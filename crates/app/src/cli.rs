//! CLI argument parsing and headless modes (`--screenshot`, `--bench`, `--audit`, `--audit-corpus`).

use std::path::PathBuf;

use compat_audit::{
    CorpusAudit, audit_page, render_json_report, render_markdown_report,
};
use net::NetClient;
use paint::{GlyphCache, save_png};

use crate::pipeline::{load_url, load_url_cached, render_to_framebuffer};
use crate::prefetch::PrefetchCache;
use crate::reftest::{REFTEST_DEFAULT_HEIGHT, REFTEST_DEFAULT_WIDTH, run_reftest_suite};
use crate::template::{TemplateEngine, format_debug_report};

pub const DEFAULT_WIDTH: u32 = 1280;
pub const DEFAULT_HEIGHT: u32 = 900;

/// Parsed CLI command.
#[derive(Debug, Clone)]
pub enum CliMode {
    Screenshot {
        url: String,
        out_path: PathBuf,
        width: u32,
        height: u32,
        full_page: bool,
    },
    Bench {
        url: String,
        width: u32,
        height: u32,
    },
    Audit {
        url: String,
        out_path: Option<PathBuf>,
        json_path: Option<PathBuf>,
        width: u32,
        height: u32,
    },
    AuditCorpus {
        corpus_path: PathBuf,
        out_path: Option<PathBuf>,
        json_path: Option<PathBuf>,
        width: u32,
        height: u32,
    },
    BenchTemplate {
        urls: Vec<String>,
        width: u32,
        height: u32,
    },
    Reftest {
        dir: PathBuf,
        width: u32,
        height: u32,
        filter: Option<String>,
        save_diffs: Option<PathBuf>,
    },
    Window {
        url: String,
        width: u32,
        height: u32,
        debug_prefetch: bool,
        debug_template: bool,
    },
    Help,
}

/// Normalize a user-provided URL (auto-prepend `https://` if missing scheme and not a local file).
pub fn normalize_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "https://example.com".to_string();
    }
    if trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("file://")
    {
        return trimmed.to_string();
    }
    let path = std::path::Path::new(trimmed);
    if path.exists()
        && let Ok(abs) = path.canonicalize()
    {
        return format!("file://{}", abs.display());
    }
    format!("https://{trimmed}")
}

pub fn parse_args<I>(args: I) -> Result<CliMode, String>
where
    I: IntoIterator<Item = String>,
{
    let mut iter = args.into_iter().skip(1);
    let mut width = DEFAULT_WIDTH;
    let mut height = DEFAULT_HEIGHT;
    let mut explicit_size = false;
    let mut full_page = false;
    let mut debug_prefetch = std::env::var_os("PBROWSER_DEBUG_PREFETCH").is_some();
    let mut debug_template = std::env::var_os("PBROWSER_DEBUG_TEMPLATE").is_some();
    let mut screenshot: Option<(String, PathBuf)> = None;
    let mut bench_url: Option<String> = None;
    let mut bench_template_urls: Vec<String> = Vec::new();
    let mut reftest_dir: Option<PathBuf> = None;
    let mut reftest_filter: Option<String> = None;
    let mut audit_url: Option<String> = None;
    let mut audit_corpus: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut json_path: Option<PathBuf> = None;
    let mut positional_url: Option<String> = None;

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(CliMode::Help),
            "--width" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--width requires a pixel value".to_string())?;
                width = val
                    .parse::<u32>()
                    .map_err(|_| format!("invalid --width value: {val}"))?
                    .clamp(160, 8192);
                explicit_size = true;
            }
            "--height" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--height requires a pixel value".to_string())?;
                height = val
                    .parse::<u32>()
                    .map_err(|_| format!("invalid --height value: {val}"))?
                    .clamp(120, 8192);
                explicit_size = true;
            }
            "--full-page" => {
                full_page = true;
            }
            "--debug-prefetch" => {
                debug_prefetch = true;
            }
            "--debug-template" => {
                debug_template = true;
            }
            "--bench-template" => {
                let u1 = iter
                    .next()
                    .ok_or_else(|| "--bench-template requires at least 2 URLs".to_string())?;
                let u2 = iter
                    .next()
                    .ok_or_else(|| "--bench-template requires at least 2 URLs".to_string())?;
                bench_template_urls.push(normalize_url(&u1));
                bench_template_urls.push(normalize_url(&u2));
            }
            "--reftest" => {
                let dir = iter
                    .next()
                    .ok_or_else(|| "--reftest requires <dir>".to_string())?;
                reftest_dir = Some(PathBuf::from(dir));
            }
            "--filter" => {
                let f = iter
                    .next()
                    .ok_or_else(|| "--filter requires <substring>".to_string())?;
                reftest_filter = Some(f);
            }
            "--screenshot" => {
                let url = iter
                    .next()
                    .ok_or_else(|| "--screenshot requires <url> <out.png>".to_string())?;
                let out = iter
                    .next()
                    .ok_or_else(|| "--screenshot requires <url> <out.png>".to_string())?;
                screenshot = Some((normalize_url(&url), PathBuf::from(out)));
            }
            "--bench" => {
                let url = iter
                    .next()
                    .ok_or_else(|| "--bench requires <url>".to_string())?;
                bench_url = Some(normalize_url(&url));
            }
            "--audit" => {
                let url = iter
                    .next()
                    .ok_or_else(|| "--audit requires <url>".to_string())?;
                audit_url = Some(normalize_url(&url));
            }
            "--audit-corpus" => {
                let path = iter
                    .next()
                    .ok_or_else(|| "--audit-corpus requires <corpus.txt>".to_string())?;
                audit_corpus = Some(PathBuf::from(path));
            }
            "--out" => {
                let path = iter
                    .next()
                    .ok_or_else(|| "--out requires <path>".to_string())?;
                out_path = Some(PathBuf::from(path));
            }
            "--json" => {
                let path = iter
                    .next()
                    .ok_or_else(|| "--json requires <path>".to_string())?;
                json_path = Some(PathBuf::from(path));
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option: {other}"));
            }
            other => {
                if !bench_template_urls.is_empty() {
                    bench_template_urls.push(normalize_url(other));
                } else {
                    positional_url = Some(normalize_url(other));
                }
            }
        }
    }

    if let Some(dir) = reftest_dir {
        let (rw, rh) = if explicit_size {
            (width, height)
        } else {
            (REFTEST_DEFAULT_WIDTH, REFTEST_DEFAULT_HEIGHT)
        };
        return Ok(CliMode::Reftest {
            dir,
            width: rw,
            height: rh,
            filter: reftest_filter,
            save_diffs: out_path,
        });
    }
    if !bench_template_urls.is_empty() {
        return Ok(CliMode::BenchTemplate {
            urls: bench_template_urls,
            width,
            height,
        });
    }

    if let Some((url, out_path)) = screenshot {
        return Ok(CliMode::Screenshot {
            url,
            out_path,
            width,
            height,
            full_page,
        });
    }
    if let Some(url) = bench_url {
        return Ok(CliMode::Bench { url, width, height });
    }
    if let Some(url) = audit_url {
        return Ok(CliMode::Audit {
            url,
            out_path,
            json_path,
            width,
            height,
        });
    }
    if let Some(corpus_path) = audit_corpus {
        return Ok(CliMode::AuditCorpus {
            corpus_path,
            out_path,
            json_path,
            width,
            height,
        });
    }
    Ok(CliMode::Window {
        url: positional_url.unwrap_or_else(|| "https://example.com".to_string()),
        width,
        height,
        debug_prefetch,
        debug_template,
    })
}

pub fn print_usage() {
    println!(
        "pbrowser - lightweight HTML/CSS browser\n\
         \n\
         USAGE:\n\
         \tpbrowser [URL] [--width PX] [--height PX] [--debug-prefetch] [--debug-template]\n\
         \tpbrowser --screenshot <URL> <OUT.PNG> [--width PX] [--height PX] [--full-page]\n\
         \tpbrowser --bench <URL> [--width PX] [--height PX]\n\
         \tpbrowser --bench-template <URL1> <URL2> [URL3 ...] [--width PX] [--height PX]\n\
         \tpbrowser --reftest <DIR> [--filter SUBSTR] [--out DIFF_DIR] [--width PX] [--height PX]\n\
         \tpbrowser --audit <URL> [--out REPORT.MD] [--json REPORT.JSON] [--width PX] [--height PX]\n\
         \tpbrowser --audit-corpus <CORPUS.TXT> [--out REPORT.MD] [--json REPORT.JSON] [--width PX] [--height PX]\n"
    );
}

pub fn run_screenshot(
    url: &str,
    out_path: &PathBuf,
    width: u32,
    height: u32,
    full_page: bool,
) -> Result<(), String> {
    let client = NetClient::new();
    let page = load_url(&client, url, width, height)?;
    let mut glyph_cache = GlyphCache::new();
    let (fb, paint_us) = render_to_framebuffer(&page, width, height, full_page, &mut glyph_cache);
    save_png(&fb, out_path)?;
    eprintln!(
        "Saved {} ({}x{}) | url={} | parse={}us style={}us layout={}us paint={}us",
        out_path.display(),
        fb.width,
        fb.height,
        page.resources.final_url,
        page.timings.parse_us,
        page.timings.style_us,
        page.timings.layout_us,
        paint_us,
    );
    Ok(())
}

pub fn run_bench(url: &str, width: u32, height: u32) -> Result<(), String> {
    let client = NetClient::new();
    let mut page = load_url(&client, url, width, height)?;
    let mut glyph_cache = GlyphCache::new();
    let (_fb, paint_us) = render_to_framebuffer(&page, width, height, false, &mut glyph_cache);
    page.timings.paint_us = paint_us;

    let t = &page.timings;
    println!("url={}", page.resources.final_url);
    println!("parse_us={}", t.parse_us);
    println!("style_us={}", t.style_us);
    println!("layout_us={}", t.layout_us);
    println!("paint_us={}", t.paint_us);
    println!("node_count={}", t.node_count);
    println!("bytes_per_node={:.2}", t.bytes_per_node);
    println!("bloom_reject_rate={:.4}", t.bloom_reject_rate);
    println!("fetch_ms={:.1}", t.fetch_ms);
    println!("content_height={:.0}", page.layout.content_height);
    println!("display_cmds={}", page.layout.display_list.len());
    Ok(())
}

pub fn run_reftest(
    dir: &std::path::Path,
    width: u32,
    height: u32,
    filter: Option<&str>,
    save_diffs: Option<&std::path::Path>,
) -> Result<(), String> {
    run_reftest_suite(dir, width, height, filter, save_diffs)
}

pub fn run_bench_template(urls: &[String], width: u32, height: u32) -> Result<(), String> {
    let client = NetClient::new();
    let prefetch_cache = PrefetchCache::new();
    let template_engine = TemplateEngine::new();

    for url in urls {
        let (page, _hit) = load_url_cached(
            &client,
            url,
            width,
            height,
            &prefetch_cache,
            Some(&template_engine),
        )?;
        if let Some((ref css_stats, ref overlap)) = page.template_report {
            println!(
                "{}",
                format_debug_report(
                    &page.resources.final_url,
                    css_stats,
                    overlap,
                    page.timings.style_us,
                    page.timings.layout_us,
                )
            );
        }
    }
    Ok(())
}

pub fn run_audit(
    url: &str,
    out_path: Option<&PathBuf>,
    json_path: Option<&PathBuf>,
    width: u32,
    height: u32,
) -> Result<(), String> {
    let client = NetClient::new();
    let page = load_url(&client, url, width, height)?;
    let css_refs: Vec<&str> = page
        .resources
        .css_sources
        .iter()
        .map(String::as_str)
        .collect();
    let audit = audit_page(
        page.resources.final_url.clone(),
        &page.resources.parsed.dom,
        &css_refs,
        &page.layout,
    );
    let corpus = CorpusAudit::from_pages(vec![audit]);
    emit_audit_reports(&corpus, out_path, json_path)
}

pub fn run_audit_corpus(
    corpus_path: &PathBuf,
    out_path: Option<&PathBuf>,
    json_path: Option<&PathBuf>,
    width: u32,
    height: u32,
) -> Result<(), String> {
    let raw = std::fs::read_to_string(corpus_path)
        .map_err(|e| format!("failed to read corpus {}: {e}", corpus_path.display()))?;
    let urls: Vec<String> = raw
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(normalize_url)
        .collect();

    if urls.is_empty() {
        return Err(format!("corpus file {} contains no URLs", corpus_path.display()));
    }

    let client = NetClient::new();
    let mut page_audits = Vec::with_capacity(urls.len());

    for (idx, url) in urls.iter().enumerate() {
        eprint!("[{}/{}] Auditing {} ... ", idx + 1, urls.len(), url);
        match load_url(&client, url, width, height) {
            Ok(page) => {
                let css_refs: Vec<&str> = page
                    .resources
                    .css_sources
                    .iter()
                    .map(String::as_str)
                    .collect();
                let audit = audit_page(
                    page.resources.final_url.clone(),
                    &page.resources.parsed.dom,
                    &css_refs,
                    &page.layout,
                );
                eprintln!(
                    "ok ({} nodes, {} CSS decls, {} scripts)",
                    audit.html.total_nodes, audit.css.total_declarations, audit.html.script_tags
                );
                page_audits.push(audit);
            }
            Err(err) => {
                eprintln!("SKIP ({err})");
            }
        }
    }

    if page_audits.is_empty() {
        return Err("all URLs in corpus failed to load".to_string());
    }

    let corpus = CorpusAudit::from_pages(page_audits);
    emit_audit_reports(&corpus, out_path, json_path)
}

fn emit_audit_reports(
    corpus: &CorpusAudit,
    out_path: Option<&PathBuf>,
    json_path: Option<&PathBuf>,
) -> Result<(), String> {
    let md = render_markdown_report(corpus);
    if let Some(path) = out_path {
        std::fs::write(path, &md)
            .map_err(|e| format!("failed to write {}: {e}", path.display()))?;
        eprintln!("Wrote Markdown backlog to {}", path.display());
    } else {
        print!("{md}");
    }

    if let Some(jpath) = json_path {
        let json = render_json_report(corpus);
        std::fs::write(jpath, &json)
            .map_err(|e| format!("failed to write {}: {e}", jpath.display()))?;
        eprintln!("Wrote JSON backlog to {}", jpath.display());
    }
    Ok(())
}
