//! Additional DOM/WebAPI helpers (`Range`, `Selection`, `AbortController`, `DOMParser`, `XMLSerializer`).

use std::cell::RefCell;
use std::rc::Rc;

/// A boundary point within a DOM node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RangeBoundary {
    pub node_id: u64,
    pub offset: usize,
}

/// A DOM `Range` representing a contiguous fragment of a document.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Range {
    pub start: RangeBoundary,
    pub end: RangeBoundary,
}

impl Range {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_start(&mut self, node_id: u64, offset: usize) {
        self.start = RangeBoundary { node_id, offset };
    }

    pub fn set_end(&mut self, node_id: u64, offset: usize) {
        self.end = RangeBoundary { node_id, offset };
    }

    pub fn collapsed(&self) -> bool {
        self.start == self.end
    }

    /// Collapses the range to one of its boundary points.
    pub fn collapse(&mut self, to_start: bool) {
        if to_start {
            self.end = self.start;
        } else {
            self.start = self.end;
        }
    }

    /// Sets the range to contain the contents of `node_id` with `content_len` units.
    pub fn select_node_contents(&mut self, node_id: u64, content_len: usize) {
        self.start = RangeBoundary { node_id, offset: 0 };
        self.end = RangeBoundary {
            node_id,
            offset: content_len,
        };
    }

    /// Returns the text covered by this range using `text_resolver` to fetch node text.
    pub fn to_string_with(&self, text_resolver: impl Fn(u64) -> Option<String>) -> String {
        if self.collapsed() {
            return String::new();
        }
        if self.start.node_id == self.end.node_id {
            let Some(text) = text_resolver(self.start.node_id) else {
                return String::new();
            };
            let chars: Vec<char> = text.chars().collect();
            let start = self.start.offset.min(chars.len());
            let end = self.end.offset.min(chars.len());
            if start >= end {
                return String::new();
            }
            return chars[start..end].iter().collect();
        }
        let start_text = text_resolver(self.start.node_id).unwrap_or_default();
        let end_text = text_resolver(self.end.node_id).unwrap_or_default();
        let start_part: String = start_text.chars().skip(self.start.offset).collect();
        let end_part: String = end_text.chars().take(self.end.offset).collect();
        format!("{start_part}{end_part}")
    }
}

/// A DOM `Selection` representing the user's selected ranges.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Selection {
    ranges: Vec<Range>,
}

impl Selection {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn range_count(&self) -> usize {
        self.ranges.len()
    }

    pub fn is_collapsed(&self) -> bool {
        self.ranges.first().is_none_or(Range::collapsed)
    }

    pub fn anchor_node(&self) -> Option<u64> {
        self.ranges.first().map(|r| r.start.node_id)
    }

    pub fn anchor_offset(&self) -> usize {
        self.ranges.first().map_or(0, |r| r.start.offset)
    }

    pub fn focus_node(&self) -> Option<u64> {
        self.ranges.first().map(|r| r.end.node_id)
    }

    pub fn focus_offset(&self) -> usize {
        self.ranges.first().map_or(0, |r| r.end.offset)
    }

    pub fn get_range_at(&self, index: usize) -> Option<&Range> {
        self.ranges.get(index)
    }

    pub fn add_range(&mut self, range: Range) {
        if !self.ranges.contains(&range) {
            self.ranges.push(range);
        }
    }

    pub fn remove_range(&mut self, range: &Range) {
        if let Some(pos) = self.ranges.iter().position(|r| r == range) {
            self.ranges.remove(pos);
        }
    }

    pub fn remove_all_ranges(&mut self) {
        self.ranges.clear();
    }

    pub fn collapse(&mut self, node_id: u64, offset: usize) {
        self.ranges.clear();
        let mut range = Range::new();
        range.set_start(node_id, offset);
        range.set_end(node_id, offset);
        self.ranges.push(range);
    }

    pub fn select_all_children(&mut self, node_id: u64, content_len: usize) {
        self.ranges.clear();
        let mut range = Range::new();
        range.select_node_contents(node_id, content_len);
        self.ranges.push(range);
    }

    pub fn to_string_with(&self, text_resolver: impl Fn(u64) -> Option<String>) -> String {
        self.ranges
            .iter()
            .map(|r| r.to_string_with(&text_resolver))
            .collect::<Vec<_>>()
            .join("")
    }
}

/// Returns a new [`Selection`] instance (backing `window.getSelection()`).
pub fn get_selection() -> Selection {
    Selection::new()
}

type AbortListener = Box<dyn FnOnce(Option<&str>)>;

#[derive(Default)]
struct AbortSignalState {
    aborted: bool,
    reason: Option<String>,
    listeners: Vec<AbortListener>,
}

/// A signal object that allows communicating with and aborting an operation.
#[derive(Clone, Default)]
pub struct AbortSignal {
    state: Rc<RefCell<AbortSignalState>>,
}

impl std::fmt::Debug for AbortSignal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.state.borrow();
        f.debug_struct("AbortSignal")
            .field("aborted", &state.aborted)
            .field("reason", &state.reason)
            .finish()
    }
}

impl AbortSignal {
    /// Creates a new non-aborted signal.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an already-aborted `AbortSignal` with an optional `reason`.
    pub fn abort(reason: Option<String>) -> Self {
        let signal = Self::new();
        signal.trigger_abort(reason);
        signal
    }

    /// Returns `true` if the signal has been aborted.
    pub fn aborted(&self) -> bool {
        self.state.borrow().aborted
    }

    /// Returns the abort reason, if aborted.
    pub fn reason(&self) -> Option<String> {
        self.state.borrow().reason.clone()
    }

    /// Returns `Err(reason)` if aborted, or `Ok(())` otherwise.
    pub fn throw_if_aborted(&self) -> Result<(), String> {
        let state = self.state.borrow();
        if state.aborted {
            Err(state
                .reason
                .clone()
                .unwrap_or_else(|| "AbortError".to_string()))
        } else {
            Ok(())
        }
    }

    /// Registers a one-shot listener invoked when the signal is aborted.
    pub fn add_abort_listener(&self, listener: impl FnOnce(Option<&str>) + 'static) {
        let mut state = self.state.borrow_mut();
        if state.aborted {
            let reason = state.reason.clone();
            drop(state);
            listener(reason.as_deref());
        } else {
            state.listeners.push(Box::new(listener));
        }
    }

    fn trigger_abort(&self, reason: Option<String>) {
        let listeners = {
            let mut state = self.state.borrow_mut();
            if state.aborted {
                return;
            }
            state.aborted = true;
            state.reason = Some(reason.unwrap_or_else(|| "AbortError".to_string()));
            std::mem::take(&mut state.listeners)
        };
        let reason_ref = self.state.borrow().reason.clone();
        for listener in listeners {
            listener(reason_ref.as_deref());
        }
    }
}

/// Controller that can abort one or more operations via its [`AbortSignal`].
#[derive(Debug, Clone, Default)]
pub struct AbortController {
    signal: AbortSignal,
}

impl AbortController {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn signal(&self) -> AbortSignal {
        self.signal.clone()
    }

    pub fn abort(&self, reason: Option<String>) {
        self.signal.trigger_abort(reason);
    }
}

/// Supported MIME types for [`DOMParser::parse_from_string`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupportedType {
    TextHtml,
    TextXml,
    ApplicationXml,
    ApplicationXhtmlXml,
    ImageSvgXml,
}

impl SupportedType {
    pub fn parse(mime: &str) -> Result<Self, String> {
        match mime.trim() {
            "text/html" => Ok(Self::TextHtml),
            "text/xml" => Ok(Self::TextXml),
            "application/xml" => Ok(Self::ApplicationXml),
            "application/xhtml+xml" => Ok(Self::ApplicationXhtmlXml),
            "image/svg+xml" => Ok(Self::ImageSvgXml),
            other => Err(format!("TypeError: unsupported MIME type '{other}'")),
        }
    }
}

/// A lightweight DOM/XML node produced by [`DOMParser`] and serialized by [`XMLSerializer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedNode {
    Element {
        tag: String,
        attributes: Vec<(String, String)>,
        children: Vec<ParsedNode>,
    },
    Text(String),
}

/// Parses HTML/XML strings into a [`ParsedNode`] tree.
#[derive(Debug, Default)]
pub struct DOMParser;

impl DOMParser {
    pub fn new() -> Self {
        Self
    }

    pub fn parse_from_string(
        &self,
        input: &str,
        mime_type: SupportedType,
    ) -> Result<ParsedNode, String> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return match mime_type {
                SupportedType::TextHtml => Ok(ParsedNode::Element {
                    tag: "html".to_string(),
                    attributes: Vec::new(),
                    children: vec![
                        ParsedNode::Element {
                            tag: "head".to_string(),
                            attributes: Vec::new(),
                            children: Vec::new(),
                        },
                        ParsedNode::Element {
                            tag: "body".to_string(),
                            attributes: Vec::new(),
                            children: Vec::new(),
                        },
                    ],
                }),
                _ => Err("parsererror: empty XML document".to_string()),
            };
        }

        let mut pos = 0;
        let bytes = trimmed.as_bytes();
        let node = parse_node(trimmed, bytes, &mut pos)?;
        Ok(node)
    }
}

fn skip_ws(bytes: &[u8], pos: &mut usize) {
    while *pos < bytes.len() && bytes[*pos].is_ascii_whitespace() {
        *pos += 1;
    }
}

fn parse_node(input: &str, bytes: &[u8], pos: &mut usize) -> Result<ParsedNode, String> {
    skip_ws(bytes, pos);
    if *pos >= bytes.len() {
        return Err("parsererror: unexpected end of input".to_string());
    }
    if bytes[*pos] != b'<' {
        let start = *pos;
        while *pos < bytes.len() && bytes[*pos] != b'<' {
            *pos += 1;
        }
        return Ok(ParsedNode::Text(input[start..*pos].to_string()));
    }

    *pos += 1; // skip '<'
    let tag_start = *pos;
    while *pos < bytes.len()
        && !bytes[*pos].is_ascii_whitespace()
        && bytes[*pos] != b'>'
        && bytes[*pos] != b'/'
    {
        *pos += 1;
    }
    let tag = input[tag_start..*pos].to_string();
    if tag.is_empty() {
        return Err("parsererror: empty tag name".to_string());
    }

    let mut attributes = Vec::new();
    loop {
        skip_ws(bytes, pos);
        if *pos >= bytes.len() {
            return Err("parsererror: unclosed start tag".to_string());
        }
        if bytes[*pos] == b'/' {
            *pos += 1;
            if *pos < bytes.len() && bytes[*pos] == b'>' {
                *pos += 1;
                return Ok(ParsedNode::Element {
                    tag,
                    attributes,
                    children: Vec::new(),
                });
            }
            return Err("parsererror: malformed self-closing tag".to_string());
        }
        if bytes[*pos] == b'>' {
            *pos += 1;
            break;
        }

        let attr_start = *pos;
        while *pos < bytes.len()
            && !bytes[*pos].is_ascii_whitespace()
            && bytes[*pos] != b'='
            && bytes[*pos] != b'>'
        {
            *pos += 1;
        }
        let attr_name = input[attr_start..*pos].to_string();
        skip_ws(bytes, pos);
        let attr_val = if *pos < bytes.len() && bytes[*pos] == b'=' {
            *pos += 1;
            skip_ws(bytes, pos);
            if *pos < bytes.len() && (bytes[*pos] == b'"' || bytes[*pos] == b'\'') {
                let quote = bytes[*pos];
                *pos += 1;
                let val_start = *pos;
                while *pos < bytes.len() && bytes[*pos] != quote {
                    *pos += 1;
                }
                let val = input[val_start..*pos].to_string();
                if *pos < bytes.len() {
                    *pos += 1;
                }
                val
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        attributes.push((attr_name, attr_val));
    }

    let mut children = Vec::new();
    loop {
        skip_ws(bytes, pos);
        if *pos >= bytes.len() {
            return Err(format!("parsererror: unclosed element <{tag}>"));
        }
        if input[*pos..].starts_with("</") {
            *pos += 2;
            let close_start = *pos;
            while *pos < bytes.len() && bytes[*pos] != b'>' {
                *pos += 1;
            }
            let close_tag = input[close_start..*pos].trim();
            if close_tag != tag {
                return Err(format!(
                    "parsererror: mismatched closing tag </{close_tag}> for <{tag}>"
                ));
            }
            if *pos < bytes.len() {
                *pos += 1;
            }
            break;
        }
        children.push(parse_node(input, bytes, pos)?);
    }

    Ok(ParsedNode::Element {
        tag,
        attributes,
        children,
    })
}

/// Serializes a [`ParsedNode`] tree back into an XML/HTML string.
#[derive(Debug, Default)]
pub struct XMLSerializer;

impl XMLSerializer {
    pub fn new() -> Self {
        Self
    }

    pub fn serialize_to_string(&self, node: &ParsedNode) -> String {
        match node {
            ParsedNode::Text(text) => escape_xml_text(text),
            ParsedNode::Element {
                tag,
                attributes,
                children,
            } => {
                let mut out = format!("<{tag}");
                for (k, v) in attributes {
                    out.push(' ');
                    out.push_str(k);
                    out.push_str("=\"");
                    out.push_str(&escape_xml_attr(v));
                    out.push('"');
                }
                if children.is_empty() {
                    out.push_str("/>");
                } else {
                    out.push('>');
                    for child in children {
                        out.push_str(&self.serialize_to_string(child));
                    }
                    out.push_str(&format!("</{tag}>"));
                }
                out
            }
        }
    }
}

fn escape_xml_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn escape_xml_attr(s: &str) -> String {
    escape_xml_text(s).replace('"', "&quot;")
}

/// Options for [`EventTarget::add_event_listener`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AddEventListenerOptions {
    pub capture: bool,
    pub once: bool,
    pub passive: bool,
}

/// A DOM `CustomEvent` with optional serialized `detail` payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomEvent {
    pub event_type: String,
    pub bubbles: bool,
    pub cancelable: bool,
    pub detail: Option<String>,
    pub default_prevented: bool,
    in_passive_listener: bool,
}

impl CustomEvent {
    pub fn new(
        event_type: impl Into<String>,
        bubbles: bool,
        cancelable: bool,
        detail: Option<String>,
    ) -> Self {
        Self {
            event_type: event_type.into(),
            bubbles,
            cancelable,
            detail,
            default_prevented: false,
            in_passive_listener: false,
        }
    }

    pub fn prevent_default(&mut self) {
        if self.cancelable && !self.in_passive_listener {
            self.default_prevented = true;
        }
    }
}

type EventCallback = Rc<RefCell<dyn FnMut(&mut CustomEvent)>>;

struct RegisteredListener {
    event_type: String,
    options: AddEventListenerOptions,
    callback: EventCallback,
}

/// A DOM `EventTarget` supporting `once`, `capture`, and `passive` listener options.
#[derive(Default)]
pub struct EventTarget {
    listeners: Vec<RegisteredListener>,
}

impl EventTarget {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_event_listener(
        &mut self,
        event_type: impl Into<String>,
        options: AddEventListenerOptions,
        callback: impl FnMut(&mut CustomEvent) + 'static,
    ) {
        self.listeners.push(RegisteredListener {
            event_type: event_type.into(),
            options,
            callback: Rc::new(RefCell::new(callback)),
        });
    }

    pub fn listener_count(&self, event_type: &str) -> usize {
        self.listeners
            .iter()
            .filter(|l| l.event_type == event_type)
            .count()
    }

    /// Dispatches `event` to matching listeners, returning `true` if `preventDefault()`
    /// was not called.
    pub fn dispatch_event(&mut self, event: &mut CustomEvent) -> bool {
        let mut to_invoke = Vec::new();
        let mut retained = Vec::with_capacity(self.listeners.len());

        for listener in self.listeners.drain(..) {
            if listener.event_type == event.event_type {
                to_invoke.push((listener.options, listener.callback.clone()));
                if !listener.options.once {
                    retained.push(listener);
                }
            } else {
                retained.push(listener);
            }
        }
        self.listeners = retained;

        for (opts, cb) in to_invoke {
            let prev_passive = event.in_passive_listener;
            event.in_passive_listener = opts.passive;
            (cb.borrow_mut())(event);
            event.in_passive_listener = prev_passive;
        }

        !event.default_prevented
    }
}

/// Result of [`TextEncoder::encode_into`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodeIntoResult {
    pub read: usize,
    pub written: usize,
}

/// Encodes UTF-16/Rust strings into UTF-8 byte sequences.
#[derive(Debug, Default)]
pub struct TextEncoder;

impl TextEncoder {
    pub fn new() -> Self {
        Self
    }

    pub fn encoding(&self) -> &'static str {
        "utf-8"
    }

    pub fn encode(&self, input: &str) -> Vec<u8> {
        input.as_bytes().to_vec()
    }

    pub fn encode_into(&self, source: &str, destination: &mut [u8]) -> EncodeIntoResult {
        let mut read = 0;
        let mut written = 0;
        for ch in source.chars() {
            let len = ch.len_utf8();
            if written + len > destination.len() {
                break;
            }
            ch.encode_utf8(&mut destination[written..written + len]);
            written += len;
            read += ch.len_utf16();
        }
        EncodeIntoResult { read, written }
    }
}

/// Decodes UTF-8 byte sequences into strings.
#[derive(Debug, Clone)]
pub struct TextDecoder {
    encoding: String,
    fatal: bool,
    ignore_bom: bool,
}

impl TextDecoder {
    pub fn new(label: Option<&str>, fatal: bool, ignore_bom: bool) -> Result<Self, String> {
        let normalized = label.unwrap_or("utf-8").trim().to_ascii_lowercase();
        if normalized != "utf-8" && normalized != "utf8" {
            return Err(format!(
                "RangeError: The encoding label provided ('{normalized}') is invalid."
            ));
        }
        Ok(Self {
            encoding: "utf-8".to_string(),
            fatal,
            ignore_bom,
        })
    }

    pub fn encoding(&self) -> &str {
        &self.encoding
    }

    pub fn fatal(&self) -> bool {
        self.fatal
    }

    pub fn ignore_bom(&self) -> bool {
        self.ignore_bom
    }

    pub fn decode(&self, input: &[u8]) -> Result<String, String> {
        let decoded = if self.fatal {
            std::str::from_utf8(input)
                .map(str::to_string)
                .map_err(|e| format!("TypeError: The encoded data was not valid ({e})"))?
        } else {
            String::from_utf8_lossy(input).into_owned()
        };

        if !self.ignore_bom && decoded.starts_with('\u{FEFF}') {
            Ok(decoded['\u{FEFF}'.len_utf8()..].to_string())
        } else {
            Ok(decoded)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_set_start_end_collapse_and_to_string() {
        let mut range = Range::new();
        range.set_start(1, 2);
        range.set_end(1, 5);
        assert!(!range.collapsed());
        assert_eq!(range.to_string_with(|_| Some("hello world".to_string())), "llo");

        range.collapse(true);
        assert!(range.collapsed());
        assert_eq!(range.start.offset, 2);
        assert_eq!(range.to_string_with(|_| Some("hello world".to_string())), "");
    }

    #[test]
    fn range_select_node_contents() {
        let mut range = Range::new();
        range.select_node_contents(42, 11);
        assert_eq!(range.start, RangeBoundary { node_id: 42, offset: 0 });
        assert_eq!(range.end, RangeBoundary { node_id: 42, offset: 11 });
        assert_eq!(
            range.to_string_with(|id| (id == 42).then(|| "hello world".to_string())),
            "hello world"
        );
    }

    #[test]
    fn selection_add_remove_collapse_and_get_selection() {
        let mut sel = get_selection();
        assert_eq!(sel.range_count(), 0);
        assert!(sel.is_collapsed());

        let mut range = Range::new();
        range.set_start(3, 1);
        range.set_end(3, 4);
        sel.add_range(range.clone());
        assert_eq!(sel.range_count(), 1);
        assert!(!sel.is_collapsed());
        assert_eq!(sel.anchor_node(), Some(3));
        assert_eq!(sel.anchor_offset(), 1);
        assert_eq!(sel.focus_node(), Some(3));
        assert_eq!(sel.focus_offset(), 4);
        assert_eq!(sel.get_range_at(0), Some(&range));
        assert_eq!(sel.to_string_with(|_| Some("abcdef".to_string())), "bcd");

        sel.collapse(3, 2);
        assert!(sel.is_collapsed());
        assert_eq!(sel.range_count(), 1);

        sel.remove_all_ranges();
        assert_eq!(sel.range_count(), 0);
    }

    #[test]
    fn abort_controller_and_signal_lifecycle() {
        let controller = AbortController::new();
        let signal = controller.signal();
        assert!(!signal.aborted());
        assert_eq!(signal.reason(), None);
        assert!(signal.throw_if_aborted().is_ok());

        let observed = Rc::new(RefCell::new(Vec::new()));
        let observed_clone = observed.clone();
        signal.add_abort_listener(move |reason| {
            observed_clone
                .borrow_mut()
                .push(reason.unwrap_or("").to_string());
        });

        controller.abort(Some("user cancelled".to_string()));
        controller.abort(Some("second abort ignored".to_string()));

        assert!(signal.aborted());
        assert_eq!(signal.reason().as_deref(), Some("user cancelled"));
        assert_eq!(signal.throw_if_aborted().unwrap_err(), "user cancelled");
        assert_eq!(*observed.borrow(), vec!["user cancelled".to_string()]);

        let pre_aborted = AbortSignal::abort(None);
        assert!(pre_aborted.aborted());
        assert_eq!(pre_aborted.reason().as_deref(), Some("AbortError"));
    }

    #[test]
    fn dom_parser_and_xml_serializer_round_trip() {
        let parser = DOMParser::new();
        let serializer = XMLSerializer::new();

        let doc = parser
            .parse_from_string(
                "<div id=\"main\" data-x=\"1&amp;2\"><span>hello</span><br/></div>",
                SupportedType::TextXml,
            )
            .unwrap();

        let serialized = serializer.serialize_to_string(&doc);
        assert_eq!(
            serialized,
            "<div id=\"main\" data-x=\"1&amp;amp;2\"><span>hello</span><br/></div>"
        );

        assert!(SupportedType::parse("application/json").is_err());
        assert!(parser
            .parse_from_string("", SupportedType::TextXml)
            .is_err());
        assert!(parser
            .parse_from_string("", SupportedType::TextHtml)
            .is_ok());
    }

    #[test]
    fn custom_event_and_event_target_options() {
        let mut target = EventTarget::new();
        let calls = Rc::new(RefCell::new(0usize));
        let calls_once = calls.clone();
        target.add_event_listener(
            "ping",
            AddEventListenerOptions {
                once: true,
                passive: true,
                capture: false,
            },
            move |ev| {
                *calls_once.borrow_mut() += 1;
                // Passive listener cannot preventDefault
                ev.prevent_default();
            },
        );
        assert_eq!(target.listener_count("ping"), 1);

        let mut ev = CustomEvent::new("ping", true, true, Some("{\"n\":1}".to_string()));
        assert!(target.dispatch_event(&mut ev));
        assert!(!ev.default_prevented);
        assert_eq!(*calls.borrow(), 1);
        assert_eq!(target.listener_count("ping"), 0);

        // Non-passive cancelable listener
        target.add_event_listener(
            "ping",
            AddEventListenerOptions::default(),
            |ev| ev.prevent_default(),
        );
        let mut ev2 = CustomEvent::new("ping", false, true, None);
        assert!(!target.dispatch_event(&mut ev2));
        assert!(ev2.default_prevented);
    }

    #[test]
    fn text_encoder_and_decoder_utf8_bom_and_fatal() {
        let encoder = TextEncoder::new();
        assert_eq!(encoder.encoding(), "utf-8");
        assert_eq!(encoder.encode("hi🦀"), b"hi\xf0\x9f\xa6\x80");

        let mut buf = [0u8; 4];
        let res = encoder.encode_into("hi🦀", &mut buf);
        assert_eq!(res, EncodeIntoResult { read: 2, written: 2 });
        assert_eq!(&buf[..2], b"hi");

        let decoder = TextDecoder::new(Some("utf-8"), false, false).unwrap();
        assert_eq!(decoder.decode(b"\xEF\xBB\xBFhello").unwrap(), "hello");
        assert_eq!(decoder.decode(b"bad\xFFbyte").unwrap(), "bad\u{FFFD}byte");

        let fatal_decoder = TextDecoder::new(None, true, true).unwrap();
        assert_eq!(
            fatal_decoder.decode(b"\xEF\xBB\xBFhello").unwrap(),
            "\u{FEFF}hello"
        );
        assert!(fatal_decoder.decode(b"bad\xFFbyte").is_err());
        assert!(TextDecoder::new(Some("latin1"), false, false).is_err());
    }
}
