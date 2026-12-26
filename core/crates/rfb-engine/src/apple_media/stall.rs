//! Detect a stopped sender independently of decoder loss and RTCP keepalives.
use super::viewer_input::Input;
use std::time::Duration;
use tokio::time::Instant;

#[derive(Default)]
pub(super) struct Stall {
    first: Option<Instant>,
    last: Option<Instant>,
    position: Option<(u16, u16)>,
    changes: u8,
    deadline: Option<Instant>,
}

impl Stall {
    pub(super) fn video(&mut self) {
        *self = Self::default();
    }

    pub(super) fn probe(&mut self, now: Instant) -> bool {
        if self.deadline.is_some() {
            return false;
        }
        self.deadline = Some(now + Duration::from_secs(2));
        true
    }

    // Probing with PLI is safe during a drag. Only a media restart must wait
    // for all buttons and keys to be released.
    pub(super) fn pointer(&mut self, now: Instant, event: &Input) -> bool {
        matches!(event, Input::Pointer { x, y, dx: 0, dy: 0, .. }
            if self.moved(now, (*x, *y)))
    }

    // A silent desktop is legal. Only probe after sustained, distinct input.
    fn moved(&mut self, now: Instant, xy: (u16, u16)) -> bool {
        if self.deadline.is_some() || self.position == Some(xy) {
            return false;
        }
        if self
            .last
            .is_some_and(|last| now.duration_since(last) > Duration::from_secs(1))
        {
            self.video();
        }
        self.position = Some(xy);
        self.last = Some(now);
        self.changes = self.changes.saturating_add(1);
        let first = *self.first.get_or_insert(now);
        self.changes >= 6
            && now.duration_since(first) >= Duration::from_millis(1500)
            && self.probe(now)
    }

    // Keep the pending probe while input is held, but do not poll an
    // expired timer in select! until an input event releases the hold.
    pub(super) fn wake_at(&self, idle: bool) -> Option<Instant> {
        self.deadline.filter(|_| idle)
    }

    pub(super) fn restart(&mut self, now: Instant, idle: bool) -> bool {
        if self.wake_at(idle).is_none_or(|due| now < due) {
            return false;
        }
        self.video();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sustained_motion_probes_once_then_restarts() {
        let mut s = Stall::default();
        let t = Instant::now();
        for i in 0..10 {
            assert_eq!(
                s.moved(t + Duration::from_millis(i * 300), (i as u16, 5)),
                i == 5
            );
        }
        assert!(!s.restart(t + Duration::from_millis(3499), true));
        assert!(s.restart(t + Duration::from_millis(3500), true));
        assert!(!s.restart(t + Duration::from_secs(30), true));
    }
    #[test]
    fn static_repeated_or_sparse_input_is_not_a_stall() {
        let mut s = Stall::default();
        let t = Instant::now();
        for i in 0..30 {
            assert!(!s.moved(t + Duration::from_secs(i), ((i / 3) as u16, 2)));
        }
        assert!(!s.restart(t + Duration::from_secs(60), true));
    }
    #[test]
    fn video_cancels_restart_even_while_holding_input() {
        let mut s = Stall::default();
        let t = Instant::now();
        assert!(s.probe(t));
        assert!(!s.probe(t));
        s.video();
        assert!(!s.restart(t + Duration::from_secs(3), true));
        assert!(s.probe(t));
        assert!(!s.restart(t + Duration::from_secs(3), false));
        s.video();
        assert!(!s.restart(t + Duration::from_secs(4), true));
    }

    #[test]
    fn expired_probe_restarts_once_on_release_without_further_motion() {
        let mut s = Stall::default();
        let t = Instant::now();
        assert!(s.probe(t));
        assert_eq!(s.wake_at(true), Some(t + Duration::from_secs(2)));
        assert_eq!(s.wake_at(false), None);
        assert!(!s.restart(t + Duration::from_secs(2), false));
        assert!(!s.restart(t + Duration::from_secs(3), false));
        assert!(s.restart(t + Duration::from_secs(4), true));
        assert!(!s.restart(t + Duration::from_secs(5), true));
    }

    #[test]
    fn drag_and_release_with_live_video_never_probe() {
        let mut stall = Stall::default();
        let start = Instant::now();
        for i in 0..=200 {
            let now = start + Duration::from_millis(i * 30);
            let event = Input::Pointer {
                buttons: u8::from(i < 200),
                x: i as u16,
                y: 4,
                dx: 0,
                dy: 0,
            };
            assert!(!stall.pointer(now, &event));
            if i % 3 == 0 {
                stall.video();
            }
        }
        assert!(stall.wake_at(true).is_none());
        assert!(!stall.restart(start + Duration::from_secs(10), true));
    }

    #[test]
    fn sustained_drag_probes_once_but_scrolling_does_not() {
        let mut s = Stall::default();
        let t = Instant::now();
        let drag = |x, dy| Input::Pointer {
            buttons: 1,
            x,
            y: 4,
            dx: 0,
            dy,
        };
        for i in 0..10 {
            assert!(!s.pointer(t + Duration::from_millis(i * 300), &drag(i as u16, 1)));
        }
        for i in 0..16 {
            let now = t + Duration::from_millis(3000 + i * 300);
            assert!(!s.restart(now, false));
            assert_eq!(s.pointer(now, &drag(i as u16, 0)), i == 5);
        }
        assert!(s.restart(t + Duration::from_secs(8), true));
    }
}
