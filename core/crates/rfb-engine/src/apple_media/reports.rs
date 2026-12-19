//! RFC 3550 §6.4.1: count authenticated arrivals before playout reordering.
//! The SRTP receiver already rejects duplicates and non-negotiated sources.
use tokio::time::Instant;

#[derive(Default)]
struct Source {
    first: Option<u64>,
    highest: u64,
    received: u64,
    previous: (u64, u64),
    transit: Option<(Instant, u32)>,
    jitter: f64,
    sender_report: Option<(u32, Instant)>,
}

impl Source {
    fn receive(&mut self, seq: u16, timestamp: u32, now: Instant) {
        if self.first.is_none() {
            self.highest = u64::from(seq);
            self.first = Some(self.highest);
        } else {
            let delta = seq.wrapping_sub(self.highest as u16) as i16;
            if delta > 0 {
                self.highest += delta as u64;
            }
        }
        self.received += 1;
        if let Some((last, ts)) = self.transit.replace((now, timestamp)) {
            let elapsed = now.duration_since(last).as_secs_f64() * 90_000.0;
            let difference = elapsed - f64::from(timestamp.wrapping_sub(ts) as i32);
            self.jitter += (difference.abs() - self.jitter) / 16.0;
        }
    }

    fn append(&mut self, ssrc: u32, now: Instant, out: &mut Vec<u8>) {
        let Some(first) = self.first else { return };
        if self.received == self.previous.1 {
            return;
        }
        let expected = self.highest - first + 1;
        let interval = expected - self.previous.0;
        let lost = interval.saturating_sub(self.received - self.previous.1);
        let fraction = (lost * 256).checked_div(interval).unwrap_or(0).min(255);
        self.previous = (expected, self.received);
        let cumulative = (expected as i64 - self.received as i64).clamp(-0x800000, 0x7fffff);
        let (lsr, delay) = self.sender_report.map_or((0, 0), |(ntp, time)| {
            (
                ntp,
                (now.duration_since(time).as_secs_f64() * 65536.0) as u32,
            )
        });
        out.extend(ssrc.to_be_bytes());
        out.push(fraction as u8);
        out.extend_from_slice(&(cumulative as i32).to_be_bytes()[1..]);
        out.extend((self.highest as u32).to_be_bytes());
        out.extend((self.jitter as u32).to_be_bytes());
        out.extend(lsr.to_be_bytes());
        out.extend(delay.to_be_bytes());
    }
}

#[derive(Default)]
pub(super) struct Reports {
    base: u32,
    sources: [Source; 4],
    echo: Option<(Instant, u32)>,
}

impl Reports {
    pub(super) fn new(base: u32) -> Self {
        Self {
            base,
            ..Self::default()
        }
    }

    fn source(&mut self, id: &[u8]) -> Option<&mut Source> {
        let id = u32::from_be_bytes(id.try_into().ok()?);
        self.sources.get_mut(id.wrapping_sub(self.base) as usize)
    }

    pub(super) fn rtp(&mut self, packet: &[u8], now: Instant) {
        if packet.len() >= 12
            && let Some(s) = self.source(&packet[8..12])
        {
            let ts = u32::from_be_bytes(packet[4..8].try_into().unwrap());
            s.receive(u16::from_be_bytes([packet[2], packet[3]]), ts, now);
            self.echo = Some((now, ts));
        }
    }

    pub(super) fn rtcp(&mut self, mut data: &[u8], now: Instant) {
        while data.len() >= 4 && data[0] >> 6 == 2 {
            let len = (usize::from(u16::from_be_bytes([data[2], data[3]])) + 1) * 4;
            let Some((packet, tail)) = data.split_at_checked(len) else {
                return;
            };
            let mut body = len;
            if packet[0] & 32 != 0 {
                let pad = usize::from(packet[len - 1]);
                if !tail.is_empty() || pad == 0 || pad > len - 4 {
                    return;
                }
                body -= pad;
            }
            if packet[1] == 200
                && body >= 28 + usize::from(packet[0] & 31) * 24
                && let Some(s) = self.source(&packet[4..8])
            {
                let ntp = u32::from_be_bytes(packet[10..14].try_into().unwrap());
                s.sender_report = Some((ntp, now));
            }
            data = tail;
        }
    }

    pub(super) fn has_echo(&self) -> bool {
        self.echo.is_some()
    }

    pub(super) fn take_echo(&mut self) -> Option<(Instant, u32)> {
        self.echo.take()
    }

    pub(super) fn interval(&self) -> (u64, u64) {
        self.sources
            .iter()
            .filter_map(|s| {
                Some((
                    s.highest - s.first? + 1 - s.previous.0,
                    s.received - s.previous.1,
                ))
            })
            .fold((0, 0), |(a, b), (c, d)| (a + c, b + d))
    }

    pub(super) fn blocks(&mut self, now: Instant) -> Vec<u8> {
        let mut blocks = Vec::new();
        for (i, s) in self.sources.iter_mut().enumerate() {
            s.append(self.base.wrapping_add(i as u32), now, &mut blocks);
        }
        blocks
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apple_media::{AppleVideoReceiver, AuthenticatedVideoPacket, VideoFeedback};
    use std::time::Duration;

    fn rtp(ssrc: u32, seq: u16, ts: u32) -> Vec<u8> {
        let mut p = vec![128, 100];
        p.extend(seq.to_be_bytes());
        p.extend(ts.to_be_bytes());
        p.extend(ssrc.to_be_bytes());
        p
    }

    #[test]
    fn sequence_wrap_loss_then_late_arrival_and_idle() {
        let mut r = Reports::new(7);
        let now = Instant::now();
        assert!(r.blocks(now).is_empty());
        r.rtp(&rtp(7, 65535, 0), now);
        r.rtp(&rtp(7, 1, 0), now);
        let block = r.blocks(now);
        assert_eq!(&block[4..12], &[85, 0, 0, 1, 0, 1, 0, 1]);
        assert!(r.blocks(now).is_empty());
        r.rtp(&rtp(7, 0, 0), now);
        assert_eq!(&r.blocks(now)[4..12], &[0, 0, 0, 0, 0, 1, 0, 1]);
    }

    #[test]
    fn jitter_uses_90khz_and_handles_timestamp_wrap() {
        let mut r = Reports::new(7);
        let now = Instant::now();
        r.rtp(&rtp(7, 0, u32::MAX - 899), now);
        r.rtp(&rtp(7, 1, 0), now + Duration::from_millis(10));
        assert_eq!(&r.blocks(now)[12..16], &[0; 4]);
        r.rtp(&rtp(7, 2, 0), now + Duration::from_millis(26));
        assert_eq!(&r.blocks(now)[12..16], &90u32.to_be_bytes());
    }

    #[test]
    fn compound_sender_report_and_invalid_lengths() {
        let mut r = Reports::new(7);
        let now = Instant::now();
        let mut packet = vec![
            128, 201, 0, 1, 0, 0, 0, 7, 128, 200, 0, 6, 0, 0, 0, 7, 1, 2, 3, 4, 5, 6, 7, 8,
        ];
        packet.resize(36, 0);
        for n in 0..packet.len() {
            r.rtcp(&packet[..n], now);
        }
        r.rtcp(&[0xa0, 200, 0, 0], now);
        r.rtp(&rtp(7, 0, 0), now);
        assert_eq!(&r.blocks(now)[16..], &[0; 8]);
        r.rtcp(&packet, now);
        r.rtp(&rtp(7, 1, 0), now);
        assert_eq!(
            &r.blocks(now + Duration::from_millis(500))[16..],
            &[3, 4, 5, 6, 0, 0, 128, 0]
        );
    }

    #[test]
    fn four_independent_sources_one_compound_report_interleaved_with_pli() {
        let mut r = Reports::new(7);
        let now = Instant::now();
        for i in 0..5 {
            r.rtp(&rtp(7 + i, i as u16, 0), now);
        }
        let mut feedback = VideoFeedback::new(42, 7, &[1; 32], &[2; 14]).unwrap();
        let mut peer = AppleVideoReceiver::new(42, 100, &[1; 32], &[2; 14]).unwrap();
        assert!(feedback.receiver_report(&[]).is_none());
        let mut pli = feedback.picture_loss().unwrap();
        assert!(peer.open(&mut pli).is_some());
        let mut wire = feedback.receiver_report(&r.blocks(now)).unwrap();
        assert_eq!(wire.len(), 138);
        let Some(AuthenticatedVideoPacket::Rtcp(packet)) = peer.open(&mut wire) else {
            panic!()
        };
        assert_eq!(&packet[..8], &[132, 201, 0, 25, 0, 0, 0, 42]);
        for i in 0..4 {
            assert_eq!(packet[11 + 24 * i], 7 + i as u8);
            assert_eq!(packet[19 + 24 * i], i as u8);
        }
        assert_eq!(
            &packet[104..],
            b"\x81\xca\0\x04\0\0\0\x2a\x01\x080000002a\0\0"
        );
        r.rtp(&rtp(8, 2, 0), now);
        let mut wire = feedback.receiver_report(&r.blocks(now)).unwrap();
        assert_eq!(wire.len(), 66);
        assert!(peer.open(&mut wire).is_some());
    }
}
