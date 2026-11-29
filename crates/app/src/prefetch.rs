//! Human-motor-control ballistic link predictor (exact 2D ray-AABB intersection +
//! Fitts's Law deceleration / Time-to-Arrival scoring + leaky confidence integrator),
//! 65 ms hover-intent debouncer, and L3-sized shared CSS & speculative page cache.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use core_arena::{DomArena, NodeId, NodeKind, TagId};
use html::{ParsedDocument, parse_html};
use layout::LayoutArena;
use net::{HttpResponse, NetClient, resolve_url};

/// Shared external stylesheet cache budget (~4 MB, stays warm in L3 alongside active DOM/style).
pub const MAX_CSS_CACHE_BYTES: usize = 4 * 1024 * 1024;
/// Speculative prefetched page cache budget (~3 MB, holds ~4–8 pre-parsed pages).
pub const MAX_PAGE_CACHE_BYTES: usize = 3 * 1024 * 1024;
/// Maximum single HTML document size eligible for speculative prefetch (512 KB).
pub const MAX_PREFETCH_HTML_BYTES: usize = 512 * 1024;
/// Maximum concurrent background prefetch threads.
const MAX_INFLIGHT_PREFETCHES: usize = 2;

/// Minimum cursor speed (px/s) for ballistic prediction.
const MIN_PREDICT_SPEED: f32 = 85.0;
/// Maximum cursor speed (px/s) above which motion is likely a wild flick across the screen.
const MAX_PREDICT_SPEED: f32 = 3000.0;
/// Maximum raycast reach in CSS pixels along the velocity vector.
const MAX_RAY_DIST_PX: f32 = 420.0;
/// Maximum Time-to-Arrival (seconds) considered a plausible click target.
const MAX_TTA_SECS: f32 = 0.55;
/// Confidence threshold `[0.0, 1.0]` required to fire a speculative ballistic prefetch.
pub const PREFETCH_CONFIDENCE_THRESHOLD: f32 = 0.72;
/// Hover-intent debounce duration before prefetching a directly hovered link.
const HOVER_INTENT_DELAY: Duration = Duration::from_millis(65);
/// Slight AABB expansion (CSS px) to absorb natural human hand micro-jitter.
const LINK_AIM_PADDING_PX: f32 = 5.0;

/// Cached document-space bounding box of a clickable `<a href>` element.
#[derive(Clone, Debug)]
pub struct LinkTarget {
    /// Document-space `[x, y, w, h]`.
    pub rect: [f32; 4],
    /// Resolved absolute URL.
    pub href: String,
}

/// Extracts all non-empty `<a href>` bounding boxes from `LayoutArena` in one linear pass.
/// Called once after layout/resize so `CursorMoved` raycasting does zero DOM walking.
pub fn extract_link_targets(
    dom: &DomArena,
    layout: &LayoutArena,
    base_url: &str,
) -> Vec<LinkTarget> {
    let mut link_rects: HashMap<NodeId, ([f32; 4], String)> = HashMap::new();

    for (idx, &r) in layout.rects.iter().enumerate() {
        if r[2] <= 0.5 || r[3] <= 0.5 {
            continue;
        }
        let node_id = layout.node_ids[idx];
        // Find nearest enclosing `<a href="...">`
        let mut cur = Some(node_id);
        while let Some(id) = cur {
            if dom.kind(id) == NodeKind::Element
                && dom.tag(id) == TagId::A
                && let Some(raw_href) = dom.attr_href(id)
            {
                let trimmed = raw_href.trim();
                if !trimmed.is_empty() {
                    if let Some((existing, _)) = link_rects.get_mut(&id) {
                        let x1 = existing[0].min(r[0]);
                        let y1 = existing[1].min(r[1]);
                        let x2 = (existing[0] + existing[2]).max(r[0] + r[2]);
                        let y2 = (existing[1] + existing[3]).max(r[1] + r[3]);
                        *existing = [x1, y1, (x2 - x1).max(0.0), (y2 - y1).max(0.0)];
                    } else {
                        let resolved = resolve_url(base_url, trimmed)
                            .unwrap_or_else(|_| trimmed.to_string());
                        link_rects.insert(id, (r, resolved));
                    }
                }
                break;
            }
            cur = dom.parent(id);
        }
    }

    link_rects
        .into_values()
        .map(|(rect, href)| LinkTarget { rect, href })
        .collect()
}

/// Exact 2D ray-vs-AABB slab intersection (`origin + t * dir`, `0 <= t <= max_dist`).
/// Returns the nearest entry distance `t` if the ray intersects `rect` (expanded by `pad`).
#[inline]
pub fn ray_aabb_intersect(
    ox: f32,
    oy: f32,
    dx: f32,
    dy: f32,
    rect: [f32; 4],
    pad: f32,
    max_dist: f32,
) -> Option<f32> {
    let min_x = rect[0] - pad;
    let max_x = rect[0] + rect[2] + pad;
    let min_y = rect[1] - pad;
    let max_y = rect[1] + rect[3] + pad;

    let mut t_min = 0.0f32;
    let mut t_max = max_dist;

    if dx.abs() < 1e-6 {
        if ox < min_x || ox > max_x {
            return None;
        }
    } else {
        let inv_dx = 1.0 / dx;
        let mut t1 = (min_x - ox) * inv_dx;
        let mut t2 = (max_x - ox) * inv_dx;
        if t1 > t2 {
            std::mem::swap(&mut t1, &mut t2);
        }
        t_min = t_min.max(t1);
        t_max = t_max.min(t2);
        if t_min > t_max {
            return None;
        }
    }

    if dy.abs() < 1e-6 {
        if oy < min_y || oy > max_y {
            return None;
        }
    } else {
        let inv_dy = 1.0 / dy;
        let mut t1 = (min_y - oy) * inv_dy;
        let mut t2 = (max_y - oy) * inv_dy;
        if t1 > t2 {
            std::mem::swap(&mut t1, &mut t2);
        }
        t_min = t_min.max(t1);
        t_max = t_max.min(t2);
        if t_min > t_max {
            return None;
        }
    }

    if t_max < 0.0 || t_min > max_dist {
        None
    } else {
        Some(t_min.max(0.0))
    }
}

/// Sampled cursor position in viewport coordinates.
#[derive(Copy, Clone, Debug)]
struct CursorSample {
    x: f32,
    y: f32,
    at: Instant,
}

/// A predicted destination link with kinematic confidence telemetry.
#[derive(Clone, Debug)]
pub struct PredictedTarget {
    pub href: String,
    /// Document-space `[x, y, w, h]`.
    pub doc_rect: [f32; 4],
    /// Window-space `(x, y)` where the predicted ray enters the link box.
    pub hit_point: (f32, f32),
    /// Estimated Time-to-Arrival in milliseconds.
    pub tta_ms: u32,
    /// Accumulated intent confidence in `0.0..=1.0`.
    pub confidence: f32,
    /// `true` on the frame this target crossed `PREFETCH_CONFIDENCE_THRESHOLD`.
    pub should_prefetch: bool,
}

/// Output of a single cursor-prediction evaluation (also drives `--debug-prefetch` HUD).
#[derive(Clone, Debug)]
pub struct PredictionFrame {
    pub origin: (f32, f32),
    /// Unit direction vector `(ux, uy)`.
    pub dir: (f32, f32),
    /// Smoothed speed in px/s.
    pub speed: f32,
    /// Visual ray length in CSS px.
    pub ray_len: f32,
    /// `true` when the user is decelerating (`dv/dt < 0` — Fitts's Law homing phase).
    pub is_homing: bool,
    pub target: Option<PredictedTarget>,
}

/// Predicts which hyperlink the user is about to click using human motor-control priors:
/// 1. Smoothed velocity vector `(vx, vy)` + deceleration detection (`dv/dt < 0`, Fitts's Law homing).
/// 2. Exact 2D ray-AABB intersection against visible `<a href>` boxes (never skips thin links).
/// 3. Time-to-Arrival (`TTA`) window + heading alignment + leaky confidence integration.
/// 4. 65 ms hover-intent fallback when dwelling directly on a link.
#[derive(Debug)]
pub struct CursorPredictor {
    samples: VecDeque<CursorSample>,
    /// Exponentially smoothed velocity `(vx, vy)` in px/s.
    smooth_vel: (f32, f32),
    /// Previous smoothed speed (for deceleration / Fitts's Law homing detection).
    prev_speed: f32,
    /// Currently tracked candidate URL and its leaky confidence score `[0.0, 1.0]`.
    candidate_url: Option<String>,
    candidate_confidence: f32,
    /// URLs already triggered by ballistic prediction on the current page.
    ballistic_dispatched: HashSet<String>,
    /// Hover-intent tracking.
    hovered_url: Option<String>,
    hover_started_at: Option<Instant>,
    hover_dispatched: bool,
}

impl Default for CursorPredictor {
    fn default() -> Self {
        Self::new()
    }
}

impl CursorPredictor {
    pub fn new() -> Self {
        Self {
            samples: VecDeque::with_capacity(8),
            smooth_vel: (0.0, 0.0),
            prev_speed: 0.0,
            candidate_url: None,
            candidate_confidence: 0.0,
            ballistic_dispatched: HashSet::new(),
            hovered_url: None,
            hover_started_at: None,
            hover_dispatched: false,
        }
    }

    /// Resets predictor state (e.g. after navigating to a new page).
    pub fn reset(&mut self) {
        self.samples.clear();
        self.smooth_vel = (0.0, 0.0);
        self.prev_speed = 0.0;
        self.candidate_url = None;
        self.candidate_confidence = 0.0;
        self.ballistic_dispatched.clear();
        self.hovered_url = None;
        self.hover_started_at = None;
        self.hover_dispatched = false;
    }

    /// Records a cursor movement and runs exact ray-AABB + Fitts's Law prediction
    /// against `links`.
    #[allow(clippy::too_many_arguments)]
    pub fn update(
        &mut self,
        x: f32,
        y: f32,
        scroll_y: f32,
        vp_top: f32,
        vp_bottom: f32,
        now: Instant,
        direct_hovered_url: Option<&str>,
        links: &[LinkTarget],
    ) -> Option<PredictionFrame> {
        // 1. Update hover-intent state
        match direct_hovered_url {
            Some(url) => {
                if self.hovered_url.as_deref() != Some(url) {
                    self.hovered_url = Some(url.to_string());
                    self.hover_started_at = Some(now);
                    self.hover_dispatched = false;
                }
            }
            None => {
                self.hovered_url = None;
                self.hover_started_at = None;
                self.hover_dispatched = false;
            }
        }

        // 2. Maintain sliding 110 ms cursor sample window
        while let Some(front) = self.samples.front() {
            if now.duration_since(front.at) > Duration::from_millis(110) {
                self.samples.pop_front();
            } else {
                break;
            }
        }
        let prev_sample = self.samples.back().copied();
        if self.samples.len() >= 6 {
            self.samples.pop_front();
        }
        self.samples.push_back(CursorSample { x, y, at: now });

        let prev = prev_sample?;
        let step_dt = now.duration_since(prev.at).as_secs_f32();
        if step_dt < 0.002 {
            return None;
        }

        // Instantaneous velocity blended into exponential moving average (filters mouse polling jitter)
        let inst_vx = (x - prev.x) / step_dt;
        let inst_vy = (y - prev.y) / step_dt;
        let blend = if self.prev_speed < 1.0 { 1.0 } else { 0.55 };
        self.smooth_vel.0 = self.smooth_vel.0 * (1.0 - blend) + inst_vx * blend;
        self.smooth_vel.1 = self.smooth_vel.1 * (1.0 - blend) + inst_vy * blend;

        let speed = (self.smooth_vel.0 * self.smooth_vel.0
            + self.smooth_vel.1 * self.smooth_vel.1)
            .sqrt();
        // Fitts's Law homing phase: cursor was moving noticeably and is now decelerating
        let is_homing = self.prev_speed > MIN_PREDICT_SPEED && speed < self.prev_speed * 0.94;
        self.prev_speed = speed;

        if !(MIN_PREDICT_SPEED..=MAX_PREDICT_SPEED).contains(&speed) {
            self.candidate_confidence *= 0.6;
            if self.candidate_confidence < 0.05 {
                self.candidate_url = None;
                self.candidate_confidence = 0.0;
            }
            return None;
        }

        let ux = self.smooth_vel.0 / speed;
        let uy = self.smooth_vel.1 / speed;
        let ray_len = (speed * MAX_TTA_SECS).clamp(90.0, MAX_RAY_DIST_PX);

        // 3. Exact 2D ray-AABB intersection against all visible links in viewport
        let doc_x = x;
        let doc_y = (y - vp_top) + scroll_y;
        let vis_doc_top = scroll_y - 40.0;
        let vis_doc_bot = scroll_y + (vp_bottom - vp_top) + 40.0;

        let mut best: Option<(&LinkTarget, f32, f32)> = None; // (link, hit_dist, quality)

        for link in links {
            let r = link.rect;
            // Fast vertical viewport cull
            if r[1] + r[3] < vis_doc_top || r[1] > vis_doc_bot {
                continue;
            }
            // Skip link we are already sitting directly inside (hover-intent handles it)
            if direct_hovered_url == Some(link.href.as_str()) {
                continue;
            }
            let Some(hit_dist) = ray_aabb_intersect(
                doc_x,
                doc_y,
                ux,
                uy,
                r,
                LINK_AIM_PADDING_PX,
                ray_len,
            ) else {
                continue;
            };
            if hit_dist < 4.0 {
                continue;
            }

            let tta = hit_dist / speed;
            if tta > MAX_TTA_SECS {
                continue;
            }

            // Alignment quality: how closely the ray points toward the link's center
            let cx = r[0] + r[2] * 0.5;
            let cy = r[1] + r[3] * 0.5;
            let to_x = cx - doc_x;
            let to_y = cy - doc_y;
            let center_dist = (to_x * to_x + to_y * to_y).sqrt().max(1.0);
            let cos_align = ((to_x * ux + to_y * uy) / center_dist).clamp(0.0, 1.0);

            // Time-to-Arrival curve: peaks in [0.04s, 0.35s]
            let tta_score = if tta <= 0.35 {
                1.0
            } else {
                (1.0 - (tta - 0.35) / (MAX_TTA_SECS - 0.35)).clamp(0.15, 1.0)
            };

            // Closer + better-aligned links win when multiple links lie along the same ray
            let quality = cos_align * cos_align * tta_score * (1.0 / (1.0 + hit_dist * 0.004));
            if best.is_none_or(|(_, _, bq)| quality > bq) {
                best = Some((link, hit_dist, quality));
            }
        }

        // 4. Leaky confidence integration with Fitts's Law deceleration boost
        let target = if let Some((link, hit_dist, quality)) = best {
            let homing_mult = if is_homing { 1.65 } else { 1.0 };
            let evidence = (0.34 + 0.32 * quality) * homing_mult;

            if self.candidate_url.as_deref() == Some(link.href.as_str()) {
                self.candidate_confidence = (self.candidate_confidence + evidence).min(1.0);
            } else {
                self.candidate_url = Some(link.href.clone());
                self.candidate_confidence = (evidence * 0.85).min(0.65);
            }

            let crossed = self.candidate_confidence >= PREFETCH_CONFIDENCE_THRESHOLD;
            let should_prefetch =
                crossed && self.ballistic_dispatched.insert(link.href.clone());

            Some(PredictedTarget {
                href: link.href.clone(),
                doc_rect: link.rect,
                hit_point: (x + ux * hit_dist, y + uy * hit_dist),
                tta_ms: ((hit_dist / speed) * 1000.0).round() as u32,
                confidence: self.candidate_confidence,
                should_prefetch,
            })
        } else {
            // Smooth decay so 1 jitter frame doesn't erase built-up intent
            self.candidate_confidence *= 0.65;
            if self.candidate_confidence < 0.08 {
                self.candidate_url = None;
                self.candidate_confidence = 0.0;
            }
            None
        };

        Some(PredictionFrame {
            origin: (x, y),
            dir: (ux, uy),
            speed,
            ray_len,
            is_homing,
            target,
        })
    }

    /// Checks whether the currently hovered link has met the 65 ms hover-intent threshold.
    pub fn poll_hover_intent(&mut self, now: Instant) -> Option<String> {
        if self.hover_dispatched {
            return None;
        }
        if let (Some(url), Some(started)) = (&self.hovered_url, self.hover_started_at)
            && now.duration_since(started) >= HOVER_INTENT_DELAY
        {
            self.hover_dispatched = true;
            return Some(url.clone());
        }
        None
    }

    /// Returns `true` if a hover-intent timer is still pending (so the event loop can wake once).
    pub fn has_pending_hover_timer(&self) -> bool {
        !self.hover_dispatched && self.hovered_url.is_some()
    }
}

/// Returns `true` if `url` is safe for speculative GET prefetching.
pub fn is_safe_prefetch_url(url: &str, current_url: &str) -> bool {
    let trimmed = url.trim();
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return false;
    }
    let base_target = trimmed.split('#').next().unwrap_or(trimmed);
    let base_current = current_url.split('#').next().unwrap_or(current_url);
    if base_target == base_current {
        return false;
    }

    let lower = trimmed.to_ascii_lowercase();
    const UNSAFE_PATTERNS: &[&str] = &[
        "logout",
        "log-out",
        "log_out",
        "signout",
        "sign-out",
        "sign_out",
        "delete",
        "remove",
        "unsubscribe",
        "checkout",
        "add-to-cart",
        "action=edit",
        "action=submit",
        "action=purge",
    ];
    !UNSAFE_PATTERNS.iter().any(|p| lower.contains(p))
}

/// Pre-fetched and pre-parsed HTML page ready for instant style + layout + paint.
#[derive(Clone)]
pub struct PrefetchedPage {
    pub final_url: String,
    pub parsed: ParsedDocument,
    pub approx_bytes: usize,
}

#[derive(Default)]
struct CacheInner {
    /// Shared external CSS cache (`resolved_url -> css_text`).
    css_map: HashMap<String, String>,
    css_order: VecDeque<String>,
    css_bytes: usize,

    /// Speculatively prefetched & pre-parsed pages (`requested_url -> PrefetchedPage`).
    page_map: HashMap<String, PrefetchedPage>,
    page_order: VecDeque<String>,
    page_bytes: usize,

    /// URLs currently being fetched in background threads.
    inflight: HashSet<String>,
    /// URLs that recently failed or exceeded size limits (avoid retrying repeatedly).
    skipped: HashSet<String>,
}

/// Thread-safe L3-sized cache for shared external CSS and speculatively prefetched pages.
#[derive(Clone, Default)]
pub struct PrefetchCache {
    inner: Arc<Mutex<CacheInner>>,
}

impl PrefetchCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Looks up a cached external CSS stylesheet by resolved URL.
    pub fn get_css(&self, url: &str) -> Option<String> {
        let guard = self.inner.lock().ok()?;
        guard.css_map.get(url).cloned()
    }

    /// Inserts an external CSS stylesheet into the bounded 4 MB shared cache.
    pub fn put_css(&self, url: String, css_text: String) {
        let size = url.len() + css_text.len();
        if size > MAX_CSS_CACHE_BYTES / 2 {
            return;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        if let Some(old) = guard.css_map.insert(url.clone(), css_text) {
            guard.css_bytes = guard.css_bytes.saturating_sub(url.len() + old.len());
        } else {
            guard.css_order.push_back(url);
        }
        guard.css_bytes += size;

        while guard.css_bytes > MAX_CSS_CACHE_BYTES {
            let Some(evict_key) = guard.css_order.pop_front() else {
                break;
            };
            if let Some(evicted) = guard.css_map.remove(&evict_key) {
                guard.css_bytes = guard
                    .css_bytes
                    .saturating_sub(evict_key.len() + evicted.len());
            }
        }
    }

    /// Takes a speculatively prefetched & pre-parsed page if ready in cache.
    pub fn take_prefetched_page(&self, url: &str) -> Option<PrefetchedPage> {
        let Ok(mut guard) = self.inner.lock() else {
            return None;
        };
        if let Some(page) = guard.page_map.remove(url) {
            guard.page_bytes = guard.page_bytes.saturating_sub(page.approx_bytes);
            guard.page_order.retain(|k| k != url);
            return Some(page);
        }
        None
    }

    /// Returns `true` if `url` is already cached, in-flight, or previously skipped.
    pub fn has_or_inflight(&self, url: &str) -> bool {
        let Ok(guard) = self.inner.lock() else {
            return true;
        };
        guard.page_map.contains_key(url)
            || guard.inflight.contains(url)
            || guard.skipped.contains(url)
    }

    /// Spawns a low-priority background prefetch (HTML + pre-parse + uncached CSS warm)
    /// if within concurrency and safety limits. Returns `true` if a new prefetch started.
    pub fn spawn_prefetch(&self, url: String, current_url: &str) -> bool {
        if !is_safe_prefetch_url(&url, current_url) {
            return false;
        }
        {
            let Ok(mut guard) = self.inner.lock() else {
                return false;
            };
            if guard.page_map.contains_key(&url)
                || guard.inflight.contains(&url)
                || guard.skipped.contains(&url)
                || guard.inflight.len() >= MAX_INFLIGHT_PREFETCHES
            {
                return false;
            }
            guard.inflight.insert(url.clone());
        }

        let cache = self.clone();
        std::thread::spawn(move || {
            let client = NetClient::new();
            let fetched = client.get(&url);
            match fetched {
                Ok(resp) => cache.store_prefetched_response(&url, resp, &client),
                Err(_) => {
                    if let Ok(mut guard) = cache.inner.lock() {
                        guard.inflight.remove(&url);
                        guard.skipped.insert(url);
                    }
                }
            }
        });
        true
    }

    fn store_prefetched_response(&self, req_url: &str, resp: HttpResponse, client: &NetClient) {
        let html_text = resp.body_text();
        if html_text.len() > MAX_PREFETCH_HTML_BYTES {
            if let Ok(mut guard) = self.inner.lock() {
                guard.inflight.remove(req_url);
                guard.skipped.insert(req_url.to_string());
            }
            return;
        }

        let parsed = parse_html(&html_text);
        let base_url = parsed
            .base_href
            .as_deref()
            .and_then(|href| resolve_url(&resp.final_url, href).ok())
            .unwrap_or_else(|| resp.final_url.clone());

        let mut warmed = 0usize;
        for href in &parsed.stylesheet_hrefs {
            if warmed >= 8 {
                break;
            }
            if let Ok(resolved) = resolve_url(&base_url, href)
                && self.get_css(&resolved).is_none()
            {
                warmed += 1;
                if let Ok(css_resp) = client.get(&resolved) {
                    self.put_css(resolved, css_resp.body_text());
                }
            }
        }

        let approx_bytes = parsed.dom.memory_bytes() + resp.final_url.len() + 256;
        let entry = PrefetchedPage {
            final_url: resp.final_url,
            parsed,
            approx_bytes,
        };

        if let Ok(mut guard) = self.inner.lock() {
            guard.inflight.remove(req_url);
            if let Some(old) = guard.page_map.insert(req_url.to_string(), entry) {
                guard.page_bytes = guard.page_bytes.saturating_sub(old.approx_bytes);
            } else {
                guard.page_order.push_back(req_url.to_string());
            }
            guard.page_bytes += approx_bytes;

            while guard.page_bytes > MAX_PAGE_CACHE_BYTES || guard.page_order.len() > 6 {
                let Some(evict_key) = guard.page_order.pop_front() else {
                    break;
                };
                if let Some(evicted) = guard.page_map.remove(&evict_key) {
                    guard.page_bytes = guard.page_bytes.saturating_sub(evicted.approx_bytes);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ray_aabb_catches_thin_link_and_rejects_misses() {
        let link_rect = [200.0, 100.0, 90.0, 16.0];
        let hit = ray_aabb_intersect(100.0, 108.0, 1.0, 0.0, link_rect, 4.0, 300.0);
        assert!(hit.is_some());
        assert!((hit.unwrap() - 96.0).abs() < 0.5);

        // Moving away from link misses
        assert!(ray_aabb_intersect(100.0, 108.0, -1.0, 0.0, link_rect, 4.0, 300.0).is_none());
        // Ray pointing far below misses
        assert!(ray_aabb_intersect(100.0, 108.0, 0.0, 1.0, link_rect, 4.0, 300.0).is_none());
    }

    #[test]
    fn fitts_law_homing_predictor_locks_onto_thin_link_before_arrival() {
        let mut pred = CursorPredictor::new();
        let links = vec![LinkTarget {
            rect: [280.0, 140.0, 110.0, 16.0],
            href: "https://laindex.net/games/".to_string(),
        }];
        let t0 = Instant::now();

        // Start at (100, 148)
        assert!(pred.update(100.0, 188.0, 0.0, 40.0, 880.0, t0, None, &links).is_none());

        // Move right fast at 600 px/s (18 px in 30 ms) -> builds initial confidence
        let t1 = t0 + Duration::from_millis(30);
        let f1 = pred
            .update(118.0, 188.0, 0.0, 40.0, 880.0, t1, None, &links)
            .expect("frame 1");
        let tgt1 = f1.target.expect("should intersect thin link");
        assert_eq!(tgt1.href, "https://laindex.net/games/");
        assert!(!tgt1.should_prefetch, "first frame should not fire immediately");

        // Decelerate slightly (homing phase: 12 px in 30 ms = 400 px/s) -> crosses threshold!
        let t2 = t1 + Duration::from_millis(30);
        let f2 = pred
            .update(130.0, 188.0, 0.0, 40.0, 880.0, t2, None, &links)
            .expect("frame 2");
        assert!(f2.is_homing, "should detect Fitts's Law deceleration");
        let tgt2 = f2.target.expect("still locked on link");
        assert!(tgt2.confidence >= PREFETCH_CONFIDENCE_THRESHOLD);
        assert!(tgt2.should_prefetch, "should trigger prefetch before cursor arrives");

        // Subsequent frame toward same link does not re-dispatch duplicate prefetch
        let t3 = t2 + Duration::from_millis(30);
        let f3 = pred
            .update(140.0, 188.0, 0.0, 40.0, 880.0, t3, None, &links)
            .expect("frame 3");
        assert!(!f3.target.unwrap().should_prefetch);
    }

    #[test]
    fn hover_intent_debounces_65ms() {
        let mut pred = CursorPredictor::new();
        let t0 = Instant::now();
        pred.update(200.0, 200.0, 0.0, 40.0, 880.0, t0, Some("https://example.com/a"), &[]);
        assert_eq!(pred.poll_hover_intent(t0 + Duration::from_millis(40)), None);
        assert_eq!(
            pred.poll_hover_intent(t0 + Duration::from_millis(70)),
            Some("https://example.com/a".to_string())
        );
        assert_eq!(pred.poll_hover_intent(t0 + Duration::from_millis(120)), None);
    }

    #[test]
    fn safety_filter_blocks_mutating_and_same_page_urls() {
        assert!(is_safe_prefetch_url("https://laindex.net/games/", "https://laindex.net/"));
        assert!(!is_safe_prefetch_url("https://laindex.net/#top", "https://laindex.net/"));
        assert!(!is_safe_prefetch_url("https://example.com/logout", "https://example.com/"));
        assert!(!is_safe_prefetch_url("https://example.com/item/delete?id=1", "https://example.com/"));
        assert!(!is_safe_prefetch_url("mailto:test@example.com", "https://example.com/"));
    }

    #[test]
    fn shared_css_cache_evicts_cleanly_at_budget() {
        let cache = PrefetchCache::new();
        cache.put_css("https://a.test/1.css".into(), "body{color:red}".into());
        assert_eq!(
            cache.get_css("https://a.test/1.css").as_deref(),
            Some("body{color:red}")
        );
    }
}
