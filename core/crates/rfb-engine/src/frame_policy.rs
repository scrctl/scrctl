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
