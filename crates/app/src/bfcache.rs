//! Instant Back-Forward Cache (`BfCache`) with Motor-Intent Back-Button Pre-Materialization.
//!
//! Keeps the last `MAX_BF_ENTRIES` visited `LoadedPage`s (DOM + `StyleTable` + `LayoutArena` +
//! scroll position) in a memory-bounded cache. A lightweight 2D ballistic ray predictor watches
//! window-space cursor motion toward the top-left Back button and pre-rasterizes the previous
//! page's viewport into an off-screen `Framebuffer` ~150–300 ms *before* the click lands.

use std::collections::{HashMap, VecDeque};
use std::time::Instant;

use paint::Framebuffer;

use crate::pipeline::LoadedPage;
use crate::prefetch::{LinkTarget, ray_aabb_intersect};

/// Maximum number of snapshots kept in the Back-Forward cache.
pub const MAX_BF_ENTRIES: usize = 6;
/// Soft memory budget for cached DOM + style + layout arenas (24 MB).
pub const MAX_BF_BYTES: usize = 24 * 1024 * 1024;
/// Top-left Back button hit-test funnel `[x, y, w, h]` in window coordinates.
pub const BACK_BUTTON_FUNNEL: [f32; 4] = [0.0, 0.0, 48.0, 46.0];

/// Snapshot of a visited page stored in `BfCache`.
pub struct BfEntry {
    pub url: String,
    pub page: LoadedPage,
    pub scroll_y: f32,
    pub link_targets: Vec<LinkTarget>,
    pub viewport_size: (u32, u32),
    pub memory_bytes: usize,
}

impl BfEntry {
    pub fn new(
        page: LoadedPage,
        scroll_y: f32,
        link_targets: Vec<LinkTarget>,
        viewport_size: (u32, u32),
    ) -> Self {
        let memory_bytes = page.timings.dom_memory_bytes
            + page.timings.style_memory_bytes
            + page.timings.layout_memory_bytes;
        let url = page.resources.final_url.clone();
        Self {
            url,
            page,
            scroll_y,
            link_targets,
            viewport_size,
            memory_bytes,
        }
    }
}

/// Pre-rasterized off-screen framebuffer ready to swap in O(1) on Back click.
pub struct PreMaterializedFrame {
    pub history_idx: usize,
    pub width: u32,
    pub height: u32,
    pub scroll_y: f32,
    pub fb: Framebuffer,
    pub paint_us: u64,
}

/// Memory-bounded Back-Forward cache keyed by `history_idx`.
pub struct BfCache {
    entries: HashMap<usize, BfEntry>,
    order: VecDeque<usize>,
    total_bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

impl Default for BfCache {
    fn default() -> Self {
        Self::new(MAX_BF_ENTRIES, MAX_BF_BYTES)
    }
}

impl BfCache {
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
            max_entries: max_entries.max(1),
            max_bytes: max_bytes.max(1024),
        }
    }

    pub fn store(&mut self, history_idx: usize, entry: BfEntry) {
        if let Some(old) = self.entries.remove(&history_idx) {
            self.total_bytes = self.total_bytes.saturating_sub(old.memory_bytes);
            self.order.retain(|&idx| idx != history_idx);
        }
        if entry.memory_bytes > self.max_bytes {
            return;
        }
        while self.entries.len() >= self.max_entries
            || self.total_bytes + entry.memory_bytes > self.max_bytes
        {
            let Some(evict_idx) = self.order.pop_front() else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&evict_idx) {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.memory_bytes);
            }
        }
        self.total_bytes += entry.memory_bytes;
        self.order.push_back(history_idx);
        self.entries.insert(history_idx, entry);
    }

    pub fn get(&self, history_idx: usize) -> Option<&BfEntry> {
        self.entries.get(&history_idx)
    }

    pub fn take(&mut self, history_idx: usize) -> Option<BfEntry> {
        let entry = self.entries.remove(&history_idx)?;
        self.total_bytes = self.total_bytes.saturating_sub(entry.memory_bytes);
        self.order.retain(|&idx| idx != history_idx);
        Some(entry)
    }

    /// Evicts any cached forward entries strictly after `max_idx` (e.g., on new navigation).
    pub fn truncate_after(&mut self, max_idx: usize) {
        let to_remove: Vec<usize> = self
            .entries
            .keys()
            .copied()
            .filter(|&k| k > max_idx)
            .collect();
        for idx in to_remove {
            if let Some(removed) = self.entries.remove(&idx) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.memory_bytes);
            }
        }
        self.order.retain(|&idx| idx <= max_idx);
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

/// Window-space ballistic motor-intent predictor targeting the top-left Back button.
#[derive(Debug, Default)]
pub struct BackButtonMotorPredictor {
    last_pos: Option<(f32, f32)>,
    last_time: Option<Instant>,
    vx: f32,
    vy: f32,
}

impl BackButtonMotorPredictor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.last_pos = None;
        self.last_time = None;
        self.vx = 0.0;
        self.vy = 0.0;
    }

    /// Updates cursor kinematics in window coordinates and returns `Some(tta_ms)` if the
    /// cursor is entering or ballistically aiming at `target_rect` within `320 ms`.
    pub fn update(&mut self, x: f32, y: f32, now: Instant, target_rect: [f32; 4]) -> Option<f32> {
        // Direct proximity / hover over the Back button funnel.
        let in_funnel = x >= target_rect[0]
            && x <= target_rect[0] + target_rect[2]
            && y >= target_rect[1]
            && y <= target_rect[1] + target_rect[3];

        let Some((px, py)) = self.last_pos else {
            self.last_pos = Some((x, y));
            self.last_time = Some(now);
            return in_funnel.then_some(0.0);
        };
        let dt = now
            .saturating_duration_since(self.last_time.unwrap_or(now))
            .as_secs_f32();
        self.last_pos = Some((x, y));
        self.last_time = Some(now);

        if in_funnel {
            return Some(0.0);
        }
        if dt <= 0.0005 || dt > 0.25 {
            self.vx = 0.0;
            self.vy = 0.0;
            return None;
        }

        let inst_vx = (x - px) / dt;
        let inst_vy = (y - py) / dt;
        // Exponential smoothing for stable direction vector.
        const ALPHA: f32 = 0.45;
        self.vx = self.vx * (1.0 - ALPHA) + inst_vx * ALPHA;
        self.vy = self.vy * (1.0 - ALPHA) + inst_vy * ALPHA;

        let speed = self.vx.hypot(self.vy);
        if speed < 160.0 {
            return None;
        }
        // Must be moving generally upward and leftward toward the top-left Back button.
        if self.vx > 0.0 || self.vy > 0.0 {
            return None;
        }

        let dx = self.vx / speed;
        let dy = self.vy / speed;
        let max_dist = (speed * 0.32).clamp(60.0, 520.0);
        let dist = ray_aabb_intersect(x, y, dx, dy, target_rect, 0.0, max_dist)?;
        let tta_ms = (dist / speed) * 1000.0;
        if tta_ms <= 320.0 { Some(tta_ms) } else { None }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::pipeline::load_html_in_memory;

    #[test]
    fn bfcache_stores_restores_truncates_and_evicts() {
        let mut cache = BfCache::new(2, 16 * 1024 * 1024);
        let p0 = load_html_in_memory("<html><body><h1>Page 0</h1></body></html>", 800, 600);
        let p1 = load_html_in_memory("<html><body><h1>Page 1</h1></body></html>", 800, 600);
        let p2 = load_html_in_memory("<html><body><h1>Page 2</h1></body></html>", 800, 600);

        cache.store(0, BfEntry::new(p0, 120.0, Vec::new(), (800, 600)));
        cache.store(1, BfEntry::new(p1, 240.0, Vec::new(), (800, 600)));
        assert_eq!(cache.len(), 2);

        // Storing index 2 should evict oldest (index 0).
        cache.store(2, BfEntry::new(p2, 360.0, Vec::new(), (800, 600)));
        assert_eq!(cache.len(), 2);
        assert!(cache.get(0).is_none());
        assert!(cache.get(1).is_some());
        assert!(cache.get(2).is_some());

        // Truncate after index 1 should drop index 2.
        cache.truncate_after(1);
        assert_eq!(cache.len(), 1);
        let restored = cache.take(1).expect("entry 1 must exist");
        assert!((restored.scroll_y - 240.0).abs() < 0.01);
        assert!(cache.is_empty());
    }

    #[test]
    fn motor_predictor_fires_on_ballistic_sweep_toward_back_button() {
        let mut pred = BackButtonMotorPredictor::new();
        let t0 = Instant::now();

        // Sweep from (260, 220) toward (20, 20) at ~1200 px/s.
        assert!(pred.update(260.0, 220.0, t0, BACK_BUTTON_FUNNEL).is_none());
        let hit1 = pred.update(
            230.0,
            195.0,
            t0 + Duration::from_millis(25),
            BACK_BUTTON_FUNNEL,
        );
        let hit2 = pred.update(
            190.0,
            162.0,
            t0 + Duration::from_millis(50),
            BACK_BUTTON_FUNNEL,
        );
        let tta = hit1.or(hit2).expect("ballistic sweep toward Back must trigger");
        assert!(tta > 0.0 && tta <= 320.0, "unexpected tta={tta}");

        // Moving away (down-right) must NOT trigger.
        pred.reset();
        assert!(pred.update(100.0, 100.0, t0, BACK_BUTTON_FUNNEL).is_none());
        assert!(
            pred.update(
                150.0,
                160.0,
                t0 + Duration::from_millis(25),
                BACK_BUTTON_FUNNEL
            )
            .is_none()
        );
    }
}
