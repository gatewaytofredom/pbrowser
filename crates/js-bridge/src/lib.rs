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
    LOCATION_HANDLE, NAVIGATOR_HANDLE, SESSION_STORAGE_HANDLE, WINDOW_HANDLE,
};
use crate::helpers::{eval_match_media, LocationState};
use crate::host::{CookieRecord, DomHost, EventData, HostState};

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
    native_console_methods: Vec<(NativeFnId, &'static str)>,
    dom_bridge_fn: NativeFnId,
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
        vm.set_global("sessionStorage", Value::from_host(SESSION_STORAGE_HANDLE));
        vm.set_global("location", Value::from_host(LOCATION_HANDLE));
        vm.set_global("customElements", Value::from_host(CUSTOM_ELEMENTS_HANDLE));
        vm.set_global("history", Value::from_host(HISTORY_HANDLE));
        vm.set_global("navigator", Value::from_host(NAVIGATOR_HANDLE));
        vm.set_global("innerWidth", Value::from_number(viewport_w as f64));
        vm.set_global("innerHeight", Value::from_number(viewport_h as f64));

        let console_fns = [
            "log", "warn", "error", "info", "debug", "assert", "dir", "trace", "table", "group",
            "groupEnd", "time", "timeEnd", "clear", "count",
        ];
        let mut native_console_methods = Vec::with_capacity(console_fns.len());
        if let Some(console_oid) = vm.get_global("console").and_then(|v| v.as_object()) {
            for &name in &console_fns {
                let atom = vm.atoms.intern(name);
                let nid = vm.heap.alloc_native_fn(atom, 0);
                vm.heap
                    .set_object_prop(console_oid, atom, Value::from_native_fn(nid), &mut vm.shapes);
                native_console_methods.push((nid, name));
            }
        }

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
            "__pbrowser_xhr_send",
        ];
        let mut native_window_methods = Vec::with_capacity(global_window_fns.len());
        for &name in &global_window_fns {
            let atom = vm.atoms.intern(name);
            let nid = vm.heap.alloc_native_fn(atom, 0);
            vm.set_global(name, Value::from_native_fn(nid));
            native_window_methods.push((nid, name));
        }

        let bridge_atom = vm.atoms.intern("__pbrowser_dom_bridge");
        let dom_bridge_fn = vm.heap.alloc_native_fn(bridge_atom, 0);

        let mut init_host = DefaultHostEnv::capturing();
        let _ = vm.eval(
            "if (!Object.hasOwnProperty && Object.prototype && Object.prototype.hasOwnProperty) {\n\
                 Object.hasOwnProperty = Object.prototype.hasOwnProperty;\n\
             }\n\
             class EventTarget {\n\
                 constructor() {\n\
                     this._listeners = {};\n\
                 }\n\
                 addEventListener(type, fn, opts) {\n\
                     if (typeof fn !== 'function') return;\n\
                     let t = String(type);\n\
                     if (!this._listeners) this._listeners = {};\n\
                     if (!this._listeners[t]) this._listeners[t] = [];\n\
                     let list = this._listeners[t];\n\
                     let once = !!(opts && typeof opts === 'object' && opts.once);\n\
                     let capture = (opts && typeof opts === 'object') ? !!opts.capture : !!opts;\n\
                     for (let i = 0; i < list.length; i++) {\n\
                         if (list[i].fn === fn && !!list[i].capture === capture) return;\n\
                     }\n\
                     list.push({ fn: fn, once: once, capture: capture });\n\
                 }\n\
                 removeEventListener(type, fn, opts) {\n\
                     if (!this._listeners) return;\n\
                     let t = String(type);\n\
                     let list = this._listeners[t];\n\
                     if (!list) return;\n\
                     let capture = (opts && typeof opts === 'object') ? !!opts.capture : !!opts;\n\
                     this._listeners[t] = list.filter(e => !(e.fn === fn && !!e.capture === capture));\n\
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
             class Document extends Node {}\n\
             class HTMLDocument extends Document {}\n\
             class XMLDocument extends Document {}\n\
             class DocumentType extends Node {}\n\
             class ShadowRoot extends Node {}\n\
             class Attr extends Node {}\n\
             class Window extends EventTarget {}\n\
             class CharacterData extends Node {}\n\
             class Text extends CharacterData {}\n\
             class Comment extends CharacterData {}\n\
             class ProcessingInstruction extends CharacterData {}\n\
             class CDATASection extends Text {}\n\
             class NamedNodeMap {}\n\
             class DOMTokenList {}\n\
             class DOMRectReadOnly {\n\
                 constructor(x, y, w, h) {\n\
                     this.x = x || 0; this.y = y || 0; this.width = w || 0; this.height = h || 0;\n\
                     this.top = this.y; this.left = this.x; this.right = this.x + this.width; this.bottom = this.y + this.height;\n\
                 }\n\
             }\n\
             class DOMRect extends DOMRectReadOnly {}\n\
             class CSSStyleDeclaration {\n\
                 getPropertyValue() { return ''; }\n\
                 getPropertyPriority() { return ''; }\n\
                 item() { return ''; }\n\
                 setProperty() {}\n\
                 removeProperty() { return ''; }\n\
             }\n\
             class HTMLUnknownElement extends HTMLElement {}\n\
             class HTMLCanvasElement extends HTMLElement {}\n\
             class HTMLMediaElement extends HTMLElement {}\n\
             class HTMLVideoElement extends HTMLMediaElement {}\n\
             class HTMLAudioElement extends HTMLMediaElement {}\n\
             class HTMLSourceElement extends HTMLElement {}\n\
             class HTMLPictureElement extends HTMLElement {}\n\
             class HTMLTemplateElement extends HTMLElement {}\n\
             class HTMLSlotElement extends HTMLElement {}\n\
             class HTMLDialogElement extends HTMLElement {}\n\
             class HTMLDetailsElement extends HTMLElement {}\n\
             class HTMLPreElement extends HTMLElement {}\n\
             class HTMLLabelElement extends HTMLElement {}\n\
             class HTMLFieldSetElement extends HTMLElement {}\n\
             class HTMLLegendElement extends HTMLElement {}\n\
             class HTMLOptGroupElement extends HTMLElement {}\n\
             class HTMLDataListElement extends HTMLElement {}\n\
             class HTMLProgressElement extends HTMLElement {}\n\
             class HTMLMeterElement extends HTMLElement {}\n\
             class HTMLTableSectionElement extends HTMLElement {}\n\
             class HTMLTableCaptionElement extends HTMLElement {}\n\
             class HTMLTableColElement extends HTMLElement {}\n\
             class HTMLObjectElement extends HTMLElement {}\n\
             class HTMLEmbedElement extends HTMLElement {}\n\
             class HTMLBaseElement extends HTMLElement {}\n\
             class HTMLTitleElement extends HTMLElement {}\n\
             class HTMLHRElement extends HTMLElement {}\n\
             class HTMLBRElement extends HTMLElement {}\n\
             class HTMLDListElement extends HTMLElement {}\n\
             class SVGSVGElement extends SVGElement {}\n\
             class SVGPathElement extends SVGElement {}\n\
             class SVGGElement extends SVGElement {}\n\
             class Blob {\n\
                 constructor(parts, opts) {\n\
                     this._parts = parts || [];\n\
                     this.type = (opts && opts.type) || '';\n\
                     this.size = 0;\n\
                     for (let i = 0; i < this._parts.length; i++) {\n\
                         const p = this._parts[i];\n\
                         this.size += typeof p === 'string' ? p.length : (p && p.byteLength ? p.byteLength : 0);\n\
                     }\n\
                 }\n\
                 text() { return Promise.resolve(this._parts.map(p => String(p)).join('')); }\n\
                 arrayBuffer() { return Promise.resolve(new ArrayBuffer(this.size)); }\n\
             }\n\
             class File extends Blob {\n\
                 constructor(parts, name, opts) {\n\
                     super(parts, opts);\n\
                     this.name = String(name || '');\n\
                     this.lastModified = (opts && opts.lastModified) || Date.now();\n\
                 }\n\
             }\n\
             class FormData {\n\
                 constructor() { this._entries = []; }\n\
                 append(k, v) { this._entries.push([String(k), String(v)]); }\n\
                 set(k, v) { const ks = String(k); this._entries = this._entries.filter(e => e[0] !== ks); this._entries.push([ks, String(v)]); }\n\
                 get(k) { const ks = String(k); for (let i = 0; i < this._entries.length; i++) if (this._entries[i][0] === ks) return this._entries[i][1]; return null; }\n\
                 getAll(k) { const ks = String(k); return this._entries.filter(e => e[0] === ks).map(e => e[1]); }\n\
                 has(k) { return this.get(k) !== null; }\n\
                 delete(k) { const ks = String(k); this._entries = this._entries.filter(e => e[0] !== ks); }\n\
                 forEach(fn) { for (let i = 0; i < this._entries.length; i++) fn(this._entries[i][1], this._entries[i][0], this); }\n\
             }\n\
             class TextEncoder {\n\
                 constructor() { this.encoding = 'utf-8'; }\n\
                 encode(str) {\n\
                     const s = String(str || '');\n\
                     const out = new Uint8Array(s.length);\n\
                     for (let i = 0; i < s.length; i++) out[i] = s.charCodeAt(i) & 255;\n\
                     return out;\n\
                 }\n\
             }\n\
             class TextDecoder {\n\
                 constructor(label) { this.encoding = label || 'utf-8'; }\n\
                 decode(buf) {\n\
                     if (!buf) return '';\n\
                     let s = '';\n\
                     const len = buf.length || buf.byteLength || 0;\n\
                     for (let i = 0; i < len; i++) s += String.fromCharCode((buf[i] || 0) & 255);\n\
                     return s;\n\
                 }\n\
             }\n\
             class PerformanceObserver {\n\
                 constructor(cb) { this._cb = cb; }\n\
                 observe() {}\n\
                 disconnect() {}\n\
                 takeRecords() { return []; }\n\
             }\n\
             class DOMException {\n\
                 constructor(message, name) {\n\
                     this.name = name || 'Error';\n\
                     this.message = message || '';\n\
                 }\n\
                 toString() { return this.name + ': ' + this.message; }\n\
             }\n\
             class AbortSignal extends EventTarget {\n\
                 constructor() {\n\
                     super();\n\
                     this.aborted = false;\n\
                     this.reason = undefined;\n\
                 }\n\
             }\n\
             class AbortController {\n\
                 constructor() {\n\
                     this.signal = new AbortSignal();\n\
                 }\n\
                 abort(reason) {\n\
                     if (this.signal.aborted) return;\n\
                     this.signal.aborted = true;\n\
                     this.signal.reason = reason === undefined ? new DOMException('The operation was aborted.', 'AbortError') : reason;\n\
                     this.signal.dispatchEvent(new Event('abort'));\n\
                 }\n\
             }\n\
             class DocumentFragment extends Node {}\n\
             class NodeList {}\n\
             class HTMLCollection {}\n\
             function Image(w, h) {\n\
                 var img = document.createElement('img');\n\
                 if (w !== undefined) img.width = w;\n\
                 if (h !== undefined) img.height = h;\n\
                 return img;\n\
             }\n\
             Image.prototype = HTMLImageElement.prototype;\n\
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
                     this._dispatching = false;\n\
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
                 get cancelBubble() {\n\
                     return this._propagationStopped;\n\
                 }\n\
                 set cancelBubble(v) {\n\
                     if (v) this._propagationStopped = true;\n\
                 }\n\
             }\n\
             class CustomEvent extends Event {\n\
                 constructor(type, opts) {\n\
                     super(type, opts);\n\
                     this.detail = (opts && opts.detail !== undefined) ? opts.detail : null;\n\
                 }\n\
             }\n\
             class UIEvent extends Event {}\n\
             class MouseEvent extends UIEvent {}\n\
             class PointerEvent extends MouseEvent {}\n\
             class KeyboardEvent extends UIEvent {}\n\
             class FocusEvent extends UIEvent {}\n\
             class InputEvent extends UIEvent {}\n\
             class HashChangeEvent extends Event {}\n\
             class PopStateEvent extends Event {}\n\
             class MessageEvent extends Event {}\n\
             class ErrorEvent extends Event {}\n\
             class PromiseRejectionEvent extends Event {}\n\
             const performance = {\n\
                 timeOrigin: 1700000000000,\n\
                 _t: 0,\n\
                 now() { this._t += 0.5; return this._t; },\n\
                 mark() {},\n\
                 measure() {},\n\
                 clearMarks() {},\n\
                 clearMeasures() {},\n\
                 getEntries() { return []; },\n\
                 getEntriesByName() { return []; },\n\
                 getEntriesByType() { return []; },\n\
                 timing: { navigationStart: 1700000000000, domLoading: 1700000000010, domInteractive: 1700000000020, loadEventEnd: 1700000000030 }\n\
             };\n\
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
                 get responseURL() { return this._responseURL; }\n\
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
                     this._responseURL = '';\n\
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
                     this._responseURL = '';\n\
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
                         this._responseURL = res.responseURL || this._url;\n\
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
             class ArrayBuffer {\n\
                 constructor(byteLength) {\n\
                     const n = Math.max(0, Math.floor(Number(byteLength) || 0));\n\
                     this.byteLength = n;\n\
                     this._bytes = [];\n\
                     for (let i = 0; i < n; i++) this._bytes.push(0);\n\
                 }\n\
                 slice(begin, end) {\n\
                     const len = this.byteLength;\n\
                     let s = begin === undefined ? 0 : (begin < 0 ? Math.max(len + begin, 0) : Math.min(begin, len));\n\
                     let e = end === undefined ? len : (end < 0 ? Math.max(len + end, 0) : Math.min(end, len));\n\
                     const out = new ArrayBuffer(Math.max(0, e - s));\n\
                     for (let i = 0; i < out.byteLength; i++) out._bytes[i] = this._bytes[s + i] || 0;\n\
                     return out;\n\
                 }\n\
                 static isView(v) {\n\
                     return !!(v && v._isTypedArrayView);\n\
                 }\n\
             }\n\
             class __TypedArrayBase {\n\
                 constructor(bpe, arg, byteOffset, length) {\n\
                     this._isTypedArrayView = true;\n\
                     this.BYTES_PER_ELEMENT = bpe;\n\
                     if (arg && arg._bytes && typeof arg.byteLength === 'number') {\n\
                         const off = Math.max(0, Math.floor(Number(byteOffset) || 0));\n\
                         const len = length === undefined ? Math.floor((arg.byteLength - off) / bpe) : Math.max(0, Math.floor(Number(length) || 0));\n\
                         this.buffer = arg;\n\
                         this.byteOffset = off;\n\
                         this.length = Math.max(0, len);\n\
                         this.byteLength = this.length * bpe;\n\
                         for (let i = 0; i < this.length; i++) this[i] = 0;\n\
                     } else if (typeof arg === 'number' || arg === undefined || arg === null) {\n\
                         const len = Math.max(0, Math.floor(Number(arg) || 0));\n\
                         this.buffer = new ArrayBuffer(len * bpe);\n\
                         this.byteOffset = 0;\n\
                         this.length = len;\n\
                         this.byteLength = len * bpe;\n\
                         for (let i = 0; i < len; i++) this[i] = 0;\n\
                     } else if (arg && typeof arg.length === 'number') {\n\
                         const len = Math.max(0, Math.floor(Number(arg.length) || 0));\n\
                         this.buffer = new ArrayBuffer(len * bpe);\n\
                         this.byteOffset = 0;\n\
                         this.length = len;\n\
                         this.byteLength = len * bpe;\n\
                         for (let i = 0; i < len; i++) this[i] = Number(arg[i]) || 0;\n\
                     } else {\n\
                         this.buffer = new ArrayBuffer(0);\n\
                         this.byteOffset = 0;\n\
                         this.length = 0;\n\
                         this.byteLength = 0;\n\
                     }\n\
                 }\n\
                 set(src, offset) {\n\
                     const off = Math.max(0, Math.floor(Number(offset) || 0));\n\
                     if (!src || typeof src.length !== 'number') return;\n\
                     for (let i = 0; i < src.length && (off + i) < this.length; i++) {\n\
                         this[off + i] = Number(src[i]) || 0;\n\
                     }\n\
                 }\n\
                 subarray(begin, end) {\n\
                     const len = this.length;\n\
                     const s = begin === undefined ? 0 : (begin < 0 ? Math.max(len + begin, 0) : Math.min(begin, len));\n\
                     const e = end === undefined ? len : (end < 0 ? Math.max(len + end, 0) : Math.min(end, len));\n\
                     const out = new __TypedArrayBase(this.BYTES_PER_ELEMENT, Math.max(0, e - s));\n\
                     out.buffer = this.buffer;\n\
                     out.byteOffset = this.byteOffset + s * this.BYTES_PER_ELEMENT;\n\
                     for (let i = 0; i < out.length; i++) out[i] = this[s + i];\n\
                     return out;\n\
                 }\n\
                 slice(begin, end) { return this.subarray(begin, end); }\n\
                 fill(val, start, end) {\n\
                     const len = this.length;\n\
                     const s = start === undefined ? 0 : (start < 0 ? Math.max(len + start, 0) : Math.min(start, len));\n\
                     const e = end === undefined ? len : (end < 0 ? Math.max(len + end, 0) : Math.min(end, len));\n\
                     const v = Number(val) || 0;\n\
                     for (let i = s; i < e; i++) this[i] = v;\n\
                     return this;\n\
                 }\n\
                 forEach(fn, thisArg) { for (let i = 0; i < this.length; i++) fn.call(thisArg, this[i], i, this); }\n\
                 map(fn, thisArg) { const out = new __TypedArrayBase(this.BYTES_PER_ELEMENT, this.length); for (let i = 0; i < this.length; i++) out[i] = Number(fn.call(thisArg, this[i], i, this)) || 0; return out; }\n\
                 some(fn, thisArg) { for (let i = 0; i < this.length; i++) if (fn.call(thisArg, this[i], i, this)) return true; return false; }\n\
                 every(fn, thisArg) { for (let i = 0; i < this.length; i++) if (!fn.call(thisArg, this[i], i, this)) return false; return true; }\n\
                 find(fn, thisArg) { for (let i = 0; i < this.length; i++) if (fn.call(thisArg, this[i], i, this)) return this[i]; return undefined; }\n\
                 findIndex(fn, thisArg) { for (let i = 0; i < this.length; i++) if (fn.call(thisArg, this[i], i, this)) return i; return -1; }\n\
                 indexOf(v, from) { const s = Math.max(0, from || 0); for (let i = s; i < this.length; i++) if (this[i] === v) return i; return -1; }\n\
                 includes(v, from) { return this.indexOf(v, from) !== -1; }\n\
                 join(sep) { const parts = []; for (let i = 0; i < this.length; i++) parts.push(String(this[i])); return parts.join(sep === undefined ? ',' : sep); }\n\
             }\n\
             class Int8Array extends __TypedArrayBase { constructor(a, b, c) { super(1, a, b, c); } static from(src) { return new Int8Array(src); } static of() { return new Int8Array(arguments); } }\n\
             Int8Array.BYTES_PER_ELEMENT = 1;\n\
             class Uint8Array extends __TypedArrayBase { constructor(a, b, c) { super(1, a, b, c); } static from(src) { return new Uint8Array(src); } static of() { return new Uint8Array(arguments); } }\n\
             Uint8Array.BYTES_PER_ELEMENT = 1;\n\
             class Uint8ClampedArray extends __TypedArrayBase { constructor(a, b, c) { super(1, a, b, c); } static from(src) { return new Uint8ClampedArray(src); } static of() { return new Uint8ClampedArray(arguments); } }\n\
             Uint8ClampedArray.BYTES_PER_ELEMENT = 1;\n\
             class Int16Array extends __TypedArrayBase { constructor(a, b, c) { super(2, a, b, c); } static from(src) { return new Int16Array(src); } static of() { return new Int16Array(arguments); } }\n\
             Int16Array.BYTES_PER_ELEMENT = 2;\n\
             class Uint16Array extends __TypedArrayBase { constructor(a, b, c) { super(2, a, b, c); } static from(src) { return new Uint16Array(src); } static of() { return new Uint16Array(arguments); } }\n\
             Uint16Array.BYTES_PER_ELEMENT = 2;\n\
             class Int32Array extends __TypedArrayBase { constructor(a, b, c) { super(4, a, b, c); } static from(src) { return new Int32Array(src); } static of() { return new Int32Array(arguments); } }\n\
             Int32Array.BYTES_PER_ELEMENT = 4;\n\
             class Uint32Array extends __TypedArrayBase { constructor(a, b, c) { super(4, a, b, c); } static from(src) { return new Uint32Array(src); } static of() { return new Uint32Array(arguments); } }\n\
             Uint32Array.BYTES_PER_ELEMENT = 4;\n\
             class Float32Array extends __TypedArrayBase { constructor(a, b, c) { super(4, a, b, c); } static from(src) { return new Float32Array(src); } static of() { return new Float32Array(arguments); } }\n\
             Float32Array.BYTES_PER_ELEMENT = 4;\n\
             class Float64Array extends __TypedArrayBase { constructor(a, b, c) { super(8, a, b, c); } static from(src) { return new Float64Array(src); } static of() { return new Float64Array(arguments); } }\n\
             Float64Array.BYTES_PER_ELEMENT = 8;\n\
             class DataView {\n\
                 constructor(buffer, byteOffset, byteLength) {\n\
                     this._isTypedArrayView = true;\n\
                     this.buffer = buffer || new ArrayBuffer(0);\n\
                     this.byteOffset = byteOffset || 0;\n\
                     this.byteLength = byteLength === undefined ? Math.max(0, this.buffer.byteLength - this.byteOffset) : byteLength;\n\
                 }\n\
                 getUint8(i) { return (this.buffer._bytes[this.byteOffset + i] || 0) & 255; }\n\
                 setUint8(i, v) { this.buffer._bytes[this.byteOffset + i] = v & 255; }\n\
                 getInt8(i) { const v = this.getUint8(i); return v > 127 ? v - 256 : v; }\n\
                 setInt8(i, v) { this.setUint8(i, v); }\n\
                 getUint16(i, le) { const b0 = this.getUint8(i), b1 = this.getUint8(i + 1); return le ? (b0 | (b1 << 8)) : ((b0 << 8) | b1); }\n\
                 setUint16(i, v, le) { if (le) { this.setUint8(i, v); this.setUint8(i + 1, v >> 8); } else { this.setUint8(i, v >> 8); this.setUint8(i + 1, v); } }\n\
                 getInt32(i, le) { const b0 = this.getUint8(i), b1 = this.getUint8(i + 1), b2 = this.getUint8(i + 2), b3 = this.getUint8(i + 3); return le ? (b0 | (b1 << 8) | (b2 << 16) | (b3 << 24)) : ((b0 << 24) | (b1 << 16) | (b2 << 8) | b3); }\n\
                 setInt32(i, v, le) { if (le) { this.setUint8(i, v); this.setUint8(i + 1, v >> 8); this.setUint8(i + 2, v >> 16); this.setUint8(i + 3, v >> 24); } else { this.setUint8(i, v >> 24); this.setUint8(i + 1, v >> 16); this.setUint8(i + 2, v >> 8); this.setUint8(i + 3, v); } }\n\
                 getUint32(i, le) { return this.getInt32(i, le) >>> 0; }\n\
                 setUint32(i, v, le) { this.setInt32(i, v, le); }\n\
             }\n\
             function __getConnected(Ctor) { return (Ctor && Ctor.prototype) ? Ctor.prototype.connectedCallback : undefined; }",
            &mut init_host,
        );

        let installer = vm.eval(
            "(function(__bridge) {\n\
                 const _etAdd = EventTarget.prototype.addEventListener;\n\
                 const _etRem = EventTarget.prototype.removeEventListener;\n\
                 EventTarget.prototype.addEventListener = function(type, fn, opts) {\n\
                     if (__bridge('isHost', this)) {\n\
                         __bridge('addEventListener', this, type, fn, opts);\n\
                         return;\n\
                     }\n\
                     return _etAdd.call(this, type, fn, opts);\n\
                 };\n\
                 EventTarget.prototype.removeEventListener = function(type, fn, opts) {\n\
                     if (__bridge('isHost', this)) {\n\
                         __bridge('removeEventListener', this, type, fn, opts);\n\
                         return;\n\
                     }\n\
                     return _etRem.call(this, type, fn, opts);\n\
                 };\n\
                 EventTarget.prototype.dispatchEvent = function(ev) {\n\
                     if (__bridge('isHost', this)) {\n\
                         if (!__bridge('isEventTarget', this)) {\n\
                             throw new TypeError('Illegal invocation');\n\
                         }\n\
                     } else if (!(this instanceof EventTarget)) {\n\
                         throw new TypeError('Illegal invocation');\n\
                     }\n\
                     if (!ev || typeof ev !== 'object') return true;\n\
                     if (ev._dispatching) {\n\
                         throw new DOMException('Failed to execute dispatchEvent: The event is already being dispatched.', 'InvalidStateError');\n\
                     }\n\
                     let t = String(ev.type || '');\n\
                     if (__bridge('isHost', this)) {\n\
                         let path = __bridge('eventPath', this, true);\n\
                         ev.target = this;\n\
                         ev._dispatching = true;\n\
                         const runPhase = (cur, phase, runOn) => {\n\
                             ev.currentTarget = cur;\n\
                             let flat = __bridge('getListeners', cur, t, phase);\n\
                             for (let i = 0; i < flat.length; i += 3) {\n\
                                 let cb = flat[i];\n\
                                 let once = flat[i + 1];\n\
                                 let cap = flat[i + 2];\n\
                                 if (!__bridge('consumeListener', cur, t, cb, once, cap)) continue;\n\
                                 cb.call(cur, ev);\n\
                                 if (ev._immediatePropagationStopped) break;\n\
                             }\n\
                             if (runOn && !ev._immediatePropagationStopped) {\n\
                                 let onCb = __bridge('getOnHandler', cur, t);\n\
                                 if (typeof onCb === 'function') onCb.call(cur, ev);\n\
                             }\n\
                         };\n\
                         try {\n\
                             for (let hIdx = path.length - 1; hIdx >= 1; hIdx--) {\n\
                                 if (ev._propagationStopped || ev._immediatePropagationStopped || ev.cancelBubble) break;\n\
                                 runPhase(path[hIdx], 'capture', false);\n\
                             }\n\
                             if (!(ev._propagationStopped || ev._immediatePropagationStopped || ev.cancelBubble) && path.length > 0) {\n\
                                 runPhase(path[0], 'target', true);\n\
                             }\n\
                             if (ev.bubbles) {\n\
                                 for (let hIdx = 1; hIdx < path.length; hIdx++) {\n\
                                     if (ev._propagationStopped || ev._immediatePropagationStopped || ev.cancelBubble) break;\n\
                                     runPhase(path[hIdx], 'bubble', true);\n\
                                 }\n\
                             }\n\
                         } finally {\n\
                             ev._dispatching = false;\n\
                             ev.currentTarget = null;\n\
                         }\n\
                         return !ev.defaultPrevented;\n\
                     }\n\
                     ev.target = this;\n\
                     ev.currentTarget = this;\n\
                     ev._dispatching = true;\n\
                     try {\n\
                         let list = (this._listeners && this._listeners[t]) ? this._listeners[t].slice() : [];\n\
                         for (let i = 0; i < list.length; i++) {\n\
                             let entry = list[i];\n\
                             let live = this._listeners && this._listeners[t];\n\
                             let stillPresent = false;\n\
                             if (live) {\n\
                                 for (let k = 0; k < live.length; k++) {\n\
                                     if (live[k].fn === entry.fn) {\n\
                                         stillPresent = true;\n\
                                         if (entry.once) live.splice(k, 1);\n\
                                         break;\n\
                                     }\n\
                                 }\n\
                             }\n\
                             if (!stillPresent) continue;\n\
                             entry.fn.call(this, ev);\n\
                             if (ev._immediatePropagationStopped) break;\n\
                         }\n\
                         if (!ev._immediatePropagationStopped) {\n\
                             let onHandler = this['on' + t];\n\
                             if (typeof onHandler === 'function') onHandler.call(this, ev);\n\
                         }\n\
                     } finally {\n\
                         ev._dispatching = false;\n\
                         ev.currentTarget = null;\n\
                     }\n\
                     return !ev.defaultPrevented;\n\
                 };\n\
                 HTMLElement.prototype.click = function() {\n\
                     if (__bridge('isHost', this)) {\n\
                         if (!__bridge('isHTMLElement', this)) {\n\
                             throw new TypeError('Illegal invocation');\n\
                         }\n\
                     } else if (!(this instanceof HTMLElement)) {\n\
                         throw new TypeError('Illegal invocation');\n\
                     }\n\
                     this.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true }));\n\
                 };\n\
                 function wrapHost(proto, name, Ctor, hostCheck) {\n\
                     const orig = proto[name];\n\
                     proto[name] = function(...args) {\n\
                         if (__bridge('isHost', this)) {\n\
                             if (hostCheck && !__bridge(hostCheck, this)) {\n\
                                 throw new TypeError('Illegal invocation');\n\
                             }\n\
                             return __bridge('callHost', this, name, args);\n\
                         }\n\
                         if (!(this instanceof Ctor)) {\n\
                             throw new TypeError('Illegal invocation');\n\
                         }\n\
                         return orig ? orig.apply(this, args) : undefined;\n\
                     };\n\
                 }\n\
                 const nodeMethods = ['contains', 'appendChild', 'removeChild', 'insertBefore', 'replaceChild', 'cloneNode'];\n\
                 for (let i = 0; i < nodeMethods.length; i++) wrapHost(Node.prototype, nodeMethods[i], Node, 'isNode');\n\
                 const elemMethods = [\n\
                     'getAttribute', 'hasAttribute', 'setAttribute', 'removeAttribute', 'toggleAttribute',\n\
                     'hasAttributes', 'getAttributeNames', 'getBoundingClientRect', 'matches', 'closest',\n\
                     'querySelector', 'querySelectorAll', 'getElementsByTagName', 'getElementsByClassName',\n\
                     'remove', 'append', 'prepend', 'before', 'after', 'replaceWith', 'replaceChildren',\n\
                     'insertAdjacentElement', 'insertAdjacentText', 'insertAdjacentHTML', 'scrollIntoView'\n\
                 ];\n\
                 for (let i = 0; i < elemMethods.length; i++) wrapHost(Element.prototype, elemMethods[i], Element, 'isElement');\n\
                 const styleMethods = ['getPropertyValue', 'getPropertyPriority', 'item', 'setProperty', 'removeProperty'];\n\
                 for (let i = 0; i < styleMethods.length; i++) wrapHost(CSSStyleDeclaration.prototype, styleMethods[i], CSSStyleDeclaration, 'isStyle');\n\
                 return function dispatchEvent(ev) {\n\
                     return EventTarget.prototype.dispatchEvent.call(window, ev);\n\
                 };\n\
             })",
            &mut init_host,
        );
        if let Ok(installer_fn) = installer
            && let Ok(win_dispatch) = vm.call_value(
                installer_fn,
                Value::UNDEFINED,
                &[Value::from_native_fn(dom_bridge_fn)],
                &mut init_host,
            )
        {
            vm.set_global("dispatchEvent", win_dispatch);
        }

        let mut state = HostState::new(url, viewport_w, viewport_h);
        if let Ok(proto_val) = vm.eval("Range.prototype", &mut init_host) {
            state.range_proto = proto_val.as_object();
        }
        if let Ok(proto_val) = vm.eval("DOMRect.prototype", &mut init_host) {
            state.dom_rect_proto = proto_val.as_object();
        }
        if let Ok(proto_val) = vm.eval("CSSStyleDeclaration.prototype", &mut init_host) {
            state.css_style_decl_proto = proto_val.as_object();
        }
        if let Ok(proto_val) = vm.eval("EventTarget.prototype", &mut init_host) {
            state.event_target_proto = proto_val.as_object();
        }
        if let Ok(proto_val) = vm.eval("Node.prototype", &mut init_host) {
            state.node_proto = proto_val.as_object();
        }
        if let Ok(proto_val) = vm.eval("Element.prototype", &mut init_host) {
            state.element_proto = proto_val.as_object();
        }
        if let Ok(proto_val) = vm.eval("HTMLElement.prototype", &mut init_host) {
            state.html_element_proto = proto_val.as_object();
        }
        if let Ok(proto_val) = vm.eval("Document.prototype", &mut init_host) {
            state.document_proto = proto_val.as_object();
        }
        if let Ok(proto_val) = vm.eval("Window.prototype", &mut init_host) {
            state.window_proto = proto_val.as_object();
        }
        let window_exposed_globals = [
            "EventTarget", "Node", "Element", "HTMLElement", "HTMLLinkElement",
            "HTMLScriptElement", "HTMLInputElement", "HTMLDivElement", "HTMLSpanElement",
            "HTMLStyleElement", "HTMLAnchorElement", "HTMLImageElement", "HTMLButtonElement",
            "HTMLFormElement", "HTMLBodyElement", "HTMLHeadElement", "HTMLHtmlElement",
            "HTMLParagraphElement", "HTMLHeadingElement", "HTMLUListElement", "HTMLOListElement",
            "HTMLLIElement", "HTMLTableElement", "HTMLTableRowElement", "HTMLTableCellElement",
            "HTMLSelectElement", "HTMLOptionElement", "HTMLTextAreaElement", "HTMLIFrameElement",
            "HTMLMetaElement", "SVGElement", "Document", "HTMLDocument", "XMLDocument",
            "DocumentType", "ShadowRoot", "Attr", "Window", "CharacterData", "Text", "Comment",
            "ProcessingInstruction", "CDATASection", "NamedNodeMap", "DOMTokenList",
            "DOMRectReadOnly", "DOMRect", "CSSStyleDeclaration", "HTMLUnknownElement",
            "HTMLCanvasElement", "HTMLMediaElement", "HTMLVideoElement", "HTMLAudioElement",
            "HTMLSourceElement", "HTMLPictureElement", "HTMLTemplateElement", "HTMLSlotElement",
            "HTMLDialogElement", "HTMLDetailsElement", "HTMLPreElement", "HTMLLabelElement",
            "HTMLFieldSetElement", "HTMLLegendElement", "HTMLOptGroupElement",
            "HTMLDataListElement", "HTMLProgressElement", "HTMLMeterElement",
            "HTMLTableSectionElement", "HTMLTableCaptionElement", "HTMLTableColElement",
            "HTMLObjectElement", "HTMLEmbedElement", "HTMLBaseElement", "HTMLTitleElement",
            "HTMLHRElement", "HTMLBRElement", "HTMLDListElement",
            "SVGSVGElement", "SVGPathElement", "SVGGElement", "UIEvent", "MouseEvent",
            "PointerEvent", "KeyboardEvent", "FocusEvent", "InputEvent", "HashChangeEvent",
            "PopStateEvent", "MessageEvent", "ErrorEvent", "PromiseRejectionEvent",
            "Blob", "File", "FormData", "TextEncoder", "TextDecoder", "PerformanceObserver",
            "DOMException", "AbortSignal", "AbortController", "DocumentFragment", "NodeList",
            "HTMLCollection", "performance",
            "Image", "Event", "CustomEvent", "Date", "MediaQueryList", "XMLHttpRequest",
            "Headers", "Request", "Response", "fetch", "CanvasRenderingContext2D",
            "MutationObserver", "ResizeObserver", "IntersectionObserver", "Range",
            "Selection", "getSelection", "URL", "URLSearchParams", "console", "escape",
            "unescape",
            "WeakMap", "WeakSet", "Map", "Set", "ArrayBuffer", "DataView",
            "Int8Array", "Uint8Array", "Uint8ClampedArray", "Int16Array", "Uint16Array",
            "Int32Array", "Uint32Array", "Float32Array", "Float64Array",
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
            native_console_methods,
            dom_bridge_fn,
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
            native_console_methods: &self.native_console_methods,
            dom_bridge_fn: self.dom_bridge_fn,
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

    /// Starts a parser-phase page script: sets `document.currentScript` and opens the
    /// `document.write` stream at this script's insertion point.
    pub fn begin_page_script(&mut self, node: Option<NodeId>) {
        self.set_current_script(node);
        self.state.doc_write_open = true;
        self.state.doc_write_after = None;
        self.state.doc_write_body_after = None;
    }

    /// Finishes a parser-phase page script: splices any remaining `document.write` output
    /// into `dom` (one fragment parse + one batched SoA rotation) and clears `currentScript`.
    pub fn end_page_script(&mut self, dom: &mut DomArena) {
        if !self.state.doc_write_buf.is_empty() {
            DomHost {
                dom,
                state: &mut self.state,
            }
            .flush_document_writes();
        }
        self.state.current_script = None;
    }

    /// Ends the parsing phase: later `document.write` calls are ignored instead of
    /// replacing the loaded document.
    pub fn close_document_stream(&mut self) {
        self.state.doc_write_open = false;
        self.state.doc_write_buf.clear();
    }

    /// Takes the `<script>` elements inserted by `document.write` since the last call, in
    /// document order, resolved to their current `NodeId`s.
    pub fn take_written_scripts(&mut self) -> Vec<NodeId> {
        let sids = std::mem::take(&mut self.state.written_scripts);
        sids.into_iter()
            .filter_map(|sid| self.state.nodes.resolve(sid))
            .collect()
    }

    /// Interns `node` as a stable handle that survives DOM splices (see `resolve_stable`).
    pub fn stable_id(&mut self, node: NodeId) -> u32 {
        self.state.nodes.intern(node)
    }

    /// Resolves a handle from [`JsRuntime::stable_id`] to the node's current `NodeId`.
    pub fn resolve_stable(&self, sid: u32) -> Option<NodeId> {
        self.state.nodes.resolve(sid)
    }

    /// Takes the `<form>` whose `submit()` was called by script, if any.
    pub fn take_pending_form_submit(&mut self) -> Option<NodeId> {
        self.state
            .pending_form_submit
            .take()
            .and_then(|sid| self.state.nodes.resolve(sid))
    }

    /// Attaches a shared `net::NetClient` (with its session `CookieJar`) for `XMLHttpRequest.send()`.
    pub fn set_net_client(&mut self, client: net::NetClient) {
        self.state.net_client = Some(client);
    }

    /// Attaches a computed `css::StyleTable` for `window.getComputedStyle(el)`.
    pub fn set_style_table(&mut self, styles: css::StyleTable) {
        let mut style_nodes = crate::handles::NodeTable::new();
        for idx in 0..styles.len() {
            style_nodes.intern(NodeId(idx as u32));
        }
        self.state.style_nodes = style_nodes;
        self.state.style_table = Some(styles);
        self.state.style_dirty = false;
        self.state.structural_style_dirty = false;
        self.state.stylesheet_text_dirty = false;
        self.state.recomputed_dirty = false;
        self.state.recomputed_style_table = None;
        self.state.ua_style_table = None;
        self.state.external_style_sources.clear();
        self.state.mutated_style_nodes.clear();
        self.state.selector_mutated_nodes.clear();
        self.state.inline_style_mutated_nodes.clear();
        self.state.removed_inline_props.clear();
    }

    /// Interns a DOM `NodeId` and returns its stable JS handle ID.
    pub fn intern_node(&mut self, nid: NodeId) -> u32 {
        self.state.nodes.intern(nid)
    }

    /// Resolves a stable JS handle ID to the current `NodeId` if still present in `DomArena`.
    pub fn resolve_node(&self, sid: u32) -> Option<NodeId> {
        self.state.nodes.resolve(sid)
    }

    /// Checks whether an optional `<link>` stable ID is still connected and not `disabled`.
    pub fn is_link_active(&self, dom: &DomArena, link_sid: Option<u32>) -> bool {
        self.state.is_link_active(dom, link_sid)
    }

    /// Attaches a computed `css::StyleTable` along with external stylesheet source texts so
    /// post-mutation `getComputedStyle` re-cascades preserve external stylesheet rules.
    pub fn set_style_table_with_sheets(
        &mut self,
        styles: css::StyleTable,
        external_css: Vec<String>,
    ) {
        self.set_style_table(styles);
        self.state.external_style_sources = external_css;
        self.state.external_style_links.clear();
    }

    /// Attaches external stylesheet entries keyed by their `<link>` stable node IDs so
    /// `getComputedStyle` and `ensure_layout_fresh` respect `link.disabled` and `<link>` removal.
    pub fn set_external_style_links(&mut self, links: Vec<(Option<u32>, Vec<String>)>) {
        self.state.external_style_links = links;
    }

    /// Installs an on-demand layout refresh callback invoked before reading geometry getters
    /// (`getBoundingClientRect`, `offsetWidth`, `clientWidth`, etc.) when DOM/styles are dirty.
    pub fn set_relayout_hook<F>(&mut self, hook: F)
    where
        F: FnMut(&DomArena, &css::StyleTable) -> (Vec<[f32; 4]>, f32, f32) + 'static,
    {
        self.state.relayout_hook = Some(Box::new(hook));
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
        self.state.layout_dirty = false;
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
        self.state.ready_state = "interactive";
        self.dispatch_simple_event(dom, DOCUMENT_HANDLE, "DOMContentLoaded", "", 0, true)
    }

    /// Dispatches the window `load` event (`window.onload` and `load` listeners) once all
    /// subresources are in, moving `document.readyState` to `"complete"`.
    pub fn dispatch_window_load(&mut self, dom: &mut DomArena) -> DispatchResult {
        self.state.ready_state = "complete";
        self.dispatch_simple_event(dom, WINDOW_HANDLE, "load", "", 0, false)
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
        let sid = self.state.nodes.intern(target);
        self.state.style_dirty = true;
        self.state.recomputed_dirty = true;
        self.state.ua_style_table = None;
        self.state.selector_mutated_nodes.insert(sid);
        self.state.mutated_style_nodes.insert(sid);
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
        self.state.cookies = cookies
            .iter()
            .map(|(name, value)| CookieRecord {
                name: name.clone(),
                value: value.clone(),
                path: "/".to_string(),
            })
            .collect();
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

    /// Runs any pending timers/rAF callbacks queued since the last tick, returning `true`
    /// if the DOM was mutated.
    pub fn tick_timers(&mut self, dom: &mut DomArena) -> bool {
        if self.state.pending_timers.is_empty() {
            return false;
        }
        self.state.dom_dirty = false;
        self.drain_timers(dom);
        self.state.dom_dirty
    }

    /// Returns `true` if there are queued timer/rAF callbacks waiting to run.
    pub fn has_pending_timers(&self) -> bool {
        !self.state.pending_timers.is_empty()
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
                    native_console_methods: &self.native_console_methods,
                    dom_bridge_fn: self.dom_bridge_fn,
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
                    native_console_methods: &self.native_console_methods,
                    dom_bridge_fn: self.dom_bridge_fn,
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
                let path = crate::host::build_event_path(
                    dom,
                    &mut self.state.nodes,
                    disp.target,
                    true,
                );
                let eid = self.state.events.len() as u32;
                self.state.events.push(EventData {
                    event_type: disp.event_type.clone(),
                    target: disp.target,
                    current_target: Some(disp.target),
                    key: String::new(),
                    key_code: 0,
                    bubbles: disp.bubbles,
                    cancelable: true,
                    default_prevented: false,
                    propagation_stopped: false,
                    immediate_propagation_stopped: false,
                    dispatching: false,
                });
                let ev_val = if disp.event_val.is_undefined() {
                    Value::from_host(HandleKind::Event(eid).to_handle())
                } else {
                    disp.event_val
                };
                self.run_listeners_for_path(
                    dom,
                    eid,
                    ev_val,
                    &disp.event_type,
                    &path,
                    disp.bubbles,
                );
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
                    native_console_methods: &self.native_console_methods,
                    dom_bridge_fn: self.dom_bridge_fn,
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
            current_target: Some(target),
            key: key.to_string(),
            key_code,
            bubbles: false,
            cancelable: true,
            default_prevented: false,
            propagation_stopped: false,
            immediate_propagation_stopped: false,
            dispatching: false,
        });
        let ev_val = Value::from_host(HandleKind::Event(eid).to_handle());
        let mut targets = vec![target];
        if include_window && target != WINDOW_HANDLE {
            targets.push(WINDOW_HANDLE);
        }
        self.run_listeners_for_path(dom, eid, ev_val, event_type, &targets, include_window);
        self.drain_upgrades(dom);
        self.drain_dispatches(dom);
        self.drain_timers(dom);
        self.drain_upgrades(dom);
        self.drain_dispatches(dom);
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
            current_target: Some(target),
            key: key.to_string(),
            key_code,
            bubbles: true,
            cancelable: true,
            default_prevented: false,
            propagation_stopped: false,
            immediate_propagation_stopped: false,
            dispatching: false,
        });
        let ev_val = Value::from_host(HandleKind::Event(eid).to_handle());
        let path = crate::host::build_event_path(dom, &mut self.state.nodes, target, true);

        self.run_listeners_for_path(dom, eid, ev_val, event_type, &path, true);
        self.drain_upgrades(dom);
        self.drain_dispatches(dom);
        self.drain_timers(dom);
        self.drain_upgrades(dom);
        self.drain_dispatches(dom);
        DispatchResult {
            dom_dirty: self.take_dom_dirty(),
            default_prevented: self.state.events[eid as usize].default_prevented,
        }
    }

    fn sync_event_propagation_flags(
        &mut self,
        eid: u32,
        ev_val: Value,
        prop_stopped_atom: pjs::AtomId,
        imm_stopped_atom: pjs::AtomId,
        cancel_bubble_atom: pjs::AtomId,
    ) {
        if let Some(oid) = ev_val.as_object() {
            let prop_stopped = self
                .vm
                .heap
                .get_object_prop(oid, prop_stopped_atom, &self.vm.shapes)
                .is_some_and(|(v, _)| js_val_is_truthy(&self.vm, v));
            let imm_stopped = self
                .vm
                .heap
                .get_object_prop(oid, imm_stopped_atom, &self.vm.shapes)
                .is_some_and(|(v, _)| js_val_is_truthy(&self.vm, v));
            let cancel_bubble = self
                .vm
                .heap
                .get_object_prop(oid, cancel_bubble_atom, &self.vm.shapes)
                .is_some_and(|(v, _)| js_val_is_truthy(&self.vm, v));
            let ev = &mut self.state.events[eid as usize];
            if imm_stopped {
                ev.immediate_propagation_stopped = true;
                ev.propagation_stopped = true;
            } else if prop_stopped || cancel_bubble {
                ev.propagation_stopped = true;
            }
        }
    }

    fn run_listeners_for_path(
        &mut self,
        dom: &mut DomArena,
        eid: u32,
        ev_val: Value,
        event_type: &str,
        path: &[HostHandle],
        run_bubble: bool,
    ) {
        if path.is_empty() {
            return;
        }
        let cur_target_atom = self.vm.atoms.intern("currentTarget");
        let prop_stopped_atom = self.vm.atoms.intern("_propagationStopped");
        let imm_stopped_atom = self.vm.atoms.intern("_immediatePropagationStopped");
        let cancel_bubble_atom = self.vm.atoms.intern("cancelBubble");
        let dispatching_atom = self.vm.atoms.intern("_dispatching");
        self.state.events[eid as usize].dispatching = true;
        if let Some(oid) = ev_val.as_object() {
            self.vm
                .heap
                .set_object_prop(oid, dispatching_atom, Value::TRUE, &mut self.vm.shapes);
        }

        let mut invoke_phase = |cur_target: HostHandle, phase_filter: Option<bool>, run_on: bool| -> bool {
            self.sync_event_propagation_flags(
                eid,
                ev_val,
                prop_stopped_atom,
                imm_stopped_atom,
                cancel_bubble_atom,
            );
            if self.state.events[eid as usize].propagation_stopped
                || self.state.events[eid as usize].immediate_propagation_stopped
            {
                return false;
            }
            self.state.events[eid as usize].current_target = Some(cur_target);
            if let Some(oid) = ev_val.as_object() {
                self.vm.heap.set_object_prop(
                    oid,
                    cur_target_atom,
                    Value::from_host(cur_target),
                    &mut self.vm.shapes,
                );
            }

            let callbacks: Vec<(Value, bool)> = self
                .state
                .listeners
                .get(&cur_target)
                .map(|list| {
                    list.iter()
                        .filter(|e| {
                            e.event_type == event_type
                                && phase_filter.is_none_or(|cap| e.capture == cap)
                        })
                        .map(|e| (e.callback, e.capture))
                        .collect()
                })
                .unwrap_or_default();

            let this_val = Value::from_host(cur_target);
            for (cb, cap) in callbacks {
                let should_run = if let Some(list) = self.state.listeners.get_mut(&cur_target)
                    && let Some(pos) = list.iter().position(|e| {
                        e.event_type == event_type && e.callback == cb && e.capture == cap
                    })
                {
                    if list[pos].once {
                        list.remove(pos);
                        if list.is_empty() {
                            self.state.listeners.remove(&cur_target);
                        }
                    }
                    true
                } else {
                    false
                };
                if !should_run {
                    continue;
                }
                let mut bridge = GlobalForwardingHost {
                    inner: DomHost {
                        dom,
                        state: &mut self.state,
                    },
                    native_window_methods: &self.native_window_methods,
                    native_console_methods: &self.native_console_methods,
                    dom_bridge_fn: self.dom_bridge_fn,
                };
                let _ = self.vm.call_value(cb, this_val, &[ev_val], &mut bridge);
                self.sync_event_propagation_flags(
                    eid,
                    ev_val,
                    prop_stopped_atom,
                    imm_stopped_atom,
                    cancel_bubble_atom,
                );
                if self.state.events[eid as usize].immediate_propagation_stopped {
                    break;
                }
            }
            if run_on
                && !self.state.events[eid as usize].immediate_propagation_stopped
                && let Some(&on_cb) = self
                    .state
                    .on_handlers
                    .get(&(cur_target, event_type.to_string()))
                && on_cb.is_callable()
            {
                let mut bridge = GlobalForwardingHost {
                    inner: DomHost {
                        dom,
                        state: &mut self.state,
                    },
                    native_window_methods: &self.native_window_methods,
                    native_console_methods: &self.native_console_methods,
                    dom_bridge_fn: self.dom_bridge_fn,
                };
                let _ = self.vm.call_value(on_cb, this_val, &[ev_val], &mut bridge);
                self.sync_event_propagation_flags(
                    eid,
                    ev_val,
                    prop_stopped_atom,
                    imm_stopped_atom,
                    cancel_bubble_atom,
                );
            }
            true
        };

        let target = path[0];
        let ancestors = &path[1..];
        let mut stopped = false;
        for &anc in ancestors.iter().rev() {
            if !invoke_phase(anc, Some(true), false) {
                stopped = true;
                break;
            }
        }
        if !stopped && !invoke_phase(target, None, true) {
            stopped = true;
        }
        if !stopped && run_bubble {
            for &anc in ancestors {
                if !invoke_phase(anc, Some(false), true) {
                    break;
                }
            }
        }
        self.state.events[eid as usize].dispatching = false;
        self.state.events[eid as usize].current_target = None;
        if let Some(oid) = ev_val.as_object() {
            self.vm
                .heap
                .set_object_prop(oid, dispatching_atom, Value::FALSE, &mut self.vm.shapes);
            self.vm
                .heap
                .set_object_prop(oid, cur_target_atom, Value::NULL, &mut self.vm.shapes);
        }
    }
}

fn js_val_is_truthy(vm: &Vm, v: Value) -> bool {
    if v.is_nullish() {
        false
    } else if let Some(b) = v.as_bool() {
        b
    } else if let Some(i) = v.as_i32() {
        i != 0
    } else if let Some(n) = v.as_number() {
        n != 0.0 && !n.is_nan()
    } else if let Some(sid) = v.as_string() {
        !vm.heap.strings.get(sid).is_empty()
    } else if let Some(aid) = v.as_atom() {
        !vm.atoms.get(aid).is_empty()
    } else {
        true
    }
}

struct GlobalForwardingHost<'a, 'b> {
    inner: DomHost<'a>,
    native_window_methods: &'b [(NativeFnId, &'static str)],
    native_console_methods: &'b [(NativeFnId, &'static str)],
    dom_bridge_fn: NativeFnId,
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
        if id == self.dom_bridge_fn {
            return self.inner.handle_dom_bridge(args, ctx);
        }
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
        if let Some(&(_, name)) = self.native_console_methods.iter().find(|&&(nid, _)| nid == id) {
            match name {
                "clear" => {}
                "assert" => {
                    let ok = args
                        .first()
                        .is_some_and(|&v| self.inner.is_truthy(v, ctx));
                    if !ok {
                        let rest: Vec<String> = args
                            .iter()
                            .skip(1)
                            .map(|&v| self.inner.value_to_string(v, ctx))
                            .collect();
                        let msg = if rest.is_empty() {
                            "Assertion failed".to_string()
                        } else {
                            format!("Assertion failed: {}", rest.join(" "))
                        };
                        self.inner.console_log(&msg);
                    }
                }
                _ => {
                    let parts: Vec<String> = args
                        .iter()
                        .map(|&v| self.inner.value_to_string(v, ctx))
                        .collect();
                    self.inner.console_log(&parts.join(" "));
                }
            }
            return Ok(Value::UNDEFINED);
        }
        if (id.0 as usize) < ctx.heap.native_fns.len() {
            let entry = ctx.heap.native_fns[id.0 as usize];
            let name_atom = entry.name;
            let target = this.as_host().unwrap_or(HostHandle(entry.tag));
            return self.inner.call_method(target, name_atom, args, ctx);
        }
        Err(JsError::HostError(format!("unhandled native fn {}", id.0)))
    }

    fn delete_property(
        &mut self,
        ctx: &mut HostContext<'_>,
        handle: HostHandle,
        prop: pjs::AtomId,
    ) -> Result<bool, JsError> {
        self.inner.delete_property(ctx, handle, prop)
    }

    fn own_keys(
        &mut self,
        ctx: &mut HostContext<'_>,
        handle: HostHandle,
    ) -> Result<Vec<pjs::AtomId>, JsError> {
        self.inner.own_keys(ctx, handle)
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
            Some("btn:ok,box,body,html,doc,win,mql,xhr:7,glob")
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

    #[test]
    fn computed_style_backed_by_style_table_and_read_only() {
        let mut doc = parse_html(
            r#"<!doctype html><html><body>
                <div id="box" style="color: blue;"><span>Hi</span></div>
                <div id="extra"></div>
            </body></html>"#,
        );
        let viewport = css::Viewport {
            width: 1280.0,
            height: 800.0,
        };
        let sheet = css::parse_stylesheet(
            "#box { display: flex; background-color: rgb(255, 0, 0); float: left; }",
            viewport,
        );
        let styles = css::compute_styles(
            &doc.dom,
            &[sheet],
            viewport,
            css::InteractionState::default(),
        );
        let mut rt = JsRuntime::new("https://example.com/", 1280.0, 800.0);
        rt.set_style_table(styles);

        rt.exec_script(
            &mut doc.dom,
            r#"
            const box = document.getElementById("box");
            const cs = window.getComputedStyle(box);
            const disp = cs.display;
            const bg1 = cs.backgroundColor;
            const bg2 = cs.getPropertyValue("background-color");
            const flt = cs.cssFloat;
            const clr = cs.color;
            const prio = cs.getPropertyPriority("display");

            // Read-only: mutating computed style must not affect inline style or computed style
            cs.color = "green";
            cs.setProperty("background-color", "yellow");
            cs.removeProperty("display");
            const inlineColorAfter = box.style.color;

            // Inline override when dom_dirty is true
            box.style.display = "none";
            const dispAfterInline = cs.display;

            // Non-host fallback returns CSSStyleDeclaration-like object
            const csNull = getComputedStyle(null);
            const csObj = getComputedStyle(new HTMLDivElement());
            const csNullGet = csNull.getPropertyValue("color");
            const csObjType = typeof csObj.getPropertyValue;

            // Structural DOM move invalidates external StyleTable when external CSS text is absent,
            // while preserving current inline styles (`display: none`).
            const extra = document.getElementById("extra");
            document.body.insertBefore(extra, box);
            const bgAfterMove = cs.backgroundColor;
            const dispAfterMove = cs.display;

            box.setAttribute(
                "data-cs",
                `${disp}|${bg1}|${bg2}|${flt}|${clr}|${prio}|${inlineColorAfter}|${dispAfterInline}|${csNullGet}|${csObjType}|${bgAfterMove}|${dispAfterMove}`
            );
            "#,
        )
        .expect("computed style script should succeed");

        let box_el = css::query_selector(&doc.dom, NodeId::ROOT, "#box").unwrap();
        assert_eq!(
            doc.dom.attr(box_el, "data-cs"),
            Some(
                "flex|rgb(255, 0, 0)|rgb(255, 0, 0)|left|rgb(0, 0, 255)||blue|none||function|rgba(0, 0, 0, 0)|none"
            )
        );
    }

    #[test]
    fn element_attributes_named_node_map_and_attr_parity() {
        let mut doc = parse_html(
            r#"<!doctype html><html><body>
                <div id="el" class="a" data-role="nav"></div>
            </body></html>"#,
        );
        let mut rt = JsRuntime::new("https://example.com/", 1280.0, 800.0);
        rt.exec_script(
            &mut doc.dom,
            r#"
            const el = document.getElementById("el");
            const attrs = el.attributes;
            const len1 = attrs.length;
            const a0 = attrs[0];
            const a0Item = attrs.item(0);
            const aId = attrs.getNamedItem("id");
            const sameIdentity = (a0 === a0Item) && (a0 === aId);
            const outOfBoundsItem = attrs.item(99);
            const outOfBoundsIdx = attrs[99];

            const meta = `${aId.nodeType}|${aId.specified}|${aId.name}|${aId.nodeName}|${aId.value}|${aId.nodeValue}|${aId.textContent}|${aId.ownerElement === el}|${aId.ownerDocument === document}`;

            // Mutating Attr.value updates DomArena
            const roleAttr = attrs.getNamedItem("data-role");
            roleAttr.value = "banner";
            const roleAfter = el.getAttribute("data-role");

            // removeNamedItem detaches Attr while preserving name/value
            const removed = attrs.removeNamedItem("data-role");
            const sameDetached = removed === roleAttr;
            const detachedState = `${removed.ownerElement}|${removed.value}|${el.hasAttribute("data-role")}`;

            // setNamedItem re-attaches detached Attr, and replaces existing Attr cleanly
            const setResNew = attrs.setNamedItem(removed);
            const reattached = `${setResNew}|${removed.ownerElement === el}|${el.getAttribute("data-role")}`;

            // removeAttribute also detaches cached Attr
            const clsAttr = attrs.getNamedItem("class");
            el.removeAttribute("class");
            const clsDetached = `${clsAttr.ownerElement}|${clsAttr.value}|${el.hasAttribute("class")}`;

            el.setAttribute("data-meta", meta);
            el.setAttribute("data-res", `${len1}|${sameIdentity}|${outOfBoundsItem}|${outOfBoundsIdx}|${roleAfter}|${sameDetached}|${detachedState}|${reattached}|${clsDetached}`);
            "#,
        )
        .expect("attributes NamedNodeMap script should succeed");

        let el = css::query_selector(&doc.dom, NodeId::ROOT, "#el").unwrap();
        assert_eq!(
            doc.dom.attr(el, "data-meta"),
            Some("2|true|id|id|el|el|el|true|true")
        );
        assert_eq!(
            doc.dom.attr(el, "data-res"),
            Some("3|true|null|undefined|banner|true|null|banner|false|null|true|banner|null|a|false")
        );
    }

    #[test]
    fn style_dataset_and_classlist_parity() {
        let mut doc = parse_html(
            r#"<!doctype html><html><body>
                <div id="el" class="alpha beta" data-v1-2="ok" data-item-id="9"></div>
            </body></html>"#,
        );
        let mut rt = JsRuntime::new("https://example.com/", 1280.0, 800.0);

        // Unit tests for helper functions & DomHost dataset helpers
        assert_eq!(crate::helpers::kebab_to_camel("item-id"), "itemId");
        assert_eq!(crate::helpers::kebab_to_camel("v1-2"), "v1-2");
        assert_eq!(crate::helpers::kebab_to_camel("a-b-c"), "aBC");
        assert_eq!(crate::helpers::style_prop_to_kebab("cssFloat"), "float");
        assert_eq!(crate::helpers::style_prop_to_kebab("css-float"), "float");

        {
            let el_nid = css::query_selector(&doc.dom, NodeId::ROOT, "#el").unwrap();
            let sid = rt.state.nodes.intern(el_nid);
            let mut host = DomHost {
                dom: &mut doc.dom,
                state: &mut rt.state,
            };
            assert_eq!(host.dataset_keys(sid), vec!["v1-2", "itemId"]);
            assert!(host.delete_dataset_prop(sid, "itemId"));
            assert_eq!(host.dataset_keys(sid), vec!["v1-2"]);
        }

        rt.exec_script(
            &mut doc.dom,
            r#"
            const el = document.getElementById("el");

            // style parity
            el.style.cssFloat = "right";
            el.style.setProperty("color", "crimson", "important");
            const clrVal = el.style.getPropertyValue("color");
            const clrPrio = el.style.getPropertyPriority("color");
            const fltVal = el.style.getPropertyValue("cssFloat");
            const styleLen1 = el.style.length;
            const styleItem0 = el.style.item(0);
            const styleIdx0 = el.style[0];
            el.style.setProperty("color", null);
            const clrAfterNull = el.style.getPropertyValue("color");
            const hasSetPropFn = typeof el.style.setProperty === "function";

            // classList parity
            const clIdx0 = el.classList[0];
            const clItem1 = el.classList.item(1);
            const clItemMissing = el.classList.item(99);
            const clIdxMissing = el.classList[99];
            const hasAddFn = typeof el.classList.add === "function";
            el.classList.value = "x y";
            const t1 = el.classList.toggle("x", undefined); // removes "x"
            const t2 = el.classList.toggle("x", undefined); // adds "x" back
            const t3 = el.classList.toggle("z", true);
            const clFinal = el.classList.toString();

            el.setAttribute(
                "data-out",
                `${clrVal}|${clrPrio}|${fltVal}|${styleLen1}|${styleItem0}|${styleIdx0}|${clrAfterNull}|${hasSetPropFn}|${clIdx0}|${clItem1}|${clItemMissing}|${clIdxMissing}|${hasAddFn}|${t1}|${t2}|${t3}|${clFinal}`
            );
            "#,
        )
        .expect("style/dataset/classList script should succeed");

        let el = css::query_selector(&doc.dom, NodeId::ROOT, "#el").unwrap();
        assert_eq!(
            doc.dom.attr(el, "data-out"),
            Some("crimson|important|right|2|float|float||true|alpha|beta|null|undefined|true|false|true|true|y x z")
        );
    }

    #[test]
    fn session_storage_cookies_console_and_match_media() {
        let mut doc = parse_html("<!doctype html><html><body><div id='out'></div></body></html>");
        let mut rt = JsRuntime::new("https://example.org/sub/page.html", 1280.0, 720.0);
        rt.seed_cookies(&[("seeded".to_string(), "1".to_string())]);

        rt.exec_script(
            &mut doc.dom,
            r#"
            // 1. sessionStorage isolated from localStorage
            localStorage.setItem("k", "local");
            sessionStorage.setItem("k", "session");
            sessionStorage.setItem("s2", "v2");
            const storageRes = [
                localStorage.getItem("k"),
                sessionStorage.getItem("k"),
                localStorage.length,
                sessionStorage.length,
                sessionStorage.key(1),
                typeof sessionStorage.getItem,
                typeof sessionStorage.clear
            ].join(",");
            sessionStorage.removeItem("s2");
            const ssLenAfterRemove = sessionStorage.length;
            sessionStorage.clear();
            const lsStillThere = localStorage.getItem("k");

            // 2. document.cookie path scoping, expires, and max-age=-1
            document.cookie = "subonly=yes; path=/sub";
            document.cookie = "other=no; path=/other";
            document.cookie = "future=ok; expires=Wed, 01 Jan 2099 00:00:00 GMT";
            document.cookie = "expired=dead; path=/";
            document.cookie = "expired=dead; path=/; expires=Thu, 01 Jan 1970 00:00:00 GMT";
            document.cookie = "neg=gone; path=/";
            document.cookie = "neg=gone; path=/; max-age=-1";
            const cookieStr = document.cookie;

            // 3. console methods & detached calls
            console.log("c-log");
            console.warn("c-warn");
            console.error("c-err");
            console.info("c-info");
            console.debug("c-debug");
            console.assert(false, "c-assert");
            console.assert(true, "should-not-log");
            const detachedLog = console.log;
            detachedLog("c-detached", 42);
            const consoleTypes = `${typeof console.log}|${typeof console.warn}|${"error" in console}|${typeof console.assert}`;

            // 4. matchMedia (height, orientation, compound, and comma-separated pointer: fine)
            const mmH = matchMedia("(min-height: 700px)").matches;
            const mmLand = matchMedia("(orientation: landscape)").matches;
            const mmPort = matchMedia("(orientation: portrait)").matches;
            const mmRange = matchMedia("(min-width: 600px) and (max-width: 1400px)").matches;
            const mmW3 = matchMedia("only print, only all and (pointer: fine)").matches;

            const out = document.getElementById("out");
            out.setAttribute("data-storage", `${storageRes}|${ssLenAfterRemove}|${lsStillThere}`);
            out.setAttribute("data-cookie", cookieStr);
            out.setAttribute("data-console", consoleTypes);
            out.setAttribute("data-mm", `${mmH}|${mmLand}|${mmPort}|${mmRange}|${mmW3}`);
            "#,
        )
        .expect("storage/cookie/console/matchMedia script should succeed");

        let out = css::query_selector(&doc.dom, NodeId::ROOT, "#out").unwrap();
        assert_eq!(
            doc.dom.attr(out, "data-storage"),
            Some("local,session,1,2,s2,function,function|1|local")
        );
        assert_eq!(
            doc.dom.attr(out, "data-cookie"),
            Some("seeded=1; subonly=yes; future=ok")
        );
        assert_eq!(
            doc.dom.attr(out, "data-console"),
            Some("function|function|true|function")
        );
        assert_eq!(
            doc.dom.attr(out, "data-mm"),
            Some("true|true|false|true|true")
        );
        assert_eq!(
            rt.logs(),
            &[
                "c-log",
                "c-warn",
                "c-err",
                "c-info",
                "c-debug",
                "Assertion failed: c-assert",
                "c-detached 42",
            ]
        );
    }

    #[test]
    fn anchor_url_navigator_mutations_reflected_attrs_and_prototypes() {
        let mut doc = parse_html(
            r#"<!doctype html><html><head>
                <link id="lnk" rel="stylesheet" href="app.css" media="only print, only all and (pointer: fine)">
            </head><body>
                <a id="rel-a" href="ch01-00-getting-started.html?v=2#intro">Ch1</a>
                <img id="pic" srcset="a.png 1x, b.png 2x" sizes="100vw" loading="lazy" crossorigin="anonymous">
                <div id="host" lang="en" dir="ltr" tabindex="2"><span id="mid">M</span></div>
                <my-widget id="w"></my-widget>
            </body></html>"#,
        );
        let mut rt = JsRuntime::new("https://doc.rust-lang.org/book/", 1280.0, 800.0);

        rt.exec_script(
            &mut doc.dom,
            r##"
            // 1. <a> URL decomposition (doc.rust-lang.org/book/ searcher.js & toc.js pattern)
            const a = document.createElement("a");
            a.href = "https://example.org:8443/docs/index.html?q=rust#top";
            const aParts = [
                a.protocol.replace(":", ""),
                a.host,
                a.hostname,
                a.port,
                a.pathname,
                a.search,
                a.hash.replace("#", ""),
                a.origin
            ].join("|");
            a.pathname = "/updated";
            a.hash = "bottom";
            const aUpdated = a.href;

            const relA = document.getElementById("rel-a");
            const relResolved = `${relA.href}|${relA.getAttribute("href")}|${relA.pathname}|${relA.search}|${relA.hash}`;

            // 2. Navigator (example.com + react.dev)
            const navHasLang = navigator.languages.some(l => l.split("-")[0] === "en");
            const navPlatform = navigator.platform;
            const navMeta = `${navHasLang}|${typeof navPlatform === "string" && navPlatform.length > 0}|${navigator.cookieEnabled}|${navigator.onLine}|${navigator.hardwareConcurrency}`;

            // 3. ParentNode / ChildNode mutations
            const host = document.getElementById("host");
            const mid = document.getElementById("mid");
            const p0 = document.createElement("b");
            p0.textContent = "P0";
            host.prepend(p0);
            const b1 = document.createElement("i");
            b1.textContent = "B1";
            mid.before(b1);
            const a1 = document.createElement("u");
            a1.textContent = "A1";
            mid.after(a1);
            const rep = document.createElement("em");
            rep.textContent = "EM";
            mid.replaceWith(rep);
            const order1 = host.children.map(c => c.tagName).join(",");
            const fin = document.createElement("p");
            fin.textContent = "FIN";
            host.replaceChildren(fin);
            const order2 = host.children.map(c => c.tagName).join(",");

            // 4. Reflected attributes & www.w3.org link.media + matchMedia
            const lnk = document.getElementById("lnk");
            const lnkMatch = window.matchMedia(lnk.media).matches;
            const pic = document.getElementById("pic");
            const refAttrs = `${lnkMatch}|${host.lang}|${host.dir}|${host.tabIndex}|${pic.srcset}|${pic.sizes}|${pic.loading}|${pic.crossOrigin}`;
            host.lang = "fr";

            // 5. Prototypes, DOMRect instanceof, performance, Object.hasOwnProperty, custom element method
            Element.prototype.customTagUpper = function() { return this.tagName + "!"; };
            Document.prototype.docMarker = function() { return "doc-ok"; };
            class MyWidget extends HTMLElement {
                greet() { return "widget-ok"; }
            }
            customElements.define("my-widget", MyWidget);
            const w = document.getElementById("w");
            const rect = host.getBoundingClientRect();
            const protoRes = `${host.customTagUpper()}|${host.matches("div")}|${document.docMarker()}|${w.greet()}|${rect instanceof DOMRect}|${typeof window.performance === "object"}|${typeof Object.hasOwnProperty === "function"}`;

            host.setAttribute("data-a", aParts);
            host.setAttribute("data-a-upd", aUpdated);
            host.setAttribute("data-rel-a", relResolved);
            host.setAttribute("data-nav", navMeta);
            host.setAttribute("data-mut", `${order1}|${order2}`);
            host.setAttribute("data-ref", refAttrs);
            host.setAttribute("data-proto", protoRes);
            "##,
        )
        .expect("anchor/navigator/mutations/prototypes script should succeed");

        let host = css::query_selector(&doc.dom, NodeId::ROOT, "#host").unwrap();
        assert_eq!(
            doc.dom.attr(host, "data-a"),
            Some("https|example.org:8443|example.org|8443|/docs/index.html|?q=rust|top|https://example.org:8443")
        );
        assert_eq!(
            doc.dom.attr(host, "data-a-upd"),
            Some("https://example.org:8443/updated?q=rust#bottom")
        );
        assert_eq!(
            doc.dom.attr(host, "data-rel-a"),
            Some("https://doc.rust-lang.org/book/ch01-00-getting-started.html?v=2#intro|ch01-00-getting-started.html?v=2#intro|/book/ch01-00-getting-started.html|?v=2|#intro")
        );
        assert_eq!(
            doc.dom.attr(host, "data-nav"),
            Some("true|true|true|true|4")
        );
        assert_eq!(
            doc.dom.attr(host, "data-mut"),
            Some("B,I,EM,U|P")
        );
        assert_eq!(
            doc.dom.attr(host, "data-ref"),
            Some("true|en|ltr|2|a.png 1x, b.png 2x|100vw|lazy|anonymous")
        );
        assert_eq!(doc.dom.attr(host, "lang"), Some("fr"));
        assert_eq!(
            doc.dom.attr(host, "data-proto"),
            Some("DIV!|true|doc-ok|widget-ok|true|true|true")
        );
    }

    #[test]
    fn game_html_style_click_inner_html_and_el_click_dispatch() {
        let mut doc = parse_html(
            r#"<!doctype html><html><body>
                <div id="status" class="status-banner">Ready</div>
                <div id="board" class="board"></div>
                <button id="btn-new">New</button>
            </body></html>"#,
        );
        let mut rt = JsRuntime::new("file:///game.html", 1280.0, 800.0);
        rt.exec_script(
            &mut doc.dom,
            r#"
            let moves = 0;
            const board = document.getElementById("board");
            const status = document.getElementById("status");
            function render() {
                status.textContent = "Moves: " + moves;
                status.className = moves > 0 ? "status-banner active" : "status-banner";
                let html = "";
                for (let i = 0; i < 4; i++) {
                    html += '<div id="c-' + i + '" class="' + (i < moves ? 'cell open' : 'cell') + '">' + i + '</div>';
                }
                board.innerHTML = html;
                for (let i = 0; i < 4; i++) {
                    const cell = document.getElementById("c-" + i);
                    cell.addEventListener("click", function(e) {
                        moves++;
                        status.setAttribute("data-clicked", e.type + ":" + (e.target === cell) + ":" + e.bubbles);
                        render();
                    });
                }
            }
            document.getElementById("btn-new").addEventListener("click", function() {
                moves = 0;
                render();
            });
            render();
            document.getElementById("c-0").click();
            "#,
        )
        .expect("game.html-style click script should succeed");

        let status = css::query_selector(&doc.dom, NodeId::ROOT, "#status").unwrap();
        assert_eq!(
            crate::helpers::collect_text_content(&doc.dom, status),
            "Moves: 1"
        );
        assert_eq!(doc.dom.attr_class(status), Some("status-banner active"));
        assert_eq!(
            doc.dom.attr(status, "data-clicked"),
            Some("click:true:true")
        );

        // Dispatch click from Rust onto the re-rendered c-1 cell and btn-new
        let c1 = css::query_selector(&doc.dom, NodeId::ROOT, "#c-1").unwrap();
        let res1 = rt.dispatch_click(&mut doc.dom, c1);
        assert!(res1.dom_dirty);
        assert_eq!(
            crate::helpers::collect_text_content(&doc.dom, status),
            "Moves: 2"
        );

        let btn_new = css::query_selector(&doc.dom, NodeId::ROOT, "#btn-new").unwrap();
        rt.dispatch_click(&mut doc.dom, btn_new);
        assert_eq!(
            crate::helpers::collect_text_content(&doc.dom, status),
            "Moves: 0"
        );
        assert_eq!(doc.dom.attr_class(status), Some("status-banner"));
    }

    #[test]
    fn host_env_delete_property_and_own_keys_end_to_end() {
        let mut doc = parse_html(
            r#"<!doctype html><html><body>
                <div id="el" class="alpha beta" style="color: red; font-size: 14px;" data-foo="bar" data-item-id="42"></div>
                <div id="out"></div>
            </body></html>"#,
        );
        let mut rt = JsRuntime::new("https://example.com/", 1280.0, 800.0);

        rt.exec_script(
            &mut doc.dom,
            r#"
            const el = document.getElementById("el");
            const out = document.getElementById("out");

            // 1. dataset own_keys (`Object.keys` + `for..in`)
            const dsKeysBefore = Object.keys(el.dataset).join(",");
            const dsForIn = [];
            for (const k in el.dataset) dsForIn.push(k);

            // 2. NamedNodeMap, ClassList, Style own_keys
            const attrKeys = Object.keys(el.attributes).join(",");
            const clKeys = Object.keys(el.classList).join(",");
            const styleKeys = Object.keys(el.style).join(",");

            // 3. localStorage & sessionStorage own_keys + delete_property
            localStorage.setItem("ls1", "a");
            localStorage.setItem("ls2", "b");
            const lsKeysBefore = Object.keys(localStorage).join(",");
            const lsDel = delete localStorage.ls1;
            const lsKeysAfter = Object.keys(localStorage).join(",");

            sessionStorage.setItem("ss1", "x");
            sessionStorage.setItem("ss2", "y");
            const ssDel = delete sessionStorage.ss1;
            const ssKeysAfter = Object.keys(sessionStorage).join(",");

            // 4. Node expando & on* handler delete_property + own_keys
            el.expProp = "v1";
            const nodeKeysBefore = Object.keys(el).join(",");
            delete el.expProp;
            const expAfter = el.expProp;
            let clicked = 0;
            el.onclick = function() { clicked++; };
            delete el.onclick;
            const onclickAfter = el.onclick;

            out.setAttribute(
                "data-res",
                `${dsKeysBefore}|${dsForIn.join(",")}|${attrKeys}|${clKeys}|${styleKeys}|${lsKeysBefore}|${lsDel}|${lsKeysAfter}|${ssDel}|${ssKeysAfter}|${nodeKeysBefore}|${expAfter}|${onclickAfter}`
            );
            "#,
        )
        .expect("own_keys/delete_property script 1 should succeed");

        // Clear dom_dirty before verifying `delete el.dataset.foo` sets `dom_dirty = true`
        let _ = rt.take_dom_dirty();
        rt.exec_script(
            &mut doc.dom,
            r#"
            const el = document.getElementById("el");
            const d1 = delete el.dataset.foo;
            const d2 = delete el.dataset.itemId;
            const dsKeysAfter = Object.keys(el.dataset).join(",");
            document.getElementById("out").setAttribute("data-ds-after", `${d1}|${d2}|${dsKeysAfter}|${el.dataset.foo}|${el.hasAttribute("data-foo")}|${el.hasAttribute("data-item-id")}`);
            "#,
        )
        .expect("dataset delete script should succeed");
        assert!(rt.take_dom_dirty(), "delete el.dataset.* must mark dom_dirty = true");

        let el = css::query_selector(&doc.dom, NodeId::ROOT, "#el").unwrap();
        assert_eq!(doc.dom.attr(el, "data-foo"), None);
        assert_eq!(doc.dom.attr(el, "data-item-id"), None);

        let out = css::query_selector(&doc.dom, NodeId::ROOT, "#out").unwrap();
        assert_eq!(
            doc.dom.attr(out, "data-res"),
            Some("foo,itemId|foo,itemId|0,1,2,3,4|0,1|color,font-size|ls1,ls2|true|ls2|true|ss2|expProp|undefined|null")
        );
        assert_eq!(
            doc.dom.attr(out, "data-ds-after"),
            Some("true|true||undefined|false|false")
        );
    }

    #[test]
    fn event_stop_propagation_immediate_cancel_bubble_and_conformance() {
        let mut doc = parse_html(
            r#"<!doctype html><html><head><style>
                .styled { width: 42px; display: inline-block; }
            </style></head><body>
                <div id="outer"><div id="inner" class="styled" style="height: 24px;"></div></div>
                <div id="out"></div>
            </body></html>"#,
        );
        let viewport = css::Viewport {
            width: 1280.0,
            height: 800.0,
        };
        let sheet = css::parse_stylesheet(".styled { width: 42px; display: inline-block; }", viewport);
        let styles = css::compute_styles(
            &doc.dom,
            &[sheet],
            viewport,
            css::InteractionState::default(),
        );
        let mut rt = JsRuntime::new("https://example.com/", 1280.0, 800.0);
        rt.set_style_table(styles);

        rt.exec_script(
            &mut doc.dom,
            r#"
            const outer = document.getElementById("outer");
            const inner = document.getElementById("inner");
            const pingLog = [];
            const stopLog = [];
            const immLog = [];
            const cbLog = [];
            let onceCount = 0;
            let removableCount = 0;

            function onRemovable() { removableCount++; }

            // 1. Normal bubbling
            outer.addEventListener("ping", () => pingLog.push("outer"));
            inner.addEventListener("ping", () => pingLog.push("inner"));
            inner.dispatchEvent(new CustomEvent("ping", { bubbles: true }));

            // 2. stopPropagation halts bubbling to outer, but second listener on inner still runs
            inner.addEventListener("stop", (ev) => {
                stopLog.push("inner-1");
                ev.stopPropagation();
            });
            inner.addEventListener("stop", () => stopLog.push("inner-2"));
            outer.addEventListener("stop", () => stopLog.push("outer-should-not-run"));
            inner.dispatchEvent(new CustomEvent("stop", { bubbles: true }));

            // 3. stopImmediatePropagation halts remaining listeners on inner AND outer
            inner.addEventListener("imm", (ev) => {
                immLog.push("inner-1");
                ev.stopImmediatePropagation();
            });
            inner.addEventListener("imm", () => immLog.push("inner-2-should-not-run"));
            outer.addEventListener("imm", () => immLog.push("outer-should-not-run"));
            inner.dispatchEvent(new CustomEvent("imm", { bubbles: true }));

            // 4. cancelBubble = true halts bubbling to outer
            inner.addEventListener("cb", (ev) => {
                cbLog.push("inner-cb:" + ev.cancelBubble);
                ev.cancelBubble = true;
                cbLog.push("after:" + ev.cancelBubble);
            });
            outer.addEventListener("cb", () => cbLog.push("outer-should-not-run"));
            inner.dispatchEvent(new CustomEvent("cb", { bubbles: true }));

            // 5. once & removeEventListener
            inner.addEventListener("onceEv", () => { onceCount++; }, { once: true });
            inner.dispatchEvent(new CustomEvent("onceEv"));
            inner.addEventListener("remEv", onRemovable);
            inner.dispatchEvent(new CustomEvent("remEv"));
            "#,
        )
        .expect("event conformance script 1 should succeed");

        rt.exec_script(
            &mut doc.dom,
            r#"
            const inner = document.getElementById("inner");
            const outer = document.getElementById("outer");
            inner.dispatchEvent(new CustomEvent("onceEv"));
            inner.removeEventListener("remEv", onRemovable);
            inner.dispatchEvent(new CustomEvent("remEv"));

            // Also test HandleKind::Event via native dispatch_click with stopImmediatePropagation & cancelBubble
            const clickLog = [];
            inner.addEventListener("click", (ev) => {
                clickLog.push("click-1");
                ev.stopImmediatePropagation();
            });
            inner.addEventListener("click", () => clickLog.push("click-2-should-not-run"));
            outer.addEventListener("click", () => clickLog.push("outer-click-should-not-run"));
            "#,
        )
        .expect("event conformance script 2 should succeed");

        let inner_nid = css::query_selector(&doc.dom, NodeId::ROOT, "#inner").unwrap();
        rt.dispatch_click(&mut doc.dom, inner_nid);

        rt.exec_script(
            &mut doc.dom,
            r#"
            const inner = document.getElementById("inner");
            const cs = window.getComputedStyle(inner);
            const csNull = window.getComputedStyle(null);
            const out = document.getElementById("out");
            out.setAttribute(
                "data-res",
                `${pingLog.join(",")}|${stopLog.join(",")}|${immLog.join(",")}|${cbLog.join(",")}|${onceCount}|${removableCount}|${clickLog.join(",")}|${cs.getPropertyValue("width")}|${cs.display}|${cs.getPropertyValue("height")}|${typeof csNull}`
            );
            "#,
        )
        .expect("event conformance script 3 should succeed");

        let out = css::query_selector(&doc.dom, NodeId::ROOT, "#out").unwrap();
        assert_eq!(
            doc.dom.attr(out, "data-res"),
            Some("inner,outer|inner-1,inner-2|inner-1|inner-cb:false,after:true|1|1|click-1|42px|inline-block|24px|object")
        );
    }

    #[test]
    fn regression_sync_dispatch_detached_bubbling_and_live_remove_listener() {
        let mut doc = parse_html(
            r#"<!doctype html><html><body>
                <div id="gp"><div id="p"><button id="c">Click</button></div></div>
                <div id="out"></div>
            </body></html>"#,
        );
        let mut rt = JsRuntime::new("https://example.com/", 1280.0, 800.0);

        rt.exec_script(
            &mut doc.dom,
            r#"
            const gp = document.getElementById("gp");
            const p = document.getElementById("p");
            const c = document.getElementById("c");
            const out = document.getElementById("out");

            // Challenge 1: synchronous dispatchEvent + preventDefault return value
            let syncRan = false;
            c.addEventListener("syncEv", (e) => {
                syncRan = true;
                e.preventDefault();
            });
            const syncEv = new CustomEvent("syncEv", { cancelable: true });
            const dispRet = c.dispatchEvent(syncEv);
            const syncRanImmediately = syncRan;
            const currentTargetAfterSync = syncEv.currentTarget;

            // Challenge 1: synchronous el.click()
            let clickSync = false;
            let clickBubbled = false;
            c.addEventListener("click", (e) => {
                clickSync = e.bubbles && e.cancelable && (e.target === c);
            });
            gp.addEventListener("click", () => { clickBubbled = true; });
            c.click();
            const clickSyncImmediately = clickSync && clickBubbled;

            // Challenge 1: MediaQueryList addListener -> dispatchEvent -> removeListener in one script
            const mql = window.matchMedia("(min-width: 100px)");
            let mqlRan = 0;
            const mqlCb = () => { mqlRan++; };
            mql.addListener(mqlCb);
            mql.dispatchEvent(new Event("change"));
            mql.removeListener(mqlCb);
            mql.dispatchEvent(new Event("change"));

            // Bare global dispatchEvent on window
            let winEvRan = false;
            window.addEventListener("winPing", () => { winEvRan = true; });
            dispatchEvent(new Event("winPing"));

            // Challenge 2: detached node must NOT bubble to document or window
            let docSawDetached = false;
            let winSawDetached = false;
            document.addEventListener("detEv", () => { docSawDetached = true; });
            window.addEventListener("detEv", () => { winSawDetached = true; });
            const detParent = document.createElement("div");
            const detChild = document.createElement("span");
            detParent.appendChild(detChild);
            let detParentRan = false;
            detParent.addEventListener("detEv", () => { detParentRan = true; });
            detChild.dispatchEvent(new CustomEvent("detEv", { bubbles: true }));

            // Challenge 2: connected bubbling path hits c -> p -> gp -> document -> window, and resets currentTarget
            const pathLog = [];
            const connEv = new CustomEvent("connEv", { bubbles: true });
            c.addEventListener("connEv", (e) => pathLog.push("c:" + (e.currentTarget === c)));
            p.addEventListener("connEv", (e) => pathLog.push("p:" + (e.currentTarget === p)));
            gp.addEventListener("connEv", (e) => pathLog.push("gp:" + (e.currentTarget === gp)));
            document.addEventListener("connEv", (e) => pathLog.push("doc:" + (e.currentTarget === document)));
            window.addEventListener("connEv", (e) => pathLog.push("win:" + (e.currentTarget === window)));
            c.dispatchEvent(connEv);
            const connCurrentTargetAfter = connEv.currentTarget;

            // Challenge 10: removeEventListener inside l1 prevents l2 on same target (JS dispatchEvent)
            const remLog = [];
            function l2() { remLog.push("l2-should-not-run"); }
            function l1() {
                remLog.push("l1");
                c.removeEventListener("rem", l2);
            }
            c.addEventListener("rem", l1);
            c.addEventListener("rem", l2);
            c.dispatchEvent(new CustomEvent("rem"));

            // Challenge 10: removeEventListener inside native dispatch_click too
            const nativeRemLog = [];
            function nl2() { nativeRemLog.push("nl2-should-not-run"); }
            function nl1() {
                nativeRemLog.push("nl1");
                p.removeEventListener("click", nl2);
            }
            p.addEventListener("click", nl1);
            p.addEventListener("click", nl2);

            out.setAttribute(
                "data-res",
                `${dispRet}|${syncRanImmediately}|${currentTargetAfterSync}|${clickSyncImmediately}|${mqlRan}|${winEvRan}|${docSawDetached}|${winSawDetached}|${detParentRan}|${pathLog.join(",")}|${connCurrentTargetAfter}|${remLog.join(",")}`
            );
            "#,
        )
        .expect("sync dispatch script should succeed");

        let p_nid = css::query_selector(&doc.dom, NodeId::ROOT, "#p").unwrap();
        rt.dispatch_click(&mut doc.dom, p_nid);
        rt.exec_script(
            &mut doc.dom,
            r#"document.getElementById("out").setAttribute("data-native-rem", nativeRemLog.join(","));"#,
        )
        .unwrap();

        let out = css::query_selector(&doc.dom, NodeId::ROOT, "#out").unwrap();
        assert_eq!(
            doc.dom.attr(out, "data-res"),
            Some("false|true|null|true|1|true|false|false|true|c:true,p:true,gp:true,doc:true,win:true|null|l1")
        );
        assert_eq!(doc.dom.attr(out, "data-native-rem"), Some("nl1"));
    }

    #[test]
    fn regression_computed_style_important_vars_and_attr_detach() {
        let mut doc = parse_html(
            r#"<!doctype html><html><head><style>
                :root { --root-x: 42px; }
                .styled { color: rgb(255, 0, 0); }
                .imp { color: rgb(255, 0, 0) !important; display: block; }
            </style></head><body>
                <div id="a" class="styled" style="color: blue; --myVar: 12px;"></div>
                <span id="b" class="imp"></span>
                <div id="x" style="display: block;"></div>
                <div id="el1" style="color: red;"></div>
                <div id="el2"></div>
                <div id="out"></div>
            </body></html>"#,
        );
        let vp = css::Viewport {
            width: 1280.0,
            height: 800.0,
        };
        let styles = css::compute_styles_from_css(
            &doc.dom,
            &[":root { --root-x: 42px; } .styled { color: rgb(255, 0, 0); } .imp { color: rgb(255, 0, 0) !important; display: block; }"],
            vp,
            css::InteractionState::default(),
        );
        let mut rt = JsRuntime::new("https://example.com/", 1280.0, 800.0);
        rt.set_style_table(styles);

        // Challenge 3: mutations before take_dom_dirty must persist in getComputedStyle after take_dom_dirty
        rt.exec_script(
            &mut doc.dom,
            r#"
            const x = document.getElementById("x");
            x.style.display = "none";
            "#,
        )
        .unwrap();
        assert!(rt.take_dom_dirty());

        rt.exec_script(
            &mut doc.dom,
            r#"
            const a = document.getElementById("a");
            const b = document.getElementById("b");
            const x = document.getElementById("x");
            const out = document.getElementById("out");

            const xDispAfterTakeDirty = getComputedStyle(x).display;
            const customMyVar = getComputedStyle(a).getPropertyValue("--myVar");
            const customRoot = getComputedStyle(a).getPropertyValue("--root-x");

            // removeProperty falls back to stylesheet `.styled` color
            a.style.removeProperty("color");
            const aColorAfterRemove = getComputedStyle(a).color;

            // non-!important inline style does NOT override stylesheet `!important`
            b.style.color = "blue";
            const bColorImp = getComputedStyle(b).color;

            // classList.remove updates computed style
            b.classList.remove("imp");
            const bDispAfterClassRemove = getComputedStyle(b).display;

            // Text node throws TypeError in getComputedStyle
            let textErr = false;
            try {
                getComputedStyle(document.createTextNode("hi"));
            } catch (e) {
                textErr = true;
            }

            // Challenge 4: removing last inline style property detaches style Attr handle
            const el1 = document.getElementById("el1");
            const el2 = document.getElementById("el2");
            const styleAttr = el1.attributes.getNamedItem("style");
            el1.style.removeProperty("color");
            const hasStyleAfter = el1.hasAttribute("style");
            const ownerAfter = styleAttr.ownerElement;
            const detachedVal = styleAttr.value;
            el2.attributes.setNamedItem(styleAttr);
            const movedStyle = el2.getAttribute("style");
            const reattachedOwner = styleAttr.ownerElement === el2;

            out.setAttribute(
                "data-res",
                `${xDispAfterTakeDirty}|${customMyVar}|${customRoot}|${aColorAfterRemove}|${bColorImp}|${bDispAfterClassRemove}|${textErr}|${hasStyleAfter}|${ownerAfter}|${detachedVal}|${movedStyle}|${reattachedOwner}`
            );
            "#,
        )
        .expect("computed style & attr detach script should succeed");

        let out = css::query_selector(&doc.dom, NodeId::ROOT, "#out").unwrap();
        assert_eq!(
            doc.dom.attr(out, "data-res"),
            Some("none|12px|42px|rgb(255, 0, 0)|rgb(255, 0, 0)|inline|true|false|null|color: red;|color: red;|true")
        );
    }

    #[test]
    fn regression_style_proto_url_vars_location_cookies_classlist_and_call_parity() {
        let mut doc = parse_html(
            r#"<!doctype html><html><body>
                <div id="el" class="a b" data-v1-2="oneTwo"><span id="child">C</span></div>
                <a id="auth" href="https://user:pass@example.com:8080/a/b?x=1#top">Auth</a>
                <a id="filea" href="file:///home/user/game.html">File</a>
                <div id="out"></div>
            </body></html>"#,
        );
        let mut rt = JsRuntime::new("https://example.com/dir/page.html", 1280.0, 800.0);

        rt.exec_script(
            &mut doc.dom,
            r##"
            const el = document.getElementById("el");
            const child = document.getElementById("child");
            const out = document.getElementById("out");

            // Challenge 5: url('data:...;...') semicolon preservation, --* casing, CSSStyleDeclaration.prototype fallback, `in` check
            el.style.backgroundImage = "url('data:image/png;base64,abc')";
            const bgImg = el.style.backgroundImage;
            el.style.setProperty("--myVar", "12px");
            const exactVar = el.style.getPropertyValue("--myVar");
            const lowerVar = el.style.getPropertyValue("--myvar");
            const cssText = el.style.cssText;
            CSSStyleDeclaration.prototype.customStyleMethod = function() { return "proto-ok"; };
            const protoType = typeof el.style.customStyleMethod;
            const protoCall = el.style.customStyleMethod();
            const colorInStyle = "color" in el.style;
            const missingInStyle = "nonExistentCamelKey" in el.style;

            // Challenge 6: LocationState user:pass@ and file:// rebuild_href
            const auth = document.getElementById("auth");
            const authRes = `${auth.host}|${auth.hostname}|${auth.port}`;
            const filea = document.getElementById("filea");
            filea.pathname = "/other.html";
            const fileRes = `${filea.href}|${filea.getAttribute("href")}`;

            // Challenge 7: Element.prototype.*.call(el, ...) and Node.prototype.contains.call(el, child)
            const matchesCall = Element.prototype.matches.call(el, "#el");
            const qsCall = Element.prototype.querySelector.call(el, "span") === child;
            const attrCall = Element.prototype.getAttribute.call(el, "id");
            const containsCall = Node.prototype.contains.call(el, child);

            // Challenge 8: HttpOnly cookie rejected
            document.cookie = "ok=1; path=/";
            document.cookie = "ho=2; HttpOnly";
            const cookieRes = document.cookie;

            // Challenge 9: classList.replace dedup, toggle("", true), whitespace error
            const repRes = el.classList.replace("a", "b");
            const clsAfterRep = el.className;
            const toggleEmpty = el.classList.toggle("", true);
            let spaceErr = false;
            try {
                el.classList.add("c d");
            } catch (e) {
                spaceErr = true;
            }

            // Challenge 10: dataset["foo-bar"] throws SyntaxError while dataset["v1-2"] works
            let dsErr = false;
            try {
                el.dataset["foo-bar"] = "1";
            } catch (e) {
                dsErr = true;
            }
            const dsV12 = el.dataset["v1-2"];

            out.setAttribute(
                "data-res",
                `${bgImg}|${exactVar}|${lowerVar}|${cssText}|${protoType}|${protoCall}|${colorInStyle}|${missingInStyle}|${authRes}|${fileRes}|${matchesCall}|${qsCall}|${attrCall}|${containsCall}|${cookieRes}|${repRes}|${clsAfterRep}|${toggleEmpty}|${spaceErr}|${dsErr}|${dsV12}`
            );
            "##,
        )
        .expect("secondary parity script should succeed");

        let out = css::query_selector(&doc.dom, NodeId::ROOT, "#out").unwrap();
        assert_eq!(
            doc.dom.attr(out, "data-res"),
            Some("url('data:image/png;base64,abc')|12px||background-image: url('data:image/png;base64,abc'); --myVar: 12px;|function|proto-ok|true|false|example.com:8080|example.com|8080|file:///other.html|file:///other.html|true|true|el|true|ok=1|true|b|false|true|true|oneTwo")
        );

        // Challenge 8: file:// rejects domain= cookies
        let mut file_doc = parse_html("<!doctype html><html><body><div id='f'></div></body></html>");
        let mut file_rt = JsRuntime::new("file:///game.html", 1280.0, 800.0);
        file_rt
            .exec_script(
                &mut file_doc.dom,
                r#"
                document.cookie = "file_bad_dom=1; domain=evil.com";
                document.getElementById("f").setAttribute("data-cookie", document.cookie);
                "#,
            )
            .unwrap();
        let f = css::query_selector(&file_doc.dom, NodeId::ROOT, "#f").unwrap();
        assert_eq!(file_doc.dom.attr(f, "data-cookie"), Some(""));
    }

    #[test]
    fn regression_ch11_structural_moves_and_style_text_content() {
        let mut doc = parse_html(
            r#"<!doctype html><html><head>
                <style id="st">
                    #wrap > .item { color: rgb(255, 0, 0); }
                    #p > div:first-child { display: flex; }
                </style>
            </head><body>
                <div id="wrap"><span class="item" id="item">X</span></div>
                <div id="other"></div>
                <div id="p"><div id="c1">1</div><div id="c2">2</div></div>
                <div id="out"></div>
            </body></html>"#,
        );
        let vp = css::Viewport {
            width: 1280.0,
            height: 800.0,
        };
        let initial_css = r#"
            #wrap > .item { color: rgb(255, 0, 0); }
            #p > div:first-child { display: flex; }
        "#;
        let styles = css::compute_styles_from_css(
            &doc.dom,
            &[initial_css],
            vp,
            css::InteractionState::default(),
        );
        let mut rt = JsRuntime::new("https://example.com/", 1280.0, 800.0);
        rt.set_style_table(styles);

        rt.exec_script(
            &mut doc.dom,
            r##"
            const item = document.getElementById("item");
            const other = document.getElementById("other");
            const c1 = document.getElementById("c1");
            const c2 = document.getElementById("c2");
            const st = document.getElementById("st");
            const out = document.getElementById("out");

            const beforeMoveCol = getComputedStyle(item).color;
            other.appendChild(item);
            const afterMoveCol = getComputedStyle(item).color;

            const beforeRemC2 = getComputedStyle(c2).display;
            c1.remove();
            const afterRemC2 = getComputedStyle(c2).display;

            st.textContent = "#other > .item { color: rgb(0, 128, 0); }";
            const afterStyleTextEdit = getComputedStyle(item).color;

            out.setAttribute(
                "data-res",
                `${beforeMoveCol}|${afterMoveCol}|${beforeRemC2}|${afterRemC2}|${afterStyleTextEdit}`
            );
            "##,
        )
        .expect("ch11 script should succeed");

        let out = css::query_selector(&doc.dom, NodeId::ROOT, "#out").unwrap();
        assert_eq!(
            doc.dom.attr(out, "data-res"),
            Some("rgb(255, 0, 0)|rgb(0, 0, 0)|block|flex|rgb(0, 128, 0)")
        );
    }

    #[test]
    fn regression_ch12_external_style_table_and_mixed_stylesheets() {
        let vp = css::Viewport {
            width: 1280.0,
            height: 800.0,
        };

        // Case A: External StyleTable with NO <style> tags (Probe 2B + Followup 2)
        let mut doc_a = parse_html(
            r#"<!doctype html><html><body>
                <div id="target" class="box" style="color: blue;">T</div>
                <div id="t" class="box">T2</div>
                <div id="b">B</div>
                <div id="sib1">1</div><div id="sib2">2</div>
                <div id="out"></div>
            </body></html>"#,
        );
        let ext_css = r#"
            .box { color: rgb(255, 0, 0); display: flex; }
            #b { color: rgb(0, 128, 0); }
            #sib1 + #sib2 { display: flex; }
        "#;
        let styles_a = css::compute_styles_from_css(
            &doc_a.dom,
            &[ext_css],
            vp,
            css::InteractionState::default(),
        );
        let mut rt_a = JsRuntime::new("https://example.com/", 1280.0, 800.0);
        rt_a.set_style_table(styles_a);
        rt_a.exec_script(
            &mut doc_a.dom,
            r#"
            const target = document.getElementById("target");
            const t = document.getElementById("t");
            const b = document.getElementById("b");
            const sib1 = document.getElementById("sib1");
            const sib2 = document.getElementById("sib2");
            const out = document.getElementById("out");

            const initTargetDisp = getComputedStyle(target).display;
            const initSib2Disp = getComputedStyle(sib2).display;

            target.classList.remove("box");
            const afterClassRemoveDisp = getComputedStyle(target).display;

            target.style.removeProperty("color");
            const afterRemoveInline = getComputedStyle(target).color;

            const beforeT = getComputedStyle(t).color;
            t.setAttribute("class", "");
            const afterSetAttrClassEmpty = getComputedStyle(t).color;

            const beforeB = getComputedStyle(b).color;
            b.id = "changed";
            const afterIdChange = getComputedStyle(b).color;

            sib1.remove();
            const afterSibRemoveDisp = getComputedStyle(sib2).display;

            out.setAttribute(
                "data-res",
                `${initTargetDisp}|${initSib2Disp}|${afterClassRemoveDisp}|${afterRemoveInline}|${beforeT}|${afterSetAttrClassEmpty}|${beforeB}|${afterIdChange}|${afterSibRemoveDisp}`
            );
            "#,
        )
        .expect("ch12 case A script should succeed");
        let out_a = css::query_selector(&doc_a.dom, NodeId::ROOT, "#out").unwrap();
        assert_eq!(
            doc_a.dom.attr(out_a, "data-res"),
            Some("flex|flex|block|rgb(0, 0, 0)|rgb(255, 0, 0)|rgb(0, 0, 0)|rgb(0, 128, 0)|rgb(0, 0, 0)|block")
        );

        // Case B: Mixed external StyleTable + <style> tags (Probe 2D)
        let mut doc_b = parse_html(
            r#"<!doctype html><html><head>
                <style>.in { color: rgb(0, 0, 255); }</style>
            </head><body>
                <div id="m" class="ext in">M</div>
                <div id="out"></div>
            </body></html>"#,
        );
        let styles_b = css::compute_styles_from_css(
            &doc_b.dom,
            &[
                ".ext { background-color: rgb(255, 255, 0); }",
                ".in { color: rgb(0, 0, 255); }",
            ],
            vp,
            css::InteractionState::default(),
        );
        let mut rt_b = JsRuntime::new("https://example.com/", 1280.0, 800.0);
        rt_b.set_style_table(styles_b);
        rt_b.exec_script(
            &mut doc_b.dom,
            r#"
            const m = document.getElementById("m");
            const out = document.getElementById("out");
            const beforeBg = getComputedStyle(m).backgroundColor;
            m.style.color = "green";
            const afterBg = getComputedStyle(m).backgroundColor;
            const afterCol = getComputedStyle(m).color;
            out.setAttribute("data-res", `${beforeBg}|${afterBg}|${afterCol}`);
            "#,
        )
        .expect("ch12 case B script should succeed");
        let out_b = css::query_selector(&doc_b.dom, NodeId::ROOT, "#out").unwrap();
        assert_eq!(
            doc_b.dom.attr(out_b, "data-res"),
            Some("rgb(255, 255, 0)|rgb(255, 255, 0)|rgb(0, 128, 0)")
        );

        // Case C: set_style_table_with_sheets preserves external rules across sibling moves
        let mut doc_c = parse_html(
            r#"<!doctype html><html><body>
                <div id="box" class="ext">Box</div>
                <div id="extra">Extra</div>
                <div id="out"></div>
            </body></html>"#,
        );
        let ext_only = ".ext { background-color: rgb(255, 0, 0); }";
        let styles_c = css::compute_styles_from_css(
            &doc_c.dom,
            &[ext_only],
            vp,
            css::InteractionState::default(),
        );
        let mut rt_c = JsRuntime::new("https://example.com/", 1280.0, 800.0);
        rt_c.set_style_table_with_sheets(styles_c, vec![ext_only.to_string()]);
        rt_c.exec_script(
            &mut doc_c.dom,
            r#"
            const box = document.getElementById("box");
            const extra = document.getElementById("extra");
            document.body.insertBefore(extra, box);
            document.getElementById("out").setAttribute("data-bg", getComputedStyle(box).backgroundColor);
            "#,
        )
        .unwrap();
        let out_c = css::query_selector(&doc_c.dom, NodeId::ROOT, "#out").unwrap();
        assert_eq!(doc_c.dom.attr(out_c, "data-bg"), Some("rgb(255, 0, 0)"));
    }

    #[test]
    fn regression_ch13_ch14_reentrant_events_and_prototype_this_guards() {
        let mut doc = parse_html(
            r#"<!doctype html><html><body>
                <button id="btn">Go</button>
                <div id="other">Other</div>
                <div id="x">X</div>
                <div id="out"></div>
            </body></html>"#,
        );
        let mut rt = JsRuntime::new("https://example.com/", 1280.0, 800.0);

        rt.exec_script(
            &mut doc.dom,
            r#"
            const btn = document.getElementById("btn");
            const other = document.getElementById("other");
            const x = document.getElementById("x");
            const out = document.getElementById("out");

            // Challenge 13a: re-dispatching an active JS CustomEvent throws InvalidStateError and preserves currentTarget
            let activeJsErr = "";
            let ctPreserved = false;
            btn.addEventListener("reenter", (e) => {
                try {
                    other.dispatchEvent(e);
                } catch (err) {
                    activeJsErr = err.name || String(err);
                }
                ctPreserved = (e.currentTarget === btn);
            });
            btn.dispatchEvent(new CustomEvent("reenter"));

            // Challenge 13b: re-dispatching an active native HandleKind::Event throws InvalidStateError
            // and saving it for post-dispatch re-dispatch honors stopImmediatePropagation()
            window._savedNative = null;
            window._nativeActiveErr = "";
            window._nativeCtPreserved = false;
            btn.addEventListener("click", (e) => {
                window._savedNative = e;
                try {
                    other.dispatchEvent(e);
                } catch (err) {
                    window._nativeActiveErr = err.name || String(err);
                }
                window._nativeCtPreserved = (e.currentTarget === btn);
            });

            const xLog = [];
            x.addEventListener("click", (e) => {
                xLog.push("x1");
                e.stopImmediatePropagation();
            });
            x.addEventListener("click", () => {
                xLog.push("x2");
            });
            window._xLog = xLog;

            // Challenge 14: this guards on dispatchEvent, click, and Element/Node/CSSStyleDeclaration prototypes
            function throwsTypeError(fn) {
                try {
                    fn();
                    return false;
                } catch (e) {
                    return e instanceof TypeError;
                }
            }
            // In non-strict mode, `.call(null)` binds `this` to `globalThis` (`window`, which is an `EventTarget`),
            // whereas invalid receivers (`{}`, `42`, `btn.style`) throw `TypeError`.
            const etNullWindow = EventTarget.prototype.dispatchEvent.call(null, new Event("a")) === true;
            const etNum = throwsTypeError(() => EventTarget.prototype.dispatchEvent.call(42, new Event("a")));
            const etObj = throwsTypeError(() => EventTarget.prototype.dispatchEvent.call({}, new Event("a")));
            const etStyle = throwsTypeError(() => EventTarget.prototype.dispatchEvent.call(btn.style, new Event("a")));
            const clickNull = throwsTypeError(() => HTMLElement.prototype.click.call(null));
            const clickObj = throwsTypeError(() => HTMLElement.prototype.click.call({}));
            const clickDoc = throwsTypeError(() => HTMLElement.prototype.click.call(document));
            const matchObj = throwsTypeError(() => Element.prototype.matches.call({}, "div"));
            const attrObj = throwsTypeError(() => Element.prototype.getAttribute.call({}, "id"));
            const nodeObj = throwsTypeError(() => Node.prototype.appendChild.call({}, other));
            const cssObj = throwsTypeError(() => CSSStyleDeclaration.prototype.getPropertyValue.call({}, "color"));

            out.setAttribute(
                "data-js",
                `${activeJsErr}|${ctPreserved}|${etNullWindow}|${etNum}|${etObj}|${etStyle}|${clickNull}|${clickObj}|${clickDoc}|${matchObj}|${attrObj}|${nodeObj}|${cssObj}`
            );
            "#,
        )
        .expect("ch13/ch14 setup should succeed");

        let btn = css::query_selector(&doc.dom, NodeId::ROOT, "#btn").unwrap();
        let _ = rt.dispatch_click(&mut doc.dom, btn);

        rt.exec_script(
            &mut doc.dom,
            r#"
            const x = document.getElementById("x");
            const out = document.getElementById("out");
            const postDispatchRet = x.dispatchEvent(window._savedNative);
            out.setAttribute(
                "data-native",
                `${window._nativeActiveErr}|${window._nativeCtPreserved}|${window._xLog.join(",")}|${postDispatchRet}`
            );
            "#,
        )
        .expect("ch13 post-dispatch script should succeed");

        let out = css::query_selector(&doc.dom, NodeId::ROOT, "#out").unwrap();
        assert_eq!(
            doc.dom.attr(out, "data-js"),
            Some("InvalidStateError|true|true|true|true|true|true|true|true|true|true|true|true")
        );
        assert_eq!(
            doc.dom.attr(out, "data-native"),
            Some("InvalidStateError|true|x1|true")
        );
    }

    #[test]
    fn event_capture_phase_options_and_remove_listener() {
        let mut doc = html::parse_html(
            r#"<!doctype html><html><body>
                <div id="p1"><div id="p2"><div id="p3">target</div></div></div>
                <div id="out"></div>
            </body></html>"#,
        );
        let mut rt = JsRuntime::new("https://example.com/", 800.0, 600.0);
        rt.exec_script(
            &mut doc.dom,
            r#"
            const p1 = document.getElementById("p1");
            const p2 = document.getElementById("p2");
            const p3 = document.getElementById("p3");
            const out = document.getElementById("out");

            const log = [];
            const capP1 = () => log.push("p1_cap");
            const capP2 = (e) => { log.push("p2_cap_stop"); e.stopPropagation(); };
            const bubP2 = () => log.push("p2_bub");
            const tgtP3 = () => log.push("p3_target");

            p1.addEventListener("ev", capP1, true);
            p2.addEventListener("ev", capP2, { capture: true });
            p2.addEventListener("ev", bubP2, false);
            p3.addEventListener("ev", tgtP3, false);

            p3.dispatchEvent(new Event("ev", { bubbles: true }));
            const firstRun = log.join(",");

            // Removing without capture=true must NOT remove capture listener
            log.length = 0;
            p2.removeEventListener("ev", capP2, false);
            p3.dispatchEvent(new Event("ev", { bubbles: true }));
            const afterMismatchRemove = log.join(",");

            // Removing with capture=true DOES remove capP2, allowing target + bubble
            log.length = 0;
            p2.removeEventListener("ev", capP2, true);
            p3.dispatchEvent(new Event("ev", { bubbles: true }));
            const afterCaptureRemove = log.join(",");

            // Native dispatch_click also honors capture order
            const clickLog = [];
            p1.addEventListener("click", () => clickLog.push("p1_cap"), true);
            p2.addEventListener("click", () => clickLog.push("p2_bub"), false);
            p3.addEventListener("click", () => clickLog.push("p3_tgt"), false);
            window._clickLog = clickLog;

            out.setAttribute("data-js", `${firstRun}|${afterMismatchRemove}|${afterCaptureRemove}`);
            "#,
        )
        .unwrap();

        let p3_nid = css::query_selector(&doc.dom, NodeId::ROOT, "#p3").unwrap();
        rt.dispatch_click(&mut doc.dom, p3_nid);
        rt.exec_script(
            &mut doc.dom,
            r#"document.getElementById("out").setAttribute("data-native", window._clickLog.join(","));"#,
        )
        .unwrap();

        let out = css::query_selector(&doc.dom, NodeId::ROOT, "#out").unwrap();
        assert_eq!(
            doc.dom.attr(out, "data-js"),
            Some("p1_cap,p2_cap_stop|p1_cap,p2_cap_stop|p1_cap,p3_target,p2_bub")
        );
        assert_eq!(
            doc.dom.attr(out, "data-native"),
            Some("p1_cap,p3_tgt,p2_bub")
        );
    }

    #[test]
    fn legacy_builtins_date_escape_xhr_descriptor_and_image() {
        let mut doc = html::parse_html(
            r#"<!doctype html><html><body><div id="out"></div></body></html>"#,
        );
        let mut rt = JsRuntime::new("https://example.com/", 800.0, 600.0);
        rt.exec_script(
            &mut doc.dom,
            r#"
            // Wayback bundle-playback.js: copy an accessor descriptor off the XHR prototype.
            var r = class extends XMLHttpRequest {};
            Object.defineProperty(r.prototype, "responseURL",
                Object.getOwnPropertyDescriptor(XMLHttpRequest.prototype, "responseURL"));
            var desc = typeof Object.getOwnPropertyDescriptor(XMLHttpRequest.prototype, "responseURL").get;

            // urchin.js / bundle-playback cookie expiry.
            var d = new Date(); d.setTime(d.getTime() + 864e5);
            var gmt = /GMT$/.test(d.toGMTString()) && new Date(0).toUTCString() === "Thu, 01 Jan 1970 00:00:00 GMT";

            var img = new Image(1, 1);
            var parts = [
                desc,
                new r().responseURL === "",
                gmt,
                window.unescape("%41%E9") + escape(" "),
                img.tagName, img.width, img.height, img.getAttribute("width")
            ];
            document.getElementById("out").setAttribute("data-r", parts.join("|"));
            "#,
        )
        .unwrap();
        let out = css::query_selector(&doc.dom, NodeId::ROOT, "#out").unwrap();
        assert_eq!(
            doc.dom.attr(out, "data-r"),
            Some("function|true|true|Aé%20|IMG|1|1|1")
        );
    }
}
