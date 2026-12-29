//! Bounded Sunshine video reception for a single negotiated stream.
//!
//! Feed the UDP payloads from the negotiated video peer to [VideoReceiver::push].
//! Poll [VideoReceiver::tick] even when no packets arrive. Deliver frames in
//! order and relay IDR requests on the control channel. Start a new receiver
//! for each session, including reconnects with a different frame counter.

mod fec;
mod frame;
mod wire;

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use frame::{Frame, Insert};
use wire::{Packet, Reader, Rejection};

const WINDOW: usize = 4;
const MAX_FRAME_STORAGE: usize = 8 * 1024 * 1024;
const REORDER_TIME: Duration = Duration::from_millis(45);
const MAX_FRAME_WAIT: Duration = Duration::from_millis(250);
const STARTUP_WAIT: Duration = Duration::from_millis(750);
const IDR_RETRY: Duration = Duration::from_millis(250);
const MAX_IDR_RETRY: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    Hevc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoError {
    InvalidPacketSize,
}

impl std::fmt::Display for VideoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GameStream video packetSize must be between 32 and 9000 bytes")
    }
}

impl std::error::Error for VideoError {}

#[derive(Debug, PartialEq, Eq)]
pub struct VideoFrame {
    pub frame_index: u32,
    /// Microseconds relative to the first delivered frame.
    pub pts_us: u64,
    pub keyframe: bool,
    /// One complete Annex B access unit, with the host's padding removed.
    pub data: Vec<u8>,
}

#[derive(Debug, Default)]
pub struct VideoOutput {
    pub frames: Vec<VideoFrame>,
    pub request_idr: bool,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct VideoStats {
    pub packets: u64,
    pub invalid_packets: u64,
    pub auth_failures: u64,
    pub duplicate_packets: u64,
    /// Includes surplus parity arriving after the data was complete.
    pub late_packets: u64,
    pub recovered_shards: u64,
    pub dropped_frames: u64,
    pub frames: u64,
    pub idr_requests: u64,
    pub waiting_for_idr: bool,
}

pub struct VideoReceiver {
    reader: Reader,
    queue: Queue,
}

impl VideoReceiver {
    /// `packet_size` is the announced `x-nv-video[0].packetSize`, excluding
    /// the RTP header and encryption prefix. Pass the session key only if
    /// video encryption was negotiated. Encrypted sessions require GCM on
    /// every datagram and never fall back to parsing unauthenticated bytes.
    pub fn new(
        codec: VideoCodec,
        packet_size: usize,
        key: Option<[u8; 16]>,
    ) -> Result<Self, VideoError> {
        Ok(Self {
            reader: Reader::new(packet_size, key)?,
            queue: Queue {
                codec,
                pending: VecDeque::with_capacity(WINDOW),
                next: None,
                clock: Clock::default(),
                decoder: Decoder::Starting(None),
                stats: VideoStats::default(),
            },
        })
    }

    /// Consume one UDP datagram. Input is borrowed only for this call.
    pub fn push(&mut self, datagram: &[u8], now: Instant) -> VideoOutput {
        let mut out = VideoOutput::default();
        self.queue.stats.packets += 1;
        match self.reader.read(datagram) {
            Ok(packet) => self.queue.insert(packet, now, &mut out),
            Err(Rejection::Authentication) => self.queue.stats.auth_failures += 1,
            Err(Rejection::Malformed) => self.queue.stats.invalid_packets += 1,
        }
        self.queue.drain(now, &mut out);
        out
    }

    /// Time out incomplete frames and retry unanswered IDR requests.
    pub fn tick(&mut self, now: Instant) -> VideoOutput {
        let mut out = VideoOutput::default();
        self.queue.drain(now, &mut out);
        out
    }

    /// A decoder flush discards all buffered references. Suppress frames
    /// through the last observed index and resume with a new random access unit.
    pub fn request_refresh(&mut self, now: Instant) -> VideoOutput {
        let mut out = VideoOutput::default();
        self.queue.discard(self.queue.pending.len() as u32);
        self.queue.pending.clear();
        self.queue.drain(now, &mut out);
        out
    }

    pub fn stats(&self) -> VideoStats {
        VideoStats {
            waiting_for_idr: !matches!(self.queue.decoder, Decoder::Synced),
            ..self.queue.stats
        }
    }
}

enum Decoder {
    Starting(Option<Instant>),
    Synced,
    Lost {
        last: Option<Instant>,
        delay: Duration,
    },
}

struct Queue {
    codec: VideoCodec,
    pending: VecDeque<Option<Frame>>,
    // Index at the front of the receive window, including absent frames.
    next: Option<u32>,
    clock: Clock,
    decoder: Decoder,
    stats: VideoStats,
}

impl Queue {
    fn insert(&mut self, packet: Packet<'_>, now: Instant, out: &mut VideoOutput) {
        let next = *self.next.get_or_insert(packet.index);
        let mut position = packet.index.wrapping_sub(next);
        if position >= 1 << 31 {
            // Before the first picture is presented, the first packet to
            // arrive may belong to a P-frame following the initial IDR.
            let earlier = next.wrapping_sub(packet.index) as usize;
            if !matches!(self.decoder, Decoder::Starting(_))
                || earlier > WINDOW - self.pending.len()
            {
                self.stats.late_packets += 1;
                return;
            }
            for _ in 0..earlier {
                self.pending.push_front(None);
            }
            self.next = Some(packet.index);
            position = 0;
        }
        // Work is bounded even for a jump of millions of frame indices.
        while position >= WINDOW as u32 && !self.pending.is_empty() {
            self.consume(out);
            position -= 1;
        }
        if position >= WINDOW as u32 {
            self.discard(position);
            position = 0;
        }
        let slot = position as usize;
        if slot >= self.pending.len() {
            self.pending.resize_with(slot + 1, || None);
        }
        let frame = self.pending[slot].get_or_insert_with(|| Frame::new(&packet, now));
        match frame.insert(packet, now) {
            Insert::Accepted => {}
            Insert::Duplicate => self.stats.duplicate_packets += 1,
            Insert::Invalid => self.stats.invalid_packets += 1,
        }
    }

    fn discard(&mut self, count: u32) {
        self.next = self.next.map(|n| n.wrapping_add(count));
        self.stats.dropped_frames += u64::from(count);
        if !matches!(self.decoder, Decoder::Lost { .. }) {
            self.decoder = Decoder::Lost {
                last: None,
                delay: IDR_RETRY,
            };
        }
    }

    fn consume(&mut self, out: &mut VideoOutput) {
        let Some(frame) = self.pending.pop_front().flatten().filter(Frame::ready) else {
            self.discard(1);
            return;
        };
        let timestamp = frame.timestamp;
        let Some((mut frame, recovered)) = frame.finish(self.codec) else {
            self.stats.invalid_packets += 1;
            self.discard(1);
            return;
        };
        self.stats.recovered_shards += recovered as u64;
        if !matches!(self.decoder, Decoder::Synced) && !frame.keyframe {
            self.discard(1);
            return;
        }
        self.decoder = Decoder::Synced;
        self.next = Some(frame.frame_index.wrapping_add(1));
        frame.pts_us = self.clock.present(timestamp);
        self.stats.frames += 1;
        out.frames.push(frame);
    }

    fn drain(&mut self, now: Instant, out: &mut VideoOutput) {
        while let Some(front) = self.pending.front() {
            let due = match front {
                // An absent frame gets a short reordering window from the
                // first evidence of a gap, irrespective of later traffic.
                None => self
                    .pending
                    .iter()
                    .flatten()
                    .any(|frame| now.saturating_duration_since(frame.since) >= REORDER_TIME),
                Some(frame) => {
                    let wait_for_first_idr =
                        matches!(self.decoder, Decoder::Starting(_)) && frame.known_delta();
                    // A large keyframe may span several intervals on a slow
                    // link. Only a fresh shard extends the inactivity timer.
                    (frame.ready() && !wait_for_first_idr)
                        || now.saturating_duration_since(frame.last_progress) >= REORDER_TIME
                        || now.saturating_duration_since(frame.since) >= MAX_FRAME_WAIT
                }
            };
            if !due && !self.pending.iter().flatten().any(Frame::ready_keyframe) {
                break;
            }
            self.consume(out);
        }

        // Give a software encoder time to start. After actual packet loss
        // prompt immediately, then back off if the host stays silent.
        let delay = match &mut self.decoder {
            Decoder::Synced => return,
            Decoder::Starting(since) => {
                if now.saturating_duration_since(*since.get_or_insert(now)) < STARTUP_WAIT {
                    return;
                }
                IDR_RETRY
            }
            Decoder::Lost { last: None, .. } => IDR_RETRY,
            Decoder::Lost {
                last: Some(last),
                delay,
            } => {
                if now.saturating_duration_since(*last) < *delay {
                    return;
                }
                (*delay * 2).min(MAX_IDR_RETRY)
            }
        };
        self.decoder = Decoder::Lost {
            last: Some(now),
            delay,
        };
        self.stats.idr_requests += 1;
        out.request_idr = true;
    }
}

#[derive(Default)]
struct Clock {
    last: Option<u32>,
    ticks: u64,
}

impl Clock {
    fn present(&mut self, timestamp: u32) -> u64 {
        if let Some(previous) = self.last {
            let delta = timestamp.wrapping_sub(previous);
            // RTP uses a 90 kHz unsigned clock. Clamp repeats and small
            // backwards jumps rather than interpreting them as a 13-hour gap.
            let elapsed = if delta < 1 << 31 { delta.max(1) } else { 1 };
            self.ticks = self.ticks.saturating_add(u64::from(elapsed));
        }
        self.last = Some(timestamp);
        self.ticks.saturating_mul(100) / 9
    }
}

#[cfg(test)]
mod tests;
