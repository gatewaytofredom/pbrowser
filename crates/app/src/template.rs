//! Cross-Page Template Synthesis (Step 1: Parsed Stylesheet Cache, Step 2: Bottom-Up Subtree
//! Merkle Overlap Telemetry).
//!
//! Exploits `pbrowser`'s flat pre-order DFS `DomArena` to:
//! 1. Cache parsed `css::Stylesheet` ASTs keyed by `(css_content_hash, viewport)` so repeated
//!    navigations on the same site skip CSS tokenization and parsing.
//! 2. Track per-origin structural subtree Merkle hashes (`DomArena::compute_subtree_hashes`) and
//!    measure exact maximal non-overlapping DOM reuse across navigations.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use core_arena::{AtomTable, CommonAtoms, DomArena, NodeId, NodeKind, TagId};
use css::{CompiledStylesheet, Stylesheet, Viewport, parse_stylesheet};

/// Maximum number of parsed `Stylesheet` entries retained in memory.
const MAX_PARSED_STYLESHEETS: usize = 256;
/// Maximum compiled stylesheet bundles retained per origin.
const MAX_COMPILED_BUNDLES_PER_ORIGIN: usize = 8;
/// Minimum subtree size (in DOM nodes) considered for cross-page template reuse.
pub const MIN_TEMPLATE_SUBTREE_NODES: usize = 8;
/// Maximum tracked subtree hashes per origin to keep memory bounded.
const MAX_HASHES_PER_ORIGIN: usize = 8192;
/// Maximum tracked origins in the overlap tracker.
const MAX_TRACKED_ORIGINS: usize = 64;

/// Cache key for a parsed `Stylesheet`: `(content_hash, width_tenths, height_tenths)`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
struct StylesheetKey {
    css_hash: u64,
    css_len: usize,
    vp_w_tenths: u32,
    vp_h_tenths: u32,
}

#[derive(Clone, Debug)]
struct CachedStylesheetEntry {
    sheet: Stylesheet,
    parse_us: u64,
}

/// Telemetry returned by `ParsedStylesheetCache::parse_all` + `OriginCompiledCssCache`.
#[derive(Clone, Debug, Default)]
pub struct StylesheetCacheStats {
    pub total_sheets: usize,
    pub cache_hits: usize,
    pub cache_misses: usize,
    pub parse_us: u64,
    pub saved_parse_us: u64,
    pub compiled_hit: bool,
    pub compiled_saved_us: u64,
}

/// Bounded LRU-ish cache of parsed `css::Stylesheet` ASTs keyed by `(css_hash, viewport)`.
pub struct ParsedStylesheetCache {
    inner: Mutex<ParsedStylesheetCacheInner>,
}

struct ParsedStylesheetCacheInner {
    entries: HashMap<StylesheetKey, CachedStylesheetEntry>,
    order: VecDeque<StylesheetKey>,
}

impl Default for ParsedStylesheetCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ParsedStylesheetCache {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(ParsedStylesheetCacheInner {
                entries: HashMap::new(),
                order: VecDeque::new(),
            }),
        }
    }

    /// Returns parsed `Stylesheet`s for all `css_sources` at `viewport`, reusing cached ASTs
    /// whenever `(css_content, viewport)` was already parsed.
    pub fn parse_all(
        &self,
        css_sources: &[String],
        viewport: Viewport,
    ) -> (Vec<Stylesheet>, StylesheetCacheStats) {
        let mut sheets = Vec::with_capacity(css_sources.len());
        let mut stats = StylesheetCacheStats {
            total_sheets: css_sources.len(),
            ..Default::default()
        };

        let vp_w_tenths = (viewport.width.max(0.0) * 10.0).round() as u32;
        let vp_h_tenths = (viewport.height.max(0.0) * 10.0).round() as u32;

        for src in css_sources {
            let key = StylesheetKey {
                css_hash: fnv1a_64(src.as_bytes()),
                css_len: src.len(),
                vp_w_tenths,
                vp_h_tenths,
            };

            let cached = {
                let guard = self.inner.lock().unwrap();
                guard.entries.get(&key).cloned()
            };

            if let Some(entry) = cached {
                stats.cache_hits += 1;
                stats.saved_parse_us += entry.parse_us;
                sheets.push(entry.sheet);
            } else {
                let t0 = Instant::now();
                let sheet = parse_stylesheet(src, viewport);
                let elapsed_us = t0.elapsed().as_micros() as u64;

                stats.cache_misses += 1;
                stats.parse_us += elapsed_us;

                let mut guard = self.inner.lock().unwrap();
                if !guard.entries.contains_key(&key) {
                    if guard.order.len() >= MAX_PARSED_STYLESHEETS
                        && let Some(evict) = guard.order.pop_front()
                    {
                        guard.entries.remove(&evict);
                    }
                    guard.order.push_back(key);
                    guard.entries.insert(
                        key,
                        CachedStylesheetEntry {
                            sheet: sheet.clone(),
                            parse_us: elapsed_us,
                        },
                    );
                }
                sheets.push(sheet);
            }
        }

        (sheets, stats)
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Human-readable description of a single reusable DOM subtree discovered across pages.
#[derive(Clone, Debug)]
pub struct ReusableSubtreeInfo {
    pub node_id: NodeId,
    pub node_count: usize,
    pub descriptor: String,
    pub hash: u64,
}

/// Per-navigation cross-page template overlap report (Step 2 telemetry).
#[derive(Clone, Debug)]
pub struct TemplateOverlapReport {
    pub origin: String,
    pub pages_seen_on_origin: usize,
    pub hash_us: u64,
    pub total_body_nodes: usize,
    pub reusable_nodes: usize,
    pub overlap_ratio: f64,
    pub reusable_subtree_count: usize,
    pub top_subtrees: Vec<ReusableSubtreeInfo>,
}

struct OriginTemplateHistory {
    pages_seen: usize,
    seen_hashes: HashSet<u64>,
    hash_order: VecDeque<u64>,
}

impl OriginTemplateHistory {
    fn new() -> Self {
        Self {
            pages_seen: 0,
            seen_hashes: HashSet::new(),
            hash_order: VecDeque::new(),
        }
    }

    fn record_hash(&mut self, hash: u64) {
        if self.seen_hashes.insert(hash) {
            if self.hash_order.len() >= MAX_HASHES_PER_ORIGIN
                && let Some(evict) = self.hash_order.pop_front()
            {
                self.seen_hashes.remove(&evict);
            }
            self.hash_order.push_back(hash);
        }
    }
}

/// Tracks previously seen structural subtree Merkle hashes per origin and measures exact
/// maximal non-overlapping DOM reuse on each navigation.
pub struct TemplateOverlapTracker {
    origins: Mutex<HashMap<String, OriginTemplateHistory>>,
    origin_order: Mutex<VecDeque<String>>,
    min_subtree_nodes: usize,
}

impl Default for TemplateOverlapTracker {
    fn default() -> Self {
        Self::new(MIN_TEMPLATE_SUBTREE_NODES)
    }
}

impl TemplateOverlapTracker {
    pub fn new(min_subtree_nodes: usize) -> Self {
        Self {
            origins: Mutex::new(HashMap::new()),
            origin_order: Mutex::new(VecDeque::new()),
            min_subtree_nodes: min_subtree_nodes.max(1),
        }
    }

    /// Computes bottom-up subtree Merkle hashes for `dom`, measures maximal non-overlapping
    /// reuse against previously visited pages on the same origin, and records the new page's
    /// hashes for subsequent navigations.
    pub fn analyze_and_record(&self, url: &str, dom: &DomArena) -> TemplateOverlapReport {
        let origin = extract_origin(url);
        let t0 = Instant::now();
        let hashes = dom.compute_subtree_hashes();
        let hash_us = t0.elapsed().as_micros() as u64;

        let root = find_body_or_root(dom);
        let Some(root_id) = root else {
            return TemplateOverlapReport {
                origin,
                pages_seen_on_origin: 0,
                hash_us,
                total_body_nodes: 0,
                reusable_nodes: 0,
                overlap_ratio: 0.0,
                reusable_subtree_count: 0,
                top_subtrees: Vec::new(),
            };
        };

        let root_start = root_id.index();
        let root_end = dom.subtree_end(root_id) as usize;
        let total_body_nodes = root_end.saturating_sub(root_start);

        let mut origins_guard = self.origins.lock().unwrap();
        if !origins_guard.contains_key(&origin) {
            let mut order_guard = self.origin_order.lock().unwrap();
            if order_guard.len() >= MAX_TRACKED_ORIGINS
                && let Some(evict) = order_guard.pop_front()
            {
                origins_guard.remove(&evict);
            }
            order_guard.push_back(origin.clone());
            origins_guard.insert(origin.clone(), OriginTemplateHistory::new());
        }

        let history = origins_guard.get_mut(&origin).unwrap();
        let prior_pages = history.pages_seen;

        // Top-down scan over `root_start..root_end` to find maximal disjoint subtrees whose
        // Merkle hash was already seen on a previous page of this origin.
        let mut reusable_nodes = 0usize;
        let mut reusable_subtrees: Vec<ReusableSubtreeInfo> = Vec::new();

        if prior_pages > 0 {
            let mut i = root_start;
            while i < root_end {
                let id = NodeId(i as u32);
                let sub_len = dom.subtree_len(id);
                if dom.kind(id) == NodeKind::Element
                    && sub_len >= self.min_subtree_nodes
                    && history.seen_hashes.contains(&hashes[i])
                {
                    reusable_nodes += sub_len;
                    reusable_subtrees.push(ReusableSubtreeInfo {
                        node_id: id,
                        node_count: sub_len,
                        descriptor: describe_node(dom, id),
                        hash: hashes[i],
                    });
                    // Skip entire matched subtree so descendants aren't double-counted.
                    i = dom.subtree_end(id) as usize;
                } else {
                    i += 1;
                }
            }
        }

        // Record all qualifying element subtrees from this page for future navigations.
        for (i, &h) in hashes.iter().enumerate().take(root_end).skip(root_start) {
            let id = NodeId(i as u32);
            if dom.kind(id) == NodeKind::Element && dom.subtree_len(id) >= self.min_subtree_nodes {
                history.record_hash(h);
            }
        }
        history.pages_seen += 1;
        let pages_seen_on_origin = history.pages_seen;

        reusable_subtrees.sort_by_key(|a| std::cmp::Reverse(a.node_count));
        let reusable_subtree_count = reusable_subtrees.len();
        reusable_subtrees.truncate(5);

        let overlap_ratio = if total_body_nodes > 0 {
            reusable_nodes as f64 / total_body_nodes as f64
        } else {
            0.0
        };

        TemplateOverlapReport {
            origin,
            pages_seen_on_origin,
            hash_us,
            total_body_nodes,
            reusable_nodes,
            overlap_ratio,
            reusable_subtree_count,
            top_subtrees: reusable_subtrees,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
struct CompiledBundleKey {
    bundle_hash: u64,
    vp_w_tenths: u32,
    vp_h_tenths: u32,
}

struct CachedCompiledBundle {
    compiled: Arc<CompiledStylesheet>,
    /// Minimum `AtomTable::len()` that a `DomArena` must have been seeded with for all
    /// `AtomId`s inside `compiled` to align 1-to-1 with `dom.atoms`.
    required_atoms: usize,
    compile_us: u64,
}

struct OriginCompiledState {
    atoms: AtomTable,
    bundles: HashMap<CompiledBundleKey, CachedCompiledBundle>,
    order: VecDeque<CompiledBundleKey>,
}

impl OriginCompiledState {
    fn new() -> Self {
        let mut atoms = AtomTable::new();
        let _ = CommonAtoms::new(&mut atoms);
        Self {
            atoms,
            bundles: HashMap::new(),
            order: VecDeque::new(),
        }
    }
}

/// Origin-persistent `AtomTable` + cached `CompiledStylesheet` store.
///
/// Each origin maintains an append-only `AtomTable` containing its CSS selector vocabulary.
/// When a page's `DomArena` is seeded with a snapshot of that `AtomTable` prior to HTML
/// parsing, any previously compiled `CompiledStylesheet` for that CSS bundle + viewport can
/// be reused directly with **zero selector recompilation**.
pub struct OriginCompiledCssCache {
    origins: Mutex<HashMap<String, OriginCompiledState>>,
    origin_order: Mutex<VecDeque<String>>,
}

impl Default for OriginCompiledCssCache {
    fn default() -> Self {
        Self::new()
    }
}

impl OriginCompiledCssCache {
    pub fn new() -> Self {
        Self {
            origins: Mutex::new(HashMap::new()),
            origin_order: Mutex::new(VecDeque::new()),
        }
    }

    /// Returns a clone of the origin's persistent `AtomTable` (if one has been warmed)
    /// along with its atom count, ready to seed `parse_html_with_atoms`.
    pub fn snapshot_atoms(&self, url: &str) -> Option<(AtomTable, usize)> {
        let origin = extract_origin(url);
        let guard = self.origins.lock().unwrap();
        let state = guard.get(&origin)?;
        let len = state.atoms.len();
        Some((state.atoms.clone(), len))
    }

    /// Looks up a cached `CompiledStylesheet` for `(origin, css_sources, viewport)` that is
    /// guaranteed sound for a `DomArena` seeded with `seeded_atom_count` atoms from this origin.
    pub fn lookup_compiled(
        &self,
        url: &str,
        css_sources: &[String],
        viewport: Viewport,
        seeded_atom_count: usize,
    ) -> Option<(Arc<CompiledStylesheet>, u64)> {
        if seeded_atom_count == 0 {
            return None;
        }
        let origin = extract_origin(url);
        let key = bundle_key(css_sources, viewport);
        let guard = self.origins.lock().unwrap();
        let state = guard.get(&origin)?;
        let entry = state.bundles.get(&key)?;
        if seeded_atom_count >= entry.required_atoms {
            Some((Arc::clone(&entry.compiled), entry.compile_us))
        } else {
            None
        }
    }

    /// Compiles and caches `(origin, css_sources, viewport)` against the origin's persistent
    /// `AtomTable` so subsequent navigations on this origin skip `CompiledStylesheet::compile`.
    pub fn warm_compiled(
        &self,
        url: &str,
        css_sources: &[String],
        parsed_sheets: &[Stylesheet],
        viewport: Viewport,
    ) {
        let origin = extract_origin(url);
        let key = bundle_key(css_sources, viewport);

        let mut origins_guard = self.origins.lock().unwrap();
        if !origins_guard.contains_key(&origin) {
            let mut order_guard = self.origin_order.lock().unwrap();
            if order_guard.len() >= MAX_TRACKED_ORIGINS
                && let Some(evict) = order_guard.pop_front()
            {
                origins_guard.remove(&evict);
            }
            order_guard.push_back(origin.clone());
            origins_guard.insert(origin.clone(), OriginCompiledState::new());
        }

        let state = origins_guard.get_mut(&origin).unwrap();
        if state.bundles.contains_key(&key) {
            return;
        }

        let t0 = Instant::now();
        let compiled = CompiledStylesheet::compile_with_atoms(
            &mut state.atoms,
            parsed_sheets,
            viewport,
        );
        let compile_us = t0.elapsed().as_micros() as u64;
        let required_atoms = state.atoms.len();

        if state.order.len() >= MAX_COMPILED_BUNDLES_PER_ORIGIN
            && let Some(evict) = state.order.pop_front()
        {
            state.bundles.remove(&evict);
        }
        state.order.push_back(key);
        state.bundles.insert(
            key,
            CachedCompiledBundle {
                compiled: Arc::new(compiled),
                required_atoms,
                compile_us,
            },
        );
    }
}

fn bundle_key(css_sources: &[String], viewport: Viewport) -> CompiledBundleKey {
    let mut h: u64 = 0xcbf29ce484222325;
    for src in css_sources {
        let sh = fnv1a_64(src.as_bytes());
        h ^= sh ^ (src.len() as u64);
        h = h.wrapping_mul(0x100000001b3);
    }
    CompiledBundleKey {
        bundle_hash: h,
        vp_w_tenths: (viewport.width.max(0.0) * 10.0).round() as u32,
        vp_h_tenths: (viewport.height.max(0.0) * 10.0).round() as u32,
    }
}

/// Combined Step 1 + Step 2 template synthesis state owned by the browser session.
pub struct TemplateEngine {
    pub stylesheets: ParsedStylesheetCache,
    pub compiled_css: OriginCompiledCssCache,
    pub tracker: TemplateOverlapTracker,
}

impl Default for TemplateEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl TemplateEngine {
    pub fn new() -> Self {
        Self {
            stylesheets: ParsedStylesheetCache::new(),
            compiled_css: OriginCompiledCssCache::new(),
            tracker: TemplateOverlapTracker::default(),
        }
    }
}

/// Formats a compact diagnostic log line for `--debug-template`.
pub fn format_debug_report(
    url: &str,
    css_stats: &StylesheetCacheStats,
    overlap: &TemplateOverlapReport,
    style_us: u64,
    layout_us: u64,
) -> String {
    let top_summary = if overlap.top_subtrees.is_empty() {
        String::from("none")
    } else {
        overlap
            .top_subtrees
            .iter()
            .take(3)
            .map(|s| format!("{}({}n)", s.descriptor, s.node_count))
            .collect::<Vec<_>>()
            .join(", ")
    };

    let compiled_str = if css_stats.compiled_hit {
        format!("HIT(saved {}us)", css_stats.compiled_saved_us)
    } else {
        "miss".to_string()
    };

    format!(
        "[template] origin={} page#{} | css_cache={}/{} hits (saved {}us, parse {}us) compiled={} | \
         dom_reuse={}/{} ({:.1}%) in {} subtrees (hash {}us) | style={}us layout={}us | top=[{}] | {}",
        overlap.origin,
        overlap.pages_seen_on_origin,
        css_stats.cache_hits,
        css_stats.total_sheets,
        css_stats.saved_parse_us,
        css_stats.parse_us,
        compiled_str,
        overlap.reusable_nodes,
        overlap.total_body_nodes,
        overlap.overlap_ratio * 100.0,
        overlap.reusable_subtree_count,
        overlap.hash_us,
        style_us,
        layout_us,
        top_summary,
        url,
    )
}

fn find_body_or_root(dom: &DomArena) -> Option<NodeId> {
    let doc = dom.root()?;
    for id in dom.descendants(doc) {
        if dom.kind(id) == NodeKind::Element && dom.tag(id) == TagId::Body {
            return Some(id);
        }
    }
    Some(doc)
}

fn describe_node(dom: &DomArena, id: NodeId) -> String {
    let tag = dom.tag_name(id);
    if let Some(el_id) = dom.attr_id(id)
        && !el_id.is_empty()
    {
        return format!("<{tag}#{el_id}>");
    }
    if let Some(cls) = dom.attr_class(id)
        && let Some(first_cls) = cls.split_ascii_whitespace().next()
    {
        return format!("<{tag}.{first_cls}>");
    }
    format!("<{tag}>")
}

/// Extracts `scheme://host[:port]` (or `file://local`) from a URL for per-origin grouping.
pub fn extract_origin(url: &str) -> String {
    if url.starts_with("file://") {
        return "file://local".to_string();
    }
    if let Some(scheme_end) = url.find("://") {
        let rest = &url[scheme_end + 3..];
        let host_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        return format!("{}{}", &url[..scheme_end + 3], &rest[..host_end]);
    }
    url.to_string()
}

#[inline]
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use html::parse_html;

    #[test]
    fn parsed_stylesheet_cache_hits_and_separates_viewports() {
        let cache = ParsedStylesheetCache::new();
        let css = vec![
            "body { margin: 0; color: #222; } @media (min-width: 800px) { .nav { width: 240px; } }"
                .to_string(),
        ];
        let vp1 = Viewport {
            width: 1280.0,
            height: 900.0,
        };
        let vp2 = Viewport {
            width: 640.0,
            height: 900.0,
        };

        let (sheets1, stats1) = cache.parse_all(&css, vp1);
        assert_eq!(sheets1.len(), 1);
        assert_eq!(stats1.cache_hits, 0);
        assert_eq!(stats1.cache_misses, 1);

        let (sheets2, stats2) = cache.parse_all(&css, vp1);
        assert_eq!(sheets2.len(), 1);
        assert_eq!(stats2.cache_hits, 1);
        assert_eq!(stats2.cache_misses, 0);

        // Different viewport must re-evaluate @media and miss cache.
        let (_sheets3, stats3) = cache.parse_all(&css, vp2);
        assert_eq!(stats3.cache_hits, 0);
        assert_eq!(stats3.cache_misses, 1);
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn overlap_tracker_detects_shared_chrome_and_survives_active_nav_change() {
        let page1_html = r#"<!doctype html><html><body>
            <header class="site-header">
                <a href="/">Home</a><a href="/docs">Docs</a><a href="/blog">Blog</a>
                <a href="/about">About</a><a href="/login">Sign In</a>
            </header>
            <nav class="sidebar">
                <div class="section active"><a href="/ch1">Ch 1</a><span>Intro</span><span>Read</span><span>Done</span></div>
                <div class="section"><a href="/ch2">Ch 2</a><span>Setup</span><span>Install</span><span>Cargo</span></div>
                <div class="section"><a href="/ch3">Ch 3</a><span>Types</span><span>Structs</span><span>Enums</span></div>
            </nav>
            <main><article><h1>Chapter 1</h1><p>Unique page 1 content.</p></article></main>
        </body></html>"#;

        let page2_html = r#"<!doctype html><html><body>
            <header class="site-header">
                <a href="/">Home</a><a href="/docs">Docs</a><a href="/blog">Blog</a>
                <a href="/about">About</a><a href="/login">Sign In</a>
            </header>
            <nav class="sidebar">
                <div class="section"><a href="/ch1">Ch 1</a><span>Intro</span><span>Read</span><span>Done</span></div>
                <div class="section active"><a href="/ch2">Ch 2</a><span>Setup</span><span>Install</span><span>Cargo</span></div>
                <div class="section"><a href="/ch3">Ch 3</a><span>Types</span><span>Structs</span><span>Enums</span></div>
            </nav>
            <main><article><h1>Chapter 2</h1><p>Completely different page 2 body text.</p></article></main>
        </body></html>"#;

        let tracker = TemplateOverlapTracker::new(8);
        let p1 = parse_html(page1_html);
        let p2 = parse_html(page2_html);

        let r1 = tracker.analyze_and_record("https://docs.example.org/ch1", &p1.dom);
        assert_eq!(r1.pages_seen_on_origin, 1);
        assert_eq!(r1.reusable_nodes, 0);

        let r2 = tracker.analyze_and_record("https://docs.example.org/ch2", &p2.dom);
        assert_eq!(r2.pages_seen_on_origin, 2);
        assert_eq!(r2.origin, "https://docs.example.org");
        // Both <header.site-header> and unchanged <div.section> (Ch 3) should hit!
        assert!(
            r2.reusable_subtree_count >= 2,
            "expected >= 2 reusable subtrees, got {}",
            r2.reusable_subtree_count
        );
        assert!(
            r2.overlap_ratio > 0.30,
            "expected >30% node reuse, got {:.1}%",
            r2.overlap_ratio * 100.0
        );
        assert!(
            r2.top_subtrees
                .iter()
                .any(|s| s.descriptor == "<header.site-header>"),
            "expected <header.site-header> in top_subtrees: {:?}",
            r2.top_subtrees
        );
    }

    #[test]
    fn extract_origin_handles_http_https_and_file() {
        assert_eq!(
            extract_origin("https://github.com/dwmkerr/hacker-laws?tab=1"),
            "https://github.com"
        );
        assert_eq!(
            extract_origin("http://localhost:8080/index.html"),
            "http://localhost:8080"
        );
        assert_eq!(
            extract_origin("file:///home/user/demo.html"),
            "file://local"
        );
    }

    #[test]
    fn origin_persistent_atom_table_reuses_compiled_stylesheet_with_identical_styles() {
        use css::{InteractionState, compute_styles_compiled, compute_styles_from_css};
        use html::parse_html_with_atoms;

        let css_str = r#"
            :root { --fg: #112233; --accent: #ff5500; }
            .card { color: var(--fg); padding: 12px; }
            .badge { color: var(--accent); font-weight: bold; }
            .only-on-page2 { background-color: #224466; }
        "#
        .to_string();
        let vp = Viewport {
            width: 1280.0,
            height: 900.0,
        };

        let engine = TemplateEngine::new();
        let (sheets, _) = engine.stylesheets.parse_all(std::slice::from_ref(&css_str), vp);

        // Warm origin compiled stylesheet on page 1 (which does NOT have .only-on-page2).
        engine
            .compiled_css
            .warm_compiled("https://example.org/p1", std::slice::from_ref(&css_str), &sheets, vp);

        // Parse page 2 seeded with origin's persistent AtomTable.
        let (seed_atoms, seed_count) = engine
            .compiled_css
            .snapshot_atoms("https://example.org/p2")
            .expect("origin atoms should be warmed");
        let html2 = r#"<!doctype html><html><body>
            <div class="card"><span class="badge">Hi</span></div>
            <div class="card only-on-page2">Second</div>
        </body></html>"#;
        let parsed2 = parse_html_with_atoms(html2, Some(seed_atoms));

        let (compiled, _saved_us) = engine
            .compiled_css
            .lookup_compiled(
                "https://example.org/p2",
                std::slice::from_ref(&css_str),
                vp,
                seed_count,
            )
            .expect("compiled stylesheet must hit cache");

        let cached_styles = compute_styles_compiled(
            &parsed2.dom,
            &compiled,
            vp,
            InteractionState::default(),
        );
        let fresh_styles = compute_styles_from_css(
            &parsed2.dom,
            &[css_str.as_str()],
            vp,
            InteractionState::default(),
        );

        assert_eq!(cached_styles.len(), fresh_styles.len());
        for i in 0..parsed2.dom.len() {
            let id = NodeId(i as u32);
            assert_eq!(
                cached_styles.inherited(id),
                fresh_styles.inherited(id),
                "inherited style mismatch at node {i}"
            );
            assert_eq!(
                cached_styles.box_style(id),
                fresh_styles.box_style(id),
                "box style mismatch at node {i}"
            );
        }
    }
}
