//! Ladybird & WPT-compatible visual Reftest runner (`--reftest <dir>`).
//!
//! Discovers `input/*.html` tests paired via `<link rel="match" href="...">` (or `rel="mismatch"`),
//! renders both test and reference offline at `800x600` (Ladybird's standard reftest viewport),
//! compares the two framebuffers pixel-by-pixel, and prints a category-grouped pass/fail scorecard.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use net::NetClient;
use paint::{Framebuffer, GlyphCache, save_png};

use crate::pipeline::{load_url, render_to_framebuffer};

/// Default Ladybird / WPT reftest viewport dimensions.
pub const REFTEST_DEFAULT_WIDTH: u32 = 800;
pub const REFTEST_DEFAULT_HEIGHT: u32 = 600;
/// Per-channel tolerance (`0..=255`) for subpixel AA rounding differences.
const CHANNEL_TOLERANCE: i32 = 2;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum RefRelation {
    Match,
    Mismatch,
}

#[derive(Clone, Debug)]
pub struct ReftestCase {
    pub name: String,
    pub category: &'static str,
    pub input_path: PathBuf,
    pub ref_path: PathBuf,
    pub relation: RefRelation,
}

#[derive(Clone, Debug)]
pub struct ReftestOutcome {
    pub case: ReftestCase,
    pub passed: bool,
    pub mismatched_pixels: usize,
    pub total_pixels: usize,
    pub mae: f64,
    pub elapsed_us: u64,
    pub error: Option<String>,
}

/// Discovers all reftests under `root` (supporting Ladybird's `input/` + `expected/` layout
/// as well as flat directories containing `<link rel="match">` HTML files).
pub fn discover_reftests(root: &Path, filter: Option<&str>) -> Result<Vec<ReftestCase>, String> {
    let scan_dir = if root.join("input").is_dir() {
        root.join("input")
    } else {
        root.to_path_buf()
    };

    let entries = std::fs::read_dir(&scan_dir)
        .map_err(|e| format!("failed to read reftest directory {}: {e}", scan_dir.display()))?;

    let mut html_paths: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_file()
            && let Some(ext) = p.extension().and_then(|e| e.to_str())
            && (ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm"))
        {
            html_paths.push(p);
        }
    }
    html_paths.sort();

    let mut cases = Vec::new();
    for input_path in html_paths {
        let name = input_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown")
            .to_string();
        if let Some(f) = filter
            && !name.to_ascii_lowercase().contains(&f.to_ascii_lowercase())
        {
            continue;
        }
        let Ok(raw_html) = std::fs::read_to_string(&input_path) else {
            continue;
        };
        let Some((relation, href)) = extract_reftest_link(&raw_html) else {
            continue;
        };
        let ref_path = input_path
            .parent()
            .unwrap_or(root)
            .join(&href);
        if !ref_path.is_file() {
            continue;
        }
        let category = classify_reftest(&name);
        cases.push(ReftestCase {
            name,
            category,
            input_path,
            ref_path,
            relation,
        });
    }

    Ok(cases)
}

/// Extracts `(RefRelation, href)` from `<link rel="match" href="...">` or `rel="mismatch"`.
pub fn extract_reftest_link(html: &str) -> Option<(RefRelation, String)> {
    let lower = html.to_ascii_lowercase();
    let mut search_from = 0;
    while let Some(pos) = lower[search_from..].find("<link") {
        let abs = search_from + pos;
        let end = lower[abs..].find('>')? + abs;
        let tag = &html[abs..=end];
        let tag_low = &lower[abs..=end];
        search_from = end + 1;

        let rel = if tag_low.contains("rel=\"match\"")
            || tag_low.contains("rel='match'")
            || tag_low.contains("rel=match")
        {
            Some(RefRelation::Match)
        } else if tag_low.contains("rel=\"mismatch\"")
            || tag_low.contains("rel='mismatch'")
            || tag_low.contains("rel=mismatch")
        {
            Some(RefRelation::Mismatch)
        } else {
            None
        };

        if let Some(relation) = rel
            && let Some(href) = extract_attr_value(tag, "href")
        {
            return Some((relation, href));
        }
    }
    None
}

fn extract_attr_value(tag: &str, attr_name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let needle = format!("{attr_name}=");
    let pos = lower.find(&needle)?;
    let rest = tag[pos + needle.len()..].trim_start();
    if let Some(stripped) = rest.strip_prefix('"') {
        let end = stripped.find('"')?;
        Some(stripped[..end].to_string())
    } else if let Some(stripped) = rest.strip_prefix('\'') {
        let end = stripped.find('\'')?;
        Some(stripped[..end].to_string())
    } else {
        let end = rest
            .find(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
            .unwrap_or(rest.len());
        Some(rest[..end].to_string())
    }
}

/// Classifies a reftest filename into an engine subsystem bucket for the scorecard.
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

/// Compares two equal-sized `Framebuffer`s, returning `(mismatched_pixels, mae)`.
pub fn compare_framebuffers(a: &Framebuffer, b: &Framebuffer) -> (usize, f64) {
    let n = a.pixels.len().min(b.pixels.len());
    if n == 0 {
        return (0, 0.0);
    }
    let mut mismatched = 0usize;
    let mut abs_sum = 0u64;

    for i in 0..n {
        let pa = a.pixels[i];
        let pb = b.pixels[i];
        if pa == pb {
            continue;
        }
        let dr = (((pa >> 16) & 0xFF) as i32 - ((pb >> 16) & 0xFF) as i32).abs();
        let dg = (((pa >> 8) & 0xFF) as i32 - ((pb >> 8) & 0xFF) as i32).abs();
        let db = ((pa & 0xFF) as i32 - (pb & 0xFF) as i32).abs();
        abs_sum += (dr + dg + db) as u64;
        if dr > CHANNEL_TOLERANCE || dg > CHANNEL_TOLERANCE || db > CHANNEL_TOLERANCE {
            mismatched += 1;
        }
    }

    let mae = abs_sum as f64 / (n as f64 * 3.0);
    (mismatched, mae)
}

/// Runs all discovered reftests under `root` and prints a detailed pass/fail scorecard.
pub fn run_reftest_suite(
    root: &Path,
    width: u32,
    height: u32,
    filter: Option<&str>,
    save_diffs_dir: Option<&Path>,
) -> Result<(), String> {
    let cases = discover_reftests(root, filter)?;
    if cases.is_empty() {
        return Err(format!("no reftests found in {}", root.display()));
    }

    if let Some(dir) = save_diffs_dir {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("failed to create diff dir {}: {e}", dir.display()))?;
    }

    let client = NetClient::new();
    let mut glyph_cache = GlyphCache::new();
    let mut outcomes: Vec<ReftestOutcome> = Vec::with_capacity(cases.len());
    let suite_start = Instant::now();

    for case in cases {
        let t0 = Instant::now();
        let in_url = path_to_file_url(&case.input_path);
        let ref_url = path_to_file_url(&case.ref_path);

        let res = (|| -> Result<(Framebuffer, Framebuffer), String> {
            let page_in = load_url(&client, &in_url, width, height)?;
            let page_ref = load_url(&client, &ref_url, width, height)?;
            let (fb_in, _) = render_to_framebuffer(&page_in, width, height, false, &mut glyph_cache);
            let (fb_ref, _) =
                render_to_framebuffer(&page_ref, width, height, false, &mut glyph_cache);
            Ok((fb_in, fb_ref))
        })();

        let elapsed_us = t0.elapsed().as_micros() as u64;
        match res {
            Ok((fb_in, fb_ref)) => {
                let total_pixels = fb_in.pixels.len();
                let (mismatched_pixels, mae) = compare_framebuffers(&fb_in, &fb_ref);
                let passed = match case.relation {
                    RefRelation::Match => mismatched_pixels == 0,
                    RefRelation::Mismatch => mismatched_pixels > 0,
                };
                if !passed && let Some(dir) = save_diffs_dir {
                    let diff_fb = build_side_by_side_diff(&fb_in, &fb_ref);
                    let stem = case
                        .input_path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("test");
                    let _ = save_png(&diff_fb, dir.join(format!("{stem}_diff.png")));
                }
                let match_pct = if total_pixels > 0 {
                    100.0 * (total_pixels - mismatched_pixels) as f64 / total_pixels as f64
                } else {
                    100.0
                };
                let status = if passed { "PASS" } else { "FAIL" };
                println!(
                    "[{status}] [{:<14}] {:<54} match={:6.2}% mae={:5.2} ({}us)",
                    case.category, case.name, match_pct, mae, elapsed_us
                );
                outcomes.push(ReftestOutcome {
                    case,
                    passed,
                    mismatched_pixels,
                    total_pixels,
                    mae,
                    elapsed_us,
                    error: None,
                });
            }
            Err(err) => {
                println!(
                    "[ERR ] [{:<14}] {:<54} {}",
                    case.category, case.name, err
                );
                outcomes.push(ReftestOutcome {
                    case,
                    passed: false,
                    mismatched_pixels: (width * height) as usize,
                    total_pixels: (width * height) as usize,
                    mae: 255.0,
                    elapsed_us,
                    error: Some(err),
                });
            }
        }
    }

    let total = outcomes.len();
    let passed = outcomes.iter().filter(|o| o.passed).count();
    let suite_ms = suite_start.elapsed().as_secs_f64() * 1000.0;

    let mut by_cat: BTreeMap<&'static str, (usize, usize)> = BTreeMap::new();
    for o in &outcomes {
        let e = by_cat.entry(o.case.category).or_insert((0, 0));
        if o.passed {
            e.0 += 1;
        }
        e.1 += 1;
    }

    println!("\n=== Reftest Scorecard ({passed}/{total} passed, {:.1}%, {suite_ms:.1} ms total) ===",
        if total > 0 { 100.0 * passed as f64 / total as f64 } else { 0.0 }
    );
    let mut rows: Vec<(&'static str, usize, usize)> =
        by_cat.into_iter().map(|(c, (p, t))| (c, p, t)).collect();
    rows.sort_by(|a, b| {
        let ra = a.1 as f64 / a.2.max(1) as f64;
        let rb = b.1 as f64 / b.2.max(1) as f64;
        ra.partial_cmp(&rb).unwrap_or(std::cmp::Ordering::Equal)
    });
    for (cat, p, t) in rows {
        println!(
            "  {:<16} {:>3}/{:<3} ({:5.1}%)",
            cat,
            p,
            t,
            100.0 * p as f64 / t.max(1) as f64
        );
    }

    Ok(())
}

fn path_to_file_url(path: &Path) -> String {
    let abs = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    format!("file://{}", abs.display())
}

fn build_side_by_side_diff(a: &Framebuffer, b: &Framebuffer) -> Framebuffer {
    let w = a.width;
    let h = a.height;
    let out_w = w * 3 + 4;
    let mut out = Framebuffer::new(out_w, h, [40, 42, 48, 255]);
    for y in 0..h {
        let row_a = (y * w) as usize;
        let row_out = (y * out_w) as usize;
        for x in 0..w {
            let pa = a.pixels[row_a + x as usize];
            let pb = b.pixels[row_a + x as usize];
            out.pixels[row_out + x as usize] = pa;
            out.pixels[row_out + (w + 2 + x) as usize] = pb;
            let dr = (((pa >> 16) & 0xFF) as i32 - ((pb >> 16) & 0xFF) as i32).abs();
            let dg = (((pa >> 8) & 0xFF) as i32 - ((pb >> 8) & 0xFF) as i32).abs();
            let db = ((pa & 0xFF) as i32 - (pb & 0xFF) as i32).abs();
            let diff_px = if dr > CHANNEL_TOLERANCE || dg > CHANNEL_TOLERANCE || db > CHANNEL_TOLERANCE
            {
                0xFFFF_2050
            } else {
                0xFF18_1A20
            };
            out.pixels[row_out + (w * 2 + 4 + x) as usize] = diff_px;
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
    }

    #[test]
    fn compare_framebuffers_detects_exact_match_and_mismatch() {
        let mut a = Framebuffer::new(10, 10, [255, 255, 255, 255]);
        let b = Framebuffer::new(10, 10, [255, 255, 255, 255]);
        assert_eq!(compare_framebuffers(&a, &b).0, 0);

        a.pixels[0] = 0xFF00_0000;
        let (mismatched, mae) = compare_framebuffers(&a, &b);
        assert_eq!(mismatched, 1);
        assert!(mae > 0.0);
    }
}
