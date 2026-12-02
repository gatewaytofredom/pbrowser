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

/// External stylesheet group associated with its source `<link>` element (or `None` for `<style>` `@import`s).
#[derive(Debug, Clone)]
pub struct ExternalSheet {
    pub link_sid: Option<u32>,
    pub css_texts: Vec<String>,
}

/// Fetched and parsed page resources kept across re-layouts.
pub struct PageResources {
    pub final_url: String,
    pub base_url: String,
    pub parsed: ParsedDocument,
    pub css_sources: Vec<String>,
    pub external_css_sources: Vec<String>,
    pub external_sheets: Vec<ExternalSheet>,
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
    let ct = resp.content_type.to_ascii_lowercase();
    let parsed = if ct.contains("xhtml+xml") {
        html::parse_xhtml_with_atoms(&html_text, seed_atoms)
    } else {
        parse_html_with_atoms(&html_text, seed_atoms)
    };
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
    let (raw_external_sheets, mut images, mut image_sizes, script_sources) =
        fetch_subresources(client, &parsed, &base_url, viewport, cache);
    let fetch_ms = initial_fetch_ms + sub_start.elapsed().as_secs_f64() * 1000.0;

    // External sheets passed to `JsRuntime::set_style_table_with_sheets` exclude DOM `<style>`
    // blocks (which `DomHost::collect_style_sources` collects live from `dom`) and exclude any
    // initially-`disabled` `<link>` elements.
    let mut external_css_sources: Vec<String> = Vec::new();
    for (link_nid, texts) in &raw_external_sheets {
        if link_nid.is_none_or(|nid| parsed.dom.attr(nid, "disabled").is_none()) {
            external_css_sources.extend(texts.iter().cloned());
        }
    }

    // Active external stylesheets first, then inline `<style>` blocks.
    let mut css_sources = external_css_sources.clone();
    css_sources.extend(parsed.inline_styles.iter().cloned());

    sync_selected_image_srcs(&parsed.dom, viewport.width, &images, &mut image_sizes);

    let style_start = Instant::now();
    let (mut styles, css_stats_opt, parsed_sheets_for_warm) = if let Some(tpl) = template {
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
    let mut style_us = style_start.elapsed().as_micros() as u64;

    if let (Some(tpl), Some(parsed_sheets)) = (template, parsed_sheets_for_warm) {
        tpl.compiled_css
            .warm_compiled(&final_url, &css_sources, &parsed_sheets, viewport);
    }

    fetch_background_images(client, &base_url, &styles, &mut images, &mut image_sizes);

    let fonts = FontSet::global();
    let layout_start = Instant::now();
    let mut layout = layout_document_with_forms(
        &parsed.dom,
        &styles,
        viewport,
        fonts,
        &image_sizes,
        None,
    );
    let mut layout_us = layout_start.elapsed().as_micros() as u64;

    let mut js = JsRuntime::new(&final_url, viewport.width, viewport.height);
    js.set_net_client(client.clone());
    let initial_cookies = client.cookies_for_url(&final_url);
    if !initial_cookies.is_empty() {
        js.seed_cookies(&initial_cookies);
    }
    let external_sheets: Vec<ExternalSheet> = raw_external_sheets
        .into_iter()
        .map(|(link_nid, css_texts)| ExternalSheet {
            link_sid: link_nid.map(|nid| js.intern_node(nid)),
            css_texts,
        })
        .collect();
    let js_external_links = build_js_external_links(&external_sheets);
    js.set_style_table_with_sheets(styles.clone(), external_css_sources.clone());
    js.set_external_style_links(js_external_links.clone());
    install_relayout_hook(&mut js, viewport, &image_sizes);
    js.set_layout_geometry(&layout.node_rects, layout.content_width, layout.content_height);

    let mut refresh_after_dom_change = |js: &mut JsRuntime, dom: &mut DomArena| {
        external_css_sources = collect_active_external_css(dom, js, &external_sheets);
        let mut rebuilt = external_css_sources.clone();
        rebuilt.extend(collect_dom_inline_styles(dom));
        css_sources = rebuilt;
        fetch_missing_dom_images(client, &base_url, dom, &mut images, &mut image_sizes);
        sync_selected_image_srcs(dom, viewport.width, &images, &mut image_sizes);

        let restyle_start = Instant::now();
        let css_refs: Vec<&str> = css_sources.iter().map(String::as_str).collect();
        styles = compute_styles_from_css(
            dom,
            &css_refs,
            viewport,
            InteractionState::default(),
        );
        style_us = restyle_start.elapsed().as_micros() as u64;

        fetch_background_images(client, &base_url, &styles, &mut images, &mut image_sizes);

        let relayout_start = Instant::now();
        layout = layout_document_with_forms(
            dom,
            &styles,
            viewport,
            fonts,
            &image_sizes,
            None,
        );
        layout_us = relayout_start.elapsed().as_micros() as u64;

        js.set_style_table_with_sheets(styles.clone(), external_css_sources.clone());
        js.set_external_style_links(js_external_links.clone());
        install_relayout_hook(js, viewport, &image_sizes);
        js.set_layout_geometry(&layout.node_rects, layout.content_width, layout.content_height);
    };

    let mut fetch_written_script = |url: &str| -> Option<String> {
        client
            .get(url)
            .ok()
            .filter(|r| r.status < 400)
            .map(|r| r.body_text())
    };
    run_page_script_tags(
        &mut js,
        &mut parsed.dom,
        &parsed.scripts,
        &base_url,
        &script_sources,
        &mut fetch_written_script,
    );
    let dcl = js.dispatch_dom_content_loaded(&mut parsed.dom);
    // One coalesced restyle/relayout for everything the scripts and DOMContentLoaded did.
    if dcl.dom_dirty | js.take_dom_dirty() {
        refresh_after_dom_change(&mut js, &mut parsed.dom);
    }
    // Every subresource is fetched synchronously above, so `load` follows immediately.
    let load = js.dispatch_window_load(&mut parsed.dom);
    if load.dom_dirty | js.take_dom_dirty() {
        refresh_after_dom_change(&mut js, &mut parsed.dom);
    }

    for raw_cookie in js.drain_written_cookies() {
        client.set_cookie_from_js(&final_url, &raw_cookie);
    }

    let template_report = match (template, css_stats_opt) {
        (Some(tpl), Some(css_stats)) => {
            let overlap = tpl.tracker.analyze_and_record(&final_url, &parsed.dom);
            Some((css_stats, overlap))
        }
        _ => None,
    };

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
            external_css_sources,
            external_sheets,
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

    let mut css_sources = parsed.inline_styles.clone();
    let viewport = Viewport {
        width: width as f32,
        height: height as f32,
    };

    let style_start = Instant::now();
    let mut styles = {
        let css_refs: Vec<&str> = css_sources.iter().map(String::as_str).collect();
        compute_styles_from_css(
            &parsed.dom,
            &css_refs,
            viewport,
            InteractionState::default(),
        )
    };
    let mut style_us = style_start.elapsed().as_micros() as u64;

    let image_sizes = ImageSizes::new();
    let fonts = FontSet::global();
    let layout_start = Instant::now();
    let mut layout = layout_document_with_forms(
        &parsed.dom,
        &styles,
        viewport,
        fonts,
        &image_sizes,
        None,
    );
    let mut layout_us = layout_start.elapsed().as_micros() as u64;

    let mut js = JsRuntime::new("about:blank", width as f32, height as f32);
    js.set_style_table_with_sheets(styles.clone(), Vec::new());
    install_relayout_hook(&mut js, viewport, &image_sizes);
    js.set_layout_geometry(&layout.node_rects, layout.content_width, layout.content_height);

    let mut refresh_in_memory = |js: &mut JsRuntime, dom: &mut DomArena| {
        css_sources = collect_dom_inline_styles(dom);
        let restyle_start = Instant::now();
        let css_refs: Vec<&str> = css_sources.iter().map(String::as_str).collect();
        styles = compute_styles_from_css(
            dom,
            &css_refs,
            viewport,
            InteractionState::default(),
        );
        style_us = restyle_start.elapsed().as_micros() as u64;

        let relayout_start = Instant::now();
        layout = layout_document_with_forms(
            dom,
            &styles,
            viewport,
            fonts,
            &image_sizes,
            None,
        );
        layout_us = relayout_start.elapsed().as_micros() as u64;

        js.set_style_table_with_sheets(styles.clone(), Vec::new());
        install_relayout_hook(js, viewport, &image_sizes);
        js.set_layout_geometry(&layout.node_rects, layout.content_width, layout.content_height);
    };

    let empty_scripts = HashMap::new();
    run_page_script_tags(
        &mut js,
        &mut parsed.dom,
        &parsed.scripts,
        "about:blank",
        &empty_scripts,
        &mut |_| None,
    );
    let dcl = js.dispatch_dom_content_loaded(&mut parsed.dom);
    if dcl.dom_dirty | js.take_dom_dirty() {
        refresh_in_memory(&mut js, &mut parsed.dom);
    }
    let load = js.dispatch_window_load(&mut parsed.dom);
    if load.dom_dirty | js.take_dom_dirty() {
        refresh_in_memory(&mut js, &mut parsed.dom);
    }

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
            external_css_sources: Vec::new(),
            external_sheets: Vec::new(),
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
        page.resources.external_css_sources = collect_active_external_css(
            &page.resources.parsed.dom,
            &page.js,
            &page.resources.external_sheets,
        );
        let mut rebuilt = page.resources.external_css_sources.clone();
        rebuilt.extend(collect_dom_inline_styles(&page.resources.parsed.dom));
        page.resources.css_sources = rebuilt;
        sync_selected_image_srcs(
            &page.resources.parsed.dom,
            viewport.width,
            &page.resources.images,
            &mut page.resources.image_sizes,
        );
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
        page.js.set_style_table_with_sheets(
            page.styles.clone(),
            page.resources.external_css_sources.clone(),
        );
        page.js
            .set_external_style_links(build_js_external_links(&page.resources.external_sheets));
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
    install_relayout_hook(&mut page.js, viewport, &page.resources.image_sizes);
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

fn collect_dom_inline_styles(dom: &DomArena) -> Vec<String> {
    let mut out = Vec::new();
    let mut skip_until: u32 = 0;
    for i in 0..dom.len() {
        let id = NodeId(i as u32);
        if dom.kind(id) != NodeKind::Element {
            continue;
        }
        let tag = dom.tag(id);
        let sub_end = dom.subtree_end(id);
        if matches!(tag, TagId::Noscript | TagId::Svg) && sub_end > skip_until {
            skip_until = sub_end;
            continue;
        }
        if (i as u32) < skip_until {
            continue;
        }
        if tag == TagId::Style {
            let mut css_text = String::new();
            for child in dom.children(id) {
                if dom.kind(child) == NodeKind::Text {
                    css_text.push_str(dom.text(child));
                }
            }
            if !css_text.is_empty() {
                out.push(css_text);
            }
        }
    }
    out
}

fn sync_selected_image_srcs(
    dom: &DomArena,
    viewport_width: f32,
    images: &ImageMap,
    image_sizes: &mut ImageSizes,
) {
    image_sizes.clear_selected_srcs();
    for i in 0..dom.len() {
        let id = NodeId(i as u32);
        if dom.kind(id) == NodeKind::Element
            && dom.tag(id) == TagId::Img
            && let Some(sel) = html::select_image_src(dom, id, viewport_width, 1.0)
            && images.contains_key(&sel)
            && dom.attr_src(id) != Some(sel.as_str())
        {
            image_sizes.insert_selected_src(id, sel);
        }
    }
}

fn fetch_background_images(
    client: &NetClient,
    base_url: &str,
    styles: &StyleTable,
    images: &mut ImageMap,
    image_sizes: &mut ImageSizes,
) {
    let mut bg_http_fetches: Vec<(String, String)> = Vec::new();
    let mut bg_seen: HashSet<String> = HashSet::new();
    for bg in styles.backgrounds.values() {
        if let css::BackgroundImage::Url(raw_url) = &bg.image {
            let trimmed = raw_url.trim();
            if trimmed.is_empty() || images.contains_key(raw_url.as_ref()) {
                continue;
            }
            if trimmed.starts_with("data:") {
                if let Some((meta, bytes)) = decode_data_uri(trimmed) {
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
                                svg_source: None,
                            },
                        );
                    }
                }
            } else if bg_http_fetches.len() < 16
                && bg_seen.insert(raw_url.to_string())
                && let Ok(resolved) = resolve_url(base_url, trimmed)
            {
                bg_http_fetches.push((raw_url.to_string(), resolved));
            }
        }
    }
    for (raw_key, resolved_url) in bg_http_fetches {
        if let Ok(decoded) = client.get_image(&resolved_url) {
            image_sizes.insert(raw_key.clone(), decoded.width, decoded.height);
            images.insert(
                raw_key,
                PaintImage {
                    width: decoded.width,
                    height: decoded.height,
                    rgba: decoded.rgba,
                    svg_source: decoded.svg_source,
                },
            );
        }
    }
}

fn collect_active_external_css(
    dom: &DomArena,
    js: &JsRuntime,
    external_sheets: &[ExternalSheet],
) -> Vec<String> {
    let mut out = Vec::new();
    for sheet in external_sheets {
        if js.is_link_active(dom, sheet.link_sid) {
            out.extend(sheet.css_texts.iter().cloned());
        }
    }
    out
}

pub(crate) fn build_js_external_links(
    external_sheets: &[ExternalSheet],
) -> Vec<(Option<u32>, Vec<String>)> {
    external_sheets
        .iter()
        .map(|s| (s.link_sid, s.css_texts.clone()))
        .collect()
}

pub(crate) fn install_relayout_hook(
    js: &mut JsRuntime,
    viewport: Viewport,
    image_sizes: &ImageSizes,
) {
    let hook_images = image_sizes.clone();
    js.set_relayout_hook(move |dom, styles| {
        let layout = layout_document_with_forms(
            dom,
            styles,
            viewport,
            FontSet::global(),
            &hook_images,
            None,
        );
        (
            layout.node_rects,
            layout.content_width,
            layout.content_height,
        )
    });
}

/// Nesting limit for scripts inserted by `document.write` from other scripts.
const MAX_WRITTEN_SCRIPT_DEPTH: u32 = 16;

fn run_page_script_tags(
    js: &mut JsRuntime,
    dom: &mut DomArena,
    scripts: &[ScriptTag],
    base_url: &str,
    script_sources: &HashMap<String, String>,
    fetch_script: &mut dyn FnMut(&str) -> Option<String>,
) {
    // Map each extracted `ScriptTag` (document order) to its `<script>` element through stable
    // handles: `document.write` splices shift raw `NodeId`s of every later script.
    let script_sids: Vec<u32> = dom
        .descendants(NodeId::ROOT)
        .filter(|&nid| dom.kind(nid) == NodeKind::Element && dom.tag(nid) == TagId::Script)
        .collect::<Vec<_>>()
        .into_iter()
        .map(|nid| js.stable_id(nid))
        .collect();

    // Execute non-module scripts in document order: non-deferred first, then `defer`.
    // No per-script restyle/relayout: the bridge recomputes style and geometry lazily when a
    // script actually reads them, and the caller refreshes the page once after this loop.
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
                let cur_node = script_sids
                    .get(idx)
                    .and_then(|&sid| js.resolve_stable(sid))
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
                run_parser_script(js, dom, cur_node, src, base_url, script_sources, fetch_script, 0);
            }
        }
    }
    // Parsing is over: from now on `document.write` must not touch the loaded document.
    js.close_document_stream();
}

/// Runs one parser-inserted script with an open `document.write` stream, then immediately
/// runs any `<script>` elements it wrote (in order, recursively), as the HTML parser would.
#[allow(clippy::too_many_arguments)]
fn run_parser_script(
    js: &mut JsRuntime,
    dom: &mut DomArena,
    node: Option<NodeId>,
    src: &str,
    base_url: &str,
    script_sources: &HashMap<String, String>,
    fetch_script: &mut dyn FnMut(&str) -> Option<String>,
    depth: u32,
) {
    js.begin_page_script(node);
    if let Err(err) = js.exec_script(dom, src) {
        eprintln!("[js] script error: {err}");
    }
    js.end_page_script(dom);

    let written: Vec<u32> = js
        .take_written_scripts()
        .into_iter()
        .map(|n| js.stable_id(n))
        .collect();
    if written.is_empty() || depth >= MAX_WRITTEN_SCRIPT_DEPTH {
        return;
    }
    for sid in written {
        let Some(n) = js.resolve_stable(sid).filter(|n| n.index() < dom.len()) else {
            continue;
        };
        let source = match dom.attr_src(n).map(str::trim) {
            Some(raw) if !raw.is_empty() && !raw.starts_with("data:") => resolve_url(base_url, raw)
                .ok()
                .and_then(|url| script_sources.get(&url).cloned().or_else(|| fetch_script(&url))),
            Some(_) => None,
            None => {
                let text: String = dom
                    .children(n)
                    .filter(|&c| dom.kind(c) == NodeKind::Text)
                    .map(|c| dom.text(c))
                    .collect();
                (!text.trim().is_empty()).then_some(text)
            }
        };
        if let Some(code) = source {
            run_parser_script(js, dom, Some(n), &code, base_url, script_sources, fetch_script, depth + 1);
        }
    }
}

/// Fetches `<img>` elements present in `dom` but not yet in `images` (e.g. markup produced by
/// `document.write` or DOM APIs) in one parallel batch, mirroring `fetch_subresources`.
fn fetch_missing_dom_images(
    client: &NetClient,
    base_url: &str,
    dom: &DomArena,
    images: &mut ImageMap,
    image_sizes: &mut ImageSizes,
) {
    let mut seen: HashSet<&str> = HashSet::new();
    let tasks: Vec<(String, String)> = dom
        .descendants(NodeId::ROOT)
        .filter(|&n| dom.kind(n) == NodeKind::Element && dom.tag(n) == TagId::Img)
        .filter_map(|n| dom.attr_src(n))
        .filter(|raw| {
            let t = raw.trim();
            !t.is_empty() && !t.starts_with("data:") && !images.contains_key(*raw) && seen.insert(raw)
        })
        .take(MAX_IMAGES)
        .filter_map(|raw| resolve_url(base_url, raw.trim()).ok().map(|u| (raw.to_string(), u)))
        .collect();
    if tasks.is_empty() {
        return;
    }
    let next = Mutex::new(0usize);
    let results: Mutex<Vec<(String, PaintImage)>> = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..FETCH_WORKERS.min(tasks.len()) {
            s.spawn(|| {
                loop {
                    let idx = {
                        let mut g = next.lock().unwrap();
                        if *g >= tasks.len() {
                            break;
                        }
                        *g += 1;
                        *g - 1
                    };
                    let (raw, url) = &tasks[idx];
                    if let Ok(decoded) = client.get_image(url) {
                        results.lock().unwrap().push((
                            raw.clone(),
                            PaintImage {
                                width: decoded.width,
                                height: decoded.height,
                                rgba: decoded.rgba,
                                svg_source: decoded.svg_source,
                            },
                        ));
                    }
                }
            });
        }
    });
    for (raw, img) in results.into_inner().unwrap() {
        image_sizes.insert(raw.clone(), img.width, img.height);
        images.insert(raw, img);
    }
}

pub(crate) fn percent_decode_bytes(input: &str) -> Vec<u8> {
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

enum CollectedLinkSource {
    Data {
        link_node: NodeId,
        css_text: String,
    },
    Http {
        link_node: NodeId,
        url: String,
    },
}

fn fetch_subresources(
    client: &NetClient,
    parsed: &ParsedDocument,
    base_url: &str,
    viewport: Viewport,
    cache: Option<&PrefetchCache>,
) -> (
    Vec<(Option<NodeId>, Vec<String>)>,
    ImageMap,
    ImageSizes,
    HashMap<String, String>,
) {
    // 1. Collect stylesheet `<link>` nodes from the DOM (including initially-disabled links so
    //    `link.disabled = false` works later, while skipping `<noscript>`, `<svg>`, and `media="print"`).
    let mut link_sources: Vec<CollectedLinkSource> = Vec::new();
    let mut css_urls: Vec<String> = Vec::new();
    let mut seen_css: HashSet<String> = HashSet::new();
    let mut skip_until: u32 = 0;
    for i in 0..parsed.dom.len() {
        let id = NodeId(i as u32);
        if parsed.dom.kind(id) != NodeKind::Element {
            continue;
        }
        let tag = parsed.dom.tag(id);
        let sub_end = parsed.dom.subtree_end(id);
        if matches!(tag, TagId::Noscript | TagId::Svg) && sub_end > skip_until {
            skip_until = sub_end;
            continue;
        }
        if (i as u32) < skip_until {
            continue;
        }
        if tag != TagId::Link {
            continue;
        }
        if link_sources.len() >= MAX_STYLESHEETS {
            break;
        }
        let is_stylesheet = parsed.dom.attr(id, "rel").is_some_and(|v| {
            let mut has_stylesheet = false;
            let mut is_alternate = false;
            for tok in v.split_ascii_whitespace() {
                if tok.eq_ignore_ascii_case("stylesheet") {
                    has_stylesheet = true;
                } else if tok.eq_ignore_ascii_case("alternate") {
                    is_alternate = true;
                }
            }
            has_stylesheet && !is_alternate
        });
        let is_print_only = parsed
            .dom
            .attr(id, "media")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("print"));
        if !is_stylesheet || is_print_only {
            continue;
        }
        let Some(href) = parsed.dom.attr(id, "href") else {
            continue;
        };
        let trimmed = href.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("data:") {
            if let Some((meta, bytes)) = decode_data_uri(trimmed) {
                let mime = meta.split(';').next().unwrap_or("").trim();
                if (mime.is_empty() || mime.eq_ignore_ascii_case("text/css"))
                    && let Ok(text) = String::from_utf8(bytes)
                {
                    link_sources.push(CollectedLinkSource::Data {
                        link_node: id,
                        css_text: text,
                    });
                }
            }
            continue;
        }
        if let Ok(resolved) = resolve_url(base_url, href) {
            if seen_css.insert(resolved.clone()) {
                css_urls.push(resolved.clone());
            }
            link_sources.push(CollectedLinkSource::Http {
                link_node: id,
                url: resolved,
            });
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
            html::select_image_src(&parsed.dom, id, viewport.width, 1.0)
        } else if tag == TagId::Object {
            parsed.dom.attr(id, "data").map(str::to_string)
        } else {
            None
        };
        if let Some(raw_src) = raw_opt {
            let trimmed = raw_src.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.starts_with("data:") {
                if seen_img.insert(raw_src.clone())
                    && let Some((meta, bytes)) = decode_data_uri(trimmed)
                {
                    let mime = meta.split(';').next().unwrap_or("").trim();
                    if mime.starts_with("image/")
                        && let Ok(decoded) = net::decode_image(&bytes)
                    {
                        data_images.push((
                            raw_src,
                            PaintImage {
                                width: decoded.width,
                                height: decoded.height,
                                rgba: decoded.rgba,
                                svg_source: None,
                            },
                        ));
                    }
                }
                continue;
            }
            if tag == TagId::Img
                && seen_img.insert(raw_src.clone())
                && let Ok(resolved) = resolve_url(base_url, trimmed)
            {
                img_tasks.push((raw_src, resolved));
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
                                svg_source: decoded.svg_source,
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

    let mut fetched_by_url: HashMap<String, Vec<String>> = HashMap::new();
    for (sheet_url, body_opt) in css_urls
        .iter()
        .zip(css_results.into_iter().map(|m| m.into_inner().unwrap()))
    {
        let Some(body) = body_opt else {
            continue;
        };
        let mut group = Vec::new();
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
                    group.push(hit);
                    continue;
                }
                if let Ok(resp) = client.get(&resolved)
                    && resp.status < 400
                {
                    let imp_body = rewrite_css_relative_urls(&resp.body_text(), &resolved);
                    if let Some(c) = cache {
                        c.put_css(resolved, imp_body.clone());
                    }
                    group.push(imp_body);
                }
            }
        }
        group.push(rewrite_css_relative_urls(&body, sheet_url));
        fetched_by_url.insert(sheet_url.clone(), group);
    }

    let mut raw_external_sheets: Vec<(Option<NodeId>, Vec<String>)> = Vec::new();
    for src in link_sources {
        match src {
            CollectedLinkSource::Data {
                link_node,
                css_text,
            } => {
                raw_external_sheets.push((Some(link_node), vec![css_text]));
            }
            CollectedLinkSource::Http { link_node, url } => {
                if let Some(texts) = fetched_by_url.get(&url) {
                    raw_external_sheets.push((Some(link_node), texts.clone()));
                }
            }
        }
    }

    // Also resolve any `@import` rules inside inline `<style>` blocks.
    let mut style_imports: Vec<String> = Vec::new();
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
                    style_imports.push(hit);
                    continue;
                }
                if let Ok(resp) = client.get(&resolved)
                    && resp.status < 400
                {
                    let imp_body = rewrite_css_relative_urls(&resp.body_text(), &resolved);
                    if let Some(c) = cache {
                        c.put_css(resolved, imp_body.clone());
                    }
                    style_imports.push(imp_body);
                }
            }
        }
    }
    if !style_imports.is_empty() {
        raw_external_sheets.push((None, style_imports));
    }

    let mut images = ImageMap::new();
    let mut image_sizes = ImageSizes::new();
    for (raw_src, img) in img_results.into_inner().unwrap().into_iter().chain(data_images) {
        image_sizes.insert(raw_src.clone(), img.width, img.height);
        images.insert(raw_src, img);
    }

    (
        raw_external_sheets,
        images,
        image_sizes,
        script_results.into_inner().unwrap(),
    )
}

/// Rewrites relative `url(...)` references inside an external stylesheet so
/// they are resolved against `sheet_url` (per CSS Values & Units §4.5) rather
/// than the document's `base_url` when later fetched during style/paint.
fn rewrite_css_relative_urls(css: &str, sheet_url: &str) -> String {
    let bytes = css.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        // Look for ASCII case-insensitive `url(` not preceded by an identifier char.
        if i + 4 <= len
            && bytes[i..i + 4].eq_ignore_ascii_case(b"url(")
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'-' || bytes[i - 1] == b'_'))
        {
            let mut j = i + 4;
            while j < len && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < len {
                let (raw_start, raw_end, close_pos) = if bytes[j] == b'"' || bytes[j] == b'\'' {
                    let q = bytes[j];
                    let start = j + 1;
                    let mut k = start;
                    while k < len && bytes[k] != q {
                        if bytes[k] == b'\\' && k + 1 < len {
                            k += 2;
                        } else {
                            k += 1;
                        }
                    }
                    let end = k;
                    if k < len && bytes[k] == q {
                        k += 1;
                    }
                    while k < len && bytes[k].is_ascii_whitespace() {
                        k += 1;
                    }
                    if k < len && bytes[k] == b')' {
                        (start, end, Some(k))
                    } else {
                        (start, end, None)
                    }
                } else {
                    let start = j;
                    let mut k = start;
                    while k < len && bytes[k] != b')' {
                        k += 1;
                    }
                    if k < len && bytes[k] == b')' {
                        (start, k, Some(k))
                    } else {
                        (start, k, None)
                    }
                };

                if let Some(close) = close_pos {
                    let raw = css[raw_start..raw_end].trim();
                    let lower = raw.to_ascii_lowercase();
                    let skip = raw.is_empty()
                        || lower.starts_with("http://")
                        || lower.starts_with("https://")
                        || lower.starts_with("data:")
                        || lower.starts_with("blob:")
                        || lower.starts_with("about:")
                        || raw.starts_with('#');
                    if !skip && let Ok(resolved) = resolve_url(sheet_url, raw) {
                        out.push_str("url(\"");
                        out.push_str(&resolved);
                        out.push_str("\")");
                        i = close + 1;
                        continue;
                    }
                    out.push_str(&css[i..=close]);
                    i = close + 1;
                    continue;
                }
            }
        }
        let ch = css[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}
