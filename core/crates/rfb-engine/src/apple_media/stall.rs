//! Detect a stopped sender independently of decoder loss and RTCP keepalives.
use std::time::Duration;
use tokio::time::Instant;

#[derive(Default)]
pub(super) struct Stall {
    first: Option<Instant>,
    last: Option<Instant>,
    position: Option<(u16, u16)>,
    changes: u8,
    pub(super) deadline: Option<Instant>,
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

    // A silent desktop is legal. Only probe after sustained, distinct input.
    pub(super) fn moved(&mut self, now: Instant, xy: (u16, u16)) -> bool {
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

    pub(super) fn restart(&mut self, now: Instant, idle: bool) -> bool {
        if self.deadline.is_none_or(|due| now < due) {
            return false;
        }
        self.video();
        idle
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
    fn video_or_held_input_cancels_restart() {
        let mut s = Stall::default();
        let t = Instant::now();
        assert!(s.probe(t));
        assert!(!s.probe(t));
        s.video();
        assert!(!s.restart(t + Duration::from_secs(3), true));
        assert!(s.probe(t));
        assert!(!s.restart(t + Duration::from_secs(3), false));
        assert!(!s.restart(t + Duration::from_secs(4), true));
    }
}
