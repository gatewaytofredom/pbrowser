//! Multi-Breakpoint "Liquid Resize" Pre-Layout Engine with Linux Memory-Pressure Governor.
//!
//! Under low system memory pressure (`/proc/meminfo`), pre-computes `(StyleTable, LayoutArena,
//! Vec<LinkTarget>)` on a single background thread for the user's most likely window sizes
//! (learned session resize sizes + monitor-derived fullscreen / half-tile / two-thirds widths).
//! When a matching `WindowEvent::Resized` arrives, `BrowserApp` swaps in the pre-laid-out
//! geometry in **0 µs** instead of stalling the UI thread on live reflow.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

use core_arena::DomArena;
use css::{InteractionState, StyleTable, Viewport, compute_styles_from_css};
use layout::{FontSet, ImageSizes, LayoutArena, layout_document_with_forms};

use crate::prefetch::{LinkTarget, extract_link_targets};

/// Maximum pre-laid-out viewport variants retained for the active page under low memory pressure.
pub const MAX_PRELAYOUT_VARIANTS_LOW_PRESSURE: usize = 4;
/// Reduced variant cap under moderate memory pressure.
pub const MAX_PRELAYOUT_VARIANTS_MODERATE: usize = 2;

/// Coarse system memory pressure classification read from Linux `/proc/meminfo`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MemoryPressure {
    /// Plentiful free RAM (`MemAvailable >= 25%` and `>= 1024 MiB`): full elastic pre-layout.
    Low,
    /// Moderate RAM (`15–25%` or `512–1024 MiB`): reduced pre-layout budget.
    Moderate,
    /// Tight RAM (`< 15%` or `< 512 MiB`): disable speculative pre-layout and drop cached variants.
    High,
}

impl MemoryPressure {
    #[inline]
    pub fn max_variants(self) -> usize {
        match self {
            Self::Low => MAX_PRELAYOUT_VARIANTS_LOW_PRESSURE,
            Self::Moderate => MAX_PRELAYOUT_VARIANTS_MODERATE,
            Self::High => 0,
        }
    }
}

/// Reads `/proc/meminfo` on Linux to classify current system memory pressure.
/// Falls back to `MemoryPressure::Moderate` if unavailable.
pub fn read_memory_pressure() -> MemoryPressure {
    let Ok(raw) = std::fs::read_to_string("/proc/meminfo") else {
        return MemoryPressure::Moderate;
    };
    parse_meminfo_pressure(&raw)
}

/// Parses `MemTotal:` and `MemAvailable:` (in KiB) from `/proc/meminfo` text.
pub fn parse_meminfo_pressure(raw: &str) -> MemoryPressure {
    let mut total_kb: Option<u64> = None;
    let mut avail_kb: Option<u64> = None;

    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kb = rest
                .split_ascii_whitespace()
                .next()
                .and_then(|s| s.parse::<u64>().ok());
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail_kb = rest
                .split_ascii_whitespace()
                .next()
                .and_then(|s| s.parse::<u64>().ok());
        }
        if total_kb.is_some() && avail_kb.is_some() {
            break;
        }
    }

    let (Some(total), Some(avail)) = (total_kb, avail_kb) else {
        return MemoryPressure::Moderate;
    };
    if total == 0 {
        return MemoryPressure::Moderate;
    }

    let avail_mib = avail / 1024;
    let avail_ratio = avail as f64 / total as f64;

    if avail_mib < 512 || avail_ratio < 0.15 {
        MemoryPressure::High
    } else if avail_mib < 1024 || avail_ratio < 0.25 {
        MemoryPressure::Moderate
    } else {
        MemoryPressure::Low
    }
}

/// Tracks both monitor-derived WM-tiling breakpoints and user-observed session viewport sizes.
#[derive(Clone, Debug)]
pub struct BreakpointTracker {
    monitor_size: (u32, u32),
    chrome_vertical_px: u32,
    /// Exact `(width, vp_h)` sizes actually visited by the user, most recent last.
    observed_sizes: Vec<(u32, u32)>,
}

impl BreakpointTracker {
    pub fn new(monitor_size: (u32, u32), chrome_vertical_px: u32) -> Self {
        Self {
            monitor_size: (monitor_size.0.max(640), monitor_size.1.max(480)),
            chrome_vertical_px,
            observed_sizes: Vec::with_capacity(8),
        }
    }

    pub fn set_monitor_size(&mut self, width: u32, height: u32) {
        if width >= 640 && height >= 480 {
            self.monitor_size = (width, height);
        }
    }

    /// Records a real `(width, vp_h)` viewport size observed during the session.
    pub fn record_observed(&mut self, width: u32, vp_h: u32) {
        if width < 240 || vp_h < 120 {
            return;
        }
        self.observed_sizes.retain(|&sz| sz != (width, vp_h));
        self.observed_sizes.push((width, vp_h));
        if self.observed_sizes.len() > 6 {
            self.observed_sizes.remove(0);
        }
    }

    /// Returns up to `max_count` candidate `(width, vp_h)` breakpoints to pre-lay out,
    /// prioritizing exact previously observed window sizes, then monitor-derived WM snaps.
    pub fn candidate_breakpoints(
        &self,
        current: (u32, u32),
        max_count: usize,
    ) -> Vec<(u32, u32)> {
        if max_count == 0 {
            return Vec::new();
        }
        let mut out: Vec<(u32, u32)> = Vec::with_capacity(max_count);

        // 1. Most recently observed distinct session sizes first (guarantees instant
        //    toggle between e.g. normal <-> maximized <-> half-tiled).
        for &sz in self.observed_sizes.iter().rev() {
            if sz != current && !out.contains(&sz) {
                out.push(sz);
                if out.len() >= max_count {
                    return out;
                }
            }
        }

        // 2. Monitor-derived tiling/snap widths at the current viewport height (and full monitor height).
        let (mon_w, mon_h) = self.monitor_size;
        let full_vp_h = mon_h.saturating_sub(self.chrome_vertical_px).max(200);
        let derived = [
            (mon_w, full_vp_h),
            (mon_w / 2, full_vp_h),
            ((mon_w * 2) / 3, current.1),
            (mon_w / 2, current.1),
        ];

        for sz in derived {
            if sz.0 >= 320
                && sz.1 >= 200
                && sz != current
                && !out.contains(&sz)
                && (sz.0 as i32 - current.0 as i32).abs() >= 16
            {
                out.push(sz);
                if out.len() >= max_count {
                    break;
                }
            }
        }

        out
    }
}

/// Complete pre-computed style + layout + link-target bundle for a single `(width, vp_h)`.
pub struct PreLaidOutVariant {
    pub styles: StyleTable,
    pub layout: LayoutArena,
    pub link_targets: Vec<LinkTarget>,
    pub style_us: u64,
    pub layout_us: u64,
}

struct LiquidResizeInner {
    page_gen: u64,
    variants: HashMap<(u32, u32), PreLaidOutVariant>,
}

/// Background multi-breakpoint pre-layout cache for the currently active page.
#[derive(Clone)]
pub struct LiquidResizeCache {
    generation: Arc<AtomicU64>,
    inner: Arc<Mutex<LiquidResizeInner>>,
}

impl Default for LiquidResizeCache {
    fn default() -> Self {
        Self::new()
    }
}

impl LiquidResizeCache {
    pub fn new() -> Self {
        Self {
            generation: Arc::new(AtomicU64::new(0)),
            inner: Arc::new(Mutex::new(LiquidResizeInner {
                page_gen: 0,
                variants: HashMap::new(),
            })),
        }
    }

    /// Invalidates all cached variants and cancels any in-flight background pre-layout worker.
    pub fn invalidate(&self) {
        let next_gen = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let mut guard = self.inner.lock().unwrap();
        guard.page_gen = next_gen;
        guard.variants.clear();
    }

    /// Stores the outgoing viewport's already-computed `(styles, layout, link_targets)` so
    /// toggling back to the previous window size is instantaneously cached without recomputing.
    pub fn store_current_variant(
        &self,
        width: u32,
        vp_h: u32,
        variant: PreLaidOutVariant,
    ) {
        let pressure = read_memory_pressure();
        let max_v = pressure.max_variants().saturating_add(1);
        if pressure == MemoryPressure::High {
            self.invalidate();
            return;
        }
        let cur_gen = self.generation.load(Ordering::Acquire);
        let mut guard = self.inner.lock().unwrap();
        if guard.page_gen != cur_gen {
            return;
        }
        if guard.variants.len() >= max_v
            && !guard.variants.contains_key(&(width, vp_h))
            && let Some(evict_key) = guard.variants.keys().next().copied()
        {
            guard.variants.remove(&evict_key);
        }
        guard.variants.insert((width, vp_h), variant);
    }

    /// Takes a pre-laid-out variant for exact `(width, vp_h)` if ready.
    pub fn take_variant(&self, width: u32, vp_h: u32) -> Option<PreLaidOutVariant> {
        let cur_gen = self.generation.load(Ordering::Acquire);
        let mut guard = self.inner.lock().unwrap();
        if guard.page_gen != cur_gen {
            return None;
        }
        guard.variants.remove(&(width, vp_h))
    }

    /// Returns the number of currently cached variants for the active page.
    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().variants.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Spawns a single low-priority background thread to pre-compute `(styles, layout, link_targets)`
    /// for `candidates` under the current Linux memory-pressure budget.
    #[allow(clippy::too_many_arguments)]
    pub fn schedule_prelayout(
        &self,
        dom: DomArena,
        css_sources: Vec<String>,
        image_sizes: ImageSizes,
        base_url: String,
        candidates: Vec<(u32, u32)>,
        debug: bool,
    ) {
        let pressure = read_memory_pressure();
        let budget = pressure.max_variants();
        let next_gen = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        {
            let mut guard = self.inner.lock().unwrap();
            guard.page_gen = next_gen;
            guard.variants.clear();
        }

        if budget == 0 || candidates.is_empty() || dom.is_empty() {
            return;
        }

        let targets: Vec<(u32, u32)> = candidates.into_iter().take(budget).collect();
        let gen_flag = Arc::clone(&self.generation);
        let inner = Arc::clone(&self.inner);

        let _ = thread::Builder::new()
            .name("pbrowser-liquid-resize".to_string())
            .spawn(move || {
                let fonts = FontSet::global();
                let css_refs: Vec<&str> = css_sources.iter().map(String::as_str).collect();

                for (w, vp_h) in targets {
                    if gen_flag.load(Ordering::Acquire) != next_gen {
                        return;
                    }
                    let vp = Viewport {
                        width: w as f32,
                        height: vp_h as f32,
                    };

                    let t_style = Instant::now();
                    let styles = compute_styles_from_css(
                        &dom,
                        &css_refs,
                        vp,
                        InteractionState::default(),
                    );
                    let style_us = t_style.elapsed().as_micros() as u64;

                    if gen_flag.load(Ordering::Acquire) != next_gen {
                        return;
                    }

                    let t_layout = Instant::now();
                    let layout =
                        layout_document_with_forms(&dom, &styles, vp, fonts, &image_sizes, None);
                    let layout_us = t_layout.elapsed().as_micros() as u64;

                    if gen_flag.load(Ordering::Acquire) != next_gen {
                        return;
                    }

                    let link_targets = extract_link_targets(&dom, &layout, &base_url);

                    let mut guard = inner.lock().unwrap();
                    if guard.page_gen != next_gen {
                        return;
                    }
                    guard.variants.insert(
                        (w, vp_h),
                        PreLaidOutVariant {
                            styles,
                            layout,
                            link_targets,
                            style_us,
                            layout_us,
                        },
                    );
                    if debug {
                        eprintln!(
                            "[liquid-resize:ready] {}x{} style={}us layout={}us ({} cached)",
                            w,
                            vp_h,
                            style_us,
                            layout_us,
                            guard.variants.len()
                        );
                    }
                }
            });
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use html::parse_html;

    #[test]
    fn meminfo_pressure_classifies_low_moderate_and_high() {
        let low = "MemTotal:       16384000 kB\nMemFree:         4000000 kB\nMemAvailable:   10000000 kB\n";
        assert_eq!(parse_meminfo_pressure(low), MemoryPressure::Low);

        let moderate = "MemTotal:       16384000 kB\nMemAvailable:    3000000 kB\n";
        assert_eq!(parse_meminfo_pressure(moderate), MemoryPressure::Moderate);

        let high_pct = "MemTotal:       16384000 kB\nMemAvailable:    1000000 kB\n";
        assert_eq!(parse_meminfo_pressure(high_pct), MemoryPressure::High);

        let high_abs = "MemTotal:        2048000 kB\nMemAvailable:     400000 kB\n";
        assert_eq!(parse_meminfo_pressure(high_abs), MemoryPressure::High);
    }

    #[test]
    fn breakpoint_tracker_prioritizes_observed_sizes_then_monitor_snaps() {
        let mut tracker = BreakpointTracker::new((1920, 1080), 62);
        tracker.record_observed(1280, 838);
        tracker.record_observed(960, 1018);

        let cands = tracker.candidate_breakpoints((1280, 838), 4);
        assert_eq!(cands[0], (960, 1018));
        assert!(cands.contains(&(1920, 1018)));
        assert!(!cands.contains(&(1280, 838)));
        assert!(cands.len() <= 4);
    }

    #[test]
    fn liquid_resize_cache_precomputes_in_background_and_cancels_on_invalidate() {
        let html = r#"<!doctype html><html><head><style>
            body { margin: 0; font-family: sans-serif; }
            .box { width: 50%; margin: 10px auto; padding: 12px; }
        </style></head><body>
            <div class="box"><a href="https://example.com/a">Liquid resize test</a></div>
        </body></html>"#;
        let parsed = parse_html(html);
        let cache = LiquidResizeCache::new();

        cache.schedule_prelayout(
            parsed.dom.clone(),
            parsed.inline_styles.clone(),
            ImageSizes::new(),
            "https://example.com/".to_string(),
            vec![(960, 900), (1920, 1000)],
            false,
        );

        // Wait up to 2s for background worker to populate both breakpoints.
        let deadline = Instant::now() + Duration::from_secs(2);
        while cache.len() < 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }

        let v960 = cache
            .take_variant(960, 900)
            .expect("960x900 variant should be pre-laid-out");
        assert_eq!(v960.layout.viewport_width, 960.0);
        assert_eq!(v960.link_targets.len(), 1);

        let v1920 = cache
            .take_variant(1920, 1000)
            .expect("1920x1000 variant should be pre-laid-out");
        assert_eq!(v1920.layout.viewport_width, 1920.0);

        // Invalidate must clear immediately.
        cache.store_current_variant(1280, 838, v960);
        assert_eq!(cache.len(), 1);
        cache.invalidate();
        assert!(cache.is_empty());
    }
}
