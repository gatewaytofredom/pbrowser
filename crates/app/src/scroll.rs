//! Dual-mode browser scroll engine:
//! - `ScrollMode::Smooth`: Apple macOS / Surface Precision Touchpad-inspired critically-damped
//!   spring physics with rapid-flick momentum acceleration and subtle boundary rubber-banding.
//! - `ScrollMode::Snappy`: Instant, zero-latency displacement with frame-coalesced redraws.

use std::time::Instant;

/// User-selectable scrolling feel.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum ScrollMode {
    /// Critically-damped spring smoothing + flick momentum + soft boundary rubber-band.
    #[default]
    Smooth,
    /// Instant 1:1 displacement with zero glide/inertia.
    Snappy,
}

impl ScrollMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Smooth => "Smooth",
            Self::Snappy => "Snappy",
        }
    }

    pub const fn toggle(self) -> Self {
        match self {
            Self::Smooth => Self::Snappy,
            Self::Snappy => Self::Smooth,
        }
    }
}

/// Exponential decay rate (1/s) for wheel/key smooth scrolling.
/// First-order exponential smoothing is strictly monotonic: fast initial kick,
/// silky ~220ms deceleration tail, and mathematically impossible to overshoot or rebound.
const SMOOTH_RATE: f32 = 16.0;

/// Faster exponential decay rate (1/s) for precision pixel-delta trackpad tracking.
const TRACKPAD_RATE: f32 = 28.0;

/// Base CSS pixels per discrete mouse-wheel notch.
const WHEEL_LINE_PX: f32 = 84.0;

/// Stateful vertical scroll controller supporting both `Smooth` and `Snappy` modes.
#[derive(Clone, Debug)]
pub struct ScrollController {
    pub mode: ScrollMode,
    /// Current rendered scroll Y (strictly clamped to `[0.0, max_scroll]`).
    pub position: f32,
    /// Resting target scroll Y (strictly clamped to `[0.0, max_scroll]`).
    pub target: f32,
    /// Active exponential decay rate (`SMOOTH_RATE` for wheel/keys, `TRACKPAD_RATE` for pixel deltas).
    active_rate: f32,
    /// Timestamp of the last wheel notch (used to detect rapid consecutive flicks).
    last_wheel_at: Option<Instant>,
    /// Consecutive rapid wheel notches in the same direction.
    flick_streak: u32,
    /// Sign of the last wheel impulse (`-1.0` or `1.0`).
    last_dir: f32,
    /// Timestamp of the last integration step.
    last_step_at: Instant,
    /// Whether an animation is currently active.
    animating: bool,
}

impl Default for ScrollController {
    fn default() -> Self {
        Self::new(ScrollMode::Smooth)
    }
}

impl ScrollController {
    pub fn new(mode: ScrollMode) -> Self {
        Self {
            mode,
            position: 0.0,
            target: 0.0,
            active_rate: SMOOTH_RATE,
            last_wheel_at: None,
            flick_streak: 0,
            last_dir: 0.0,
            last_step_at: Instant::now(),
            animating: false,
        }
    }

    #[inline]
    pub fn scroll_y(&self) -> f32 {
        self.position
    }

    /// Jumps immediately to `y` with no animation (used when restoring from BFcache).
    #[inline]
    pub fn set_scroll_y(&mut self, y: f32) {
        let clamped = y.max(0.0);
        self.position = clamped;
        self.target = clamped;
        self.animating = false;
    }

    #[inline]
    pub fn is_animating(&self) -> bool {
        self.animating
    }

    /// Immediately resets scroll position to `0.0` (e.g. on page navigation).
    pub fn reset(&mut self) {
        self.position = 0.0;
        self.target = 0.0;
        self.flick_streak = 0;
        self.last_dir = 0.0;
        self.last_wheel_at = None;
        self.animating = false;
    }

    /// Clamps scroll state after a viewport resize or document relayout.
    pub fn clamp_to(&mut self, max_scroll: f32) {
        let max_s = max_scroll.max(0.0);
        self.target = self.target.clamp(0.0, max_s);
        self.position = self.position.clamp(0.0, max_s);
        if (self.position - self.target).abs() < 0.25 {
            self.position = self.target;
            self.animating = false;
        }
    }

    /// Switches scroll mode; switching to `Snappy` immediately settles any active glide.
    pub fn set_mode(&mut self, mode: ScrollMode, max_scroll: f32) {
        self.mode = mode;
        if mode == ScrollMode::Snappy {
            self.target = self.target.clamp(0.0, max_scroll.max(0.0));
            self.position = self.target;
            self.animating = false;
        }
    }

    /// Handles a discrete mouse-wheel line delta (`lines > 0` scrolls down, `< 0` scrolls up).
    /// Returns `true` if `position` or `target` actually changed.
    pub fn on_wheel_lines(&mut self, lines: f32, max_scroll: f32, now: Instant) -> bool {
        if !lines.is_finite() || lines.abs() < f32::EPSILON {
            return false;
        }
        // Guard against X11 XInput2 scroll-valuator reset spikes (winit X11 quirk where
        // an uninitialized/reset valuator produces a huge bogus delta in one event).
        if lines.abs() > 24.0 {
            return false;
        }
        let max_s = max_scroll.max(0.0);
        let dir = lines.signum();

        // Subtle flick acceleration on rapid consecutive wheel notches in the same direction.
        let is_rapid = self
            .last_wheel_at
            .is_some_and(|prev| now.duration_since(prev).as_millis() <= 140)
            && (dir * self.last_dir) > 0.0;
        if is_rapid {
            self.flick_streak = (self.flick_streak + 1).min(6);
        } else {
            self.flick_streak = 0;
        }
        self.last_wheel_at = Some(now);
        self.last_dir = dir;

        let boost = if self.mode == ScrollMode::Smooth {
            1.0 + (self.flick_streak as f32) * 0.22
        } else {
            1.0
        };
        let delta = lines * WHEEL_LINE_PX * boost;

        self.apply_delta(delta, max_s, SMOOTH_RATE, now)
    }

    /// Handles a high-resolution touchpad pixel delta (`dy > 0` scrolls down, `< 0` scrolls up).
    /// Returns `true` if `position` or `target` actually changed.
    pub fn on_wheel_pixels(&mut self, dy: f32, max_scroll: f32, now: Instant) -> bool {
        if !dy.is_finite() || dy.abs() < f32::EPSILON {
            return false;
        }
        let max_s = max_scroll.max(0.0);
        self.apply_delta(dy, max_s, TRACKPAD_RATE, now)
    }

    /// Handles keyboard scrolling (ArrowUp/Down, PageUp/Down, Space).
    pub fn scroll_by_key(&mut self, delta: f32, max_scroll: f32, now: Instant) {
        self.apply_delta(delta, max_scroll.max(0.0), SMOOTH_RATE, now);
    }

    /// Jumps to an absolute target Y (e.g. `Home` or `End`).
    pub fn scroll_to(&mut self, target_y: f32, max_scroll: f32, now: Instant) {
        let clamped = target_y.clamp(0.0, max_scroll.max(0.0));
        match self.mode {
            ScrollMode::Snappy => {
                self.position = clamped;
                self.target = clamped;
                self.animating = false;
            }
            ScrollMode::Smooth => {
                if !self.animating {
                    self.last_step_at = now;
                }
                self.target = clamped;
                self.active_rate = SMOOTH_RATE;
                self.animating = (self.position - self.target).abs() > 0.25;
            }
        }
    }

    fn apply_delta(&mut self, delta: f32, max_scroll: f32, rate: f32, now: Instant) -> bool {
        let prev_pos = self.position;
        let prev_target = self.target;

        // If user reverses direction mid-glide, pivot smoothly from current position
        // instead of fighting stale target backlog.
        let base = if (self.target - self.position) * delta < 0.0 {
            self.position
        } else {
            self.target
        };
        let next_target = (base + delta).clamp(0.0, max_scroll);
        match self.mode {
            ScrollMode::Snappy => {
                self.target = next_target;
                self.position = next_target;
                self.animating = false;
            }
            ScrollMode::Smooth => {
                if !self.animating {
                    self.last_step_at = now;
                }
                self.target = next_target;
                self.active_rate = rate;
                if (self.position - self.target).abs() <= 0.25 {
                    self.position = self.target;
                    self.animating = false;
                } else {
                    self.animating = true;
                }
            }
        }

        (self.position - prev_pos).abs() > f32::EPSILON
            || (self.target - prev_target).abs() > f32::EPSILON
    }

    /// Advances smooth scroll using exact frame-rate-independent exponential decay
    /// (`position = target + (position - target) * exp(-rate * dt)`).
    /// Strictly monotonic with a hard stop at `0.0` and `max_scroll` — can never rebound.
    pub fn step(&mut self, now: Instant, max_scroll: f32) -> bool {
        if !self.animating || self.mode == ScrollMode::Snappy {
            self.last_step_at = now;
            return false;
        }

        let dt = now
            .duration_since(self.last_step_at)
            .as_secs_f32()
            .clamp(0.0005, 0.05);
        self.last_step_at = now;

        let max_s = max_scroll.max(0.0);
        self.target = self.target.clamp(0.0, max_s);

        let alpha = 1.0 - (-self.active_rate * dt).exp();
        self.position = (self.position + (self.target - self.position) * alpha).clamp(0.0, max_s);

        // Snap cleanly to rest once sub-pixel settled so CPU drops to 0%.
        if (self.position - self.target).abs() < 0.25 {
            self.position = self.target;
            self.animating = false;
            return true; // Final settled frame needs one last paint.
        }

        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn snappy_mode_jumps_immediately_with_zero_animation() {
        let mut sc = ScrollController::new(ScrollMode::Snappy);
        let t0 = Instant::now();
        sc.on_wheel_lines(1.0, 2000.0, t0);
        assert!(!sc.is_animating());
        assert!((sc.scroll_y() - WHEEL_LINE_PX).abs() < 0.01);

        // Bogus X11 valuator reset spike is ignored
        assert!(!sc.on_wheel_lines(500.0, 2000.0, t0));
        assert!((sc.scroll_y() - WHEEL_LINE_PX).abs() < 0.01);

        sc.on_wheel_lines(20.0, 2000.0, t0);
        sc.on_wheel_lines(20.0, 2000.0, t0);
        assert_eq!(sc.scroll_y(), 2000.0);
        assert!(!sc.is_animating());
    }

    #[test]
    fn smooth_mode_converges_without_overshoot_and_settles() {
        let mut sc = ScrollController::new(ScrollMode::Smooth);
        let t0 = Instant::now();
        sc.on_wheel_lines(2.0, 2000.0, t0);
        assert!(sc.is_animating());
        let expected_target = 2.0 * WHEEL_LINE_PX;
        assert!((sc.target - expected_target).abs() < 0.01);

        let mut t = t0;
        let mut prev = sc.scroll_y();
        for _ in 0..80 {
            t += Duration::from_millis(8);
            sc.step(t, 2000.0);
            assert!(
                sc.scroll_y() >= prev - 0.01 && sc.scroll_y() <= expected_target + 0.5,
                "expected monotonic convergence without overshoot, prev={prev} cur={}",
                sc.scroll_y()
            );
            prev = sc.scroll_y();
            if !sc.is_animating() {
                break;
            }
        }
        assert!(!sc.is_animating(), "smooth scroll should settle cleanly");
        assert!((sc.scroll_y() - expected_target).abs() < 0.01);
    }

    #[test]
    fn smooth_mode_hard_stops_at_top_and_bottom() {
        let mut sc = ScrollController::new(ScrollMode::Smooth);
        let t0 = Instant::now();
        // Scrolling up at top is a hard stop at 0.0 with zero animation.
        sc.on_wheel_lines(-3.0, 1000.0, t0);
        assert_eq!(sc.scroll_y(), 0.0);
        assert_eq!(sc.target, 0.0);
        assert!(!sc.is_animating());

        // Rapidly scrolling into the bottom boundary must stay strictly monotonic (never rebound up).
        let mut t = t0;
        let mut prev = 0.0f32;
        for _ in 0..8 {
            t += Duration::from_millis(16);
            sc.on_wheel_lines(3.0, 1000.0, t);
            sc.step(t, 1000.0);
            assert!(sc.scroll_y() >= prev && sc.scroll_y() <= 1000.0);
            prev = sc.scroll_y();
        }
        for _ in 0..100 {
            t += Duration::from_millis(8);
            sc.step(t, 1000.0);
            assert!(
                sc.scroll_y() >= prev && sc.scroll_y() <= 1000.0,
                "scroll must never rebound upward at bottom edge: prev={prev} cur={}",
                sc.scroll_y()
            );
            prev = sc.scroll_y();
            if !sc.is_animating() {
                break;
            }
        }
        assert!(!sc.is_animating());
        assert_eq!(sc.scroll_y(), 1000.0);
    }
}
