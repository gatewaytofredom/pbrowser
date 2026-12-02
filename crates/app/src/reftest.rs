//! WPT / Ladybird / Mozilla-compatible visual reftest runner (`--reftest <dir>`).
//!
//! * **Discovery**: recursively finds `.html`/`.htm`/`.xht`/`.xhtml` files carrying
//!   `<link rel="match|mismatch" href>` (Ladybird `input/` + `expected/` layouts and nested WPT
//!   trees alike), skipping `reference/`, `support/` and `resources/` directories.
//! * **Semantics** (web-platform-tests `docs/writing-tests/reftests.md`): with several
//!   references the test passes if *any* `match` reference matches and *all* `mismatch`
//!   references mismatch; `<meta name="fuzzy" content="[ref:]maxDifference=a-b;totalPixels=c-d">`
//!   is honoured (inclusive ranges, optional per-reference prefix); `class="reftest-wait"` on the
//!   root element is waited on by pumping timers until the class is removed.
//! * **Isolation**: tests run in `--jobs` worker subprocesses (`--reftest-worker`). A test that
//!   hangs (pjs has no execution budget) is killed after `--timeout-ms` and its worker respawned;
//!   a panic only costs that test. Each worker caches rendered references, which are heavily
//!   shared across the W3C suites.
//! * **Measurement**: `--json` writes machine-readable results; `--expectations FILE` compares
//!   against recorded per-test statuses and reports regressions / progressions (non-zero exit
//!   on regressions); `--update-expectations` (re)writes that file.
//!
//! Without a fuzzy annotation a pixel counts as different only when a channel differs by more
//! than `CHANNEL_TOLERANCE`, pbrowser's long-standing allowance for anti-aliasing rounding.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use core_arena::{DomArena, NodeId, NodeKind, TagId};
use css::InteractionState;
use net::NetClient;
use paint::{Framebuffer, GlyphCache, save_png};

use crate::pipeline::{load_url, relayout_page, render_to_framebuffer};

/// Default Ladybird / WPT reftest viewport dimensions.
pub const REFTEST_DEFAULT_WIDTH: u32 = 800;
pub const REFTEST_DEFAULT_HEIGHT: u32 = 600;
/// Per-channel tolerance (`0..=255`) for subpixel AA rounding differences (non-fuzzy tests).
const CHANNEL_TOLERANCE: u8 = 2;
/// Timer-pump rounds allowed for `reftest-wait` tests before screenshotting anyway.
const REFTEST_WAIT_MAX_ROUNDS: u32 = 64;
/// Rendered references kept per worker.
const REF_CACHE_CAP: usize = 512;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum RefRelation {
    Match,
    Mismatch,
}

/// Inclusive fuzzy-matching ranges (`maxDifference`, `totalPixels`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Fuzzy {
    pub max_diff: (u32, u32),
    pub total_pixels: (u64, u64),
}

#[derive(Clone, Debug)]
pub struct ReftestCase {
    /// Path relative to the suite root (stable identifier used by expectations).
    pub name: String,
    pub category: String,
    pub input_path: PathBuf,
}

/// Outcome status of one reftest.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Status {
    Pass,
    Fail,
    Error,
    Timeout,
    Crash,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Pass => "PASS",
            Status::Fail => "FAIL",
            Status::Error => "ERROR",
            Status::Timeout => "TIMEOUT",
            Status::Crash => "CRASH",
        }
    }
    fn parse(s: &str) -> Option<Status> {
        Some(match s {
            "PASS" => Status::Pass,
            "FAIL" => Status::Fail,
            "ERROR" => Status::Error,
            "TIMEOUT" => Status::Timeout,
            "CRASH" => Status::Crash,
            _ => return None,
        })
    }
}

/// Result of one test as reported by a worker.
#[derive(Clone, Debug)]
pub struct TestResult {
    pub status: Status,
    /// Largest per-channel difference against the best-matching `match` reference.
    pub max_diff: u32,
    /// Pixels differing (beyond tolerance) against that reference.
    pub diff_pixels: u64,
    pub elapsed_ms: f64,
    pub message: String,
}

/// Options for [`run_reftest_suite`].
#[derive(Clone, Debug, Default)]
pub struct ReftestOptions {
    pub width: u32,
    pub height: u32,
    pub filter: Option<String>,
    pub save_diffs: Option<PathBuf>,
    pub json_out: Option<PathBuf>,
    pub expectations: Option<PathBuf>,
    pub update_expectations: bool,
    pub jobs: usize,
    pub timeout_ms: u64,
}

// ---------------------------------------------------------------------------------------------
// Discovery & metadata parsing
// ---------------------------------------------------------------------------------------------

fn is_test_extension(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "html" | "htm" | "xht" | "xhtml"))
}

fn is_skipped_dir(name: &str) -> bool {
    matches!(
        name,
        "reference" | "support" | "resources" | "expected" | "data" | "tools" | ".git"
    )
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if p.is_dir() {
            if !is_skipped_dir(&name) {
                walk(&p, out);
            }
        } else if is_test_extension(&p) {
            out.push(p);
        }
    }
}

/// Discovers all reftests under `root`: Ladybird-style suites scan `root/input`, otherwise the
/// tree is walked recursively. A file is a test when it links at least one existing reference.
pub fn discover_reftests(root: &Path, filter: Option<&str>) -> Result<Vec<ReftestCase>, String> {
    if !root.is_dir() {
        return Err(format!("reftest directory not found: {}", root.display()));
    }
    let scan_dir = if root.join("input").is_dir() {
        root.join("input")
    } else {
        root.to_path_buf()
    };
    let mut paths = Vec::new();
    walk(&scan_dir, &mut paths);
    paths.sort();

    let filter_low = filter.map(str::to_ascii_lowercase);
    let mut cases = Vec::new();
    for input_path in paths {
        let rel = input_path
            .strip_prefix(&scan_dir)
            .unwrap_or(&input_path)
            .to_string_lossy()
            .replace('\\', "/");
        if let Some(f) = &filter_low
            && !rel.to_ascii_lowercase().contains(f)
        {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&input_path) else {
            continue;
        };
        let refs = extract_reftest_links(&raw);
        let parent = input_path.parent().unwrap_or(root);
        if !refs.iter().any(|(_, href)| resolve_ref(parent, href).is_file()) {
            continue;
        }
        let category = match rel.split_once('/') {
            Some((dir, _)) => dir.to_string(),
            None => classify_reftest(&rel).to_string(),
        };
        cases.push(ReftestCase {
            name: rel,
            category,
            input_path,
        });
    }
    Ok(cases)
}

fn resolve_ref(parent: &Path, href: &str) -> PathBuf {
    let clean = href.split(['?', '#']).next().unwrap_or(href);
    parent.join(clean)
}

/// Iterates `<tag ...>` start tags with the given lowercase name.
fn start_tags<'a>(html: &'a str, lower: &'a str, tag: &'a str) -> impl Iterator<Item = &'a str> + 'a {
    let open = format!("<{tag}");
    let mut from = 0usize;
    std::iter::from_fn(move || {
        loop {
            let pos = lower[from..].find(&open)? + from;
            let after = lower.as_bytes().get(pos + open.len()).copied();
            let end = lower[pos..].find('>')? + pos;
            from = end + 1;
            if after.is_some_and(|c| c.is_ascii_whitespace() || c == b'/' || c == b'>') {
                return Some(&html[pos..=end]);
            }
        }
    })
}

/// Extracts every `(RefRelation, href)` from `<link rel="match|mismatch" href>` elements.
pub fn extract_reftest_links(html: &str) -> Vec<(RefRelation, String)> {
    let lower = html.to_ascii_lowercase();
    let mut out = Vec::new();
    for tag in start_tags(html, &lower, "link") {
        let Some(rel) = extract_attr_value(tag, "rel") else {
            continue;
        };
        let relation = match rel.trim().to_ascii_lowercase().as_str() {
            "match" => RefRelation::Match,
            "mismatch" => RefRelation::Mismatch,
            _ => continue,
        };
        if let Some(href) = extract_attr_value(tag, "href") {
            out.push((relation, href));
        }
    }
    out
}

/// Back-compat helper: the first reference link, if any.
pub fn extract_reftest_link(html: &str) -> Option<(RefRelation, String)> {
    extract_reftest_links(html).into_iter().next()
}

/// Extracts `<meta name="fuzzy" content>` annotations as `(optional ref href, Fuzzy)`.
pub fn extract_fuzzy(html: &str) -> Vec<(Option<String>, Fuzzy)> {
    let lower = html.to_ascii_lowercase();
    start_tags(html, &lower, "meta")
        .filter(|tag| {
            extract_attr_value(tag, "name").is_some_and(|n| n.trim().eq_ignore_ascii_case("fuzzy"))
        })
        .filter_map(|tag| extract_attr_value(tag, "content"))
        .filter_map(|c| parse_fuzzy(&c))
        .collect()
}

fn parse_range(s: &str) -> Option<(u64, u64)> {
    let s = s.trim();
    match s.split_once('-') {
        Some((a, b)) => Some((a.trim().parse().ok()?, b.trim().parse().ok()?)),
        None => {
            let v = s.parse().ok()?;
            Some((v, v))
        }
    }
}

/// Parses a WPT fuzzy value: `[ref-url:]maxDifference=a-b;totalPixels=c-d` (names optional,
/// single numbers allowed).
pub fn parse_fuzzy(content: &str) -> Option<(Option<String>, Fuzzy)> {
    let content = content.trim();
    // A reference prefix is everything before the last ':' that precedes the ranges.
    let (prefix, ranges) = match content.rfind(':') {
        Some(i) if !content[..i].contains('=') => (Some(content[..i].trim().to_string()), &content[i + 1..]),
        _ => (None, content),
    };
    let mut max_diff = None;
    let mut total = None;
    for (idx, part) in ranges.split(';').map(str::trim).filter(|p| !p.is_empty()).enumerate() {
        let (key, val) = match part.split_once('=') {
            Some((k, v)) => (k.trim().to_ascii_lowercase(), v),
            None => (if idx == 0 { "maxdifference".into() } else { "totalpixels".into() }, part),
        };
        let r = parse_range(val)?;
        match key.as_str() {
            "maxdifference" => max_diff = Some((r.0 as u32, r.1 as u32)),
            "totalpixels" => total = Some(r),
            _ => return None,
        }
    }
    Some((
        prefix,
        Fuzzy {
            max_diff: max_diff?,
            total_pixels: total?,
        },
    ))
}

fn extract_attr_value(tag: &str, attr_name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut search = 0usize;
    while let Some(rel) = lower[search..].find(attr_name) {
        let pos = search + rel;
        search = pos + attr_name.len();
        // Must be a whole attribute name: preceded by whitespace, followed by optional ws + '='.
        if pos == 0 || !bytes[pos - 1].is_ascii_whitespace() {
            continue;
        }
        let rest = lower[search..].trim_start();
        if !rest.starts_with('=') {
            continue;
        }
        let val_start = tag.len() - rest.len() + 1;
        let rest = tag[val_start..].trim_start();
        return if let Some(stripped) = rest.strip_prefix('"') {
            Some(stripped[..stripped.find('"')?].to_string())
        } else if let Some(stripped) = rest.strip_prefix('\'') {
            Some(stripped[..stripped.find('\'')?].to_string())
        } else {
            let end = rest
                .find(|c: char| c.is_ascii_whitespace() || c == '>')
                .unwrap_or(rest.len());
            Some(rest[..end].trim_end_matches('/').to_string())
        };
    }
    None
}

/// Classifies a flat reftest filename into an engine subsystem bucket for the scorecard.
pub fn classify_reftest(name: &str) -> &'static str {
    let low = name.to_ascii_lowercase();
    if low.contains("grid") {
        "grid"
    } else if low.contains("flex") {
        "flex"
    } else if low.contains("float") || low.contains("clear") {
        "float"
    } else if low.contains("table") && !low.contains("paintable") {
        "table"
    } else if low.contains("svg") {
        "svg"
    } else if low.contains("border") {
        "border"
    } else if low.contains("transform") || low.contains("translate") {
        "transform"
    } else if low.contains("calc")
        || low.contains("var")
        || low.contains("custom-prop")
        || low.contains("hsl")
        || low.contains("color")
    {
        "calc_var_color"
    } else if low.contains("abspos")
        || low.contains("position")
        || low.contains("margin")
        || low.contains("padding")
        || low.contains("overflow")
        || low.contains("z-index")
        || low.contains("box-sizing")
    {
        "box_pos"
    } else {
        "other"
    }
}

// ---------------------------------------------------------------------------------------------
// Image comparison
// ---------------------------------------------------------------------------------------------

/// Pixel comparison summary between two framebuffers.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct Comparison {
    /// Largest per-channel absolute difference over all pixels.
    pub max_diff: u32,
    /// Pixels with any channel difference (WPT fuzzy `totalPixels` semantics).
    pub diff_any: u64,
    /// Pixels with a channel difference above `CHANNEL_TOLERANCE`.
    pub diff_tol: u64,
    pub mae: f64,
}

fn channel_diffs(pa: u32, pb: u32) -> (u32, u32, u32) {
    let dr = (((pa >> 16) & 0xFF) as i32 - ((pb >> 16) & 0xFF) as i32).unsigned_abs();
    let dg = (((pa >> 8) & 0xFF) as i32 - ((pb >> 8) & 0xFF) as i32).unsigned_abs();
    let db = ((pa & 0xFF) as i32 - (pb & 0xFF) as i32).unsigned_abs();
    (dr, dg, db)
}

/// Compares two framebuffers (sizes are equal in practice; extra pixels are ignored).
pub fn compare(a: &Framebuffer, b: &Framebuffer) -> Comparison {
    let n = a.pixels.len().min(b.pixels.len());
    let mut c = Comparison::default();
    let mut abs_sum = 0u64;
    for i in 0..n {
        let (pa, pb) = (a.pixels[i], b.pixels[i]);
        if pa == pb {
            continue;
        }
        let (dr, dg, db) = channel_diffs(pa, pb);
        let m = dr.max(dg).max(db);
        if m == 0 {
            continue;
        }
        abs_sum += u64::from(dr + dg + db);
        c.max_diff = c.max_diff.max(m);
        c.diff_any += 1;
        if m > u32::from(CHANNEL_TOLERANCE) {
            c.diff_tol += 1;
        }
    }
    if n > 0 {
        c.mae = abs_sum as f64 / (n as f64 * 3.0);
    }
    c
}

/// Back-compat: `(pixels differing beyond tolerance, mean absolute error)`.
pub fn compare_framebuffers(a: &Framebuffer, b: &Framebuffer) -> (usize, f64) {
    let c = compare(a, b);
    (c.diff_tol as usize, c.mae)
}

fn is_match(c: &Comparison, fuzzy: Option<&Fuzzy>) -> bool {
    match fuzzy {
        Some(f) => {
            (f.max_diff.0..=f.max_diff.1).contains(&c.max_diff)
                && (f.total_pixels.0..=f.total_pixels.1).contains(&c.diff_any)
        }
        None => c.diff_tol == 0,
    }
}

fn fuzzy_for<'a>(fuzzy: &'a [(Option<String>, Fuzzy)], href: &str) -> Option<&'a Fuzzy> {
    let file = |s: &str| s.rsplit('/').next().unwrap_or(s).to_string();
    fuzzy
        .iter()
        .find(|(p, _)| p.as_deref().is_some_and(|p| p == href || file(p) == file(href)))
        .or_else(|| fuzzy.iter().find(|(p, _)| p.is_none()))
        .map(|(_, f)| f)
}

// ---------------------------------------------------------------------------------------------
// Worker: render + judge one test
// ---------------------------------------------------------------------------------------------

fn root_has_reftest_wait(dom: &DomArena) -> bool {
    dom.children(NodeId::ROOT)
        .find(|&n| dom.kind(n) == NodeKind::Element && dom.tag(n) == TagId::Html)
        .and_then(|html| dom.attr(html, "class"))
        .is_some_and(|c| c.split_ascii_whitespace().any(|t| t == "reftest-wait"))
}

fn path_to_file_url(path: &Path) -> String {
    let abs = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    format!("file://{}", abs.display())
}

struct Renderer {
    client: NetClient,
    glyphs: GlyphCache,
    width: u32,
    height: u32,
    ref_cache: HashMap<PathBuf, Arc<Framebuffer>>,
}

impl Renderer {
    fn new(width: u32, height: u32) -> Self {
        Self {
            client: NetClient::new(),
            glyphs: GlyphCache::new(),
            width,
            height,
            ref_cache: HashMap::new(),
        }
    }

    fn render(&mut self, path: &Path) -> Result<Framebuffer, String> {
        let url = path_to_file_url(path);
        let mut page = load_url(&self.client, &url, self.width, self.height)?;
        if root_has_reftest_wait(&page.resources.parsed.dom) {
            // Firefox dynamic reftests listen for `MozReftestInvalidate` on document / documentElement
            // after initial layout to apply DOM mutations and clear `reftest-wait`.
            let _ = page.js.exec_script(
                &mut page.resources.parsed.dom,
                "(function(){try{var e=new Event('MozReftestInvalidate',{bubbles:true});(document.documentElement||document).dispatchEvent(e);}catch(_){}})();",
            );
            if page.js.take_dom_dirty() {
                relayout_page(&mut page, self.width, self.height, InteractionState::default(), true);
            }
            for _ in 0..REFTEST_WAIT_MAX_ROUNDS {
                if !root_has_reftest_wait(&page.resources.parsed.dom) {
                    break;
                }
                if !page.js.has_pending_timers() {
                    break;
                }
                if page.js.tick_timers(&mut page.resources.parsed.dom) {
                    relayout_page(&mut page, self.width, self.height, InteractionState::default(), true);
                }
                if !root_has_reftest_wait(&page.resources.parsed.dom) {
                    break;
                }
            }
        }
        Ok(render_to_framebuffer(&page, self.width, self.height, false, &mut self.glyphs).0)
    }

    fn render_ref(&mut self, path: &Path) -> Result<Arc<Framebuffer>, String> {
        let key = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if let Some(fb) = self.ref_cache.get(&key) {
            return Ok(Arc::clone(fb));
        }
        let fb = Arc::new(self.render(&key)?);
        if self.ref_cache.len() >= REF_CACHE_CAP {
            self.ref_cache.clear();
        }
        self.ref_cache.insert(key, Arc::clone(&fb));
        Ok(fb)
    }

    fn run_test(&mut self, input: &Path, save_diffs: Option<&Path>) -> TestResult {
        let t0 = Instant::now();
        let result = (|| -> Result<(Status, Comparison, Option<(Framebuffer, Arc<Framebuffer>)>), String> {
            let raw = std::fs::read_to_string(input).map_err(|e| e.to_string())?;
            let links = extract_reftest_links(&raw);
            let fuzzy = extract_fuzzy(&raw);
            let parent = input.parent().unwrap_or(Path::new("."));
            let test_fb = self.render(input)?;

            let mut any_match_ref = false;
            let mut matched = false;
            let mut mismatch_ok = true;
            let mut best: Option<(Comparison, Arc<Framebuffer>)> = None;
            for (relation, href) in &links {
                let ref_path = resolve_ref(parent, href);
                if !ref_path.is_file() {
                    continue;
                }
                let ref_fb = self.render_ref(&ref_path)?;
                let cmp = compare(&test_fb, &ref_fb);
                let ok = is_match(&cmp, fuzzy_for(&fuzzy, href));
                match relation {
                    RefRelation::Match => {
                        any_match_ref = true;
                        matched |= ok;
                        if best.as_ref().is_none_or(|(b, _)| cmp.diff_tol < b.diff_tol) {
                            best = Some((cmp, ref_fb));
                        }
                    }
                    RefRelation::Mismatch => {
                        mismatch_ok &= !ok;
                        if best.is_none() {
                            best = Some((cmp, ref_fb));
                        }
                    }
                }
            }
            let pass = (!any_match_ref || matched) && mismatch_ok;
            let status = if pass { Status::Pass } else { Status::Fail };
            let (cmp, ref_fb) = best.ok_or("no reference found")?;
            Ok((status, cmp, Some((test_fb, ref_fb))))
        })();
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        match result {
            Ok((status, cmp, fbs)) => {
                if status != Status::Pass
                    && let (Some(dir), Some((t, r))) = (save_diffs, fbs)
                {
                    let stem = input.file_stem().and_then(|s| s.to_str()).unwrap_or("test");
                    let _ = save_png(&build_side_by_side_diff(&t, &r), dir.join(format!("{stem}_diff.png")));
                }
                TestResult {
                    status,
                    max_diff: cmp.max_diff,
                    diff_pixels: cmp.diff_tol,
                    elapsed_ms,
                    message: String::new(),
                }
            }
            Err(e) => TestResult {
                status: Status::Error,
                max_diff: 255,
                diff_pixels: 0,
                elapsed_ms,
                message: e,
            },
        }
    }
}

fn encode_result(r: &TestResult) -> String {
    let msg = r.message.replace(['\t', '\n', '\r'], " ");
    format!(
        "{}\t{}\t{}\t{:.3}\t{}",
        r.status.as_str(),
        r.max_diff,
        r.diff_pixels,
        r.elapsed_ms,
        msg
    )
}

fn decode_result(line: &str) -> Option<TestResult> {
    let mut it = line.trim_end_matches(['\n', '\r']).splitn(5, '\t');
    Some(TestResult {
        status: Status::parse(it.next()?)?,
        max_diff: it.next()?.parse().ok()?,
        diff_pixels: it.next()?.parse().ok()?,
        elapsed_ms: it.next()?.parse().ok()?,
        message: it.next().unwrap_or("").to_string(),
    })
}

/// `--reftest-worker` entry point: reads one test path per stdin line and answers one
/// tab-separated result line on stdout, until stdin closes.
pub fn run_reftest_worker(width: u32, height: u32, save_diffs: Option<&Path>) -> Result<(), String> {
    let mut renderer = Renderer::new(width, height);
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line.map_err(|e| e.to_string())?;
        let path = line.trim();
        if path.is_empty() {
            continue;
        }
        let r = renderer.run_test(Path::new(path), save_diffs);
        writeln!(stdout, "{}", encode_result(&r)).map_err(|e| e.to_string())?;
        stdout.flush().map_err(|e| e.to_string())?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Parent: worker pool, scorecard, expectations, JSON
// ---------------------------------------------------------------------------------------------

struct Worker {
    child: Child,
    stdin: ChildStdin,
    rx: Receiver<String>,
}

fn spawn_worker(opts: &ReftestOptions) -> Result<Worker, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = Command::new(exe);
    cmd.arg("--reftest-worker")
        .arg("--width")
        .arg(opts.width.to_string())
        .arg("--height")
        .arg(opts.height.to_string());
    if let Some(d) = &opts.save_diffs {
        cmd.arg("--out").arg(d);
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to spawn reftest worker: {e}"))?;
    let stdin = child.stdin.take().ok_or("worker stdin")?;
    let stdout = child.stdout.take().ok_or("worker stdout")?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            match line {
                Ok(l) => {
                    if tx.send(l).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    Ok(Worker { child, stdin, rx })
}

fn load_expectations(path: &Path) -> Result<BTreeMap<String, Status>, String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Ok(BTreeMap::new());
    };
    let mut map = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (status, name) = line
            .split_once(' ')
            .ok_or_else(|| format!("bad expectations line: {line}"))?;
        let status = Status::parse(status).ok_or_else(|| format!("bad status in: {line}"))?;
        map.insert(name.trim().to_string(), status);
    }
    Ok(map)
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Runs all discovered reftests under `root` and prints a scorecard; see module docs.
pub fn run_reftest_suite(root: &Path, opts: &ReftestOptions) -> Result<(), String> {
    let cases = discover_reftests(root, opts.filter.as_deref())?;
    if cases.is_empty() {
        return Err(format!("no reftests found in {}", root.display()));
    }
    if let Some(dir) = &opts.save_diffs {
        std::fs::create_dir_all(dir).map_err(|e| format!("failed to create diff dir {}: {e}", dir.display()))?;
    }
    let jobs = if opts.jobs == 0 {
        std::thread::available_parallelism().map_or(4, |n| n.get())
    } else {
        opts.jobs
    }
    .min(cases.len())
    .max(1);
    let timeout = Duration::from_millis(if opts.timeout_ms == 0 { 10_000 } else { opts.timeout_ms });

    let suite_start = Instant::now();
    let next = Arc::new(Mutex::new(0usize));
    let cases = Arc::new(cases);
    let results: Arc<Mutex<Vec<Option<TestResult>>>> = Arc::new(Mutex::new(vec![None; cases.len()]));
    let print_lock = Arc::new(Mutex::new(()));

    std::thread::scope(|s| -> Result<(), String> {
        let mut handles = Vec::new();
        for _ in 0..jobs {
            let (next, cases, results, print_lock) =
                (Arc::clone(&next), Arc::clone(&cases), Arc::clone(&results), Arc::clone(&print_lock));
            handles.push(s.spawn(move || -> Result<(), String> {
                let mut worker = spawn_worker(opts)?;
                loop {
                    let idx = {
                        let mut g = next.lock().unwrap();
                        if *g >= cases.len() {
                            break;
                        }
                        *g += 1;
                        *g - 1
                    };
                    let case = &cases[idx];
                    let abs = case.input_path.canonicalize().unwrap_or_else(|_| case.input_path.clone());
                    let sent = writeln!(worker.stdin, "{}", abs.display()).and_then(|_| worker.stdin.flush());
                    let res = match sent.map_err(|e| e.to_string()).and_then(|_| {
                        worker.rx.recv_timeout(timeout).map_err(|e| match e {
                            RecvTimeoutError::Timeout => "timeout".to_string(),
                            RecvTimeoutError::Disconnected => "crash".to_string(),
                        })
                    }) {
                        Ok(line) => decode_result(&line).unwrap_or(TestResult {
                            status: Status::Crash,
                            max_diff: 255,
                            diff_pixels: 0,
                            elapsed_ms: 0.0,
                            message: format!("unparseable worker output: {line}"),
                        }),
                        Err(kind) => {
                            let _ = worker.child.kill();
                            let _ = worker.child.wait();
                            worker = spawn_worker(opts)?;
                            TestResult {
                                status: if kind == "timeout" { Status::Timeout } else { Status::Crash },
                                max_diff: 255,
                                diff_pixels: 0,
                                elapsed_ms: if kind == "timeout" { timeout.as_secs_f64() * 1000.0 } else { 0.0 },
                                message: kind,
                            }
                        }
                    };
                    {
                        let _g = print_lock.lock().unwrap();
                        println!(
                            "[{:<7}] {:<70} maxdiff={:3} px={:<7} {:7.1}ms {}",
                            res.status.as_str(),
                            case.name,
                            res.max_diff,
                            res.diff_pixels,
                            res.elapsed_ms,
                            res.message
                        );
                    }
                    results.lock().unwrap()[idx] = Some(res);
                }
                drop(worker.stdin);
                let _ = worker.child.wait();
                Ok(())
            }));
        }
        for h in handles {
            h.join().map_err(|_| "reftest worker thread panicked".to_string())??;
        }
        Ok(())
    })?;

    let suite_ms = suite_start.elapsed().as_secs_f64() * 1000.0;
    let results: Vec<TestResult> = Arc::try_unwrap(results)
        .map_err(|_| "results still shared")?
        .into_inner()
        .unwrap()
        .into_iter()
        .map(|r| r.expect("every test produces a result"))
        .collect();

    // Scorecard.
    let total = results.len();
    let passed = results.iter().filter(|r| r.status == Status::Pass).count();
    let mut by_status: BTreeMap<Status, usize> = BTreeMap::new();
    let mut by_cat: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for (case, r) in cases.iter().zip(&results) {
        *by_status.entry(r.status).or_default() += 1;
        let e = by_cat.entry(case.category.as_str()).or_default();
        e.0 += usize::from(r.status == Status::Pass);
        e.1 += 1;
    }
    println!(
        "\n=== Reftest Scorecard ({passed}/{total} passed, {:.1}%, {:.1} s wall, {jobs} jobs) ===",
        100.0 * passed as f64 / total.max(1) as f64,
        suite_ms / 1000.0
    );
    println!(
        "  {}",
        by_status
            .iter()
            .map(|(s, n)| format!("{}={n}", s.as_str()))
            .collect::<Vec<_>>()
            .join("  ")
    );
    let mut rows: Vec<(&str, usize, usize)> = by_cat.into_iter().map(|(c, (p, t))| (c, p, t)).collect();
    rows.sort_by(|a, b| {
        (a.1 as f64 / a.2.max(1) as f64)
            .partial_cmp(&(b.1 as f64 / b.2.max(1) as f64))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(b.2.cmp(&a.2))
    });
    for (cat, p, t) in rows {
        println!("  {:<24} {:>5}/{:<5} ({:5.1}%)", cat, p, t, 100.0 * p as f64 / t.max(1) as f64);
    }

    // JSON results.
    if let Some(path) = &opts.json_out {
        let mut j = String::new();
        j.push_str(&format!(
            "{{\"suite\":\"{}\",\"viewport\":[{},{}],\"total\":{total},\"passed\":{passed},\"results\":[\n",
            json_escape(&root.display().to_string()),
            opts.width,
            opts.height
        ));
        for (i, (case, r)) in cases.iter().zip(&results).enumerate() {
            j.push_str(&format!(
                "{{\"test\":\"{}\",\"category\":\"{}\",\"status\":\"{}\",\"max_diff\":{},\"diff_pixels\":{},\"ms\":{:.2},\"message\":\"{}\"}}{}\n",
                json_escape(&case.name),
                json_escape(&case.category),
                r.status.as_str(),
                r.max_diff,
                r.diff_pixels,
                r.elapsed_ms,
                json_escape(&r.message),
                if i + 1 < total { "," } else { "" }
            ));
        }
        j.push_str("]}\n");
        std::fs::write(path, j).map_err(|e| format!("failed to write {}: {e}", path.display()))?;
    }

    // Expectations: regressions / progressions.
    let mut regressions = 0usize;
    if let Some(path) = &opts.expectations {
        let expected = load_expectations(path)?;
        let mut regressed = Vec::new();
        let mut progressed = Vec::new();
        let mut new_tests = 0usize;
        for (case, r) in cases.iter().zip(&results) {
            match expected.get(&case.name) {
                None => new_tests += 1,
                Some(&Status::Pass) if r.status != Status::Pass => regressed.push((&case.name, r.status)),
                Some(&e) if e != Status::Pass && r.status == Status::Pass => progressed.push(&case.name),
                _ => {}
            }
        }
        regressions = regressed.len();
        println!(
            "\n=== Expectations ({}): {} regressions, {} progressions, {} new ===",
            path.display(),
            regressed.len(),
            progressed.len(),
            new_tests
        );
        for (name, st) in &regressed {
            println!("  REGRESSION  {name}  (expected PASS, got {})", st.as_str());
        }
        for name in &progressed {
            println!("  PROGRESSION {name}");
        }
        if opts.update_expectations {
            // Merge: tests outside this (possibly filtered) run keep their recorded status.
            let mut merged = expected;
            for (case, r) in cases.iter().zip(&results) {
                merged.insert(case.name.clone(), r.status);
            }
            let mut out = String::from(
                "# pbrowser reftest expectations: `<STATUS> <test path relative to the suite root>`.\n\
                 # Regenerate with `pbrowser --reftest <dir> --expectations <this file> --update-expectations`.\n",
            );
            for (name, st) in &merged {
                out.push_str(&format!("{} {name}\n", st.as_str()));
            }
            std::fs::write(path, out).map_err(|e| format!("failed to write {}: {e}", path.display()))?;
            println!("  updated {} ({} entries)", path.display(), merged.len());
            regressions = 0;
        }
    }
    if regressions > 0 {
        return Err(format!("{regressions} reftest regression(s)"));
    }
    Ok(())
}

fn build_side_by_side_diff(a: &Framebuffer, b: &Framebuffer) -> Framebuffer {
    let w = a.width.min(b.width);
    let h = a.height.min(b.height);
    let out_w = w * 3 + 4;
    let mut out = Framebuffer::new(out_w, h, [40, 42, 48, 255]);
    for y in 0..h {
        let row_a = (y * a.width) as usize;
        let row_b = (y * b.width) as usize;
        let row_out = (y * out_w) as usize;
        for x in 0..w {
            let pa = a.pixels[row_a + x as usize];
            let pb = b.pixels[row_b + x as usize];
            out.pixels[row_out + x as usize] = pa;
            out.pixels[row_out + (w + 2 + x) as usize] = pb;
            let (dr, dg, db) = channel_diffs(pa, pb);
            let differs = dr.max(dg).max(db) > u32::from(CHANNEL_TOLERANCE);
            out.pixels[row_out + (w * 2 + 4 + x) as usize] = if differs { 0xFFFF_2050 } else { 0xFF18_1A20 };
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_match_and_mismatch_reftest_links() {
        let html = r#"<!doctype html><link rel="match" href="../expected/foo-ref.html"><div></div>"#;
        assert_eq!(
            extract_reftest_link(html),
            Some((RefRelation::Match, "../expected/foo-ref.html".to_string()))
        );
        let html2 = r#"<link href='../expected/bar-ref.html' rel='mismatch'>"#;
        assert_eq!(
            extract_reftest_link(html2),
            Some((RefRelation::Mismatch, "../expected/bar-ref.html".to_string()))
        );
        // Multiple references, XHTML self-closing syntax, unrelated rel values ignored.
        let html3 = r#"<link rel="author" href="x"/><link rel="help" href="h"/>
            <link rel="match" href="a-ref.xht"/><link rel="match" href="b-ref.xht"/>
            <link rel="mismatch" href="c-notref.xht" />"#;
        assert_eq!(
            extract_reftest_links(html3),
            vec![
                (RefRelation::Match, "a-ref.xht".to_string()),
                (RefRelation::Match, "b-ref.xht".to_string()),
                (RefRelation::Mismatch, "c-notref.xht".to_string()),
            ]
        );
    }

    #[test]
    fn parses_wpt_fuzzy_annotations() {
        let f = |c: &str| parse_fuzzy(c).unwrap();
        assert_eq!(
            f("maxDifference=10-15;totalPixels=200-300"),
            (None, Fuzzy { max_diff: (10, 15), total_pixels: (200, 300) })
        );
        assert_eq!(f("10-15;200-300").1, Fuzzy { max_diff: (10, 15), total_pixels: (200, 300) });
        assert_eq!(f("maxDifference=15;totalPixels=300").1, Fuzzy { max_diff: (15, 15), total_pixels: (300, 300) });
        assert_eq!(
            f("option1-ref.html:10-15;200-300"),
            (Some("option1-ref.html".to_string()), Fuzzy { max_diff: (10, 15), total_pixels: (200, 300) })
        );
        assert!(parse_fuzzy("maxDifference=3").is_none(), "both parameters are required");
        let html = r#"<meta name="fuzzy" content="maxDifference=0-2;totalPixels=0-12000">
                      <meta content="b-ref.html:0-80;0-6400" name=fuzzy>"#;
        let all = extract_fuzzy(html);
        assert_eq!(all.len(), 2);
        assert_eq!(fuzzy_for(&all, "../b-ref.html").unwrap().max_diff, (0, 80));
        assert_eq!(fuzzy_for(&all, "a-ref.html").unwrap().max_diff, (0, 2));
    }

    #[test]
    fn comparison_and_fuzzy_judgement() {
        let mut a = Framebuffer::new(10, 10, [255, 255, 255, 255]);
        let b = Framebuffer::new(10, 10, [255, 255, 255, 255]);
        assert_eq!(compare(&a, &b), Comparison::default());
        a.pixels[0] = 0xFF00_0000; // black vs white: max diff 255
        a.pixels[1] = 0xFFFF_FFFE; // 1-unit AA rounding: within tolerance
        let c = compare(&a, &b);
        assert_eq!((c.max_diff, c.diff_any, c.diff_tol), (255, 2, 1));
        assert!(!is_match(&c, None));
        assert!(is_match(&c, Some(&Fuzzy { max_diff: (0, 255), total_pixels: (0, 2) })));
        assert!(!is_match(&c, Some(&Fuzzy { max_diff: (0, 254), total_pixels: (0, 2) })));
        assert_eq!(compare_framebuffers(&a, &b).0, 1);
    }

    #[test]
    fn worker_protocol_roundtrips() {
        let r = TestResult {
            status: Status::Fail,
            max_diff: 37,
            diff_pixels: 1200,
            elapsed_ms: 12.5,
            message: "a\tb".into(),
        };
        let d = decode_result(&encode_result(&r)).unwrap();
        assert_eq!((d.status, d.max_diff, d.diff_pixels, d.message.as_str()), (Status::Fail, 37, 1200, "a b"));
    }
}
