//! Sunshine uses a fixed four-byte RTP extension before the NV video header.

use aes_gcm::{AeadInOut, Aes128Gcm, KeyInit, aead::inout::InOutBuf};
use zeroize::Zeroizing;

use crate::{MAX_FRAME_STORAGE, VideoError};

const RTP: usize = 16;
const NV: usize = 16;
const PREFIX: usize = 32;
const MIN_PACKET_SIZE: usize = NV + 16;
const MAX_PACKET_SIZE: usize = 9000;

pub(super) struct Reader {
    max_len: usize,
    encryption: Option<(Aes128Gcm, Vec<u8>)>,
}

pub(super) enum Rejection {
    Malformed,
    Authentication,
}

impl Reader {
    pub fn new(packet_size: usize, key: Option<[u8; 16]>) -> Result<Self, VideoError> {
        let key = key.map(Zeroizing::new);
        if !(MIN_PACKET_SIZE..=MAX_PACKET_SIZE).contains(&packet_size) {
            return Err(VideoError::InvalidPacketSize);
        }
        let max_len = RTP + packet_size;
        let encryption = key.map(|key| (Aes128Gcm::new((&*key).into()), vec![0; max_len]));
        Ok(Self {
            max_len,
            encryption,
        })
    }

    pub fn read<'a>(&'a mut self, datagram: &'a [u8]) -> Result<Packet<'a>, Rejection> {
        use Rejection::{Authentication, Malformed};
        // A host can clamp the packet size in ANNOUNCE. A frame must still
        // consist entirely of equally sized shards, including its padded tail.
        let valid_len = (RTP + MIN_PACKET_SIZE)..=self.max_len;
        let Some((cipher, scratch)) = &mut self.encryption else {
            if !valid_len.contains(&datagram.len()) {
                return Err(Malformed);
            }
            return Packet::parse(datagram).ok_or(Malformed);
        };

        let (prefix, body) = datagram.split_first_chunk::<PREFIX>().ok_or(Malformed)?;
        if !valid_len.contains(&body.len()) {
            return Err(Malformed);
        }
        let iv: &[u8; 12] = prefix.first_chunk().ok_or(Malformed)?;
        let tag: &[u8; 16] = prefix.last_chunk().ok_or(Malformed)?;
        let plain = &mut scratch[..body.len()];
        cipher
            .decrypt_inout_detached(
                iv.into(),
                &[],
                InOutBuf::new(body, plain).map_err(|_| Malformed)?,
                tag.into(),
            )
            .map_err(|_| Authentication)?;

        // The routing hint is outside GCM's authenticated payload. Never use
        // it to advance the receive window or drive allocation before checking.
        let packet = Packet::parse(plain).ok_or(Malformed)?;
        if prefix[12..16] != packet.index.to_le_bytes() || iv[11] != b'V' {
            return Err(Malformed);
        }
        Ok(packet)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct BlockSpec {
    pub start_seq: u16,
    pub data: usize,
    pub total: usize,
}

pub(super) struct Packet<'a> {
    pub index: u32,
    pub timestamp: u32,
    pub block: usize,
    pub blocks: usize,
    pub spec: BlockSpec,
    pub shard: usize,
    pub payload: &'a [u8],
}

impl<'a> Packet<'a> {
    fn parse(raw: &'a [u8]) -> Option<Self> {
        let (header, payload) = raw.split_first_chunk::<{ RTP + NV }>()?;
        if header[0] != 0x90 {
            return None;
        }
        let seq = u16::from_be_bytes(header[2..4].try_into().ok()?);
        let timestamp = u32::from_be_bytes(header[4..8].try_into().ok()?);
        let index = u32::from_le_bytes(header[20..24].try_into().ok()?);
        let block = usize::from((header[27] >> 4) & 3);
        let blocks = usize::from(header[27] >> 6) + 1;
        let fec = u32::from_le_bytes(header[28..32].try_into().ok()?) as usize;
        let data = fec >> 22;
        let shard = (fec >> 12) & 0x3ff;
        let percent = (fec >> 4) & 0xff;
        let total = data + (data * percent).div_ceil(100);
        // On very large frames Sunshine disables FEC. Only those blocks can
        // exceed the 255-shard limit of the 8-bit codec.
        if block >= blocks
            || shard >= total
            || (percent != 0 && total > 255)
            || total * payload.len() > MAX_FRAME_STORAGE
        {
            return None;
        }
        if shard < data {
            // SOF and EOF apply to each block. A parity packet carries coded
            // bytes in these fields and in streamPacketIndex.
            let flags = 1 | (u8::from(shard == 0) << 2) | (u8::from(shard + 1 == data) << 1);
            let stream_seq = u16::from_le_bytes([header[17], header[18]]);
            if header[24] & 7 != flags || stream_seq != seq {
                return None;
            }
        }
        let spec = BlockSpec {
            start_seq: seq.wrapping_sub(shard as u16),
            data,
            total,
        };
        Some(Self {
            index,
            timestamp,
            block,
            blocks,
            spec,
            shard,
            payload,
        })
    }
}
