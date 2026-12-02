//! Static JavaScript & WebAPI scanner over inline `<script>` blocks and `on*` handlers.
//!
//! Designed to measure which ECMAScript language constructs and DOM/WebAPI surfaces
//! real-world websites actually rely on — directly informing a future hardware-oriented JS engine.

use std::collections::BTreeMap;

/// Static JS/WebAPI telemetry for a single page.
#[derive(Clone, Debug, Default)]
pub struct JsAudit {
    pub snippets_scanned: usize,
    pub total_js_bytes: usize,
    pub js_dependency_class: JsDependencyClass,
    /// Unimplemented or stubbed JS/WebAPI features (fed into missing-feature ROI backlog).
    pub feature_hits: BTreeMap<String, usize>,
    /// Implemented JS syntax, builtins, and WebAPIs observed in inline scripts/handlers.
    pub supported_feature_hits: BTreeMap<String, usize>,
}

/// High-level classification of how much a page relies on JS for initial content.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum JsDependencyClass {
    #[default]
    StaticNoJs,
    ProgressiveEnhancement,
    JsHeavySpaRisk,
}

impl JsDependencyClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StaticNoJs => "Static (No JS)",
            Self::ProgressiveEnhancement => "SSR + Progressive JS",
            Self::JsHeavySpaRisk => "JS-Heavy / SPA Risk",
        }
    }
}

/// Scans inline JS snippets and classifies the page's JS dependency profile.
pub fn audit_js(
    snippets: &[String],
    script_tag_count: usize,
    visible_text_bytes: usize,
) -> JsAudit {
    let mut out = JsAudit {
        snippets_scanned: snippets.len(),
        ..Default::default()
    };

    out.js_dependency_class = if script_tag_count == 0 && snippets.is_empty() {
        JsDependencyClass::StaticNoJs
    } else if visible_text_bytes < 200 && script_tag_count >= 2 {
        JsDependencyClass::JsHeavySpaRisk
    } else {
        JsDependencyClass::ProgressiveEnhancement
    };

    for snippet in snippets {
        out.total_js_bytes += snippet.len();
        scan_js_snippet(snippet, &mut out.feature_hits, &mut out.supported_feature_hits);
    }

    out
}

/// Token-aware single-pass JS scanner that skips comments and string literals
/// while tallying ES syntax constructs and WebAPI identifiers into unsupported (`hits`)
/// vs implemented (`supported_hits`).
fn scan_js_snippet(
    src: &str,
    hits: &mut BTreeMap<String, usize>,
    supported_hits: &mut BTreeMap<String, usize>,
) {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        let b = bytes[i];

        // Skip single-line comments `// ...`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Skip block comments `/* ... */`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }
        // Skip single/double quoted strings
        if b == b'"' || b == b'\'' {
            let q = b;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if bytes[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        // Template literals `` `...` ``
        if b == b'`' {
            *supported_hits
                .entry("js:syntax:template-literal".to_string())
                .or_insert(0) += 1;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'`' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }

        // Operators of interest
        if b == b'=' && i + 1 < len && bytes[i + 1] == b'>' {
            *supported_hits
                .entry("js:syntax:arrow-fn".to_string())
                .or_insert(0) += 1;
            i += 2;
            continue;
        }
        if b == b'?' && i + 1 < len && bytes[i + 1] == b'.' {
            *supported_hits
                .entry("js:syntax:optional-chaining".to_string())
                .or_insert(0) += 1;
            i += 2;
            continue;
        }
        if b == b'?' && i + 1 < len && bytes[i + 1] == b'?' {
            *supported_hits
                .entry("js:syntax:nullish-coalescing".to_string())
                .or_insert(0) += 1;
            i += 2;
            continue;
        }
        if b == b'.' && i + 2 < len && bytes[i + 1] == b'.' && bytes[i + 2] == b'.' {
            *supported_hits
                .entry("js:syntax:spread-rest".to_string())
                .or_insert(0) += 1;
            i += 3;
            continue;
        }

        // Identifiers & keywords
        if is_ident_start(b) {
            let start = i;
            i += 1;
            while i < len && is_ident_continue(bytes[i]) {
                i += 1;
            }
            let ident = &src[start..i];
            let preceded_by_dot = start > 0 && bytes[start - 1] == b'.';
            classify_ident(ident, preceded_by_dot, hits, supported_hits);
            continue;
        }

        i += 1;
    }
}

#[inline]
fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

#[inline]
fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn classify_ident(
    ident: &str,
    preceded_by_dot: bool,
    hits: &mut BTreeMap<String, usize>,
    supported_hits: &mut BTreeMap<String, usize>,
) {
    // ES language syntax / runtime constructs (only when not a property access like `obj.class`)
    if !preceded_by_dot {
        match ident {
            "const" | "let" => {
                *supported_hits
                    .entry("js:syntax:const/let".to_string())
                    .or_insert(0) += 1;
                return;
            }
            "async" | "await" => {
                *supported_hits
                    .entry("js:syntax:async/await".to_string())
                    .or_insert(0) += 1;
                return;
            }
            "class" => {
                *supported_hits
                    .entry("js:syntax:class".to_string())
                    .or_insert(0) += 1;
                return;
            }
            "import" | "export" => {
                *hits
                    .entry("js:syntax:esm-import/export".to_string())
                    .or_insert(0) += 1;
                return;
            }
            "Promise" => {
                *supported_hits
                    .entry("js:runtime:Promise".to_string())
                    .or_insert(0) += 1;
                return;
            }
            "Map" | "Set" | "WeakMap" | "WeakSet" => {
                *supported_hits
                    .entry("js:runtime:Map/Set".to_string())
                    .or_insert(0) += 1;
                return;
            }
            "Symbol" => {
                *supported_hits
                    .entry("js:runtime:Symbol".to_string())
                    .or_insert(0) += 1;
                return;
            }
            "Proxy" => {
                *supported_hits
                    .entry("js:runtime:Proxy".to_string())
                    .or_insert(0) += 1;
                return;
            }
            "JSON" => {
                *supported_hits
                    .entry("js:runtime:JSON".to_string())
                    .or_insert(0) += 1;
                return;
            }
            "RegExp" => {
                *supported_hits
                    .entry("js:runtime:RegExp".to_string())
                    .or_insert(0) += 1;
                return;
            }
            "Intl" => {
                *hits.entry("js:runtime:Intl".to_string()).or_insert(0) += 1;
                return;
            }
            _ => {}
        }
    }

    // Genuinely unimplemented or stubbed WebAPI surfaces stay in `feature_hits`.
    if let Some(gap_key) = match ident {
        "fetch" => Some("webapi:net:fetch"),
        "indexedDB" => Some("webapi:storage:IndexedDB"),
        "pushState" | "replaceState" => Some("webapi:history:pushState"),
        "IntersectionObserver" => Some("webapi:observer:IntersectionObserver"),
        "MutationObserver" => Some("webapi:observer:MutationObserver"),
        "ResizeObserver" => Some("webapi:observer:ResizeObserver"),
        "WebSocket" => Some("webapi:net:WebSocket"),
        "Worker" | "SharedWorker" | "serviceWorker" => Some("webapi:workers:Worker"),
        _ => None,
    } {
        *hits.entry(gap_key.to_string()).or_insert(0) += 1;
        return;
    }

    // Implemented WebAPI / DOM API surfaces go into `supported_feature_hits`.
    let webapi = match ident {
        "querySelector" | "querySelectorAll" => Some("webapi:dom:querySelector"),
        "getElementById" => Some("webapi:dom:getElementById"),
        "getElementsByClassName" | "getElementsByTagName" => Some("webapi:dom:getElementsBy*"),
        "createElement" | "createTextNode" | "createDocumentFragment" => {
            Some("webapi:dom:createElement")
        }
        "appendChild" | "removeChild" | "insertBefore" | "replaceChild" | "append" | "prepend" => {
            Some("webapi:dom:tree-mutation")
        }
        "addEventListener" | "removeEventListener" | "dispatchEvent" => {
            Some("webapi:events:addEventListener")
        }
        "classList" => Some("webapi:dom:classList"),
        "setAttribute" | "getAttribute" | "removeAttribute" | "hasAttribute" => {
            Some("webapi:dom:attributes")
        }
        "innerHTML" | "outerHTML" | "insertAdjacentHTML" => Some("webapi:dom:innerHTML"),
        "textContent" | "innerText" => Some("webapi:dom:textContent"),
        "dataset" => Some("webapi:dom:dataset"),
        "getBoundingClientRect" | "offsetWidth" | "offsetHeight" | "clientWidth"
        | "clientHeight" | "scrollTop" | "scrollLeft" => Some("webapi:layout:geometry-read"),
        "XMLHttpRequest" => Some("webapi:net:XMLHttpRequest"),
        "localStorage" | "sessionStorage" => Some("webapi:storage:WebStorage"),
        "cookie" => Some("webapi:storage:document.cookie"),
        "setTimeout" | "setInterval" | "clearTimeout" | "clearInterval" => {
            Some("webapi:timers:setTimeout/Interval")
        }
        "requestAnimationFrame" => Some("webapi:timers:requestAnimationFrame"),
        "matchMedia" => Some("webapi:cssom:matchMedia"),
        "getComputedStyle" => Some("webapi:cssom:getComputedStyle"),
        "URL" | "URLSearchParams" => Some("webapi:url:URL/SearchParams"),
        "CustomEvent" => Some("webapi:events:CustomEvent"),
        "navigator" => Some("webapi:bom:navigator"),
        "location" => Some("webapi:bom:location"),
        "console" => Some("webapi:console"),
        "documentElement" => Some("webapi:dom:documentElement"),
        _ => None,
    };

    if let Some(key) = webapi {
        *supported_hits.entry(key.to_string()).or_insert(0) += 1;
    }
}
