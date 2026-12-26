//! AVConference's video RTCP APP messages. The APP header subtype is zero;
//! the numeric LTR selector and ASCII RCTL selector occupy the name field.
//! Interop reference: Chapoly1305/iShareScreen, proxy/protocol/rtcp.py.
use super::VideoFeedback;
use std::time::Duration;
use tokio::time::Instant;

pub(super) const PERIOD: Duration = Duration::from_millis(50);

pub(super) struct AppFeedback {
    start: Instant,
    last: Option<u16>,
    automatic: u16,
    ceiling: u16,
    estimate: u16,
    loss: u16,
}

impl AppFeedback {
    pub(super) fn new(now: Instant, size: (u16, u16)) -> Self {
        // RCTL reports link capacity in kb/s, not the encoder target. On a
        // clean 1080p LAN, reporting 5490 reduced the target to 3522 and
        // caused persistent prediction drift on desktop transitions.
        // 8600 leaves room for overhead while retaining the 5490 target.
        // Interpolate between the measured operating points by pixel count.
        // Portrait and landscape must signal the same link capacity.
        let pixels = u64::from(size.0) * u64::from(size.1);
        let hd = 1280 * 720;
        let full = 1920 * 1080;
        let ultra = 3840 * 2160;
        let ceiling = if pixels <= full {
            3000 + pixels.saturating_sub(hd) * 5600 / (full - hd)
        } else {
            8600 + (pixels.min(ultra) - full) * 12171 / (ultra - full)
        } as u16;
        Self {
            start: now,
            last: None,
            automatic: ceiling,
            ceiling,
            estimate: ceiling,
            loss: 0,
        }
    }

    // 0 = automatic, 1 = economy, 2 = quality, otherwise decimal kb/s.
    // Preserve the current loss backoff when a preference changes.
    pub(super) fn apply_preference(&mut self, value: u16) -> u16 {
        let ceiling = match value {
            1 => self.automatic / 2,
            2 => self.automatic * 2,
            1000..=60000 => value,
            _ => self.automatic,
        };
        if ceiling != self.ceiling {
            self.estimate =
                (u32::from(self.estimate) * u32::from(ceiling) / u32::from(self.ceiling)) as u16;
            self.ceiling = ceiling;
        }
        self.estimate
    }

    // Only the base strip has an acknowledgement path. The number must
    // come from the decoded HEVC access unit, never from local frame counts.
    pub(super) fn acknowledge(
        &mut self,
        order: u16,
        feedback: &mut VideoFeedback,
    ) -> Option<Vec<u8>> {
        if self
            .last
            .is_some_and(|last| order.wrapping_sub(last) as i16 <= 0)
        {
            return None;
        }
        self.last = Some(order);
        feedback.app(5u32.to_be_bytes(), &u32::from(order).to_be_bytes())
    }

    pub(super) fn update_loss(&mut self, expected: u64, received: u64) {
        if expected == 0 {
            return;
        }
        let missing = expected.saturating_sub(received);
        self.loss = ((missing * 100 + expected / 2) / expected).min(100) as u16;
        if self.loss >= 2 {
            self.estimate = (self.estimate - self.estimate / 4).max(self.ceiling / 4);
        } else if missing == 0 && expected >= 16 {
            self.estimate = (self.estimate + self.ceiling / 20).min(self.ceiling);
        }
    }

    pub(super) fn rate(
        &self,
        now: Instant,
        (arrival, ts): (Instant, u32),
        feedback: &mut VideoFeedback,
    ) -> Option<Vec<u8>> {
        let delay = now.duration_since(arrival);
        if delay > PERIOD * 4 {
            return None;
        }
        let clock = (now.duration_since(self.start).as_micros() * 1024 / 1_000_000) as u16;
        let mut body = [0u8; 20];
        body[..4].copy_from_slice(&[0x85, 0, 0, 4]);
        body[4..6].copy_from_slice(&(ts as u16).to_be_bytes());
        body[10..12].copy_from_slice(&(delay.as_millis() as u16).to_be_bytes());
        body[12..14].copy_from_slice(&clock.to_be_bytes());
        // Do not invent one-way delay or burst length without a measurement.
        body[16..18].copy_from_slice(&self.loss.to_be_bytes());
        body[18..].copy_from_slice(&self.estimate.to_be_bytes());
        feedback.app(*b"RCTL", &body)
    }
}

// Mode 5 can drift after sustained large, low-cadence pictures even with
// continuous RTP sequences. This is a heuristic, not proof of decode loss.
// Count pictures, not fragments; a normal 60 Hz tick is 400 sender units.
#[derive(Default)]
pub(super) struct MotionRecovery {
    previous: Option<u32>,
    pointer: Option<(u16, u16)>,
    moves: u8,
    drag_large: u8,
    last_large: Option<Instant>,
    partial_timestamp: Option<u32>,
    bytes: usize,
    delayed: u16,
    large: u16,
    remaining: u8,
    quiet: u8,
    last_request: Option<Instant>,
    pub(super) settle_at: Option<Instant>,
}

impl MotionRecovery {
    pub(super) fn requested(&mut self, now: Instant) {
        *self = Self {
            last_request: Some(now),
            ..Self::default()
        };
    }

    // A fast drag can corrupt prediction even at full cadence. Release
    // explicitly ends the burst, so do not wait for six more pictures.
    pub(super) fn pointer(&mut self, position: Option<(u16, u16)>, now: Instant) -> bool {
        if let Some(xy) = position {
            if self.pointer.is_some_and(|old| old != xy) {
                self.moves = self.moves.saturating_add(1);
            }
            self.pointer = position;
            return false;
        }
        let refresh = self.moves >= 8
            && self.drag_large >= 4
            && self
                .last_large
                .is_some_and(|at| now.duration_since(at) < Duration::from_millis(500));
        self.pointer = None;
        self.moves = 0;
        self.drag_large = 0;
        self.last_large = None;
        if refresh {
            self.requested(now);
        }
        refresh
    }

    pub(super) fn packet(&mut self, packet: &[u8], now: Instant) -> bool {
        if packet.len() < 12
            || self
                .last_request
                .is_some_and(|t| now.duration_since(t) < Duration::from_secs(5))
        {
            return false;
        }
        const SETTLE: Duration = Duration::from_millis(180);
        let ts = u32::from_be_bytes(packet[4..8].try_into().unwrap());
        // A missing marker must not inflate the next picture's size.
        if self.partial_timestamp != Some(ts) {
            self.bytes = 0;
        }
        self.bytes = self.bytes.saturating_add(packet.len());
        if packet[1] & 128 == 0 {
            self.partial_timestamp = Some(ts);
            // Fragments defer an armed refresh, but cannot cancel it:
            // the last marker may be lost just as the desktop goes idle.
            if let Some(deadline) = &mut self.settle_at {
                *deadline = now + SETTLE;
            }
            return false;
        }
        self.partial_timestamp = None;
        self.settle_at = None;
        let bytes = std::mem::take(&mut self.bytes);
        if self.pointer.is_some() && bytes >= 12000 {
            self.drag_large = self.drag_large.saturating_add(1);
            self.last_large = Some(now);
        }
        let Some(prev) = self.previous.replace(ts) else {
            return false;
        };
        let step = ts.wrapping_sub(prev);
        if step == 0 || step > 6000 {
            self.delayed = 0;
            self.large = 0;
            self.remaining = 0;
            self.quiet = 0;
            return false;
        }
        self.delayed = ((self.delayed << 1) | u16::from(step >= 800)) & 0xfff;
        self.large = ((self.large << 1) | u16::from(bytes >= 12000)) & 0xfff;
        if self.delayed.count_ones() >= 8 && (self.delayed & self.large).count_ones() >= 4 {
            self.remaining = 48;
        }
        if self.remaining == 0 {
            return false;
        }
        // A drag can end on a completely static desktop, with no six
        // quiet frames to trigger the normal recovery path.
        self.settle_at = Some(now + SETTLE);
        self.remaining -= 1;
        self.quiet = if bytes < 5000 && step <= 800 {
            self.quiet + 1
        } else {
            0
        };
        if self.quiet >= 6 {
            self.requested(now);
            return true;
        }
        if self.remaining == 0 {
            self.quiet = 0;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apple_media::{
        AppleVideoReceiver, AuthenticatedVideoPacket,
        reports::Reports,
        viewer_input::{Input, parse_record},
    };

    #[test]
    fn preference_respects_congestion_and_wire_limit() {
        let mut app = AppFeedback::new(Instant::now(), (1920, 1080));
        assert_eq!(app.apply_preference(1), 4300);
        assert_eq!(app.apply_preference(2), 17200);
        assert_eq!(app.apply_preference(60000), 60000);
        app.update_loss(100, 90);
        assert_eq!(app.apply_preference(60000), 45000);
        assert_eq!(app.apply_preference(0), 6450);
        assert_eq!(app.apply_preference(65535), 6450);
    }

    #[test]
    fn drag_release_refreshes_fast_large_motion_once() {
        let mut m = MotionRecovery::default();
        let now = Instant::now();
        let mut p = vec![0; 15000];
        p[1] = 128;
        for (count, bytes, expected) in [
            (1, 15000, false),
            (20, 900, false),
            (20, 15000, true),
            (20, 15000, false),
        ] {
            for i in 0..count {
                assert!(!m.pointer(Some((i, 20)), now));
                p[4..8].copy_from_slice(&(u32::from(i) * 400).to_be_bytes());
                assert!(!m.packet(&p[..bytes], now));
            }
            assert_eq!(m.pointer(None, now), expected);
            assert!(!m.pointer(None, now));
        }
    }

    #[test]
    fn idle_refresh_only_arms_after_sustained_motion() {
        let mut m = MotionRecovery::default();
        let now = Instant::now();
        let mut p = vec![0; 15000];
        p[1] = 128;
        for i in 0..12u32 {
            p[4..8].copy_from_slice(&(i * 1200).to_be_bytes());
            assert!(!m.packet(&p, now));
            if i < 8 {
                assert!(m.settle_at.is_none());
            }
        }
        assert!(m.settle_at.unwrap() > now);
        m.requested(now);
        assert!(m.settle_at.is_none());
    }

    #[test]
    fn incomplete_tail_preserves_armed_refresh_until_fragments_stop() {
        let mut m = MotionRecovery::default();
        let start = Instant::now();
        let mut p = vec![0; 15000];
        p[1] = 128;
        for i in 0..12u32 {
            p[4..8].copy_from_slice(&(i * 1200).to_be_bytes());
            assert!(!m.packet(&p, start + Duration::from_millis(u64::from(i) * 50)));
        }
        assert!(m.settle_at.is_some());
        p[1] = 0;
        p[4..8].copy_from_slice(&14400u32.to_be_bytes());
        for offset in [600, 700, 800] {
            let now = start + Duration::from_millis(offset);
            assert!(m.settle_at.unwrap() > now);
            assert!(!m.packet(&p[..1200], now));
            assert_eq!(m.settle_at, Some(now + Duration::from_millis(180)));
        }
        let due = m.settle_at.unwrap();
        m.requested(due);
        assert!(!m.packet(&p[..1200], due + Duration::from_millis(1)));
        assert!(m.settle_at.is_none());
    }

    #[test]
    fn missing_markers_cannot_merge_small_drag_pictures_into_large_ones() {
        let mut m = MotionRecovery::default();
        let now = Instant::now();
        let mut p = vec![0; 7000];
        for i in 0..12u16 {
            assert!(!m.pointer(Some((i, 3)), now));
            p[4..8].copy_from_slice(&(u32::from(i) * 400).to_be_bytes());
            p[1] = if i % 2 == 0 { 0 } else { 128 };
            assert!(!m.packet(&p, now));
            assert!(m.settle_at.is_none());
        }
        assert!(!m.pointer(None, now));
    }

    #[test]
    fn capacity_tracks_pixel_count_in_both_orientations() {
        let rate = |w, h| AppFeedback::new(Instant::now(), (w, h)).estimate;
        assert_eq!(rate(720, 1280), 3000);
        assert_eq!(rate(1080, 1920), 8600);
        assert_eq!(rate(3840, 2160), 20771);
        assert_eq!(rate(1216, 2528), rate(2528, 1216));
        assert!(rate(1216, 2528) > 8600);
    }

    #[test]
    fn refresh_only_when_sustained_slow_large_frames_settle() {
        let mut m = MotionRecovery::default();
        let mut t = u32::MAX - 1200;
        let now = Instant::now();
        let mut feed = |step: u32, len: usize, at: Instant| {
            t = t.wrapping_add(step);
            let mut p = vec![0; len / 2];
            p[4..8].copy_from_slice(&t.to_be_bytes());
            assert!(!m.packet(&p, at));
            p[1] = 128;
            m.packet(&p, at)
        };
        for (step, len) in [(400, 18000), (800, 1800), (400, 1800)] {
            for _ in 0..80 {
                assert!(!feed(step, len, now));
            }
        }
        for _ in 0..20 {
            assert!(!feed(1200, 16000, now));
        }
        for _ in 0..5 {
            assert!(!feed(400, 2400, now));
        }
        assert!(feed(400, 2400, now));
        for _ in 0..20 {
            assert!(!feed(1200, 16000, now));
        }
        for _ in 0..10 {
            assert!(!feed(400, 2400, now));
        }
        let later = now + Duration::from_secs(6);
        for _ in 0..20 {
            assert!(!feed(1200, 16000, later));
        }
        assert!(!feed(12000, 16000, later));
        for _ in 0..10 {
            assert!(!feed(400, 2400, later));
        }
    }

    #[test]
    fn decode_receipt_wrap_and_wire_format() {
        let mut f = VideoFeedback::new(12, 13, &[1; 32], &[2; 14]).unwrap();
        let mut peer = AppleVideoReceiver::new(12, 100, &[1; 32], &[2; 14]).unwrap();
        let mut app = AppFeedback::new(Instant::now(), (3840, 2160));
        assert_eq!(
            parse_record(&[7, 0, 0, 0, 0, 0, 255, 255], (3840, 2160)),
            Some(Input::DecodedStrip(65535))
        );
        assert!(parse_record(&[7, 0, 1, 0, 0, 0, 0, 1], (3840, 2160)).is_none());
        let mut pkt = app.acknowledge(65535, &mut f).unwrap();
        assert_eq!(pkt.len(), 30);
        let Some(AuthenticatedVideoPacket::Rtcp(body)) = peer.open(&mut pkt) else {
            panic!()
        };
        assert_eq!(
            body,
            &[128, 204, 0, 3, 0, 0, 0, 12, 0, 0, 0, 5, 0, 0, 255, 255]
        );
        assert!(app.acknowledge(65535, &mut f).is_none());
        assert!(app.acknowledge(0, &mut f).is_some());
        assert!(app.acknowledge(65534, &mut f).is_none());
    }

    #[test]
    fn rate_echo_once_delay_clock_and_loss_budget() {
        let now = Instant::now();
        let mut f = VideoFeedback::new(12, 13, &[1; 32], &[2; 14]).unwrap();
        let mut peer = AppleVideoReceiver::new(12, 100, &[1; 32], &[2; 14]).unwrap();
        let mut r = Reports::new(13);
        let mut app = AppFeedback::new(now, (1920, 1080));
        assert!(!r.has_echo());
        r.rtp(&[128, 100, 0, 1, 1, 2, 3, 4, 0, 0, 0, 13], now);
        r.rtp(&[128, 100, 0, 3, 1, 2, 3, 5, 0, 0, 0, 13], now);
        assert_eq!(r.interval(), (3, 2));
        let mut packet = app
            .rate(now + PERIOD, r.take_echo().unwrap(), &mut f)
            .unwrap();
        assert!(!r.has_echo());
        assert_eq!(packet.len(), 46);
        let Some(AuthenticatedVideoPacket::Rtcp(body)) = peer.open(&mut packet) else {
            panic!()
        };
        assert_eq!(&body[..12], b"\x80\xcc\0\x07\0\0\0\x0cRCTL");
        assert_eq!(
            &body[12..],
            &[
                133, 0, 0, 4, 3, 5, 0, 0, 0, 0, 0, 50, 0, 51, 0, 0, 0, 0, 33, 152
            ]
        );
        assert!(
            app.rate(now + Duration::from_secs(1), (now, 12), &mut f)
                .is_none()
        );
        app.update_loss(100, 95);
        assert_eq!(app.loss, 5);
        assert_eq!(app.estimate, 6450);
        for _ in 0..100 {
            app.update_loss(100, 100);
        }
        assert_eq!(app.estimate, 8600);
    }
}
