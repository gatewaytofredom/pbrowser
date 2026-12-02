//! Interactive desktop window using `winit` + `softbuffer`.

use std::num::NonZeroU32;
use std::rc::Rc;
use std::time::{Duration, Instant};

use core_arena::{NodeId, NodeKind};
use css::InteractionState;
use layout::{FontId, FontSet, HitKind};
use net::{NetClient, resolve_url};
use paint::{
    ClipRect, Framebuffer, GlyphCache, PaintOptions, ScaledImageCache, StrokeStyle,
    paint_display_list, paint_display_list_cached,
};
use softbuffer::{Context, Surface};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{Window, WindowId};

use crate::bfcache::{
    BACK_BUTTON_FUNNEL, BackButtonMotorPredictor, BfCache, BfEntry, PreMaterializedFrame,
};
use crate::cli::normalize_url;
use crate::liquid_resize::{
    BreakpointTracker, LiquidResizeCache, PreLaidOutVariant, read_memory_pressure,
};
use crate::pipeline::{
    LoadedPage, build_form_submission, load_html_in_memory, load_url_cached, relayout_page,
    submit_form,
};
use crate::prefetch::{
    CursorPredictor, LinkTarget, PREFETCH_CONFIDENCE_THRESHOLD, PrefetchCache, PredictionFrame,
    extract_link_targets,
};
use crate::scroll::{ScrollController, ScrollMode};
use crate::template::{TemplateEngine, format_debug_report};
use crate::text_edit::{TextField, read_clipboard, write_clipboard};

const CHROME_HEIGHT: u32 = 40;
const STATUS_HEIGHT: u32 = 22;
const URL_BOX_X: f32 = 112.0;
const URL_TEXT_PAD_X: f32 = 8.0;
const URL_FONT_SIZE: f32 = 14.0;
const SCROLL_BTN_W: f32 = 66.0;
const SCROLL_BTN_GAP: f32 = 8.0;
/// ~120 Hz animation tick interval while smooth scroll is active (0% CPU when idle).
const ANIM_FRAME_INTERVAL: Duration = Duration::from_millis(8);

/// Visual telemetry state for `--debug-prefetch` overlay rendering.
#[derive(Clone, Debug)]
struct PrefetchDebugVisual {
    frame: PredictionFrame,
    locked: bool,
    updated_at: Instant,
}

struct BrowserApp {
    client: NetClient,
    width: u32,
    height: u32,
    initial_url: String,

    window: Option<Rc<Window>>,
    surface: Option<Surface<Rc<Window>, Rc<Window>>>,
    surface_size: (u32, u32),
    needs_redraw: bool,

    page: LoadedPage,
    link_targets: Vec<LinkTarget>,
    history: Vec<String>,
    history_idx: usize,

    scroll: ScrollController,
    prefetch_cache: PrefetchCache,
    template_engine: TemplateEngine,
    bfcache: BfCache,
    liquid_resize: LiquidResizeCache,
    breakpoints: BreakpointTracker,
    back_motor_predictor: BackButtonMotorPredictor,
    premat_back: Option<PreMaterializedFrame>,
    skip_next_viewport_paint: bool,
    last_nav_bfcache_hit: bool,
    last_nav_premat_hit: bool,
    predictor: CursorPredictor,
    last_nav_prefetch_hit: bool,
    debug_prefetch: bool,
    debug_template: bool,
    prefetch_visual: Option<PrefetchDebugVisual>,
    url_field: TextField,
    url_focused: bool,
    url_dragging: bool,
    modifiers: ModifiersState,
    focused_control: Option<NodeId>,
    hover_status: Option<String>,
    cursor_pos: (f32, f32),

    fb: Framebuffer,
    glyph_cache: GlyphCache,
    scaled_images: ScaledImageCache,
    last_painted_scroll_y: Option<f32>,
    /// Viewport-relative bounds of each `position: fixed` layer (empty if none).
    fixed_bounds: Vec<ClipRect>,
}

impl BrowserApp {
    fn new(
        initial_url: String,
        width: u32,
        height: u32,
        debug_prefetch: bool,
        debug_template: bool,
    ) -> Self {
        let client = NetClient::new();
        let prefetch_cache = PrefetchCache::new();
        let template_engine = TemplateEngine::new();
        let vp_h = viewport_height(height);
        let (mut page, hit) = match load_url_cached(
            &client,
            &initial_url,
            width,
            vp_h,
            &prefetch_cache,
            Some(&template_engine),
        ) {
            Ok(p) => p,
            Err(e) => (error_page(&initial_url, &e, width, vp_h), false),
        };
        if debug_template
            && let Some((ref css_stats, ref overlap)) = page.template_report
        {
            eprintln!(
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
        let mut final_url = page.resources.final_url.clone();
        if let Some((_, frag)) = initial_url.split_once('#')
            && !final_url.contains('#')
        {
            final_url = format!("{final_url}#{frag}");
            page.resources.final_url = final_url.clone();
        }
        let link_targets = extract_link_targets(
            &page.resources.parsed.dom,
            &page.layout,
            &page.resources.base_url,
        );
        let fixed_bounds = paint::fixed_layer_bounds(&page.layout, width as f32);
        let mut app = Self {
            client,
            width,
            height,
            initial_url,
            window: None,
            surface: None,
            surface_size: (0, 0),
            needs_redraw: true,
            page,
            link_targets,
            history: vec![final_url.clone()],
            history_idx: 0,
            scroll: ScrollController::new(ScrollMode::Smooth),
            prefetch_cache,
            template_engine,
            bfcache: BfCache::default(),
            liquid_resize: LiquidResizeCache::new(),
            breakpoints: BreakpointTracker::new((1920, 1080), CHROME_HEIGHT + STATUS_HEIGHT),
            back_motor_predictor: BackButtonMotorPredictor::new(),
            premat_back: None,
            skip_next_viewport_paint: false,
            last_nav_bfcache_hit: false,
            last_nav_premat_hit: false,
            predictor: CursorPredictor::new(),
            last_nav_prefetch_hit: hit,
            debug_prefetch,
            debug_template,
            prefetch_visual: None,
            url_field: TextField::new(final_url.clone()),
            url_focused: false,
            url_dragging: false,
            modifiers: ModifiersState::empty(),
            focused_control: None,
            hover_status: None,
            cursor_pos: (0.0, 0.0),
            fb: Framebuffer::new(width, height, [255, 255, 255, 255]),
            glyph_cache: GlyphCache::new(),
            scaled_images: ScaledImageCache::new(),
            last_painted_scroll_y: None,
            fixed_bounds,
        };
        app.scroll_to_url_fragment(&final_url);
        app
    }

    fn on_page_or_layout_changed(&mut self, clear_scaled_images: bool) {
        self.last_painted_scroll_y = None;
        self.fixed_bounds = paint::fixed_layer_bounds(&self.page.layout, self.width as f32);
        if clear_scaled_images {
            self.scaled_images.clear();
        }
    }

    fn request_redraw(&mut self) {
        self.needs_redraw = true;
        if let Some(win) = &self.window {
            win.request_redraw();
        }
    }

    fn scroll_btn_x(&self) -> f32 {
        (self.width as f32 - 12.0 - SCROLL_BTN_W).max(URL_BOX_X + 48.0)
    }

    fn url_box_width(&self) -> f32 {
        (self.scroll_btn_x() - SCROLL_BTN_GAP - URL_BOX_X).max(40.0)
    }

    fn url_text_visible_width(&self) -> f32 {
        (self.url_box_width() - URL_TEXT_PAD_X * 2.0).max(16.0)
    }

    fn navigate(&mut self, raw_url: &str, push_history: bool) {
        if let Some(code) = javascript_url_body(raw_url) {
            self.run_javascript_url(&code);
            return;
        }
        self.navigate_with_redirects(raw_url, push_history, 0);
    }

    /// Executes a `javascript:` URL in the current page instead of navigating (HTML §7.4.2.3,
    /// minus the "replace document with the result string" step, which no modern site relies on).
    fn run_javascript_url(&mut self, code: &str) {
        if let Err(err) = self
            .page
            .js
            .exec_script(&mut self.page.resources.parsed.dom, code)
        {
            eprintln!("[js] javascript: URL error: {err}");
        }
        let dirty = self.page.js.take_dom_dirty();
        self.apply_js_dom_mutation(dirty);
    }

    /// Follows a clicked link after its `click` handlers ran: runs `javascript:` URLs in-page,
    /// handles same-document fragments, and otherwise navigates, unless a handler already
    /// navigated or submitted a form (which would otherwise navigate twice).
    fn follow_link(&mut self, href: &str, dom_dirty: bool) {
        if let Some(code) = javascript_url_body(href) {
            if !self.apply_js_dom_mutation(dom_dirty) {
                self.run_javascript_url(&code);
            }
            return;
        }
        let Ok(resolved) = resolve_url(&self.page.resources.base_url, href) else {
            self.apply_js_dom_mutation(dom_dirty);
            return;
        };
        if is_same_document_hash_nav(&self.page.resources.final_url, &resolved) {
            self.navigate_same_document_hash(&resolved, dom_dirty, true);
        } else if !self.apply_js_dom_mutation(dom_dirty) {
            self.navigate(&resolved, true);
        }
    }

    fn navigate_with_redirects(&mut self, raw_url: &str, push_history: bool, redirect_depth: u8) {
        let normalized = normalize_url(raw_url);
        if is_same_document_hash_nav(&self.page.resources.final_url, &normalized) {
            self.navigate_same_document_hash(&normalized, false, push_history);
            return;
        }
        let vp_h = viewport_height(self.height);
        let (mut page, hit) = match load_url_cached(
            &self.client,
            &normalized,
            self.width,
            vp_h,
            &self.prefetch_cache,
            Some(&self.template_engine),
        ) {
            Ok(p) => p,
            Err(e) => (error_page(&normalized, &e, self.width, vp_h), false),
        };
        if let Some((_, frag)) = normalized.split_once('#')
            && !page.resources.final_url.contains('#')
        {
            page.resources.final_url = format!("{}#{frag}", page.resources.final_url);
        }
        // Follow immediate JS `location.href` / `<meta http-equiv="refresh" content="0;url=...">` redirects.
        if redirect_depth < 4 {
            let pending_redirect = page.js.take_pending_navigation().or_else(|| {
                page.resources
                    .parsed
                    .meta_refresh
                    .as_ref()
                    .filter(|(delay, _)| *delay == 0)
                    .map(|(_, url)| url.clone())
            });
            if let Some(target) = pending_redirect
                && let Ok(resolved) = resolve_url(&page.resources.base_url, &target)
                && resolved != page.resources.final_url
            {
                self.navigate_with_redirects(&resolved, push_history, redirect_depth + 1);
                return;
            }
        }
        if self.debug_template
            && let Some((ref css_stats, ref overlap)) = page.template_report
        {
            eprintln!(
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
        let final_url = page.resources.final_url.clone();
        if push_history {
            let old_idx = self.history_idx;
            let old_scroll = self.scroll.scroll_y();
            let old_vp = (self.width, vp_h);
            let old_links = std::mem::take(&mut self.link_targets);
            let old_page = std::mem::replace(&mut self.page, page);
            self.bfcache
                .store(old_idx, BfEntry::new(old_page, old_scroll, old_links, old_vp));
            self.bfcache.truncate_after(old_idx);
        } else {
            self.page = page;
        }
        self.link_targets = extract_link_targets(
            &self.page.resources.parsed.dom,
            &self.page.layout,
            &self.page.resources.base_url,
        );
        self.last_nav_prefetch_hit = hit;
        self.last_nav_bfcache_hit = false;
        self.last_nav_premat_hit = false;
        self.premat_back = None;
        self.back_motor_predictor.reset();
        self.scroll.reset();
        self.on_page_or_layout_changed(true);
        self.scroll_to_url_fragment(&final_url);
        self.predictor.reset();
        self.prefetch_visual = None;
        self.url_field.set_text(final_url.clone());
        self.url_focused = false;
        self.url_dragging = false;
        self.focused_control = None;
        self.hover_status = None;

        if push_history {
            if self.history_idx + 1 < self.history.len() {
                self.history.truncate(self.history_idx + 1);
            }
            if self.history.last().map(String::as_str) != Some(final_url.as_str()) {
                self.history.push(final_url);
                self.history_idx = self.history.len() - 1;
            }
        }
        self.update_window_title();
        self.schedule_liquid_resize();
    }

    fn schedule_liquid_resize(&mut self) {
        let vp_h = viewport_height(self.height);
        self.breakpoints.record_observed(self.width, vp_h);
        if !self.page.form_values.is_empty() {
            self.liquid_resize.invalidate();
            return;
        }
        let budget = read_memory_pressure().max_variants();
        let candidates = self
            .breakpoints
            .candidate_breakpoints((self.width, vp_h), budget);
        self.liquid_resize.schedule_prelayout(
            self.page.resources.parsed.dom.clone(),
            self.page.resources.css_sources.clone(),
            self.page.resources.image_sizes.clone(),
            self.page.resources.base_url.clone(),
            candidates,
            self.debug_template || self.debug_prefetch,
        );
    }

    fn restore_from_bfcache(&mut self, target_idx: usize) -> bool {
        let Some(mut entry) = self.bfcache.take(target_idx) else {
            return false;
        };
        let vp_h = viewport_height(self.height);
        let old_idx = self.history_idx;
        let old_scroll = self.scroll.scroll_y();
        let old_links = std::mem::take(&mut self.link_targets);
        let old_page = std::mem::replace(&mut self.page, entry.page);
        self.bfcache.store(
            old_idx,
            BfEntry::new(old_page, old_scroll, old_links, (self.width, vp_h)),
        );

        let mut premat_hit = false;
        if entry.viewport_size != (self.width, vp_h) {
            relayout_page(
                &mut self.page,
                self.width,
                vp_h,
                InteractionState::default(),
                true,
            );
            entry.link_targets = extract_link_targets(
                &self.page.resources.parsed.dom,
                &self.page.layout,
                &self.page.resources.base_url,
            );
        } else if let Some(premat) = self.premat_back.take()
            && premat.history_idx == target_idx
            && premat.width == self.width
            && premat.height == self.height
            && (premat.scroll_y - entry.scroll_y).abs() < 0.5
        {
            self.fb = premat.fb;
            self.skip_next_viewport_paint = true;
            premat_hit = true;
            if self.debug_prefetch || self.debug_template {
                eprintln!(
                    "[bfcache:swap] instant pre-materialized frame swap for history_idx={} ({})",
                    target_idx, entry.url
                );
            }
        }

        self.link_targets = entry.link_targets;
        self.history_idx = target_idx;
        self.on_page_or_layout_changed(true);
        self.scroll.reset();
        let max_s = self.max_scroll();
        self.scroll.set_scroll_y(entry.scroll_y.clamp(0.0, max_s));
        self.predictor.reset();
        self.back_motor_predictor.reset();
        self.prefetch_visual = None;
        self.premat_back = None;
        self.last_nav_prefetch_hit = false;
        self.last_nav_bfcache_hit = true;
        self.last_nav_premat_hit = premat_hit;
        self.url_field.set_text(entry.url);
        self.url_focused = false;
        self.url_dragging = false;
        self.focused_control = None;
        self.hover_status = None;
        self.update_window_title();
        self.schedule_liquid_resize();
        true
    }

    fn maybe_prematerialize_back(&mut self, x: f32, y: f32, now: Instant) {
        if self.history_idx == 0 {
            return;
        }
        let target_idx = self.history_idx - 1;
        if let Some(ref existing) = self.premat_back
            && existing.history_idx == target_idx
            && existing.width == self.width
            && existing.height == self.height
        {
            return;
        }
        let Some(tta_ms) = self
            .back_motor_predictor
            .update(x, y, now, BACK_BUTTON_FUNNEL)
        else {
            return;
        };
        let vp_h = viewport_height(self.height);
        let Some(entry) = self.bfcache.get(target_idx) else {
            return;
        };
        if entry.viewport_size != (self.width, vp_h) {
            return;
        }

        let t0 = Instant::now();
        let mut fb = Framebuffer::new(self.width, self.height, [255, 255, 255, 255]);
        let fonts = FontSet::global();
        let vp_clip = ClipRect::new(
            0,
            CHROME_HEIGHT as i32,
            self.width as i32,
            (CHROME_HEIGHT + vp_h) as i32,
        );
        paint_display_list(
            &mut fb,
            &entry.page.layout,
            fonts,
            &entry.page.resources.images,
            &mut self.glyph_cache,
            PaintOptions {
                scroll_x: 0.0,
                scroll_y: entry.scroll_y,
                viewport_offset_x: 0.0,
                viewport_offset_y: CHROME_HEIGHT as f32,
                viewport_clip: Some(vp_clip),
                focused_rect: None,
            },
        );
        let paint_us = t0.elapsed().as_micros() as u64;
        if self.debug_prefetch || self.debug_template {
            eprintln!(
                "[bfcache:premat] tta={:.0}ms paint={}us history_idx={} {}",
                tta_ms, paint_us, target_idx, entry.url
            );
        }
        self.premat_back = Some(PreMaterializedFrame {
            history_idx: target_idx,
            width: self.width,
            height: self.height,
            scroll_y: entry.scroll_y,
            fb,
            paint_us,
        });
    }

    fn scroll_to_url_fragment(&mut self, url: &str) -> bool {
        let Some((_, frag)) = url.split_once('#') else {
            return false;
        };
        if let Some(target_y) = find_fragment_target_y(
            &self.page.resources.parsed.dom,
            &self.page.layout,
            frag,
        ) {
            let max_s = self.max_scroll();
            self.scroll.set_scroll_y(target_y.clamp(0.0, max_s));
            self.request_redraw();
            true
        } else {
            false
        }
    }

    fn navigate_same_document_hash(
        &mut self,
        resolved: &str,
        click_dirty: bool,
        push_history: bool,
    ) {
        let changed = self.page.resources.final_url != resolved;
        self.page.resources.final_url = resolved.to_string();
        self.url_field.set_text(resolved.to_string());
        self.url_focused = false;
        self.url_dragging = false;
        if push_history && changed {
            if self.history_idx + 1 < self.history.len() {
                self.history.truncate(self.history_idx + 1);
            }
            if self.history.last().map(String::as_str) != Some(resolved) {
                self.history.push(resolved.to_string());
                self.history_idx = self.history.len() - 1;
            }
        }
        let hash_res = self
            .page
            .js
            .dispatch_hashchange(&mut self.page.resources.parsed.dom, resolved);
        self.apply_js_dom_mutation(click_dirty || hash_res.dom_dirty);
        self.scroll_to_url_fragment(resolved);
    }

    fn go_back(&mut self) {
        if self.history_idx > 0 {
            let target_idx = self.history_idx - 1;
            if self.restore_from_bfcache(target_idx) {
                return;
            }
            let url = self.history[target_idx].clone();
            if same_document_base(&self.page.resources.final_url, &url) {
                self.history_idx = target_idx;
                self.page.resources.final_url = url.clone();
                self.url_field.set_text(url.clone());
                if !self.scroll_to_url_fragment(&url) {
                    self.scroll.set_scroll_y(0.0);
                    self.request_redraw();
                }
                return;
            }
            self.history_idx = target_idx;
            self.navigate(&url, false);
        }
    }

    fn go_forward(&mut self) {
        if self.history_idx + 1 < self.history.len() {
            let target_idx = self.history_idx + 1;
            if self.restore_from_bfcache(target_idx) {
                return;
            }
            let url = self.history[target_idx].clone();
            if same_document_base(&self.page.resources.final_url, &url) {
                self.history_idx = target_idx;
                self.page.resources.final_url = url.clone();
                self.url_field.set_text(url.clone());
                if !self.scroll_to_url_fragment(&url) {
                    self.scroll.set_scroll_y(0.0);
                    self.request_redraw();
                }
                return;
            }
            self.history_idx = target_idx;
            self.navigate(&url, false);
        }
    }

    fn reload(&mut self) {
        let url = self.page.resources.final_url.clone();
        self.navigate(&url, false);
    }

    fn submit_active_form(&mut self, control_id: NodeId) {
        let Some(sub) = build_form_submission(
            &self.page.resources.parsed.dom,
            control_id,
            &self.page.form_values,
            &self.page.resources.base_url,
        ) else {
            return;
        };
        let vp_h = viewport_height(self.height);
        let page = match submit_form(&self.client, &sub, self.width, vp_h) {
            Ok(p) => p,
            Err(e) => error_page(&sub.action_url, &e, self.width, vp_h),
        };
        let final_url = page.resources.final_url.clone();
        self.link_targets = extract_link_targets(
            &page.resources.parsed.dom,
            &page.layout,
            &page.resources.base_url,
        );
        self.page = page;
        self.on_page_or_layout_changed(true);
        self.scroll.reset();
        self.url_field.set_text(final_url.clone());
        self.url_focused = false;
        self.url_dragging = false;
        self.focused_control = None;
        self.hover_status = None;

        if self.history_idx + 1 < self.history.len() {
            self.history.truncate(self.history_idx + 1);
        }
        self.history.push(final_url);
        self.history_idx = self.history.len() - 1;
        self.update_window_title();
    }

    fn update_window_title(&self) {
        if let Some(win) = &self.window {
            let title = &self.page.resources.parsed.title;
            if title.is_empty() {
                win.set_title(&format!("pbrowser - {}", self.page.resources.final_url));
            } else {
                win.set_title(&format!("{title} - pbrowser"));
            }
        }
    }

    fn max_scroll(&self) -> f32 {
        let vp_h = viewport_height(self.height) as f32;
        (self.page.layout.content_height - vp_h).max(0.0)
    }

    fn toggle_scroll_mode(&mut self) {
        let next = self.scroll.mode.toggle();
        let max_s = self.max_scroll();
        self.scroll.set_mode(next, max_s);
    }

    fn sync_form_values_from_dom(&mut self) {
        let dom = &self.page.resources.parsed.dom;
        if let Some(ctrl_id) = self.focused_control
            && ctrl_id.index() >= dom.len()
        {
            self.focused_control = None;
        }
        self.page.form_values.retain(|&id, _| {
            id.index() < dom.len() && dom.kind(id) == NodeKind::Element
        });
        for (&id, val) in &mut self.page.form_values {
            if let Some(dom_val) = dom.attr_value(id)
                && val != dom_val
            {
                *val = dom_val.to_string();
            }
        }
    }

    /// Applies script side effects; returns `true` when it navigated away (JS navigation or
    /// a `form.submit()`), in which case the caller must not run its own default action.
    fn apply_js_dom_mutation(&mut self, dom_dirty: bool) -> bool {
        let cur_url = self.page.resources.final_url.clone();
        for raw_cookie in self.page.js.drain_written_cookies() {
            self.client.set_cookie_from_js(&cur_url, &raw_cookie);
        }
        if let Some(target) = self.page.js.take_pending_navigation()
            && let Ok(resolved) = resolve_url(&self.page.resources.base_url, &target)
            && resolved != self.page.resources.final_url
        {
            self.navigate(&resolved, true);
            return true;
        }
        if let Some(form) = self.page.js.take_pending_form_submit() {
            if dom_dirty {
                self.sync_form_values_from_dom();
            }
            self.submit_active_form(form);
            return true;
        }
        if !dom_dirty {
            return false;
        }
        self.sync_form_values_from_dom();
        let vp_h = viewport_height(self.height);
        relayout_page(
            &mut self.page,
            self.width,
            vp_h,
            InteractionState::default(),
            true,
        );
        self.link_targets = extract_link_targets(
            &self.page.resources.parsed.dom,
            &self.page.layout,
            &self.page.resources.base_url,
        );
        self.needs_redraw = true;
        false
    }

    fn handle_click(&mut self, x: f32, y: f32) {
        // 1. Top chrome bar clicks.
        if y < CHROME_HEIGHT as f32 {
            self.focused_control = None;
            let sbtn_x = self.scroll_btn_x();
            if (6.0..=36.0).contains(&x) && (6.0..=34.0).contains(&y) {
                self.go_back();
            } else if (40.0..=70.0).contains(&x) && (6.0..=34.0).contains(&y) {
                self.go_forward();
            } else if (74.0..=104.0).contains(&x) && (6.0..=34.0).contains(&y) {
                self.reload();
            } else if x >= sbtn_x && x <= (sbtn_x + SCROLL_BTN_W) && (6.0..=34.0).contains(&y) {
                self.url_focused = false;
                self.url_dragging = false;
                self.toggle_scroll_mode();
            } else {
                let in_url = x >= URL_BOX_X
                    && x <= (URL_BOX_X + self.url_box_width())
                    && (6.0..=34.0).contains(&y);
                let was_focused = self.url_focused;
                self.url_focused = in_url;
                self.url_dragging = in_url;
                if in_url {
                    let fonts = FontSet::global();
                    let rel_x = x - (URL_BOX_X + URL_TEXT_PAD_X);
                    if !was_focused && !self.modifiers.shift_key() {
                        // First click into the URL bar places cursor accurately at click point
                        self.url_field.set_cursor_from_x(
                            rel_x,
                            fonts,
                            FontId::SansRegular,
                            URL_FONT_SIZE,
                            false,
                        );
                    } else {
                        self.url_field.set_cursor_from_x(
                            rel_x,
                            fonts,
                            FontId::SansRegular,
                            URL_FONT_SIZE,
                            self.modifiers.shift_key(),
                        );
                    }
                    let vis_w = self.url_text_visible_width();
                    self.url_field.ensure_cursor_visible(
                        vis_w,
                        fonts,
                        FontId::SansRegular,
                        URL_FONT_SIZE,
                    );
                }
            }
            return;
        }

        // 2. Bottom status bar ignores clicks.
        if y >= (self.height.saturating_sub(STATUS_HEIGHT)) as f32 {
            self.url_focused = false;
            self.url_dragging = false;
            return;
        }

        // 3. Page viewport hit-test.
        self.url_focused = false;
        self.url_dragging = false;
        let doc_x = x;
        let doc_y = (y - CHROME_HEIGHT as f32) + self.scroll.scroll_y();
        let hit = self
            .page
            .layout
            .hit_test(&self.page.resources.parsed.dom, doc_x, doc_y);

        let Some(hit) = hit else {
            self.focused_control = None;
            return;
        };

        let click_res = self
            .page
            .js
            .dispatch_click(&mut self.page.resources.parsed.dom, hit.node_id);
        if click_res.default_prevented {
            self.apply_js_dom_mutation(click_res.dom_dirty);
            return;
        }

        match hit.kind {
            HitKind::Link { href, .. } => self.follow_link(&href, click_res.dom_dirty),
            HitKind::TextInput { node_id } | HitKind::Textarea { node_id } => {
                self.focused_control = Some(node_id);
                self.page.form_values.entry(node_id).or_insert_with(|| {
                    self.page
                        .resources
                        .parsed
                        .dom
                        .attr_value(node_id)
                        .unwrap_or("")
                        .to_string()
                });
                self.apply_js_dom_mutation(click_res.dom_dirty);
            }
            HitKind::Checkbox { node_id } => {
                let dom = &mut self.page.resources.parsed.dom;
                if dom.attr(node_id, "checked").is_some() {
                    dom.remove_attr(node_id, "checked");
                } else {
                    dom.set_attr(node_id, "checked", "");
                }
                let change_res = self
                    .page
                    .js
                    .dispatch_change(&mut self.page.resources.parsed.dom, node_id);
                self.apply_js_dom_mutation(true || click_res.dom_dirty || change_res.dom_dirty);
            }
            HitKind::SubmitButton { node_id } => {
                if !self.apply_js_dom_mutation(click_res.dom_dirty) {
                    self.submit_active_form(node_id);
                }
            }
            _ => {
                if let Some(href) = hit.link_href {
                    self.follow_link(&href, click_res.dom_dirty);
                } else {
                    self.focused_control = None;
                    self.apply_js_dom_mutation(click_res.dom_dirty);
                }
            }
        }
    }

    fn handle_hover(&mut self, x: f32, y: f32) {
        self.cursor_pos = (x, y);
        let now = Instant::now();
        let vp_top = CHROME_HEIGHT as f32;
        let vp_bot = (self.height.saturating_sub(STATUS_HEIGHT)) as f32;

        if y < vp_top || y >= vp_bot {
            self.hover_status = None;
            self.predictor.update(
                x,
                y,
                self.scroll.scroll_y(),
                vp_top,
                vp_bot,
                now,
                None,
                &self.link_targets,
            );
            return;
        }

        let scroll_y = self.scroll.scroll_y();
        let doc_x = x;
        let doc_y = (y - vp_top) + scroll_y;
        let direct_url = self
            .page
            .layout
            .hit_test(&self.page.resources.parsed.dom, doc_x, doc_y)
            .and_then(|hit| hit.link_href)
            .map(|href| resolve_url(&self.page.resources.base_url, &href).unwrap_or(href));

        self.hover_status = direct_url.clone();

        // Run exact 2D ray-AABB + Fitts's Law deceleration predictor against cached link boxes.
        if let Some(frame) = self.predictor.update(
            x,
            y,
            scroll_y,
            vp_top,
            vp_bot,
            now,
            direct_url.as_deref(),
            &self.link_targets,
        ) {
            let mut locked = false;
            if let Some(ref tgt) = frame.target {
                if tgt.should_prefetch {
                    let current = self.page.resources.final_url.clone();
                    if self.prefetch_cache.spawn_prefetch(tgt.href.clone(), &current)
                        && self.debug_prefetch
                    {
                        eprintln!(
                            "[prefetch:ballistic] conf={:.0}% tta={}ms homing={} {}",
                            tgt.confidence * 100.0,
                            tgt.tta_ms,
                            frame.is_homing,
                            tgt.href
                        );
                    }
                    locked = true;
                } else if tgt.confidence >= PREFETCH_CONFIDENCE_THRESHOLD
                    || self.prefetch_cache.has_or_inflight(&tgt.href)
                {
                    locked = true;
                }
            }

            if self.debug_prefetch {
                self.prefetch_visual = Some(PrefetchDebugVisual {
                    frame,
                    locked,
                    updated_at: now,
                });
            }
        } else if self.debug_prefetch
            && let Some(ref vis) = self.prefetch_visual
            && now.duration_since(vis.updated_at) > Duration::from_millis(450)
        {
            self.prefetch_visual = None;
        }
    }

    fn redraw(&mut self) {
        if self.width == 0 || self.height == 0 {
            return;
        }
        if self.fb.width != self.width || self.fb.height != self.height {
            self.fb.resize(self.width, self.height, [255, 255, 255, 255]);
            self.last_painted_scroll_y = None;
        }

        let fonts = FontSet::global();
        let vp_h = viewport_height(self.height);
        let vp_clip = ClipRect::new(
            0,
            CHROME_HEIGHT as i32,
            self.width as i32,
            (CHROME_HEIGHT + vp_h) as i32,
        );

        let focused_rect = self
            .focused_control
            .map(|id| self.page.layout.rect_of(id))
            .filter(|r| r[2] > 0.0 && r[3] > 0.0);

        let cur_sy = self.scroll.scroll_y().round();
        if self.skip_next_viewport_paint {
            self.skip_next_viewport_paint = false;
            self.last_painted_scroll_y = Some(cur_sy);
        } else {
            let can_scroll_blit = !self.debug_prefetch
                && focused_rect.is_none();
            let mut did_scroll_blit = false;

            if can_scroll_blit && let Some(prev_sy) = self.last_painted_scroll_y {
                let delta = cur_sy as i32 - prev_sy as i32;
                let sb_x0 = (self.width as i32 - 14).max(0);
                let sb_strip = ClipRect::new(sb_x0, vp_clip.y0, self.width as i32, vp_clip.y1);
                if delta == 0 {
                    // Sub-pixel scroll delta < 0.5px: only refresh scrollbar column.
                    paint_display_list_cached(
                        &mut self.fb,
                        &self.page.layout,
                        fonts,
                        &self.page.resources.images,
                        &mut self.glyph_cache,
                        &mut self.scaled_images,
                        PaintOptions {
                            scroll_x: 0.0,
                            scroll_y: cur_sy,
                            viewport_offset_x: 0.0,
                            viewport_offset_y: CHROME_HEIGHT as f32,
                            viewport_clip: Some(sb_strip),
                            focused_rect: None,
                        },
                    );
                    did_scroll_blit = true;
                } else if delta.abs() < vp_h as i32 {
                    self.fb.scroll_vertical(vp_clip, delta);
                    let strip_clip = if delta > 0 {
                        ClipRect::new(0, vp_clip.y1 - delta, self.width as i32, vp_clip.y1)
                    } else {
                        ClipRect::new(0, vp_clip.y0, self.width as i32, vp_clip.y0 - delta)
                    };
                    paint_display_list_cached(
                        &mut self.fb,
                        &self.page.layout,
                        fonts,
                        &self.page.resources.images,
                        &mut self.glyph_cache,
                        &mut self.scaled_images,
                        PaintOptions {
                            scroll_x: 0.0,
                            scroll_y: cur_sy,
                            viewport_offset_x: 0.0,
                            viewport_offset_y: CHROME_HEIGHT as f32,
                            viewport_clip: Some(strip_clip),
                            focused_rect: None,
                        },
                    );
                    // Fixed layers moved with the blit: repaint them and the ghost they left.
                    for region in paint::fixed_repaint_regions(
                        &self.fixed_bounds,
                        delta,
                        CHROME_HEIGHT as i32,
                        vp_clip,
                    ) {
                        paint_display_list_cached(
                            &mut self.fb,
                            &self.page.layout,
                            fonts,
                            &self.page.resources.images,
                            &mut self.glyph_cache,
                            &mut self.scaled_images,
                            PaintOptions {
                                scroll_x: 0.0,
                                scroll_y: cur_sy,
                                viewport_offset_x: 0.0,
                                viewport_offset_y: CHROME_HEIGHT as f32,
                                viewport_clip: Some(region),
                                focused_rect: None,
                            },
                        );
                    }
                    // Erase old scrollbar thumb in the remaining vertical range.
                    let rem_sb = if delta > 0 {
                        ClipRect::new(sb_x0, vp_clip.y0, self.width as i32, vp_clip.y1 - delta)
                    } else {
                        ClipRect::new(sb_x0, vp_clip.y0 - delta, self.width as i32, vp_clip.y1)
                    };
                    if !rem_sb.is_empty() {
                        paint_display_list_cached(
                            &mut self.fb,
                            &self.page.layout,
                            fonts,
                            &self.page.resources.images,
                            &mut self.glyph_cache,
                            &mut self.scaled_images,
                            PaintOptions {
                                scroll_x: 0.0,
                                scroll_y: cur_sy,
                                viewport_offset_x: 0.0,
                                viewport_offset_y: CHROME_HEIGHT as f32,
                                viewport_clip: Some(rem_sb),
                                focused_rect: None,
                            },
                        );
                    }
                    did_scroll_blit = true;
                }
            }

            if !did_scroll_blit {
                paint_display_list_cached(
                    &mut self.fb,
                    &self.page.layout,
                    fonts,
                    &self.page.resources.images,
                    &mut self.glyph_cache,
                    &mut self.scaled_images,
                    PaintOptions {
                        scroll_x: 0.0,
                        scroll_y: cur_sy,
                        viewport_offset_x: 0.0,
                        viewport_offset_y: CHROME_HEIGHT as f32,
                        viewport_clip: Some(vp_clip),
                        focused_rect,
                    },
                );
            }
            self.last_painted_scroll_y = if can_scroll_blit { Some(cur_sy) } else { None };
        }

        if self.debug_prefetch {
            self.draw_prefetch_overlay(fonts, vp_clip);
        }
        self.draw_scrollbar(vp_clip);
        self.draw_chrome(fonts);
        self.draw_status_bar(fonts);
        self.needs_redraw = false;

        if let Some(surface) = &mut self.surface
            && let (Some(w), Some(h)) = (NonZeroU32::new(self.width), NonZeroU32::new(self.height))
        {
            if self.surface_size != (self.width, self.height) {
                let _ = surface.resize(w, h);
                self.surface_size = (self.width, self.height);
            }
            if let Ok(mut buf) = surface.buffer_mut() {
                let len = buf.len().min(self.fb.pixels.len());
                buf[..len].copy_from_slice(&self.fb.pixels[..len]);
                let _ = buf.present();
            }
        }
    }

    fn draw_prefetch_overlay(&mut self, fonts: &FontSet, vp_clip: ClipRect) {
        let Some(vis) = self.prefetch_visual.clone() else {
            return;
        };
        if Instant::now().duration_since(vis.updated_at) > Duration::from_millis(600) {
            return;
        }

        let frame = &vis.frame;
        let (ox, oy) = frame.origin;
        let (ux, uy) = frame.dir;

        let ray_color = if vis.locked {
            [16, 185, 129, 240] // Emerald green: locked & prefetching/cached
        } else if frame.target.is_some() {
            [245, 158, 11, 235] // Amber: candidate link intersected on trajectory
        } else {
            [56, 189, 248, 200] // Cyan: active ballistic lookahead ray
        };

        // 1. Draw ±7° human aim corridor cone lines (faint) + primary velocity vector ray
        let cone_color = [ray_color[0], ray_color[1], ray_color[2], 70];
        let angle = 7.0f32.to_radians();
        let (sin_a, cos_a) = angle.sin_cos();
        for sign in [-1.0f32, 1.0f32] {
            let s = sin_a * sign;
            let cx = ux * cos_a - uy * s;
            let cy = ux * s + uy * cos_a;
            self.fb.draw_line(
                ox,
                oy,
                ox + cx * frame.ray_len,
                oy + cy * frame.ray_len,
                1.0,
                cone_color,
                vp_clip,
            );
        }

        let ray_end = if let Some(ref tgt) = frame.target {
            tgt.hit_point
        } else {
            (ox + ux * frame.ray_len, oy + uy * frame.ray_len)
        };
        self.fb
            .draw_line(ox, oy, ray_end.0, ray_end.1, 2.0, ray_color, vp_clip);

        // Origin dot + impact crosshair
        self.fb
            .fill_rect(ox - 2.5, oy - 2.5, 5.0, 5.0, ray_color, vp_clip);
        self.fb.fill_rect(
            ray_end.0 - 3.5,
            ray_end.1 - 3.5,
            7.0,
            7.0,
            ray_color,
            vp_clip,
        );

        // 2. Highlight predicted destination link bounding box + kinematic telemetry pill
        if let Some(ref tgt) = frame.target {
            let sx = tgt.doc_rect[0];
            let sy = tgt.doc_rect[1] - self.scroll.scroll_y() + CHROME_HEIGHT as f32;
            let sw = tgt.doc_rect[2].max(8.0);
            let sh = tgt.doc_rect[3].max(8.0);

            let fill_col = [ray_color[0], ray_color[1], ray_color[2], 45];
            self.fb
                .fill_rect(sx - 2.0, sy - 2.0, sw + 4.0, sh + 4.0, fill_col, vp_clip);
            self.fb.draw_border(
                sx - 2.0,
                sy - 2.0,
                sw + 4.0,
                sh + 4.0,
                [2.0; 4],
                [ray_color; 4],
                [StrokeStyle::Solid; 4],
                vp_clip,
            );

            if let Some(font) = fonts.font(FontId::MonoRegular) {
                let state = if vis.locked { "PREFETCH" } else { "PREDICT" };
                let phase = if frame.is_homing { "HOMING" } else { "BALLISTIC" };
                let short = tgt
                    .href
                    .strip_prefix("https://")
                    .or_else(|| tgt.href.strip_prefix("http://"))
                    .unwrap_or(&tgt.href);
                let short = if short.len() > 34 {
                    format!("{}...", &short[..31])
                } else {
                    short.to_string()
                };
                let label = format!(
                    "{state} {:.0}% · {}ms [{phase}] -> {short}",
                    tgt.confidence * 100.0,
                    tgt.tta_ms
                );
                let tw = fonts.measure_text(FontId::MonoRegular, &label, 11.0);
                let lw = tw + 10.0;
                let lh = 18.0;
                let lx = sx.clamp(4.0, (self.width as f32 - lw - 4.0).max(4.0));
                let ly = if sy - lh - 4.0 >= CHROME_HEIGHT as f32 {
                    sy - lh - 4.0
                } else {
                    sy + sh + 4.0
                };
                self.fb
                    .fill_rect(lx, ly, lw, lh, [15, 23, 42, 235], vp_clip);
                self.fb.draw_border(
                    lx,
                    ly,
                    lw,
                    lh,
                    [1.0; 4],
                    [ray_color; 4],
                    [StrokeStyle::Solid; 4],
                    vp_clip,
                );
                self.glyph_cache.draw_text(
                    &mut self.fb,
                    font,
                    FontId::MonoRegular as u8,
                    &label,
                    lx + 5.0,
                    ly + 13.0,
                    11.0,
                    ray_color,
                    vp_clip,
                );
            }
        }
    }

    fn draw_scrollbar(&mut self, vp_clip: ClipRect) {
        let max_s = self.max_scroll();
        if max_s <= 1.0 {
            return;
        }
        let vp_h = viewport_height(self.height) as f32;
        let content_h = self.page.layout.content_height.max(vp_h);
        let track_pad = 3.0;
        let track_h = (vp_h - track_pad * 2.0).max(16.0);
        let thumb_h = ((vp_h / content_h) * track_h).clamp(28.0, track_h);
        let frac = (self.scroll.scroll_y() / max_s).clamp(0.0, 1.0);
        let thumb_y = CHROME_HEIGHT as f32 + track_pad + frac * (track_h - thumb_h);
        let thumb_w = 7.0;
        let thumb_x = (self.width as f32 - thumb_w - 3.0).max(0.0);
        let color = if self.scroll.is_animating() {
            [100, 110, 128, 190]
        } else {
            [120, 130, 148, 120]
        };
        self.fb
            .fill_rect(thumb_x, thumb_y, thumb_w, thumb_h, color, vp_clip);
    }

    fn draw_chrome(&mut self, fonts: &FontSet) {
        let clip = ClipRect::new(0, 0, self.width as i32, CHROME_HEIGHT as i32);
        self.fb
            .fill_rect(0.0, 0.0, self.width as f32, CHROME_HEIGHT as f32, [238, 240, 244, 255], clip);
        self.fb.draw_line(
            0.0,
            CHROME_HEIGHT as f32 - 0.5,
            self.width as f32,
            CHROME_HEIGHT as f32 - 0.5,
            1.0,
            [196, 200, 208, 255],
            clip,
        );

        let can_back = self.history_idx > 0;
        let can_fwd = self.history_idx + 1 < self.history.len();
        self.draw_nav_button(6.0, "<", can_back, fonts, clip);
        self.draw_nav_button(40.0, ">", can_fwd, fonts, clip);
        self.draw_nav_button(74.0, "R", true, fonts, clip);

        // Scroll mode toggle button (`Smooth` / `Snappy`) on the right of the chrome bar.
        let sbtn_x = self.scroll_btn_x();
        let is_smooth = self.scroll.mode == ScrollMode::Smooth;
        let (sbg, sborder, sfg) = if is_smooth {
            ([239, 246, 255, 255], [59, 130, 246, 255], [29, 78, 216, 255])
        } else {
            ([250, 251, 253, 255], [180, 186, 196, 255], [55, 65, 81, 255])
        };
        self.fb.fill_rect(sbtn_x, 6.0, SCROLL_BTN_W, 28.0, sbg, clip);
        self.fb.draw_border(
            sbtn_x,
            6.0,
            SCROLL_BTN_W,
            28.0,
            [1.0; 4],
            [sborder; 4],
            [StrokeStyle::Solid; 4],
            clip,
        );
        if let Some(font) = fonts.font(FontId::SansBold) {
            let label = self.scroll.mode.label();
            let tw = fonts.measure_text(FontId::SansBold, label, 12.0);
            let tx = sbtn_x + ((SCROLL_BTN_W - tw) * 0.5).max(4.0);
            self.glyph_cache.draw_text(
                &mut self.fb,
                font,
                FontId::SansBold as u8,
                label,
                tx,
                24.0,
                12.0,
                sfg,
                clip,
            );
        }

        // URL input box.
        let url_x = URL_BOX_X;
        let url_w = self.url_box_width();
        self.fb
            .fill_rect(url_x, 6.0, url_w, 28.0, [255, 255, 255, 255], clip);
        let border_col = if self.url_focused {
            [37, 99, 235, 255]
        } else {
            [180, 186, 196, 255]
        };
        let bw = if self.url_focused { 2.0 } else { 1.0 };
        self.fb.draw_border(
            url_x,
            6.0,
            url_w,
            28.0,
            [bw; 4],
            [border_col; 4],
            [StrokeStyle::Solid; 4],
            clip,
        );

        if let Some(font) = fonts.font(FontId::SansRegular) {
            let text_left = url_x + URL_TEXT_PAD_X;
            let text_clip = ClipRect::new(
                (url_x + 6.0) as i32,
                6,
                (url_x + url_w - 6.0) as i32,
                34,
            )
            .intersect(clip);
            let draw_x = text_left - self.url_field.scroll_x;

            // Selection highlight rectangle when focused
            if self.url_focused
                && let Some((sel_start, sel_end)) = self.url_field.selection()
            {
                let x0 = draw_x
                    + fonts.measure_text(
                        FontId::SansRegular,
                        &self.url_field.text[..sel_start],
                        URL_FONT_SIZE,
                    );
                let x1 = draw_x
                    + fonts.measure_text(
                        FontId::SansRegular,
                        &self.url_field.text[..sel_end],
                        URL_FONT_SIZE,
                    );
                self.fb.fill_rect(
                    x0,
                    10.0,
                    (x1 - x0).max(1.0),
                    20.0,
                    [191, 219, 254, 255],
                    text_clip,
                );
            }

            self.glyph_cache.draw_text(
                &mut self.fb,
                font,
                FontId::SansRegular as u8,
                self.url_field.as_str(),
                draw_x,
                25.0,
                URL_FONT_SIZE,
                [24, 24, 27, 255],
                text_clip,
            );

            // Crisp vertical caret line at the exact cursor position
            if self.url_focused {
                let caret_x = draw_x
                    + fonts.measure_text(
                        FontId::SansRegular,
                        &self.url_field.text[..self.url_field.cursor],
                        URL_FONT_SIZE,
                    );
                self.fb.fill_rect(
                    caret_x,
                    10.0,
                    1.5,
                    20.0,
                    [24, 24, 27, 255],
                    text_clip,
                );
            }
        }
    }

    fn draw_nav_button(
        &mut self,
        x: f32,
        label: &str,
        enabled: bool,
        fonts: &FontSet,
        clip: ClipRect,
    ) {
        let bg = if enabled {
            [250, 251, 253, 255]
        } else {
            [232, 234, 238, 255]
        };
        let fg = if enabled {
            [30, 34, 42, 255]
        } else {
            [160, 165, 174, 255]
        };
        self.fb.fill_rect(x, 6.0, 30.0, 28.0, bg, clip);
        self.fb.draw_border(
            x,
            6.0,
            30.0,
            28.0,
            [1.0; 4],
            [[190, 195, 204, 255]; 4],
            [StrokeStyle::Solid; 4],
            clip,
        );
        if let Some(font) = fonts.font(FontId::SansBold) {
            self.glyph_cache.draw_text(
                &mut self.fb,
                font,
                FontId::SansBold as u8,
                label,
                x + 9.0,
                25.0,
                14.0,
                fg,
                clip,
            );
        }
    }

    fn draw_status_bar(&mut self, fonts: &FontSet) {
        let y0 = self.height.saturating_sub(STATUS_HEIGHT);
        let clip = ClipRect::new(0, y0 as i32, self.width as i32, self.height as i32);
        self.fb.fill_rect(
            0.0,
            y0 as f32,
            self.width as f32,
            STATUS_HEIGHT as f32,
            [242, 244, 247, 255],
            clip,
        );
        self.fb.draw_line(
            0.0,
            y0 as f32 + 0.5,
            self.width as f32,
            y0 as f32 + 0.5,
            1.0,
            [200, 204, 212, 255],
            clip,
        );

        let text = if let Some(hover) = &self.hover_status {
            hover.clone()
        } else {
            let t = &self.page.timings;
            let title = if self.page.resources.parsed.title.is_empty() {
                self.page.resources.final_url.as_str()
            } else {
                self.page.resources.parsed.title.as_str()
            };
            let hit_badge = if self.last_nav_premat_hit {
                " [BFCACHE+PREMAT]"
            } else if self.last_nav_bfcache_hit {
                " [BFCACHE HIT]"
            } else if self.last_nav_prefetch_hit {
                " [PREFETCH HIT]"
            } else {
                ""
            };
            format!(
                "{title}{hit_badge}  |  fetch {:.0}ms  parse {}us  style {}us  layout {}us  ({} nodes)",
                t.fetch_ms, t.parse_us, t.style_us, t.layout_us, t.node_count
            )
        };

        if let Some(font) = fonts.font(FontId::SansRegular) {
            self.glyph_cache.draw_text(
                &mut self.fb,
                font,
                FontId::SansRegular as u8,
                &text,
                8.0,
                y0 as f32 + 15.0,
                12.0,
                [60, 65, 75, 255],
                clip,
            );
        }
    }
}

impl ApplicationHandler for BrowserApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title(format!("pbrowser - {}", self.initial_url))
            .with_inner_size(LogicalSize::new(self.width, self.height));
        let window = Rc::new(
            event_loop
                .create_window(attrs)
                .expect("failed to create window"),
        );
        let context = Context::new(window.clone()).expect("failed to create softbuffer context");
        let surface =
            Surface::new(&context, window.clone()).expect("failed to create softbuffer surface");

        if let Some(monitor) = window.current_monitor() {
            let scale = monitor.scale_factor().max(1.0);
            let phys = monitor.size();
            let mon_w = ((phys.width as f64) / scale).round() as u32;
            let mon_h = ((phys.height as f64) / scale).round() as u32;
            self.breakpoints.set_monitor_size(mon_w, mon_h);
        }

        self.window = Some(window);
        self.surface = Some(surface);
        self.update_window_title();
        self.redraw();
        self.schedule_liquid_resize();
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                if size.width > 0 && size.height > 0 {
                    let old_w = self.width;
                    let old_vp_h = viewport_height(self.height);
                    self.width = size.width;
                    self.height = size.height;
                    self.on_page_or_layout_changed(false);
                    let vp_h = viewport_height(self.height);
                    self.breakpoints.record_observed(self.width, vp_h);

                    if (self.width, vp_h) != (old_w, old_vp_h) && self.page.form_values.is_empty() {
                        self.page.js.set_viewport(self.width as f32, vp_h as f32);
                        if let Some(variant) = self.liquid_resize.take_variant(self.width, vp_h) {
                            let old_styles =
                                std::mem::replace(&mut self.page.styles, variant.styles);
                            let old_layout =
                                std::mem::replace(&mut self.page.layout, variant.layout);
                            let old_links =
                                std::mem::replace(&mut self.link_targets, variant.link_targets);
                            self.liquid_resize.store_current_variant(
                                old_w,
                                old_vp_h,
                                PreLaidOutVariant {
                                    styles: old_styles,
                                    layout: old_layout,
                                    link_targets: old_links,
                                    style_us: self.page.timings.style_us,
                                    layout_us: self.page.timings.layout_us,
                                },
                            );
                            if self.debug_template || self.debug_prefetch {
                                eprintln!(
                                    "[liquid-resize:HIT] {}x{} instant swap (saved style={}us layout={}us)",
                                    self.width, vp_h, variant.style_us, variant.layout_us
                                );
                            }
                            self.page.timings.style_us = 0;
                            self.page.timings.layout_us = 0;
                            self.page.timings.style_memory_bytes = self.page.styles.memory_bytes();
                            self.page.timings.layout_memory_bytes = self.page.layout.memory_bytes();
                            self.page.js.set_style_table_with_sheets(
                                self.page.styles.clone(),
                                self.page.resources.external_css_sources.clone(),
                            );
                            self.page.js.set_external_style_links(
                                crate::pipeline::build_js_external_links(
                                    &self.page.resources.external_sheets,
                                ),
                            );
                            crate::pipeline::install_relayout_hook(
                                &mut self.page.js,
                                css::Viewport {
                                    width: self.width as f32,
                                    height: vp_h as f32,
                                },
                                &self.page.resources.image_sizes,
                            );
                            self.page.js.set_layout_geometry(
                                &self.page.layout.node_rects,
                                self.page.layout.content_width,
                                self.page.layout.content_height,
                            );
                        } else {
                            // Preserve the outgoing layout so toggling back is instant.
                            let old_styles = self.page.styles.clone();
                            let old_layout = self.page.layout.clone();
                            let old_links = self.link_targets.clone();
                            self.liquid_resize.store_current_variant(
                                old_w,
                                old_vp_h,
                                PreLaidOutVariant {
                                    styles: old_styles,
                                    layout: old_layout,
                                    link_targets: old_links,
                                    style_us: self.page.timings.style_us,
                                    layout_us: self.page.timings.layout_us,
                                },
                            );
                            relayout_page(
                                &mut self.page,
                                self.width,
                                vp_h,
                                InteractionState::default(),
                                true,
                            );
                            self.link_targets = extract_link_targets(
                                &self.page.resources.parsed.dom,
                                &self.page.layout,
                                &self.page.resources.base_url,
                            );
                        }
                    } else {
                        relayout_page(
                            &mut self.page,
                            self.width,
                            vp_h,
                            InteractionState::default(),
                            true,
                        );
                        self.link_targets = extract_link_targets(
                            &self.page.resources.parsed.dom,
                            &self.page.layout,
                            &self.page.resources.base_url,
                        );
                    }
                    let max_s = self.max_scroll();
                    self.scroll.clamp_to(max_s);
                    self.request_redraw();
                }
            }
            WindowEvent::ModifiersChanged(new_mods) => {
                self.modifiers = new_mods.state();
            }
            WindowEvent::CursorMoved { position, .. } => {
                let x = position.x as f32;
                let y = position.y as f32;
                if self.url_dragging && self.url_focused {
                    self.cursor_pos = (x, y);
                    let fonts = FontSet::global();
                    let rel_x = x - (URL_BOX_X + URL_TEXT_PAD_X);
                    self.url_field.set_cursor_from_x(
                        rel_x,
                        fonts,
                        FontId::SansRegular,
                        URL_FONT_SIZE,
                        true,
                    );
                    let vis_w = self.url_text_visible_width();
                    self.url_field.ensure_cursor_visible(
                        vis_w,
                        fonts,
                        FontId::SansRegular,
                        URL_FONT_SIZE,
                    );
                    self.request_redraw();
                    return;
                }
                let prev = self.hover_status.clone();
                self.maybe_prematerialize_back(x, y, Instant::now());
                self.handle_hover(x, y);
                if self.hover_status != prev || self.debug_prefetch {
                    self.request_redraw();
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => {
                let (x, y) = self.cursor_pos;
                self.handle_click(x, y);
                self.request_redraw();
            }
            WindowEvent::MouseInput {
                state: ElementState::Released,
                button: MouseButton::Left,
                ..
            } => {
                self.url_dragging = false;
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let now = Instant::now();
                let max_s = self.max_scroll();
                let changed = match delta {
                    MouseScrollDelta::LineDelta(_, y) => self.scroll.on_wheel_lines(-y, max_s, now),
                    MouseScrollDelta::PixelDelta(pos) => {
                        self.scroll.on_wheel_pixels(-(pos.y as f32), max_s, now)
                    }
                };
                if std::env::var_os("PBROWSER_DEBUG_SCROLL").is_some() {
                    eprintln!(
                        "[scroll] delta={delta:?} pos={:.1} target={:.1} max={:.1} anim={} changed={}",
                        self.scroll.position,
                        self.scroll.target,
                        max_s,
                        self.scroll.is_animating(),
                        changed,
                    );
                }
                if changed {
                    self.request_redraw();
                }
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                let mut needs_redraw = false;
                let ctrl = self.modifiers.control_key() || self.modifiers.super_key();
                let shift = self.modifiers.shift_key();
                let alt = self.modifiers.alt_key();

                // Global browser shortcuts (`Ctrl+L`/`Alt+D` URL bar, `Ctrl+R` reload, `Alt+S` scroll mode)
                if let Key::Character(c) = &event.logical_key {
                    let lower = c.to_ascii_lowercase();
                    if (ctrl && lower == "l") || (alt && lower == "d") {
                        self.url_focused = true;
                        self.focused_control = None;
                        self.url_field.select_all();
                        let vis_w = self.url_text_visible_width();
                        self.url_field.ensure_cursor_visible(
                            vis_w,
                            FontSet::global(),
                            FontId::SansRegular,
                            URL_FONT_SIZE,
                        );
                        self.request_redraw();
                        return;
                    }
                    if ctrl && lower == "r" {
                        self.reload();
                        self.request_redraw();
                        return;
                    }
                    if alt && lower == "s" {
                        self.toggle_scroll_mode();
                        self.request_redraw();
                        return;
                    }
                }

                if self.url_focused {
                    let fonts = FontSet::global();
                    match &event.logical_key {
                        Key::Named(NamedKey::Enter) => {
                            let target = self.url_field.as_str().to_string();
                            self.navigate(&target, true);
                            needs_redraw = true;
                        }
                        Key::Named(NamedKey::Escape) => {
                            let current = self.page.resources.final_url.clone();
                            self.url_field.set_text(current);
                            self.url_focused = false;
                            self.url_dragging = false;
                            needs_redraw = true;
                        }
                        Key::Named(NamedKey::ArrowLeft) => {
                            self.url_field.move_left(ctrl, shift);
                            needs_redraw = true;
                        }
                        Key::Named(NamedKey::ArrowRight) => {
                            self.url_field.move_right(ctrl, shift);
                            needs_redraw = true;
                        }
                        Key::Named(NamedKey::Home) => {
                            self.url_field.move_home(shift);
                            needs_redraw = true;
                        }
                        Key::Named(NamedKey::End) => {
                            self.url_field.move_end(shift);
                            needs_redraw = true;
                        }
                        Key::Named(NamedKey::Backspace) => {
                            needs_redraw = self.url_field.backspace(ctrl);
                        }
                        Key::Named(NamedKey::Delete) => {
                            needs_redraw = self.url_field.delete_forward(ctrl);
                        }
                        Key::Character(c) if ctrl => match c.to_ascii_lowercase().as_str() {
                            "a" => {
                                self.url_field.select_all();
                                needs_redraw = true;
                            }
                            "c" => {
                                let to_copy = if self.url_field.selection().is_some() {
                                    self.url_field.selected_text()
                                } else {
                                    self.url_field.as_str()
                                };
                                write_clipboard(to_copy);
                            }
                            "x" => {
                                if self.url_field.selection().is_some() {
                                    let sel = self.url_field.selected_text().to_string();
                                    write_clipboard(&sel);
                                    needs_redraw = self.url_field.delete_selection();
                                } else if !self.url_field.as_str().is_empty() {
                                    write_clipboard(self.url_field.as_str());
                                    self.url_field.set_text(String::new());
                                    needs_redraw = true;
                                }
                            }
                            "v" => {
                                if let Some(clip_text) = read_clipboard() {
                                    needs_redraw = self.url_field.insert_str(&clip_text);
                                }
                            }
                            _ => {}
                        },
                        _ => {
                            if !ctrl
                                && !alt
                                && let Some(txt) = &event.text
                            {
                                needs_redraw = self.url_field.insert_str(txt);
                            }
                        }
                    }
                    if needs_redraw && self.url_focused {
                        let vis_w = self.url_text_visible_width();
                        self.url_field.ensure_cursor_visible(
                            vis_w,
                            fonts,
                            FontId::SansRegular,
                            URL_FONT_SIZE,
                        );
                    }
                } else if let Some(ctrl_id) = self.focused_control {
                    let key_res = if let Some(key_name) = logical_key_name(&event.logical_key) {
                        let res = self.page.js.dispatch_keydown(
                            &mut self.page.resources.parsed.dom,
                            ctrl_id,
                            key_name,
                        );
                        if res.dom_dirty {
                            self.apply_js_dom_mutation(true);
                            needs_redraw = true;
                        }
                        res
                    } else {
                        Default::default()
                    };
                    if !key_res.default_prevented {
                        match &event.logical_key {
                            Key::Named(NamedKey::Enter) => {
                                self.submit_active_form(ctrl_id);
                                needs_redraw = true;
                            }
                            Key::Named(NamedKey::Escape) => {
                                self.focused_control = None;
                                needs_redraw = true;
                            }
                            Key::Named(NamedKey::Backspace) => {
                                if let Some(val) = self.page.form_values.get_mut(&ctrl_id) {
                                    val.pop();
                                    let current_val = val.clone();
                                    let input_res = self.page.js.dispatch_input(
                                        &mut self.page.resources.parsed.dom,
                                        ctrl_id,
                                        &current_val,
                                    );
                                    if input_res.dom_dirty {
                                        self.apply_js_dom_mutation(true);
                                    } else {
                                        let vp_h = viewport_height(self.height);
                                        relayout_page(
                                            &mut self.page,
                                            self.width,
                                            vp_h,
                                            InteractionState::default(),
                                            false,
                                        );
                                    }
                                    needs_redraw = true;
                                }
                            }
                            Key::Character(c) if ctrl => match c.to_ascii_lowercase().as_str() {
                                "c" => {
                                    if let Some(val) = self.page.form_values.get(&ctrl_id) {
                                        write_clipboard(val);
                                    }
                                }
                                "v" => {
                                    if let Some(clip_text) = read_clipboard() {
                                        let clean: String = clip_text
                                            .chars()
                                            .filter(|&ch| !ch.is_control())
                                            .collect();
                                        if !clean.is_empty() {
                                            let entry =
                                                self.page.form_values.entry(ctrl_id).or_default();
                                            entry.push_str(&clean);
                                            let current_val = entry.clone();
                                            let input_res = self.page.js.dispatch_input(
                                                &mut self.page.resources.parsed.dom,
                                                ctrl_id,
                                                &current_val,
                                            );
                                            if input_res.dom_dirty {
                                                self.apply_js_dom_mutation(true);
                                            } else {
                                                let vp_h = viewport_height(self.height);
                                                relayout_page(
                                                    &mut self.page,
                                                    self.width,
                                                    vp_h,
                                                    InteractionState::default(),
                                                    false,
                                                );
                                            }
                                            needs_redraw = true;
                                        }
                                    }
                                }
                                _ => {}
                            },
                            _ => {
                                if !ctrl
                                    && !alt
                                    && let Some(txt) = &event.text
                                {
                                    let entry = self.page.form_values.entry(ctrl_id).or_default();
                                    let mut changed = false;
                                    for ch in txt.chars() {
                                        if !ch.is_control() {
                                            entry.push(ch);
                                            changed = true;
                                        }
                                    }
                                    if changed {
                                        let current_val = entry.clone();
                                        let input_res = self.page.js.dispatch_input(
                                            &mut self.page.resources.parsed.dom,
                                            ctrl_id,
                                            &current_val,
                                        );
                                        if input_res.dom_dirty {
                                            self.apply_js_dom_mutation(true);
                                        } else {
                                            let vp_h = viewport_height(self.height);
                                            relayout_page(
                                                &mut self.page,
                                                self.width,
                                                vp_h,
                                                InteractionState::default(),
                                                false,
                                            );
                                        }
                                        needs_redraw = true;
                                    }
                                }
                            }
                        }
                    }
                } else {
                    let vp_h = viewport_height(self.height) as f32;
                    let max_s = self.max_scroll();
                    let now = Instant::now();
                    match &event.logical_key {
                        Key::Named(NamedKey::ArrowDown) => {
                            self.scroll.scroll_by_key(72.0, max_s, now);
                            needs_redraw = true;
                        }
                        Key::Named(NamedKey::ArrowUp) => {
                            self.scroll.scroll_by_key(-72.0, max_s, now);
                            needs_redraw = true;
                        }
                        Key::Named(NamedKey::PageDown) | Key::Named(NamedKey::Space) => {
                            self.scroll
                                .scroll_by_key((vp_h - 40.0).max(100.0), max_s, now);
                            needs_redraw = true;
                        }
                        Key::Named(NamedKey::PageUp) => {
                            self.scroll
                                .scroll_by_key(-(vp_h - 40.0).max(100.0), max_s, now);
                            needs_redraw = true;
                        }
                        Key::Named(NamedKey::Home) => {
                            self.scroll.scroll_to(0.0, max_s, now);
                            needs_redraw = true;
                        }
                        Key::Named(NamedKey::End) => {
                            self.scroll.scroll_to(max_s, max_s, now);
                            needs_redraw = true;
                        }
                        Key::Named(NamedKey::F5) => {
                            self.reload();
                            needs_redraw = true;
                        }
                        _ => {}
                    }
                }
                if needs_redraw {
                    self.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => {
                if self.scroll.is_animating() {
                    let max_s = self.max_scroll();
                    self.scroll.step(Instant::now(), max_s);
                }
                self.redraw();
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        // Pump any queued JS timers / requestAnimationFrame callbacks on the live event loop.
        if self.page.js.has_pending_timers() {
            let dirty = self.page.js.tick_timers(&mut self.page.resources.parsed.dom);
            self.apply_js_dom_mutation(dirty);
        }
        // Check if a hovered link passed the 65ms hover-intent debounce threshold.
        if let Some(hover_url) = self.predictor.poll_hover_intent(now) {
            let current = self.page.resources.final_url.clone();
            if self.prefetch_cache.spawn_prefetch(hover_url.clone(), &current)
                && std::env::var_os("PBROWSER_DEBUG_PREFETCH").is_some()
            {
                eprintln!("[prefetch:hover] {hover_url}");
            }
        }

        if self.scroll.is_animating() {
            if let Some(win) = &self.window {
                win.request_redraw();
            }
            event_loop.set_control_flow(ControlFlow::WaitUntil(now + ANIM_FRAME_INTERVAL));
        } else {
            if self.needs_redraw
                && let Some(win) = &self.window
            {
                win.request_redraw();
            }
            if self.predictor.has_pending_hover_timer() {
                event_loop.set_control_flow(ControlFlow::WaitUntil(now + Duration::from_millis(25)));
            } else {
                event_loop.set_control_flow(ControlFlow::Wait);
            }
        }
    }
}

fn same_document_base(current_url: &str, target_url: &str) -> bool {
    let cur_base = current_url.split('#').next().unwrap_or(current_url);
    let tgt_base = target_url.split('#').next().unwrap_or(target_url);
    cur_base == tgt_base
}

fn is_same_document_hash_nav(current_url: &str, target_url: &str) -> bool {
    same_document_base(current_url, target_url) && target_url.contains('#')
}

/// Percent-decodes UTF-8 `%XX` sequences in a URL fragment (e.g. `2006%E2%80%932009` -> `2006–2009`).
pub(crate) fn percent_decode_fragment(frag: &str) -> String {
    let bytes = frag.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| frag.to_string())
}

#[inline]
fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Resolves a URL `#fragment` to a document scroll-Y coordinate per HTML5 §7.4.6.3:
/// 1. Empty fragment (`#`) -> `0.0` (scroll to top).
/// 2. Exact `id` match (raw or percent-decoded).
/// 3. Fallback `<a name="...">` match (raw or percent-decoded).
/// 4. Case-insensitive `top` -> `0.0`.
pub(crate) fn find_fragment_target_y(
    dom: &core_arena::DomArena,
    layout: &layout::LayoutArena,
    fragment: &str,
) -> Option<f32> {
    if fragment.is_empty() {
        return Some(0.0);
    }
    let decoded = percent_decode_fragment(fragment);
    let mut anchor_name_match: Option<NodeId> = None;

    for idx in 0..dom.len() {
        let node = NodeId(idx as u32);
        if dom.kind(node) != core_arena::NodeKind::Element {
            continue;
        }
        if let Some(id_val) = dom.attr_id(node)
            && (id_val == fragment || id_val == decoded)
        {
            return node_document_y(dom, layout, node).map(|y| (y - 8.0).max(0.0));
        }
        if anchor_name_match.is_none()
            && dom.tag(node) == core_arena::TagId::A
            && let Some(name_val) = dom.attr(node, "name")
            && (name_val == fragment || name_val == decoded)
        {
            anchor_name_match = Some(node);
        }
    }

    if let Some(node) = anchor_name_match {
        return node_document_y(dom, layout, node).map(|y| (y - 8.0).max(0.0));
    }

    if fragment.eq_ignore_ascii_case("top") {
        return Some(0.0);
    }
    None
}

fn node_document_y(
    dom: &core_arena::DomArena,
    layout: &layout::LayoutArena,
    node: NodeId,
) -> Option<f32> {
    let has_rect = |n: NodeId| -> Option<f32> {
        let r = *layout.node_rects.get(n.index())?;
        if r[2] > 0.0 || r[3] > 0.0 || r[1] > 0.0 {
            Some(r[1])
        } else {
            None
        }
    };
    if let Some(y) = has_rect(node) {
        return Some(y);
    }
    // Empty inline anchor (e.g. `<span id="History"></span>`): check descendants, then ancestors.
    for desc in dom.descendants(node) {
        if let Some(y) = has_rect(desc) {
            return Some(y);
        }
    }
    let mut cur = dom.parent(node);
    while let Some(p) = cur {
        if let Some(y) = has_rect(p) {
            return Some(y);
        }
        cur = dom.parent(p);
    }
    None
}

fn logical_key_name(key: &Key) -> Option<&str> {
    match key {
        Key::Named(NamedKey::Enter) => Some("Enter"),
        Key::Named(NamedKey::Escape) => Some("Escape"),
        Key::Named(NamedKey::Backspace) => Some("Backspace"),
        Key::Named(NamedKey::Tab) => Some("Tab"),
        Key::Named(NamedKey::ArrowUp) => Some("ArrowUp"),
        Key::Named(NamedKey::ArrowDown) => Some("ArrowDown"),
        Key::Named(NamedKey::ArrowLeft) => Some("ArrowLeft"),
        Key::Named(NamedKey::ArrowRight) => Some("ArrowRight"),
        Key::Character(c) => Some(c.as_str()),
        _ => None,
    }
}

fn viewport_height(window_height: u32) -> u32 {
    window_height
        .saturating_sub(CHROME_HEIGHT + STATUS_HEIGHT)
        .max(60)
}

fn error_page(url: &str, err: &str, width: u32, height: u32) -> LoadedPage {
    let html = format!(
        "<!doctype html><html><head><title>Load Error</title>\
         <style>body {{ font-family: sans-serif; padding: 32px; background: #fafafa; color: #222; }}\
         .box {{ max-width: 640px; margin: 40px auto; padding: 24px; background: #fff; border: 1px solid #ddd; }}\
         h1 {{ color: #b91c1c; margin-top: 0; }} code {{ background: #f3f4f6; padding: 2px 6px; }}</style>\
         </head><body><div class=\"box\"><h1>Failed to load page</h1>\
         <p>URL: <code>{url}</code></p><p>{err}</p></div></body></html>"
    );
    let mut page = load_html_in_memory(&html, width, height);
    page.resources.final_url = url.to_string();
    page
}

/// Launch the interactive desktop browser window.
pub fn run_window(
    initial_url: String,
    width: u32,
    height: u32,
    debug_prefetch: bool,
    debug_template: bool,
) -> Result<(), String> {
    let event_loop = EventLoop::new().map_err(|e| format!("failed to create event loop: {e}"))?;
    let mut app = BrowserApp::new(initial_url, width, height, debug_prefetch, debug_template);
    event_loop
        .run_app(&mut app)
        .map_err(|e| format!("event loop error: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_decodes_utf8_wikipedia_fragments() {
        assert_eq!(
            percent_decode_fragment("2006%E2%80%932009:_Early_years"),
            "2006\u{2013}2009:_Early_years"
        );
        assert_eq!(percent_decode_fragment("C%2B%2B"), "C++");
        assert_eq!(percent_decode_fragment("History"), "History");
    }

    #[test]
    fn resolves_fragment_targets_for_ids_encoded_ids_empty_anchors_and_top() {
        let doc = r#"<!doctype html>
            <style>body { margin: 0; } .spacer { height: 600px; }</style>
            <div class="spacer"></div>
            <h2 id="History">History</h2>
            <div class="spacer"></div>
            <h2 id="2006–2009">Early years</h2>
            <div class="spacer"></div>
            <div><span id="empty-anchor"></span><p>After empty span</p></div>
            <div class="spacer"></div>
            <div><a name="legacy"></a><p>Legacy anchor</p></div>
        "#;
        let parsed = html::parse_html(doc);
        let vp = css::Viewport {
            width: 800.0,
            height: 600.0,
        };
        let css_refs: Vec<&str> = parsed.inline_styles.iter().map(String::as_str).collect();
        let styles = css::compute_styles_from_css(
            &parsed.dom,
            &css_refs,
            vp,
            css::InteractionState::default(),
        );
        let layout_arena = layout::layout_document(
            &parsed.dom,
            &styles,
            vp,
            layout::FontSet::global(),
            &layout::ImageSizes::new(),
        );

        assert_eq!(find_fragment_target_y(&parsed.dom, &layout_arena, ""), Some(0.0));
        assert_eq!(find_fragment_target_y(&parsed.dom, &layout_arena, "top"), Some(0.0));

        let y_hist = find_fragment_target_y(&parsed.dom, &layout_arena, "History").expect("History id");
        assert!((580.0..=620.0).contains(&y_hist), "y_hist={y_hist}");

        let y_enc = find_fragment_target_y(&parsed.dom, &layout_arena, "2006%E2%80%932009")
            .expect("percent-encoded UTF-8 id");
        assert!(y_enc > y_hist + 550.0, "y_enc={y_enc}, y_hist={y_hist}");

        let y_empty =
            find_fragment_target_y(&parsed.dom, &layout_arena, "empty-anchor").expect("empty span id");
        assert!(y_empty > y_enc + 550.0, "y_empty={y_empty}, y_enc={y_enc}");

        let y_legacy =
            find_fragment_target_y(&parsed.dom, &layout_arena, "legacy").expect("legacy <a name>");
        assert!(
            y_legacy > y_empty + 550.0,
            "y_legacy={y_legacy}, y_empty={y_empty}"
        );

        assert_eq!(
            find_fragment_target_y(&parsed.dom, &layout_arena, "does-not-exist"),
            None
        );
    }
}

/// Returns the percent-decoded script of a `javascript:` URL (ASCII case-insensitive scheme,
/// leading whitespace/C0 controls ignored as by the URL parser), or `None` for other URLs.
fn javascript_url_body(url: &str) -> Option<String> {
    let t = url.trim_start_matches(|c: char| c <= ' ');
    let scheme = t.get(..11)?;
    if !scheme.eq_ignore_ascii_case("javascript:") {
        return None;
    }
    let bytes = crate::pipeline::percent_decode_bytes(&t[11..]);
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod javascript_url_tests {
    use super::javascript_url_body;

    #[test]
    fn detects_and_decodes_javascript_urls() {
        assert_eq!(
            javascript_url_body("javascript:document.searchsite.submit();").as_deref(),
            Some("document.searchsite.submit();")
        );
        assert_eq!(javascript_url_body("  JavaScript:a%20=%201").as_deref(), Some("a = 1"));
        assert_eq!(javascript_url_body("https://example.com/javascript:x"), None);
        assert_eq!(javascript_url_body("java"), None);
    }
}
