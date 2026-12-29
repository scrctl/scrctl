//! Frame-local storage. The regular path makes no per-shard allocations.

use std::time::Instant;

use crate::wire::{BlockSpec, Packet};
use crate::{MAX_FRAME_STORAGE, VideoCodec, VideoFrame, fec};

const SHORT_HEADER: usize = 8;

struct Block {
    spec: BlockSpec,
    bytes: Vec<u8>,
    missing: Vec<u8>,
    received: usize,
}

impl Block {
    fn new(spec: BlockSpec, size: usize) -> Self {
        Self {
            spec,
            bytes: vec![0; spec.total * size],
            missing: vec![1; spec.total],
            received: 0,
        }
    }

    fn recover(&mut self) -> Option<usize> {
        let count = self.missing[..self.spec.data]
            .iter()
            .filter(|&&m| m != 0)
            .count();
        if count > 0 && !fec::recover(self.spec.data, &mut self.bytes, &mut self.missing) {
            return None;
        }
        Some(count)
    }
}

pub(super) struct Frame {
    pub since: Instant,
    pub last_progress: Instant,
    pub timestamp: u32,
    index: u32,
    size: usize,
    blocks: Vec<Option<Block>>,
    storage: usize,
}

pub(super) enum Insert {
    Accepted,
    Duplicate,
    Invalid,
}

impl Frame {
    pub fn new(packet: &Packet<'_>, since: Instant) -> Self {
        Self {
            since,
            last_progress: since,
            timestamp: packet.timestamp,
            index: packet.index,
            size: packet.payload.len(),
            blocks: (0..packet.blocks).map(|_| None).collect(),
            storage: 0,
        }
    }

    pub fn insert(&mut self, packet: Packet<'_>, now: Instant) -> Insert {
        if self.timestamp != packet.timestamp
            || self.size != packet.payload.len()
            || self.blocks.len() != packet.blocks
        {
            return Insert::Invalid;
        }
        let slot = &mut self.blocks[packet.block];
        if slot.is_none() {
            let size = packet.spec.total * self.size;
            if self.storage + size > MAX_FRAME_STORAGE {
                return Insert::Invalid;
            }
            self.storage += size;
        }
        let block = slot.get_or_insert_with(|| Block::new(packet.spec, self.size));
        if block.spec != packet.spec {
            return Insert::Invalid;
        }
        if block.missing[packet.shard] == 0 {
            return Insert::Duplicate;
        }
        let start = packet.shard * self.size;
        block.bytes[start..start + self.size].copy_from_slice(packet.payload);
        block.missing[packet.shard] = 0;
        block.received += 1;
        self.last_progress = now;
        Insert::Accepted
    }

    pub fn ready(&self) -> bool {
        self.blocks
            .iter()
            .all(|b| b.as_ref().is_some_and(|b| b.received >= b.spec.data))
    }

    fn frame_type_hint(&self) -> Option<u8> {
        let first = self.blocks[0].as_ref()?;
        (first.missing[0] == 0 && first.bytes[0] == 1).then_some(first.bytes[3])
    }

    pub fn known_delta(&self) -> bool {
        matches!(self.frame_type_hint(), Some(1 | 4 | 5))
    }

    pub fn ready_keyframe(&self) -> bool {
        self.ready() && self.frame_type_hint() == Some(2)
    }

    pub fn finish(self, codec: VideoCodec) -> Option<(VideoFrame, usize)> {
        let mut recovered = 0;
        let mut expected = None;
        let mut data = Vec::new();
        for block in self.blocks {
            let mut block = block?;
            if expected.is_some_and(|seq| seq != block.spec.start_seq) {
                return None;
            }
            expected = Some(block.spec.start_seq.wrapping_add(block.spec.total as u16));
            recovered += block.recover()?;
            block.bytes.truncate(block.spec.data * self.size);
            if data.is_empty() {
                data = block.bytes;
                data.reserve_exact(self.storage - data.len());
            } else {
                data.extend_from_slice(&block.bytes);
            }
        }
        // A single short header belongs to the entire frame. lastPayloadLen
        // includes the header when the frame fits in a single shard.
        let header = data.first_chunk::<SHORT_HEADER>()?;
        let tail = usize::from(u16::from_le_bytes([header[4], header[5]]));
        if header[0] != 1 || !(1..=self.size).contains(&tail) {
            return None;
        }
        let keyframe = match header[3] {
            2 => true,
            1 | 4 | 5 => false,
            _ => return None,
        };
        let end = data.len() - self.size + tail;
        if data[end..].iter().any(|&b| b != 0)
            || annex_b_keyframe(codec, data.get(SHORT_HEADER..end)?)? != keyframe
        {
            return None;
        }
        data.truncate(end);
        data.drain(..SHORT_HEADER);
        Some((
            VideoFrame {
                frame_index: self.index,
                pts_us: 0,
                keyframe,
                data,
            },
            recovered,
        ))
    }
}

// Parameter sets, AUD and SEI may precede the picture. Do not unlock a
// decoder on a metadata-only frame or a delta slice labelled as an IDR.
fn annex_b_keyframe(codec: VideoCodec, data: &[u8]) -> Option<bool> {
    let mut start = data.iter().position(|&b| b != 0)?;
    if start < 2 || data[start] != 1 {
        return None;
    }
    loop {
        let nal = data.get(start + 1..)?;
        let first = *nal.first()?;
        if first & 0x80 != 0 {
            return None;
        }
        match codec {
            VideoCodec::H264 => match first & 31 {
                1..=5 if nal.len() > 1 => return Some(first & 31 == 5),
                6..=23 => {}
                _ => return None,
            },
            VideoCodec::Hevc => {
                if nal.len() < 3 || nal[1] & 7 == 0 {
                    return None;
                }
                let kind = (first >> 1) & 63;
                if kind <= 31 {
                    return Some((16..=21).contains(&kind));
                }
            }
        }
        start += 1 + nal.windows(3).position(|p| p == [0, 0, 1])? + 2;
    }
}
