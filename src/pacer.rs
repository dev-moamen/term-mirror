//! Adaptive pacing and rolling bandwidth limiting.
//!
//! * [`Pacer`] owns the target FPS and backs off the inter-frame interval when
//!   terminal writes (`write` + `flush`) block or take a large fraction of the
//!   frame budget; it recovers gradually after a streak of fast writes.
//! * [`RateLimiter`] enforces `--max-kbps` over a one-second rolling window of
//!   wire bytes, returning how long to wait before the next frame may be sent.

use std::collections::VecDeque;
use std::time::Duration;

const BACKOFF_FACTOR: f64 = 1.5;
const MAX_BACKOFF: f64 = 4.0;
const RECOVERY_STREAK: u32 = 8;
const RECOVERY_FACTOR: f64 = 0.85;
const MIN_SLOW_THRESHOLD: Duration = Duration::from_millis(15);

/// Adaptive inter-frame pacing driven by observed write/flush latency.
#[derive(Debug, Clone)]
pub struct Pacer {
    fps: u32,
    base: Duration,
    current: Duration,
    good_streak: u32,
}

impl Pacer {
    pub fn new(fps: u32) -> Self {
        let fps = fps.clamp(1, 60);
        let base = Duration::from_secs_f64(1.0 / fps as f64);
        Self {
            fps,
            base,
            current: base,
            good_streak: 0,
        }
    }

    pub fn fps(&self) -> u32 {
        self.fps
    }

    /// Change the target FPS and reset adaptive backoff.
    pub fn set_fps(&mut self, fps: u32) {
        let fps = fps.clamp(1, 60);
        self.fps = fps;
        self.base = Duration::from_secs_f64(1.0 / fps as f64);
        self.current = self.base;
        self.good_streak = 0;
    }

    pub fn base_interval(&self) -> Duration {
        self.base
    }

    /// Current effective inter-frame interval (`base_interval` scaled by the
    /// adaptive backoff multiplier).
    pub fn interval(&self) -> Duration {
        self.current
    }

    /// Write duration above which a frame is considered backpressured.
    pub fn slow_threshold(&self) -> Duration {
        (self.base / 2).max(MIN_SLOW_THRESHOLD)
    }

    pub fn backoff_multiplier(&self) -> f64 {
        self.current.as_secs_f64() / self.base.as_secs_f64().max(f64::EPSILON)
    }

    /// Feed back the measured duration of one frame's write + flush.
    pub fn observe_write(&mut self, write_time: Duration) {
        if write_time > self.slow_threshold() {
            let max = self.base.mul_f64(MAX_BACKOFF);
            let next = self.current.mul_f64(BACKOFF_FACTOR);
            // `min(max)` keeps a ceiling of 4x the base interval.
            self.current = if next > max { max } else { next };
            self.good_streak = 0;
        } else {
            self.good_streak = self.good_streak.saturating_add(1);
            if self.good_streak >= RECOVERY_STREAK {
                self.good_streak = 0;
                let next = self.current.mul_f64(RECOVERY_FACTOR);
                self.current = if next < self.base { self.base } else { next };
            }
        }
    }
}

/// Rolling one-second wire-byte budget (`--max-kbps`, kilobits per second with
/// 1 kbps = 1000 bits/s). `max_kbps == 0` means unlimited.
#[derive(Debug, Clone)]
pub struct RateLimiter {
    bytes_per_sec: u64,
    window_ms: u64,
    entries: VecDeque<(u64, u64)>, // (timestamp_ms, bytes)
}

impl RateLimiter {
    pub fn new(max_kbps: u64) -> Self {
        Self {
            bytes_per_sec: max_kbps.saturating_mul(1000) / 8,
            window_ms: 1000,
            entries: VecDeque::new(),
        }
    }

    pub fn unlimited(&self) -> bool {
        self.bytes_per_sec == 0
    }

    pub fn bytes_per_sec(&self) -> u64 {
        self.bytes_per_sec
    }

    fn window_budget(&self) -> u64 {
        self.bytes_per_sec.saturating_mul(self.window_ms) / 1000
    }

    fn purge(&mut self, now_ms: u64) {
        while let Some(&(ts, _)) = self.entries.front() {
            if ts.saturating_add(self.window_ms) <= now_ms {
                self.entries.pop_front();
            } else {
                break;
            }
        }
    }

    /// Bytes recorded inside the rolling window ending at `now_ms`.
    pub fn usage(&mut self, now_ms: u64) -> u64 {
        self.purge(now_ms);
        self.entries.iter().map(|&(_, b)| b).sum()
    }

    /// How long to wait before sending `next_bytes` would keep the total wire
    /// bytes in any rolling one-second window at or below the budget.
    ///
    /// A single frame larger than the entire budget is still allowed to make
    /// progress, but only after the window has drained (so consecutive
    /// oversized frames are spaced roughly one window apart).
    pub fn delay_for(&mut self, now_ms: u64, next_bytes: u64) -> Duration {
        if self.unlimited() {
            return Duration::ZERO;
        }
        self.purge(now_ms);
        let budget = self.window_budget();
        if budget == 0 {
            return Duration::ZERO;
        }
        let current: u64 = self.entries.iter().map(|&(_, b)| b).sum();
        if current.saturating_add(next_bytes) <= budget {
            return Duration::ZERO;
        }
        let allowed_others = budget.saturating_sub(next_bytes);
        let mut remaining = current;
        let mut wait_ms = 0u64;
        for &(ts, bytes) in &self.entries {
            if remaining <= allowed_others {
                break;
            }
            remaining = remaining.saturating_sub(bytes);
            let expiry = ts.saturating_add(self.window_ms);
            wait_ms = wait_ms.max(expiry.saturating_sub(now_ms));
        }
        Duration::from_millis(wait_ms)
    }

    /// Record that `bytes` were (or will be) written at `now_ms`.
    pub fn record(&mut self, now_ms: u64, bytes: u64) {
        if self.unlimited() || bytes == 0 {
            return;
        }
        self.purge(now_ms);
        self.entries.push_back((now_ms, bytes));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pacer_interval_matches_fps() {
        let p = Pacer::new(10);
        assert_eq!(p.base_interval(), Duration::from_millis(100));
        assert_eq!(p.interval(), Duration::from_millis(100));
        let p = Pacer::new(25);
        assert!((p.interval().as_secs_f64() - 0.04).abs() < 1e-9);
        // clamps
        assert_eq!(Pacer::new(0).fps(), 1);
        assert_eq!(Pacer::new(1000).fps(), 60);
    }

    #[test]
    fn pacer_backs_off_on_slow_writes_and_caps_at_4x() {
        let mut p = Pacer::new(10);
        let slow = Duration::from_millis(80);
        p.observe_write(slow);
        assert!(
            (p.backoff_multiplier() - 1.5).abs() < 1e-6,
            "{}",
            p.backoff_multiplier()
        );
        assert_eq!(p.interval(), Duration::from_millis(150));
        for _ in 0..10 {
            p.observe_write(slow);
        }
        assert!((p.backoff_multiplier() - 4.0).abs() < 1e-6);
        assert_eq!(p.interval(), Duration::from_millis(400));
    }

    #[test]
    fn pacer_ignores_fast_writes_until_recovery_streak() {
        let mut p = Pacer::new(10);
        p.observe_write(Duration::from_millis(80));
        assert_eq!(p.interval(), Duration::from_millis(150));
        for _ in 0..(RECOVERY_STREAK - 1) {
            p.observe_write(Duration::from_millis(2));
            assert_eq!(p.interval(), Duration::from_millis(150));
        }
        p.observe_write(Duration::from_millis(2));
        assert!(p.interval() < Duration::from_millis(150));
        assert!(p.interval() >= Duration::from_millis(100));
        // Eventually returns to the target interval, never below it.
        for _ in 0..200 {
            p.observe_write(Duration::from_millis(1));
        }
        assert_eq!(p.interval(), Duration::from_millis(100));
    }

    #[test]
    fn pacer_set_fps_resets_backoff_and_threshold_moves() {
        let mut p = Pacer::new(10);
        p.observe_write(Duration::from_millis(80));
        assert!(p.interval() > Duration::from_millis(100));
        p.set_fps(20);
        assert_eq!(p.fps(), 20);
        assert_eq!(p.interval(), Duration::from_millis(50));
        assert_eq!(p.base_interval(), Duration::from_millis(50));
        // 20 ms is below half of a 50 ms frame (25 ms), so not slow
        p.observe_write(Duration::from_millis(20));
        assert_eq!(p.interval(), Duration::from_millis(50));
        // 30 ms is above 25 ms -> backoff
        p.observe_write(Duration::from_millis(30));
        assert!(p.interval() > Duration::from_millis(50));
    }

    #[test]
    fn slow_threshold_has_floor_for_high_fps() {
        let p = Pacer::new(60); // base 16.67ms, half = 8.3ms < 15ms floor
        assert_eq!(p.slow_threshold(), Duration::from_millis(15));
    }

    #[test]
    fn rate_limiter_unlimited_is_always_zero() {
        let mut l = RateLimiter::new(0);
        assert!(l.unlimited());
        l.record(0, 10_000_000);
        assert_eq!(l.delay_for(0, 10_000_000), Duration::ZERO);
        assert_eq!(l.usage(0), 0);
    }

    #[test]
    fn rate_limiter_allows_within_budget() {
        // 800 kbps = 100,000 bytes/s
        let mut l = RateLimiter::new(800);
        assert_eq!(l.bytes_per_sec(), 100_000);
        assert_eq!(l.delay_for(0, 50_000), Duration::ZERO);
        l.record(0, 50_000);
        assert_eq!(l.delay_for(0, 50_000), Duration::ZERO);
        l.record(0, 50_000);
        assert_eq!(l.usage(0), 100_000);
        // budget is full now; next frame must wait for entries to expire
        assert_eq!(l.delay_for(0, 10_000), Duration::from_millis(1000));
        assert_eq!(l.delay_for(500, 10_000), Duration::from_millis(500));
        assert_eq!(l.delay_for(1000, 10_000), Duration::ZERO);
    }

    #[test]
    fn rate_limiter_partial_expiry_waits_just_enough() {
        let mut l = RateLimiter::new(800); // 100,000 B per 1000 ms
        l.record(0, 40_000);
        l.record(400, 40_000);
        // At t=500: current 80,000; next 30,000 -> need <= 70,000 others.
        // Oldest entry at t=0 (40,000) expires at t=1000, so wait 500 ms.
        assert_eq!(l.delay_for(500, 30_000), Duration::from_millis(500));
        // An entry exactly expiring at now is already purged.
        assert_eq!(l.usage(1000), 40_000);
    }

    #[test]
    fn rate_limiter_spaces_oversized_frames_by_a_full_window() {
        let mut l = RateLimiter::new(800); // budget 100,000
        let huge = 150_000;
        assert_eq!(l.delay_for(0, huge), Duration::ZERO);
        l.record(0, huge);
        // Even a tiny follow-up has to wait until the huge frame leaves the window.
        assert_eq!(l.delay_for(100, 1_000), Duration::from_millis(900));
        // After the window drains, the next huge frame is allowed again.
        assert_eq!(l.delay_for(1000, huge), Duration::ZERO);
        l.record(1000, huge);
        assert_eq!(l.delay_for(1000, huge), Duration::from_millis(1000));
    }

    #[test]
    fn rate_limiter_purges_old_entries() {
        let mut l = RateLimiter::new(80); // 10,000 B/s
        l.record(0, 9_000);
        l.record(100, 1_000);
        assert_eq!(l.usage(100), 10_000);
        assert_eq!(l.usage(1000), 1_000);
        assert_eq!(l.usage(1100), 0);
        assert_eq!(l.delay_for(1100, 10_000), Duration::ZERO);
    }
}
