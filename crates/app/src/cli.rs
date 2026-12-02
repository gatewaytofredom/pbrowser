//! CLI argument parsing and headless modes (`--screenshot`, `--bench`, `--audit`, `--audit-corpus`).

use std::path::PathBuf;

use compat_audit::{
    CorpusAudit, audit_page, render_json_report, render_markdown_report,
};
use net::NetClient;
use paint::{
    ClipRect, Framebuffer, GlyphCache, PaintOptions, PaintProfile, ScaledImageCache,
    paint_display_list_profiled, save_png,
};

use crate::pipeline::{load_url, load_url_cached, render_to_framebuffer};
use crate::prefetch::PrefetchCache;
use crate::reftest::{
    REFTEST_DEFAULT_HEIGHT, REFTEST_DEFAULT_WIDTH, ReftestOptions, run_reftest_suite,
    run_reftest_worker,
};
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
    ProfileScroll {
        url: String,
        width: u32,
        height: u32,
        step_px: f32,
        no_blit: bool,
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
        opts: ReftestOptions,
    },
    /// Internal: one isolated reftest worker process (driven over stdin/stdout by `--reftest`).
    ReftestWorker {
        width: u32,
        height: u32,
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
    let mut profile_scroll_url: Option<String> = None;
    let mut step_px: f32 = 120.0;
    let mut no_blit = false;
    let mut bench_template_urls: Vec<String> = Vec::new();
    let mut reftest_dir: Option<PathBuf> = None;
    let mut reftest_filter: Option<String> = None;
    let mut reftest_worker = false;
    let mut expectations: Option<PathBuf> = None;
    let mut update_expectations = false;
    let mut jobs: usize = 0;
    let mut timeout_ms: u64 = 0;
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
            "--reftest-worker" => reftest_worker = true,
            "--update-expectations" => update_expectations = true,
            "--expectations" => {
                let p = iter
                    .next()
                    .ok_or_else(|| "--expectations requires <file>".to_string())?;
                expectations = Some(PathBuf::from(p));
            }
            "--jobs" | "-j" => {
                let v = iter.next().ok_or_else(|| "--jobs requires <n>".to_string())?;
                jobs = v.parse().map_err(|_| format!("invalid --jobs value: {v}"))?;
            }
            "--timeout-ms" => {
                let v = iter
                    .next()
                    .ok_or_else(|| "--timeout-ms requires <ms>".to_string())?;
                timeout_ms = v.parse().map_err(|_| format!("invalid --timeout-ms value: {v}"))?;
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
            "--profile-scroll" => {
                let url = iter
                    .next()
                    .ok_or_else(|| "--profile-scroll requires <url>".to_string())?;
                profile_scroll_url = Some(normalize_url(&url));
            }
            "--step-px" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--step-px requires a pixel value".to_string())?;
                step_px = val
                    .parse::<f32>()
                    .map_err(|_| format!("invalid --step-px value: {val}"))?
                    .clamp(1.0, 4096.0);
            }
            "--no-blit" => {
                no_blit = true;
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

    let (rw, rh) = if explicit_size {
        (width, height)
    } else {
        (REFTEST_DEFAULT_WIDTH, REFTEST_DEFAULT_HEIGHT)
    };
    if reftest_worker {
        return Ok(CliMode::ReftestWorker {
            width: rw,
            height: rh,
            save_diffs: out_path,
        });
    }
    if let Some(dir) = reftest_dir {
        if update_expectations && expectations.is_none() {
            return Err("--update-expectations requires --expectations <file>".into());
        }
        return Ok(CliMode::Reftest {
            dir,
            opts: ReftestOptions {
                width: rw,
                height: rh,
                filter: reftest_filter,
                save_diffs: out_path,
                json_out: json_path,
                expectations,
                update_expectations,
                jobs,
                timeout_ms,
            },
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
    if let Some(url) = profile_scroll_url {
        return Ok(CliMode::ProfileScroll {
            url,
            width,
            height,
            step_px,
            no_blit,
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
         \tpbrowser --profile-scroll <URL> [--width PX] [--height PX] [--step-px PX] [--no-blit]\n\
         \tpbrowser --bench-template <URL1> <URL2> [URL3 ...] [--width PX] [--height PX]\n\
         \tpbrowser --reftest <DIR> [--filter SUBSTR] [--out DIFF_DIR] [--json RESULTS.JSON]\n\
         \t         [--expectations FILE [--update-expectations]] [--jobs N] [--timeout-ms MS]\n\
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

pub fn run_profile_scroll(
    url: &str,
    width: u32,
    height: u32,
    step_px: f32,
    no_blit: bool,
) -> Result<(), String> {
    let client = NetClient::new();
    let page = load_url(&client, url, width, height)?;
    let fonts = layout::FontSet::global();
    let mut glyph_cache = GlyphCache::new();
    let mut scaled_images = ScaledImageCache::new();
    let mut fb = Framebuffer::new(width, height, [255, 255, 255, 255]);
    let vp_clip = ClipRect::new(0, 0, width as i32, height as i32);

    let fixed_bounds = paint::fixed_layer_bounds(&page.layout, width as f32);
    let has_fixed_layers = !fixed_bounds.is_empty();
    let can_scroll_blit = !no_blit;
    let max_scroll = (page.layout.content_height - height as f32).max(0.0);

    // Build scroll sequence: initial frame (0.0), top -> bottom, bottom -> top.
    let mut steps: Vec<(&'static str, f32)> = Vec::new();
    steps.push(("init", 0.0));
    if max_scroll > 0.0 {
        let mut y = step_px;
        while y < max_scroll {
            steps.push(("down", y));
            y += step_px;
        }
        steps.push(("down", max_scroll));
        let mut y = (max_scroll - step_px).max(0.0);
        while y > 0.0 {
            steps.push(("up", y));
            y -= step_px;
        }
        steps.push(("up", 0.0));
    } else {
        steps.push(("idle", 0.0));
    }

    #[derive(Clone)]
    struct FrameSample {
        idx: usize,
        dir: &'static str,
        scroll_y: f32,
        ms: f64,
        blitted: bool,
        slow_cmds: Vec<paint::SlowCmdSample>,
    }

    let mut samples: Vec<FrameSample> = Vec::with_capacity(steps.len());
    let mut agg_profile = PaintProfile::default();
    let mut last_sy: Option<f32> = None;
    let mut blit_mismatches = 0usize;

    for (idx, (dir, raw_sy)) in steps.iter().enumerate() {
        let cur_sy = raw_sy.round();
        let mut frame_prof = PaintProfile::default();
        let t0 = std::time::Instant::now();
        let mut blitted = false;

        if can_scroll_blit && let Some(prev_sy) = last_sy {
            let delta = cur_sy as i32 - prev_sy as i32;
            if delta != 0 && delta.abs() < height as i32 {
                fb.scroll_vertical(vp_clip, delta);
                let strip_clip = if delta > 0 {
                    ClipRect::new(0, vp_clip.y1 - delta, width as i32, vp_clip.y1)
                } else {
                    ClipRect::new(0, vp_clip.y0, width as i32, vp_clip.y0 - delta)
                };
                paint_display_list_profiled(
                    &mut fb,
                    &page.layout,
                    fonts,
                    &page.resources.images,
                    &mut glyph_cache,
                    &mut scaled_images,
                    PaintOptions {
                        scroll_x: 0.0,
                        scroll_y: cur_sy,
                        viewport_offset_x: 0.0,
                        viewport_offset_y: 0.0,
                        viewport_clip: Some(strip_clip),
                        focused_rect: None,
                    },
                    &mut frame_prof,
                );
                for region in paint::fixed_repaint_regions(&fixed_bounds, delta, 0, vp_clip) {
                    paint_display_list_profiled(
                        &mut fb,
                        &page.layout,
                        fonts,
                        &page.resources.images,
                        &mut glyph_cache,
                        &mut scaled_images,
                        PaintOptions {
                            scroll_x: 0.0,
                            scroll_y: cur_sy,
                            viewport_offset_x: 0.0,
                            viewport_offset_y: 0.0,
                            viewport_clip: Some(region),
                            focused_rect: None,
                        },
                        &mut frame_prof,
                    );
                }
                blitted = true;
            }
        }

        if !blitted {
            paint_display_list_profiled(
                &mut fb,
                &page.layout,
                fonts,
                &page.resources.images,
                &mut glyph_cache,
                &mut scaled_images,
                PaintOptions {
                    scroll_x: 0.0,
                    scroll_y: cur_sy,
                    viewport_offset_x: 0.0,
                    viewport_offset_y: 0.0,
                    viewport_clip: Some(vp_clip),
                    focused_rect: None,
                },
                &mut frame_prof,
            );
        }
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        last_sy = if can_scroll_blit { Some(cur_sy) } else { None };

        // `PBROWSER_VERIFY_BLIT=1`: every frame must equal a from-scratch repaint with chunk
        // skipping disabled (covers both scroll-blit and off-screen skipping).
        if std::env::var_os("PBROWSER_VERIFY_BLIT").is_some() {
            paint::set_chunk_skipping(false);
            let mut reference = Framebuffer::new(width, height, [255, 255, 255, 255]);
            paint_display_list_profiled(
                &mut reference,
                &page.layout,
                fonts,
                &page.resources.images,
                &mut glyph_cache,
                &mut scaled_images,
                PaintOptions {
                    scroll_x: 0.0,
                    scroll_y: cur_sy,
                    viewport_offset_x: 0.0,
                    viewport_offset_y: 0.0,
                    viewport_clip: Some(vp_clip),
                    focused_rect: None,
                },
                &mut PaintProfile::default(),
            );
            paint::set_chunk_skipping(true);
            if reference.pixels != fb.pixels {
                blit_mismatches += 1;
                let w = width as usize;
                let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0, 0);
                for (i, (a, b)) in reference.pixels.iter().zip(&fb.pixels).enumerate() {
                    if a != b {
                        let (x, y) = (i % w, i / w);
                        (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
                    }
                }
                eprintln!(
                    "blit mismatch at scroll_y={cur_sy} (frame {idx}) diff bbox x={x0}..{x1} y={y0}..{y1}"
                );
            }
        }

        if idx > 0 {
            agg_profile.merge(&frame_prof);
            samples.push(FrameSample {
                idx,
                dir,
                scroll_y: cur_sy,
                ms: elapsed_ms,
                blitted,
                slow_cmds: frame_prof.slow_cmds,
            });
        } else {
            println!(
                "init_frame_ms={:.3} (cold cache) | url={} | parse={}us style={}us layout={}us | content_height={:.0} | display_cmds={} | has_fixed_layers={} | scroll_blit={}",
                elapsed_ms,
                page.resources.final_url,
                page.timings.parse_us,
                page.timings.style_us,
                page.timings.layout_us,
                page.layout.content_height,
                page.layout.display_list.len(),
                has_fixed_layers,
                can_scroll_blit,
            );
        }
    }

    let mut times: Vec<f64> = samples.iter().map(|s| s.ms).collect();
    times.sort_by(|a, b| a.total_cmp(b));
    let n = times.len().max(1);
    let total_ms: f64 = times.iter().sum();
    let avg_ms = total_ms / n as f64;
    let p50 = times[n / 2];
    let p95 = times[((n as f64 * 0.95) as usize).min(n - 1)];
    let p99 = times[((n as f64 * 0.99) as usize).min(n - 1)];
    let max_ms = *times.last().unwrap_or(&0.0);
    let over_16 = times.iter().filter(|&&t| t > 16.667).count();
    let over_33 = times.iter().filter(|&&t| t > 33.333).count();

    println!(
        "scroll_frames={} total_ms={:.2} avg_ms={:.3} p50_ms={:.3} p95_ms={:.3} p99_ms={:.3} max_ms={:.3} over_16ms={} over_33ms={}",
        samples.len(),
        total_ms,
        avg_ms,
        p50,
        p95,
        p99,
        max_ms,
        over_16,
        over_33,
    );

    println!("\n--- Command Breakdown (across {} scroll frames) ---", samples.len());
    println!(
        "{:<18} {:>10} {:>10} {:>10} {:>10}",
        "Command", "Calls", "Culled", "Total(ms)", "Max(ms)"
    );
    let rows: [(&str, &paint::CmdStats); 11] = [
        ("FillRect", &agg_profile.fill_rect),
        ("BackgroundImage", &agg_profile.background_image),
        ("BorderRect", &agg_profile.border_rect),
        ("DrawText", &agg_profile.draw_text),
        ("DrawSvg", &agg_profile.draw_svg),
        ("DrawImage", &agg_profile.draw_image),
        ("DrawLine", &agg_profile.draw_line),
        ("OutlineRect", &agg_profile.outline_rect),
        ("PushClip/Meta", &agg_profile.push_clip),
        ("PushRoundedClip", &agg_profile.push_rounded_clip),
        ("PopRoundedClip", &agg_profile.pop_rounded_clip),
    ];
    println!(
        "{:<18} {:>10} {:>10} {:>10.2} {:>10}",
        "CanvasClear",
        samples.len(),
        0,
        agg_profile.canvas_clear_ns as f64 / 1e6,
        "-"
    );
    for (name, st) in rows {
        if st.count > 0 {
            println!(
                "{:<18} {:>10} {:>10} {:>10.2} {:>10.3}",
                name,
                st.count,
                st.culled,
                st.total_ns as f64 / 1e6,
                st.max_ns as f64 / 1e6
            );
        }
    }

    if std::env::var_os("PBROWSER_VERIFY_BLIT").is_some() {
        println!("blit_verify: mismatches={blit_mismatches}");
        if blit_mismatches > 0 {
            return Err(format!("{blit_mismatches} scroll-blit frame(s) differ from a full repaint"));
        }
    }

    samples.sort_by(|a, b| b.ms.total_cmp(&a.ms));
    println!("\n--- Top 10 Slowest Scroll Frames ---");
    for s in samples.iter().take(10) {
        println!(
            "frame={:<4} dir={:<4} scroll_y={:<7.0} ms={:<8.3} blit={}",
            s.idx, s.dir, s.scroll_y, s.ms, s.blitted
        );
        let mut cmds = s.slow_cmds.clone();
        cmds.sort_by(|a, b| b.us.total_cmp(&a.us));
        for c in cmds.iter().take(4) {
            println!(
                "    slow_cmd={} us={:.1} rect=[{:.0},{:.0},{:.0},{:.0}] {}",
                c.kind, c.us, c.rect[0], c.rect[1], c.rect[2], c.rect[3], c.detail
            );
        }
    }

    Ok(())
}

pub fn run_reftest(dir: &std::path::Path, opts: &ReftestOptions) -> Result<(), String> {
    run_reftest_suite(dir, opts)
}

pub fn run_reftest_worker_mode(
    width: u32,
    height: u32,
    save_diffs: Option<&std::path::Path>,
) -> Result<(), String> {
    run_reftest_worker(width, height, save_diffs)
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
