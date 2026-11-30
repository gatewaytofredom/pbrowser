//! Full browser pipeline orchestration: fetch -> parse -> subresources -> style -> layout -> paint.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Instant;

use core_arena::{DomArena, NodeId, NodeKind, TagId};
use css::{
    InteractionState, StyleTable, Viewport, compute_styles, compute_styles_compiled,
    compute_styles_from_css, extract_stylesheet_imports,
};
use html::{ParsedDocument, ScriptTag, parse_html, parse_html_with_atoms};
use js_bridge::JsRuntime;
use layout::{FontSet, FormValues, ImageSizes, LayoutArena, layout_document_with_forms};
use net::{HttpResponse, NetClient, resolve_url};
use paint::{Framebuffer, GlyphCache, ImageMap, PaintImage, PaintOptions, paint_display_list};

use crate::prefetch::PrefetchCache;
use crate::template::{StylesheetCacheStats, TemplateEngine, TemplateOverlapReport};

const MAX_STYLESHEETS: usize = 64;
const MAX_IMAGES: usize = 64;
const MAX_SCRIPTS: usize = 64;
const FETCH_WORKERS: usize = 8;

/// Timing and memory metrics for a loaded page (used by `--bench` and status bar).
#[derive(Debug, Clone)]
pub struct PageTimings {
    pub fetch_ms: f64,
    pub parse_us: u64,
    pub style_us: u64,
    pub layout_us: u64,
    pub paint_us: u64,
    pub node_count: usize,
    pub bytes_per_node: f64,
    pub bloom_reject_rate: f64,
    pub dom_memory_bytes: usize,
    pub style_memory_bytes: usize,
    pub layout_memory_bytes: usize,
}

/// Fetched and parsed page resources kept across re-layouts.
pub struct PageResources {
    pub final_url: String,
    pub base_url: String,
    pub parsed: ParsedDocument,
    pub css_sources: Vec<String>,
    pub images: ImageMap,
    pub image_sizes: ImageSizes,
}

/// Fully styled and laid-out page ready for painting and interaction.
pub struct LoadedPage {
    pub resources: PageResources,
    pub styles: StyleTable,
    pub layout: LayoutArena,
    pub timings: PageTimings,
    pub form_values: FormValues,
    pub template_report: Option<(StylesheetCacheStats, TemplateOverlapReport)>,
    pub js: JsRuntime,
}

/// Form submission descriptor produced from DOM + user-edited `FormValues`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormSubmission {
    pub action_url: String,
    pub is_post: bool,
    pub fields: Vec<(String, String)>,
}

/// Fetch `url` and run the full pipeline at `(width, height)`.
pub fn load_url(
    client: &NetClient,
    url: &str,
    width: u32,
    height: u32,
) -> Result<LoadedPage, String> {
    let fetch_start = Instant::now();
    let resp = client.get(url).map_err(|e| e.to_string())?;
    let fetch_ms = fetch_start.elapsed().as_secs_f64() * 1000.0;
    Ok(load_response_with_cache(
        client, resp, width, height, fetch_ms, None, None,
    ))
}

/// Fetch `url` using the L3-sized `PrefetchCache` and optional `TemplateEngine`
/// (parsed stylesheet cache + cross-page subtree overlap tracker).
/// Returns `(LoadedPage, was_page_prefetch_hit)`.
pub fn load_url_cached(
    client: &NetClient,
    url: &str,
    width: u32,
    height: u32,
    cache: &PrefetchCache,
    template: Option<&TemplateEngine>,
) -> Result<(LoadedPage, bool), String> {
    if let Some(prefetched) = cache.take_prefetched_page(url) {
        let page = finish_parsed_page(
            client,
            prefetched.final_url,
            prefetched.parsed,
            0,
            0,
            0.0,
            width,
            height,
            Some(cache),
            template,
        );
        return Ok((page, true));
    }
    let fetch_start = Instant::now();
    let resp = client.get(url).map_err(|e| e.to_string())?;
    let fetch_ms = fetch_start.elapsed().as_secs_f64() * 1000.0;
    Ok((
        load_response_with_cache(client, resp, width, height, fetch_ms, Some(cache), template),
        false,
    ))
}

/// Submit a form via GET or POST and run the full pipeline on the response.
pub fn submit_form(
    client: &NetClient,
    sub: &FormSubmission,
    width: u32,
    height: u32,
) -> Result<LoadedPage, String> {
    let fetch_start = Instant::now();
    let resp = if sub.is_post {
        client
            .post_form(&sub.action_url, &sub.fields)
            .map_err(|e| e.to_string())?
    } else {
        let target = net::append_query_params(&sub.action_url, &sub.fields)
            .map_err(|e| e.to_string())?;
        client.get(&target).map_err(|e| e.to_string())?
    };
    let fetch_ms = fetch_start.elapsed().as_secs_f64() * 1000.0;
    Ok(load_response(client, resp, width, height, fetch_ms))
}

/// Parse HTML, fetch external CSS + images, compute styles, and lay out the document.
pub fn load_response(
    client: &NetClient,
    resp: HttpResponse,
    width: u32,
    height: u32,
    initial_fetch_ms: f64,
) -> LoadedPage {
    load_response_with_cache(client, resp, width, height, initial_fetch_ms, None, None)
}

fn load_response_with_cache(
    client: &NetClient,
    resp: HttpResponse,
    width: u32,
    height: u32,
    initial_fetch_ms: f64,
    cache: Option<&PrefetchCache>,
    template: Option<&TemplateEngine>,
) -> LoadedPage {
    let final_url = resp.final_url.clone();
    let html_text = resp.body_text();

    let (seed_atoms, seeded_atom_count) = match template.and_then(|t| t.compiled_css.snapshot_atoms(&final_url)) {
        Some((atoms, count)) => (Some(atoms), count),
        None => (None, 0),
    };

    let parse_start = Instant::now();
    let parsed = parse_html_with_atoms(&html_text, seed_atoms);
    let parse_us = parse_start.elapsed().as_micros() as u64;

    finish_parsed_page(
        client,
        final_url,
        parsed,
        seeded_atom_count,
        parse_us,
        initial_fetch_ms,
        width,
        height,
        cache,
        template,
    )
}

#[allow(clippy::too_many_arguments)]
fn finish_parsed_page(
    client: &NetClient,
    final_url: String,
    mut parsed: ParsedDocument,
    seeded_atom_count: usize,
    parse_us: u64,
    initial_fetch_ms: f64,
    width: u32,
    height: u32,
    cache: Option<&PrefetchCache>,
    template: Option<&TemplateEngine>,
) -> LoadedPage {
    let base_url = parsed
        .base_href
        .as_deref()
        .and_then(|href| resolve_url(&final_url, href).ok())
        .unwrap_or_else(|| final_url.clone());

    let viewport = Viewport {
        width: width as f32,
        height: height as f32,
    };

    let sub_start = Instant::now();
    let (external_css, data_css, mut images, mut image_sizes, script_sources) =
        fetch_subresources(client, &parsed, &base_url, viewport, cache);
    let fetch_ms = initial_fetch_ms + sub_start.elapsed().as_secs_f64() * 1000.0;

    let mut js = JsRuntime::new(&final_url, viewport.width, viewport.height);
    js.set_net_client(client.clone());
    let initial_cookies = client.cookies_for_url(&final_url);
    if !initial_cookies.is_empty() {
        js.seed_cookies(&initial_cookies);
    }
    run_page_scripts(&mut js, &mut parsed.dom, &parsed.scripts, &base_url, &script_sources);
    for raw_cookie in js.drain_written_cookies() {
        client.set_cookie_from_js(&final_url, &raw_cookie);
    }
    let _ = js.take_dom_dirty();

    // External stylesheets first, then inline <style> blocks, then `data:text/css` links.
    let mut css_sources = external_css;
    css_sources.extend(parsed.inline_styles.iter().cloned());
    css_sources.extend(data_css);

    let style_start = Instant::now();
    let (styles, css_stats_opt, parsed_sheets_for_warm) = if let Some(tpl) = template {
        if let Some((compiled, saved_compile_us)) = tpl.compiled_css.lookup_compiled(
            &final_url,
            &css_sources,
            viewport,
            seeded_atom_count,
        ) {
            let styles = compute_styles_compiled(
                &parsed.dom,
                &compiled,
                viewport,
                InteractionState::default(),
            );
            let css_stats = StylesheetCacheStats {
                total_sheets: css_sources.len(),
                cache_hits: css_sources.len(),
                cache_misses: 0,
                parse_us: 0,
                saved_parse_us: 0,
                compiled_hit: true,
                compiled_saved_us: saved_compile_us,
            };
            (styles, Some(css_stats), None)
        } else {
            let (parsed_sheets, css_stats) = tpl.stylesheets.parse_all(&css_sources, viewport);
            let styles = compute_styles(
                &parsed.dom,
                &parsed_sheets,
                viewport,
                InteractionState::default(),
            );
            (styles, Some(css_stats), Some(parsed_sheets))
        }
    } else {
        let css_refs: Vec<&str> = css_sources.iter().map(String::as_str).collect();
        let styles = compute_styles_from_css(
            &parsed.dom,
            &css_refs,
            viewport,
            InteractionState::default(),
        );
        (styles, None, None)
    };
    let style_us = style_start.elapsed().as_micros() as u64;

    if let (Some(tpl), Some(parsed_sheets)) = (template, parsed_sheets_for_warm) {
        tpl.compiled_css
            .warm_compiled(&final_url, &css_sources, &parsed_sheets, viewport);
    }

    let template_report = match (template, css_stats_opt) {
        (Some(tpl), Some(css_stats)) => {
            let overlap = tpl.tracker.analyze_and_record(&final_url, &parsed.dom);
            Some((css_stats, overlap))
        }
        _ => None,
    };

    for bg in styles.backgrounds.values() {
        if let css::BackgroundImage::Url(raw_url) = &bg.image
            && raw_url.trim().starts_with("data:")
            && !images.contains_key(raw_url.as_ref())
            && let Some((meta, bytes)) = decode_data_uri(raw_url.trim())
        {
            let mime = meta.split(';').next().unwrap_or("").trim();
            if mime.starts_with("image/")
                && let Ok(decoded) = net::decode_image(&bytes)
            {
                let key = raw_url.to_string();
                image_sizes.insert(key.clone(), decoded.width, decoded.height);
                images.insert(
                    key,
                    PaintImage {
                        width: decoded.width,
                        height: decoded.height,
                        rgba: decoded.rgba,
                    },
                );
            }
        }
    }

    let fonts = FontSet::global();
    let layout_start = Instant::now();
    let layout = layout_document_with_forms(
        &parsed.dom,
        &styles,
        viewport,
        fonts,
        &image_sizes,
        None,
    );
    let layout_us = layout_start.elapsed().as_micros() as u64;
    js.set_layout_geometry(&layout.node_rects, layout.content_width, layout.content_height);

    let node_count = parsed.dom.len();
    let bytes_per_node = parsed.dom.bytes_per_node();
    let bloom_reject_rate = styles.stats.bloom_reject_rate();
    let dom_memory_bytes = parsed.dom.memory_bytes();
    let style_memory_bytes = styles.memory_bytes();
    let layout_memory_bytes = layout.memory_bytes();

    let timings = PageTimings {
        fetch_ms,
        parse_us,
        style_us,
        layout_us,
        paint_us: 0,
        node_count,
        bytes_per_node,
        bloom_reject_rate,
        dom_memory_bytes,
        style_memory_bytes,
        layout_memory_bytes,
    };

    LoadedPage {
        resources: PageResources {
            final_url,
            base_url,
            parsed,
            css_sources,
            images,
            image_sizes,
        },
        styles,
        layout,
        timings,
        form_values: FormValues::new(),
        template_report,
        js,
    }
}

/// Build a `LoadedPage` directly from in-memory HTML (no network I/O, ideal for tests).
pub fn load_html_in_memory(html_text: &str, width: u32, height: u32) -> LoadedPage {
    let parse_start = Instant::now();
    let mut parsed = parse_html(html_text);
    let parse_us = parse_start.elapsed().as_micros() as u64;

    let mut js = JsRuntime::new("about:blank", width as f32, height as f32);
    let empty_scripts = HashMap::new();
    run_page_scripts(&mut js, &mut parsed.dom, &parsed.scripts, "about:blank", &empty_scripts);
    let _ = js.take_dom_dirty();

    let css_sources = parsed.inline_styles.clone();
    let css_refs: Vec<&str> = css_sources.iter().map(String::as_str).collect();
    let viewport = Viewport {
        width: width as f32,
        height: height as f32,
    };

    let style_start = Instant::now();
    let styles = compute_styles_from_css(
        &parsed.dom,
        &css_refs,
        viewport,
        InteractionState::default(),
    );
    let style_us = style_start.elapsed().as_micros() as u64;

    let image_sizes = ImageSizes::new();
    let fonts = FontSet::global();
    let layout_start = Instant::now();
    let layout = layout_document_with_forms(
        &parsed.dom,
        &styles,
        viewport,
        fonts,
        &image_sizes,
        None,
    );
    let layout_us = layout_start.elapsed().as_micros() as u64;
    js.set_layout_geometry(&layout.node_rects, layout.content_width, layout.content_height);

    let timings = PageTimings {
        fetch_ms: 0.0,
        parse_us,
        style_us,
        layout_us,
        paint_us: 0,
        node_count: parsed.dom.len(),
        bytes_per_node: parsed.dom.bytes_per_node(),
        bloom_reject_rate: styles.stats.bloom_reject_rate(),
        dom_memory_bytes: parsed.dom.memory_bytes(),
        style_memory_bytes: styles.memory_bytes(),
        layout_memory_bytes: layout.memory_bytes(),
    };

    LoadedPage {
        resources: PageResources {
            final_url: "about:blank".to_string(),
            base_url: "about:blank".to_string(),
            parsed,
            css_sources,
            images: ImageMap::new(),
            image_sizes,
        },
        styles,
        layout,
        timings,
        form_values: FormValues::new(),
        template_report: None,
        js,
    }
}

/// Re-style (when viewport changes) and re-layout `page` with current `form_values`.
pub fn relayout_page(
    page: &mut LoadedPage,
    width: u32,
    height: u32,
    interaction: InteractionState,
    restyle: bool,
) {
    let viewport = Viewport {
        width: width as f32,
        height: height as f32,
    };
    if restyle {
        let css_refs: Vec<&str> = page.resources.css_sources.iter().map(String::as_str).collect();
        let style_start = Instant::now();
        page.styles = compute_styles_from_css(
            &page.resources.parsed.dom,
            &css_refs,
            viewport,
            interaction,
        );
        page.timings.style_us = style_start.elapsed().as_micros() as u64;
        page.timings.bloom_reject_rate = page.styles.stats.bloom_reject_rate();
        page.timings.style_memory_bytes = page.styles.memory_bytes();
    }

    let fonts = FontSet::global();
    let layout_start = Instant::now();
    page.layout = layout_document_with_forms(
        &page.resources.parsed.dom,
        &page.styles,
        viewport,
        fonts,
        &page.resources.image_sizes,
        Some(&page.form_values),
    );
    page.timings.layout_us = layout_start.elapsed().as_micros() as u64;
    page.timings.layout_memory_bytes = page.layout.memory_bytes();
    page.js.set_layout_geometry(
        &page.layout.node_rects,
        page.layout.content_width,
        page.layout.content_height,
    );
}

/// Paint `page` into a freshly allocated `Framebuffer` and return `(fb, paint_us)`.
pub fn render_to_framebuffer(
    page: &LoadedPage,
    width: u32,
    height: u32,
    full_page: bool,
    glyph_cache: &mut GlyphCache,
) -> (Framebuffer, u64) {
    let fb_height = if full_page {
        (page.layout.content_height.ceil() as u32).clamp(height, 16_384)
    } else {
        height
    };
    let mut fb = Framebuffer::new(width, fb_height, [255, 255, 255, 255]);
    let fonts = FontSet::global();

    let paint_start = Instant::now();
    paint_display_list(
        &mut fb,
        &page.layout,
        fonts,
        &page.resources.images,
        glyph_cache,
        PaintOptions::default(),
    );
    let paint_us = paint_start.elapsed().as_micros() as u64;
    (fb, paint_us)
}

/// Collect and submit the `<form>` enclosing `control_id` (input/button/textarea).
pub fn build_form_submission(
    dom: &DomArena,
    control_id: NodeId,
    form_values: &FormValues,
    base_url: &str,
) -> Option<FormSubmission> {
    // Walk up to find enclosing `<form>`.
    let mut form_node = None;
    let mut cur = Some(control_id);
    while let Some(id) = cur {
        if dom.kind(id) == NodeKind::Element && dom.tag(id) == TagId::Form {
            form_node = Some(id);
            break;
        }
        cur = dom.parent(id);
    }
    let form_id = form_node?;

    let action_raw = dom.attr_action(form_id).unwrap_or("");
    let action_url = resolve_url(base_url, action_raw).unwrap_or_else(|_| base_url.to_string());
    let is_post = dom
        .attr_method(form_id)
        .is_some_and(|m| m.eq_ignore_ascii_case("post"));

    let mut fields = Vec::new();
    for id in dom.descendants(form_id) {
        if dom.kind(id) != NodeKind::Element {
            continue;
        }
        let tag = dom.tag(id);
        match tag {
            TagId::Input => {
                let Some(name) = dom.attr_name(id) else {
                    continue;
                };
                if name.is_empty() {
                    continue;
                }
                let ty = dom.attr_type(id).unwrap_or("text");
                if ty.eq_ignore_ascii_case("submit") || ty.eq_ignore_ascii_case("button") {
                    if id == control_id {
                        let val = dom.attr_value(id).unwrap_or("").to_string();
                        fields.push((name.to_string(), val));
                    }
                    continue;
                }
                if ty.eq_ignore_ascii_case("checkbox") || ty.eq_ignore_ascii_case("radio") {
                    if dom.attr(id, "checked").is_some() {
                        let val = dom.attr_value(id).unwrap_or("on").to_string();
                        fields.push((name.to_string(), val));
                    }
                    continue;
                }
                let val = form_values
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| dom.attr_value(id).unwrap_or("").to_string());
                fields.push((name.to_string(), val));
            }
            TagId::Textarea => {
                if let Some(name) = dom.attr_name(id)
                    && !name.is_empty()
                {
                    let val = form_values.get(&id).cloned().unwrap_or_default();
                    fields.push((name.to_string(), val));
                }
            }
            TagId::Select => {
                if let Some(name) = dom.attr_name(id)
                    && !name.is_empty()
                {
                    // Pick first selected option or first option.
                    let mut chosen = None;
                    for opt in dom.descendants(id) {
                        if dom.kind(opt) == NodeKind::Element && dom.tag(opt) == TagId::Option {
                            let val = dom.attr_value(opt).unwrap_or("").to_string();
                            if dom.attr(opt, "selected").is_some() {
                                chosen = Some(val);
                                break;
                            }
                            if chosen.is_none() {
                                chosen = Some(val);
                            }
                        }
                    }
                    if let Some(v) = chosen {
                        fields.push((name.to_string(), v));
                    }
                }
            }
            _ => {}
        }
    }

    Some(FormSubmission {
        action_url,
        is_post,
        fields,
    })
}

fn run_page_scripts(
    js: &mut JsRuntime,
    dom: &mut DomArena,
    scripts: &[ScriptTag],
    base_url: &str,
    script_sources: &HashMap<String, String>,
) {
    // Map each extracted `ScriptTag` (document order) to its `<script>` `NodeId` in `dom`.
    let script_nodes: Vec<NodeId> = dom
        .descendants(NodeId::ROOT)
        .filter(|&nid| {
            dom.kind(nid) == NodeKind::Element && dom.tag(nid) == TagId::Script
        })
        .collect();

    // Execute non-module scripts in document order: non-deferred first, then `defer`.
    for deferred in [false, true] {
        for (idx, script) in scripts.iter().enumerate() {
            if script.is_module || script.defer != deferred {
                continue;
            }
            let source_opt: Option<&str> = if let Some(raw_src) = &script.src {
                let trimmed = raw_src.trim();
                if trimmed.is_empty() || trimmed.starts_with("data:") {
                    None
                } else {
                    resolve_url(base_url, trimmed)
                        .ok()
                        .and_then(|resolved| script_sources.get(&resolved).map(String::as_str))
                }
            } else if !script.inline.trim().is_empty() {
                Some(script.inline.as_str())
            } else {
                None
            };
            if let Some(src) = source_opt {
                let cur_node = script_nodes
                    .get(idx)
                    .copied()
                    .filter(|&nid| nid.index() < dom.len())
                    .or_else(|| {
                        script.src.as_deref().and_then(|raw_src| {
                            dom.descendants(NodeId::ROOT).find(|&nid| {
                                dom.kind(nid) == NodeKind::Element
                                    && dom.tag(nid) == TagId::Script
                                    && dom.attr_src(nid) == Some(raw_src)
                            })
                        })
                    });
                js.set_current_script(cur_node);
                if let Err(err) = js.exec_script(dom, src) {
                    eprintln!("[js] script error: {err}");
                }
                js.set_current_script(None);
            }
        }
    }
    let _ = js.dispatch_dom_content_loaded(dom);
}

fn percent_decode_bytes(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| -> Option<u8> {
                match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                }
            };
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn base64_decode_bytes(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            b' ' | b'\t' | b'\r' | b'\n' => continue,
            _ => return None,
        };
        buf = (buf << 6) | (val as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

fn decode_data_uri(uri: &str) -> Option<(&str, Vec<u8>)> {
    let rest = uri.strip_prefix("data:")?;
    let (meta, payload) = rest.split_once(',')?;
    let is_base64 = meta
        .split(';')
        .any(|part| part.trim().eq_ignore_ascii_case("base64"));
    let bytes = if is_base64 {
        let decoded_pct = percent_decode_bytes(payload);
        let s = std::str::from_utf8(&decoded_pct).ok()?;
        base64_decode_bytes(s)?
    } else {
        percent_decode_bytes(payload)
    };
    Some((meta, bytes))
}

fn fetch_subresources(
    client: &NetClient,
    parsed: &ParsedDocument,
    base_url: &str,
    viewport: Viewport,
    cache: Option<&PrefetchCache>,
) -> (Vec<String>, Vec<String>, ImageMap, ImageSizes, HashMap<String, String>) {
    // 1. Collect unique external stylesheet URLs (and inline `data:text/css` stylesheets).
    let mut css_urls: Vec<String> = Vec::new();
    let mut data_css: Vec<String> = Vec::new();
    let mut seen_css: HashSet<String> = HashSet::new();
    for href in &parsed.stylesheet_hrefs {
        if css_urls.len() + data_css.len() >= MAX_STYLESHEETS {
            break;
        }
        let trimmed = href.trim();
        if trimmed.starts_with("data:") {
            if let Some((meta, bytes)) = decode_data_uri(trimmed) {
                let mime = meta.split(';').next().unwrap_or("").trim();
                if (mime.is_empty() || mime.eq_ignore_ascii_case("text/css"))
                    && let Ok(text) = String::from_utf8(bytes)
                {
                    data_css.push(text);
                }
            }
            continue;
        }
        if let Ok(resolved) = resolve_url(base_url, href)
            && seen_css.insert(resolved.clone())
        {
            css_urls.push(resolved);
        }
    }

    // 2. Collect unique `<img src="...">` and `<object data="...">` image pairs.
    let mut img_tasks: Vec<(String, String)> = Vec::new();
    let mut data_images: Vec<(String, PaintImage)> = Vec::new();
    let mut seen_img: HashSet<String> = HashSet::new();
    for i in 0..parsed.dom.len() {
        if img_tasks.len() + data_images.len() >= MAX_IMAGES {
            break;
        }
        let id = NodeId(i as u32);
        if parsed.dom.kind(id) != NodeKind::Element {
            continue;
        }
        let tag = parsed.dom.tag(id);
        let raw_opt = if tag == TagId::Img {
            parsed.dom.attr_src(id)
        } else if tag == TagId::Object {
            parsed.dom.attr(id, "data")
        } else {
            None
        };
        if let Some(raw_src) = raw_opt {
            let trimmed = raw_src.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.starts_with("data:") {
                if seen_img.insert(raw_src.to_string())
                    && let Some((meta, bytes)) = decode_data_uri(trimmed)
                {
                    let mime = meta.split(';').next().unwrap_or("").trim();
                    if mime.starts_with("image/")
                        && let Ok(decoded) = net::decode_image(&bytes)
                    {
                        data_images.push((
                            raw_src.to_string(),
                            PaintImage {
                                width: decoded.width,
                                height: decoded.height,
                                rgba: decoded.rgba,
                            },
                        ));
                    }
                }
                continue;
            }
            if tag == TagId::Img
                && seen_img.insert(raw_src.to_string())
                && let Ok(resolved) = resolve_url(base_url, trimmed)
            {
                img_tasks.push((raw_src.to_string(), resolved));
            }
        }
    }

    // 2b. Collect unique non-module `<script src="...">` URLs.
    let mut script_urls: Vec<String> = Vec::new();
    let mut seen_scripts: HashSet<String> = HashSet::new();
    for script in &parsed.scripts {
        if script_urls.len() >= MAX_SCRIPTS {
            break;
        }
        if script.is_module {
            continue;
        }
        if let Some(raw_src) = &script.src {
            let trimmed = raw_src.trim();
            if trimmed.is_empty() || trimmed.starts_with("data:") {
                continue;
            }
            if let Ok(resolved) = resolve_url(base_url, trimmed)
                && seen_scripts.insert(resolved.clone())
            {
                script_urls.push(resolved);
            }
        }
    }

    // 3. Fetch stylesheets concurrently (preserving order).
    let css_results: Vec<Mutex<Option<String>>> = (0..css_urls.len())
        .map(|_| Mutex::new(None))
        .collect();
    let next_css = Mutex::new(0usize);

    // 4. Fetch & decode images concurrently.
    let img_results: Mutex<Vec<(String, PaintImage)>> = Mutex::new(Vec::new());
    let next_img = Mutex::new(0usize);

    // 5. Fetch external scripts concurrently.
    let script_results: Mutex<HashMap<String, String>> = Mutex::new(HashMap::new());
    let next_script = Mutex::new(0usize);

    let worker_count = FETCH_WORKERS
        .min(css_urls.len() + img_tasks.len() + script_urls.len())
        .max(1);
    std::thread::scope(|s| {
        for _ in 0..worker_count {
            s.spawn(|| {
                loop {
                    let idx = {
                        let mut guard = next_css.lock().unwrap();
                        if *guard >= css_urls.len() {
                            break;
                        }
                        let i = *guard;
                        *guard += 1;
                        i
                    };
                    let css_url = &css_urls[idx];
                    if let Some(c) = cache
                        && let Some(hit) = c.get_css(css_url)
                    {
                        *css_results[idx].lock().unwrap() = Some(hit);
                        continue;
                    }
                    if let Ok(resp) = client.get(css_url)
                        && resp.status < 400
                    {
                        let body = resp.body_text();
                        if let Some(c) = cache {
                            c.put_css(css_url.clone(), body.clone());
                        }
                        *css_results[idx].lock().unwrap() = Some(body);
                    }
                }
                loop {
                    let idx = {
                        let mut guard = next_img.lock().unwrap();
                        if *guard >= img_tasks.len() {
                            break;
                        }
                        let i = *guard;
                        *guard += 1;
                        i
                    };
                    let (raw_src, resolved) = &img_tasks[idx];
                    if let Ok(decoded) = client.get_image(resolved) {
                        img_results.lock().unwrap().push((
                            raw_src.clone(),
                            PaintImage {
                                width: decoded.width,
                                height: decoded.height,
                                rgba: decoded.rgba,
                            },
                        ));
                    }
                }
                loop {
                    let idx = {
                        let mut guard = next_script.lock().unwrap();
                        if *guard >= script_urls.len() {
                            break;
                        }
                        let i = *guard;
                        *guard += 1;
                        i
                    };
                    let script_url = &script_urls[idx];
                    if let Ok(resp) = client.get(script_url)
                        && resp.status < 400
                    {
                        script_results
                            .lock()
                            .unwrap()
                            .insert(script_url.clone(), resp.body_text());
                    }
                }
            });
        }
    });

    let mut external_css: Vec<String> = Vec::new();
    for (sheet_url, body_opt) in css_urls
        .iter()
        .zip(css_results.into_iter().map(|m| m.into_inner().unwrap()))
    {
        let Some(body) = body_opt else {
            continue;
        };
        // Fetch 1-hop `@import` stylesheets in cascade order (imported sheet precedes importer).
        for import_href in extract_stylesheet_imports(&body, viewport) {
            if seen_css.len() >= MAX_STYLESHEETS {
                break;
            }
            if let Ok(resolved) = resolve_url(sheet_url, &import_href)
                && seen_css.insert(resolved.clone())
            {
                if let Some(c) = cache
                    && let Some(hit) = c.get_css(&resolved)
                {
                    external_css.push(hit);
                    continue;
                }
                if let Ok(resp) = client.get(&resolved)
                    && resp.status < 400
                {
                    let imp_body = resp.body_text();
                    if let Some(c) = cache {
                        c.put_css(resolved, imp_body.clone());
                    }
                    external_css.push(imp_body);
                }
            }
        }
        external_css.push(body);
    }

    // Also resolve any `@import` rules inside inline `<style>` blocks.
    for inline_css in &parsed.inline_styles {
        for import_href in extract_stylesheet_imports(inline_css, viewport) {
            if seen_css.len() >= MAX_STYLESHEETS {
                break;
            }
            if let Ok(resolved) = resolve_url(base_url, &import_href)
                && seen_css.insert(resolved.clone())
            {
                if let Some(c) = cache
                    && let Some(hit) = c.get_css(&resolved)
                {
                    external_css.push(hit);
                    continue;
                }
                if let Ok(resp) = client.get(&resolved)
                    && resp.status < 400
                {
                    let imp_body = resp.body_text();
                    if let Some(c) = cache {
                        c.put_css(resolved, imp_body.clone());
                    }
                    external_css.push(imp_body);
                }
            }
        }
    }

    let mut images = ImageMap::new();
    let mut image_sizes = ImageSizes::new();
    for (raw_src, img) in img_results.into_inner().unwrap().into_iter().chain(data_images) {
        image_sizes.insert(raw_src.clone(), img.width, img.height);
        images.insert(raw_src, img);
    }

    (
        external_css,
        data_css,
        images,
        image_sizes,
        script_results.into_inner().unwrap(),
    )
}
