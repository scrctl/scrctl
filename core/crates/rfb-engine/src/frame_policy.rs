use std::time::Duration;

use tokio::time::Instant;

use crate::session::AppleFrameUpdateMode::{self, OnDemand, ServerDriven};

const MAX_ACTIVE_GAP: Duration = Duration::from_millis(300);
const MAX_HEALTHY_GAP: Duration = Duration::from_millis(150);
const HEALTHY_WINDOW: Duration = Duration::from_millis(1_200);
const PRESSURE_WINDOW: Duration = Duration::from_millis(350);
const INITIAL_HOLD: Duration = Duration::from_secs(2);
const LIVE_HOLD: Duration = Duration::from_secs(1);
const RETRY_HOLD: Duration = Duration::from_secs(12);
const TRANSFER_PRESSURE_WINDOW: Duration = Duration::from_secs(1);
const TRANSFER_RETRY_HOLD: Duration = Duration::from_secs(30);

// Sample independently of framebuffer boundaries: a busy DCT stream may
// consist almost entirely of small refinements. Ignore short network bursts.
pub(crate) const BACKLOG_INTERVAL: Duration = Duration::from_millis(100);
const HIGH_WATER: u64 = 256 * 1024;
const LOW_WATER: u64 = HIGH_WATER / 4;
const MIN_HIGH_WATER: u64 = 96 * 1024;
const MAX_HIGH_WATER: u64 = 512 * 1024;

// Amount the single read/decode loop actually consumed in 80 ms, not the
// link capacity. Keep a hard byte limit even for very fast local links.
#[derive(Default)]
struct DrainBudget {
    last: Option<(Instant, u64)>,
    smoothed: u64,
    samples: u8,
}

impl DrainBudget {
    fn update(&mut self, now: Instant, total: u64, queued: u64) {
        let Some((then, before)) = self.last.replace((now, total)) else {
            return;
        };
        let elapsed = now.saturating_duration_since(then);
        let bytes = total.saturating_sub(before);
        if elapsed > MAX_ACTIVE_GAP || total < before || (queued == 0 && bytes < 1024) {
            // A static desktop or a new stream provides no rate evidence.
            self.samples = 0;
            return;
        }
        if elapsed < BACKLOG_INTERVAL / 2 {
            // A late tick can leave a very short sample. Accumulate it.
            self.last = Some((then, before));
            return;
        }
        let budget = bytes.saturating_mul(80) / elapsed.as_millis() as u64;
        let budget = budget.min(MAX_HIGH_WATER * 2);
        self.smoothed = if self.samples == 0 {
            budget
        } else {
            (3 * self.smoothed + budget) / 4
        };
        self.samples = self.samples.saturating_add(1);
    }

    fn high_water(&self) -> u64 {
        if self.samples < 3 {
            HIGH_WATER
        } else {
            self.smoothed.clamp(MIN_HIGH_WATER, MAX_HIGH_WATER)
        }
    }
}

#[derive(Default)]
pub(crate) struct AppleBacklog {
    budget: DrainBudget,
    previous: u64,
    high_samples: u8,
    low_samples: u8,
}

impl AppleBacklog {
    pub(crate) fn observe(
        &mut self,
        now: Instant,
        total: u64,
        queued: u64,
        waiting_events: usize,
        paused: bool,
    ) -> bool {
        if paused {
            // Do not learn a lower rate from our own stop command.
            self.budget.last = None;
        } else {
            self.budget.update(now, total, queued);
        }
        self.sample(queued, waiting_events, paused)
    }

    fn sample(&mut self, queued: u64, waiting_events: usize, paused: bool) -> bool {
        let high = self.budget.high_water();
        if paused {
            self.high_samples = 0;
            self.low_samples = if queued <= LOW_WATER.min(high / 4) && waiting_events <= 1 {
                self.low_samples.saturating_add(1)
            } else {
                0
            };
            return self.low_samples >= 2;
        }

        self.low_samples = 0;
        self.high_samples = if queued >= high || waiting_events >= 4 {
            self.high_samples.saturating_add(1)
        } else {
            0
        };
        // Give a shrinking queue longer to clear on its own.
        let required = if queued < self.previous && waiting_events < 4 {
            6
        } else if self.previous >= high
            && queued >= (2 * high).min(MAX_HIGH_WATER)
            && queued > self.previous
        {
            // Already growing through half a MiB. A further 100 ms of live
            // traffic would be added to everything still in flight.
            2
        } else {
            3
        };
        self.previous = queued;
        self.high_samples >= required
    }
}

// Apple AutoFrameBufferUpdate v1 specifies the minimum spacing in microseconds.
// Only pace explicit live subscriptions. Auto has its own pull/live controller.
const LIVE_INTERVALS_US: [u32; 5] = [0, 33_333, 50_000, 66_667, 100_000];

#[derive(Default)]
pub(crate) struct LivePacing {
    level: usize,
    pressure: u8,
    clear: u16,
    recovery_penalty: u8,
    last_speedup: Option<Instant>,
    last_change: Option<Instant>,
}

impl LivePacing {
    pub(crate) fn interval_us(&self) -> u32 {
        LIVE_INTERVALS_US[self.level]
    }

    pub(crate) fn update(
        &mut self,
        now: Instant,
        backlog: &AppleBacklog,
        queued: u64,
        waiting: usize,
        entering_drain: bool,
    ) -> bool {
        let high = backlog.budget.high_water();
        let previous = self.level;
        // Forget failed probes once unrestricted delivery is stable again.
        if self.level == 0
            && self
                .last_speedup
                .is_some_and(|at| now.saturating_duration_since(at) > Duration::from_secs(2))
        {
            self.last_speedup = None;
            self.recovery_penalty = 0;
        }
        let busy = queued >= high / 2 || waiting >= 2;
        self.pressure = if busy {
            self.pressure.saturating_add(1)
        } else {
            0
        };
        self.clear = if queued <= high / 4 && waiting <= 1 && !entering_drain {
            self.clear.saturating_add(1)
        } else {
            0
        };
        // Leave time for a new subscription to take effect before acting on
        // more bytes already in flight. Never delay an actual drain.
        if entering_drain
            || (self.pressure >= 2
                && self.last_change.is_none_or(|last| {
                    now.saturating_duration_since(last) >= Duration::from_millis(600)
                }))
        {
            // If the previous speedup immediately overloaded the reader,
            // wait longer before probing again (3, 6, 12, then 24 seconds).
            if self
                .last_speedup
                .take()
                .is_some_and(|at| now.saturating_duration_since(at) <= Duration::from_secs(2))
            {
                self.recovery_penalty = (self.recovery_penalty + 1).min(3);
            }
            self.level = (self.level + 1).min(LIVE_INTERVALS_US.len() - 1);
        } else if self.level > 0 && self.clear >= (30 << self.recovery_penalty) {
            if self.last_speedup.is_some() {
                self.recovery_penalty = self.recovery_penalty.saturating_sub(1);
            }
            self.last_speedup = Some(now);
            self.level -= 1;
        }
        if previous == self.level {
            return false;
        }
        self.pressure = 0;
        self.clear = 0;
        self.last_change = Some(now);
        true
    }
}

pub(crate) struct AutomaticFrames {
    enabled: bool,
    next_change: Instant,
    last_sample: Option<Instant>,
    window: Option<(Instant, u32)>,
    transfer_pressure_since: Option<Instant>,
}

impl AutomaticFrames {
    pub(crate) fn new(enabled: bool, now: Instant) -> Self {
        Self {
            enabled,
            next_change: now + INITIAL_HOLD,
            last_sample: None,
            window: None,
            transfer_pressure_since: None,
        }
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// The Apple live subscription is still delivering a large pixel update
    /// while no complete image can be published.
    pub(crate) fn observe_transfer_pressure(
        &mut self,
        now: Instant,
        pressured: bool,
    ) -> Option<AppleFrameUpdateMode> {
        if !self.enabled || !pressured {
            self.transfer_pressure_since = None;
            return None;
        }
        let start = *self.transfer_pressure_since.get_or_insert(now);
        if now < self.next_change || now.duration_since(start) < TRANSFER_PRESSURE_WINDOW {
            return None;
        }
        self.change(now, TRANSFER_RETRY_HOLD);
        Some(OnDemand)
    }

    pub(crate) fn demote_for_backlog(&mut self, now: Instant) -> Option<AppleFrameUpdateMode> {
        if !self.enabled || now < self.next_change {
            return None;
        }
        self.change(now, TRANSFER_RETRY_HOLD);
        Some(OnDemand)
    }

    pub(crate) fn clear_transfer_pressure(&mut self) {
        self.transfer_pressure_since = None;
    }

    fn change(&mut self, now: Instant, hold: Duration) {
        self.clear_transfer_pressure();
        self.window = None;
        self.last_sample = None;
        self.next_change = now + hold;
    }

    /// Accept only samples that carry new pixels and appreciable traffic.
    /// A gap between such samples is inactivity and expires the evidence.
    pub(crate) fn observe(
        &mut self,
        now: Instant,
        mode: AppleFrameUpdateMode,
        pressured: bool,
    ) -> Option<AppleFrameUpdateMode> {
        if !self.enabled {
            return None;
        }
        let gap = self
            .last_sample
            .replace(now)
            .map(|last| now.duration_since(last));
        let qualifies = gap.is_some_and(|gap| match mode {
            OnDemand => gap <= MAX_HEALTHY_GAP && !pressured,
            ServerDriven => gap <= MAX_ACTIVE_GAP && pressured,
        });
        if !qualifies {
            self.window = None;
            return None;
        }

        let (start, samples) = self.window.get_or_insert((now, 0));
        *samples += 1;
        let (duration, needed, target, hold) = match mode {
            OnDemand => (HEALTHY_WINDOW, 12, ServerDriven, LIVE_HOLD),
            ServerDriven => (PRESSURE_WINDOW, 4, OnDemand, RETRY_HOLD),
        };
        if now < self.next_change || now.duration_since(*start) < duration || *samples < needed {
            return None;
        }

        self.change(now, hold);
        Some(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_pacing_ignores_spikes_limits_churn_and_recovers_in_steps() {
        let mut pace = LivePacing::default();
        let backlog = AppleBacklog::default();
        let start = Instant::now();
        let mut tick = |n, bytes, drain| {
            let changed = pace.update(start + BACKLOG_INTERVAL * n, &backlog, bytes, 0, drain);
            (changed, pace.interval_us())
        };
        assert_eq!(tick(0, HIGH_WATER, false), (false, 0));
        assert_eq!(tick(1, 0, false), (false, 0));
        assert_eq!(tick(2, HIGH_WATER / 2, false), (false, 0));
        assert_eq!(tick(3, HIGH_WATER / 2, false), (true, 33_333));
        for n in 4..9 {
            assert_eq!(tick(n, HIGH_WATER / 2, false), (false, 33_333));
        }
        assert_eq!(tick(9, HIGH_WATER / 2, false), (true, 50_000));
        assert_eq!(tick(10, HIGH_WATER * 4, true), (true, 66_667));
        for n in 11..40 {
            assert_eq!(tick(n, 0, false), (false, 66_667));
        }
        assert_eq!(tick(40, 0, false), (true, 50_000));
        for n in 41..100 {
            tick(n, 0, false);
        }
        assert_eq!(tick(100, 0, false), (true, 0));
    }

    #[test]
    fn live_pacing_backs_off_after_failed_speedup() {
        let mut pace = LivePacing::default();
        let backlog = AppleBacklog::default();
        let start = Instant::now();
        let mut tick = |n, bytes| {
            pace.update(start + BACKLOG_INTERVAL * n, &backlog, bytes, 0, false);
            pace.interval_us()
        };
        tick(0, HIGH_WATER);
        assert_eq!(tick(1, HIGH_WATER), 33_333);
        for n in 2..31 {
            tick(n, 0);
        }
        assert_eq!(tick(31, 0), 0);
        tick(32, HIGH_WATER);
        for n in 33..=37 {
            tick(n, HIGH_WATER);
        }
        for n in 38..97 {
            assert_eq!(tick(n, 0), 33_333);
        }
        assert_eq!(tick(97, 0), 0);
        assert_eq!(tick(120, 0), 0);
        assert_eq!(pace.recovery_penalty, 0);
    }

    #[test]
    fn apple_backlog_ignores_bursts_and_waits_for_drain() {
        let mut queue = AppleBacklog::default();
        assert!(!queue.sample(HIGH_WATER * 3, 0, false));
        assert!(!queue.sample(HIGH_WATER * 2, 0, false));
        assert!(!queue.sample(HIGH_WATER, 0, false));
        assert!(!queue.sample(0, 0, false));
        for i in 1..=3 {
            assert_eq!(queue.sample(HIGH_WATER, 0, false), i == 3);
        }
        assert!(!queue.sample(LOW_WATER, 0, true));
        assert!(!queue.sample(LOW_WATER + 1, 0, true));
        assert!(!queue.sample(0, 3, true));
        assert!(!queue.sample(0, 0, true));
        assert!(queue.sample(0, 0, true));
        assert!(!queue.sample(HIGH_WATER, 0, false));
    }

    #[test]
    fn growing_large_backlog_reacts_on_second_sample_only() {
        let mut queue = AppleBacklog::default();
        assert!(!queue.sample(HIGH_WATER * 4, 0, false));
        assert!(!queue.sample(0, 0, false));
        assert!(!queue.sample(HIGH_WATER, 0, false));
        assert!(queue.sample(HIGH_WATER * 2, 0, false));
        assert!(!queue.sample(0, 0, true));
        assert!(queue.sample(0, 0, true));
        assert!(!queue.sample(HIGH_WATER * 4, 0, false));
    }

    #[test]
    fn same_unread_bytes_only_pause_a_slow_consumer() {
        let now = Instant::now();
        for (step, expected, pressure) in [
            (100 * 1024, MIN_HIGH_WATER, true),
            (400 * 1024, 320 * 1024, false),
            (900 * 1024, MAX_HIGH_WATER, false),
        ] {
            let mut queue = AppleBacklog::default();
            for n in 0..=3 {
                assert!(!queue.observe(
                    now + BACKLOG_INTERVAL * n,
                    u64::from(n) * step,
                    0,
                    0,
                    false
                ));
            }
            assert_eq!(queue.budget.high_water(), expected);
            for n in 4..=6 {
                assert_eq!(
                    queue.observe(
                        now + BACKLOG_INTERVAL * n,
                        u64::from(n) * step,
                        160 * 1024,
                        0,
                        false
                    ),
                    n == 6 && pressure
                );
            }
        }
    }

    #[test]
    fn drain_budget_ignores_jitter_and_expires_idle_windows() {
        let start = Instant::now();
        let mut b = DrainBudget::default();
        b.update(start, 0, 0);
        b.update(start + Duration::from_millis(10), 300_000, 0);
        for n in 1..=3 {
            b.update(start + BACKLOG_INTERVAL * n, u64::from(n) * 500_000, 0);
        }
        assert_eq!(b.high_water(), 400_000);
        b.update(start + BACKLOG_INTERVAL * 4, 1_500_000, 0);
        assert_eq!(b.high_water(), HIGH_WATER);
        for n in 5..=7 {
            b.update(start + BACKLOG_INTERVAL * n, 1_500_000, HIGH_WATER);
        }
        assert_eq!(b.high_water(), MIN_HIGH_WATER);
        b.update(start + Duration::from_secs(2), 2_000_000, HIGH_WATER);
        assert_eq!(b.high_water(), HIGH_WATER);
    }

    #[test]
    fn adaptive_watermarks_keep_event_pressure_and_resume_hysteresis() {
        let now = Instant::now();
        let mut q = AppleBacklog::default();
        for n in 0..=3 {
            q.observe(
                now + BACKLOG_INTERVAL * n,
                u64::from(n) * 20_000,
                0,
                0,
                false,
            );
        }
        for i in 1..=3 {
            assert_eq!(q.sample(0, 4, false), i == 3);
        }
        for n in 4..=6 {
            assert!(!q.observe(now + BACKLOG_INTERVAL * n, 60_000, 32 * 1024, 0, true));
        }
        assert!(!q.sample(0, 0, true));
        assert!(q.sample(0, 0, true));
        assert_eq!(q.budget.high_water(), MIN_HIGH_WATER);
    }

    #[test]
    fn backlog_respects_auto_hold_and_does_not_change_manual_mode() {
        let start = Instant::now();
        let mut manual = AutomaticFrames::new(false, start);
        let mut auto = AutomaticFrames::new(true, start);
        let busy = start + INITIAL_HOLD;
        assert_eq!(manual.demote_for_backlog(busy), None);
        assert_eq!(auto.demote_for_backlog(start), None);
        assert_eq!(auto.demote_for_backlog(busy), Some(OnDemand));
        for step in 1..300 {
            assert_eq!(
                auto.observe(busy + Duration::from_millis(step * 100), OnDemand, false),
                None
            );
        }
        assert_eq!(
            auto.observe(busy + TRANSFER_RETRY_HOLD, OnDemand, false),
            Some(ServerDriven)
        );
    }

    #[test]
    fn active_clean_samples_promote_and_sustained_pressure_demotes() {
        let start = Instant::now();
        let mut controller = AutomaticFrames::new(true, start);
        let mut mode = OnDemand;
        let mut changes = Vec::new();
        for i in 0..160 {
            let now = start + Duration::from_millis(i * 100);
            let pressure = (25..42).contains(&i);
            if let Some(target) = controller.observe(now, mode, pressure) {
                mode = target;
                changes.push((i, target));
            }
        }
        assert_eq!(
            changes,
            [(20, ServerDriven), (30, OnDemand), (150, ServerDriven)]
        );
    }

    #[test]
    fn sustained_transfer_pressure_delays_the_next_live_probe() {
        let start = Instant::now();
        let mut controller = AutomaticFrames::new(true, start);
        let live = start + Duration::from_secs(3);
        assert_eq!(controller.observe_transfer_pressure(live, true), None);
        assert_eq!(
            controller.observe_transfer_pressure(live + Duration::from_millis(500), false),
            None
        );
        let busy = live + Duration::from_secs(1);
        assert_eq!(controller.observe_transfer_pressure(busy, true), None);
        let demotion = busy + TRANSFER_PRESSURE_WINDOW;
        assert_eq!(
            controller.observe_transfer_pressure(demotion, true),
            Some(OnDemand)
        );
        for step in 1..300 {
            assert_eq!(
                controller.observe(
                    demotion + Duration::from_millis(step * 100),
                    OnDemand,
                    false
                ),
                None
            );
        }
        assert_eq!(
            controller.observe(demotion + TRANSFER_RETRY_HOLD, OnDemand, false),
            Some(ServerDriven)
        );
    }

    #[test]
    fn idle_and_transient_pressure_do_not_trigger_changes() {
        let start = Instant::now();
        let mut controller = AutomaticFrames::new(true, start);
        for i in 0..20 {
            assert_eq!(
                controller.observe(start + Duration::from_secs(i), OnDemand, false),
                None
            );
        }
        let start = start + Duration::from_secs(20);
        for i in 0..30 {
            let pressured = i % 7 < 2;
            assert_eq!(
                controller.observe(
                    start + Duration::from_millis(i * 100),
                    ServerDriven,
                    pressured
                ),
                None
            );
        }
        let mut manual = AutomaticFrames::new(false, start);
        for i in 0..40 {
            assert_eq!(
                manual.observe(start + Duration::from_millis(i * 100), OnDemand, false),
                None
            );
        }
    }
}
