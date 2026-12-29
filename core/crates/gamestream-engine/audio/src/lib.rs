//! Sunshine audio RTP reception and Opus playback.
//!
//! One receiver per session. Hand it datagrams from the negotiated audio
//! peer only. The caller owns UDP, keepalives and platform playback.

mod fec;
mod wire;

pub use rusty_opus::Error as AudioError;
pub use wire::AudioEncryption;

use fec::Block;
use rusty_opus::{OpusDecoder, repacketizer};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};
use wire::{MAX_PAYLOAD, Shard};

const RATE: i32 = 48_000;
const CHANNELS: usize = 2;
const FRAME_MS: u32 = 5;
const SAMPLES: usize = RATE as usize * FRAME_MS as usize / 1000;
const WAIT: Duration = Duration::from_millis(15);
const MAX_AHEAD: u32 = 8;

#[derive(Debug, PartialEq, Eq)]
pub struct AudioPacket {
    /// Sunshine's media clock is in milliseconds, modulo 2^32.
    pub time_ms: u32,
    pub sample_rate: u32,
    pub channels: u8,
    /// Interleaved signed 16-bit little-endian stereo, exactly 5 ms.
    pub pcm: Vec<u8>,
    /// The decoder concealed this interval after unrecoverable packet loss.
    pub concealed: bool,
}

#[derive(Clone, Copy, Default)]
struct Cursor {
    seq: u16,
    time_ms: u32,
    ssrc: u32,
}

impl Cursor {
    fn distance(self, packet: &Shard<'_>) -> Option<u32> {
        let delta = packet.time_ms.wrapping_sub(self.time_ms);
        let frames = delta / FRAME_MS;
        // Cross-check both counters, including wrap. A delayed packet from
        // a previous sequence epoch must not trigger a forward resync.
        (self.ssrc == packet.ssrc
            && delta <= i32::MAX as u32
            && delta.is_multiple_of(FRAME_MS)
            && self.seq.wrapping_add(frames as u16) == packet.seq)
            .then_some(frames)
    }
}

/// Receives the negotiated 48 kHz stereo stream. Consecutive packets are
/// delivered immediately. A gap can wait for up to one FEC block.
pub struct AudioReceiver {
    decoder: Box<OpusDecoder>,
    encryption: Option<AudioEncryption>,
    next: Option<Cursor>,
    // The window is at most nine 5 ms slots, spanning three four-slot
    // blocks. Use four ring entries so the block index wraps with RTP.
    blocks: [Block; 4],
    // First evidence for each not-yet-delivered slot, including holes.
    pending: VecDeque<Instant>,
}

impl AudioReceiver {
    pub fn new(encryption: Option<AudioEncryption>) -> Result<Self, AudioError> {
        Ok(Self {
            decoder: Box::new(OpusDecoder::new(RATE, CHANNELS)?),
            encryption,
            next: None,
            blocks: Default::default(),
            pending: VecDeque::with_capacity(MAX_AHEAD as usize + 1),
        })
    }

    /// Feed a single datagram. Late, duplicate and malformed packets are
    /// ignored. A repair or timeout can release several packets at once.
    pub fn push(&mut self, datagram: &[u8], now: Instant) -> Vec<AudioPacket> {
        let mut scratch = [0; MAX_PAYLOAD];
        let packet = Shard::parse(datagram).and_then(|shard| self.insert(shard, now, &mut scratch));
        self.release(now, packet)
    }

    // Keep the wire bytes for FEC but hand the validated Opus payload to
    // release() directly so an in-order packet is decrypted only once.
    fn insert<'a>(
        &mut self,
        shard: Shard<'a>,
        now: Instant,
        scratch: &'a mut [u8; MAX_PAYLOAD],
    ) -> Option<(u16, &'a [u8])> {
        if self.encryption.is_some() && !shard.bytes.len().is_multiple_of(16) {
            return None;
        }
        let first_block =
            shard.ssrc == 0 && shard.seq < 4 && shard.time_ms == u32::from(shard.seq) * FRAME_MS;
        if self.next.is_none() && shard.index >= 4 {
            // Initial repair rows can beat the media to the socket. Retain
            // only the known Sunshine opening block, without starting PLC.
            if first_block {
                self.blocks[0].insert(shard.index, shard.bytes);
            }
            return None;
        }
        let mut ahead = if let Some(next) = self.next {
            next.distance(&shard)?
        } else {
            0
        };
        // Reject bad framing and padding before a packet occupies a slot:
        // the original wire bytes also contribute to other slots' repair.
        let encryption = self.encryption.as_ref();
        let packet = if shard.index < 4 {
            Some((
                shard.seq,
                Self::opus(encryption, shard.seq, shard.bytes, scratch)?,
            ))
        } else {
            None
        };
        if self.next.is_none() && first_block {
            self.next = Some(Cursor::default());
            ahead = if self.blocks[0].has_parity() {
                3
            } else {
                u32::from(shard.seq)
            };
        } else if self.next.is_none() || ahead > MAX_AHEAD {
            // Never synthesize seconds of PLC after a pause.
            packet?;
            if self.next.is_some() {
                *self.decoder = OpusDecoder::new(RATE, CHANNELS).ok()?;
            }
            self.blocks = Default::default();
            self.pending.clear();
            ahead = 0;
            self.next = Some(Cursor {
                seq: shard.seq,
                time_ms: shard.time_ms,
                ssrc: shard.ssrc,
            });
        }
        let block = &mut self.blocks[block_index(shard.seq)];
        if !block.insert(shard.index, shard.bytes) {
            return None;
        }
        block.repair(|index, data| {
            let seq = (shard.seq & !3) | index as u16;
            Self::opus(encryption, seq, data, &mut [0; MAX_PAYLOAD]).is_some()
        });
        while self.pending.len() <= ahead as usize {
            self.pending.push_back(now);
        }
        packet
    }

    /// Call on a receive timeout (e.g. every 5 ms) to release delayed packets.
    /// There is no unbounded generation of samples when the host goes quiet.
    pub fn poll(&mut self, now: Instant) -> Vec<AudioPacket> {
        self.release(now, None)
    }

    fn release(&mut self, now: Instant, packet: Option<(u16, &[u8])>) -> Vec<AudioPacket> {
        let mut out = Vec::new();
        let Some(mut next) = self.next else {
            return out;
        };
        while let Some(&observed) = self.pending.front() {
            let index = block_index(next.seq);
            let offset = usize::from(next.seq % 4);
            let mut scratch = [0; MAX_PAYLOAD];
            let input = match packet {
                Some((seq, opus)) if seq == next.seq => Some(opus),
                _ => self.blocks[index].data[offset].as_deref().and_then(|data| {
                    Self::opus(self.encryption.as_ref(), next.seq, data, &mut scratch)
                }),
            };
            if input.is_none()
                && self.pending.len() <= 4
                && now.saturating_duration_since(observed) < WAIT
            {
                break;
            }
            out.push(decode(&mut self.decoder, input, next.time_ms));
            self.pending.pop_front();
            if offset == 3 {
                self.blocks[index] = Block::default();
            }
            next.seq = next.seq.wrapping_add(1);
            next.time_ms = next.time_ms.wrapping_add(FRAME_MS);
        }
        self.next = Some(next);
        out
    }

    fn opus<'a>(
        encryption: Option<&AudioEncryption>,
        seq: u16,
        wire: &'a [u8],
        scratch: &'a mut [u8; MAX_PAYLOAD],
    ) -> Option<&'a [u8]> {
        let data = match encryption {
            Some(cipher) => cipher.decrypt(seq, wire, scratch)?,
            None => wire,
        };
        // Validate the exact duration before changing decoder history. The
        // usual one-frame CELT packet needs no allocated frame table.
        let toc = *data.first()?;
        let frames = if toc & 3 == 0 {
            if data.len() > 1276 {
                return None;
            }
            1
        } else {
            repacketizer::parse_packet(data, false).ok()?.1.len()
        };
        (repacketizer::samples_per_frame(toc, RATE) as usize * frames == SAMPLES).then_some(data)
    }
}

fn block_index(seq: u16) -> usize {
    usize::from(seq / 4 % 4)
}

fn decode(decoder: &mut OpusDecoder, input: Option<&[u8]>, time_ms: u32) -> AudioPacket {
    let mut samples = [0.0_f32; SAMPLES * CHANNELS];
    let concealed =
        !input.is_some_and(|data| decoder.decode(data, SAMPLES, &mut samples) == Ok(SAMPLES));
    if concealed && decoder.decode(&[], SAMPLES, &mut samples) != Ok(SAMPLES) {
        samples.fill(0.0);
    }
    let mut pcm = Vec::with_capacity(samples.len() * 2);
    for sample in samples {
        let value = (sample * 32768.0).round_ties_even() as i16;
        pcm.extend_from_slice(&value.to_le_bytes());
    }
    AudioPacket {
        time_ms,
        sample_rate: RATE as u32,
        channels: CHANNELS as u8,
        pcm,
        concealed,
    }
}
