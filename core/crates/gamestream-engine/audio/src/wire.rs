use aes::cipher::{BlockModeDecrypt, KeyIvInit, block_padding::Pkcs7};
use zeroize::Zeroize;

use crate::FRAME_MS;

// One Opus frame (at most 1275 compressed bytes) plus the TOC and CBC padding.
pub(crate) const MAX_PAYLOAD: usize = 1280;
const AUDIO: u8 = 97;
const PARITY: u8 = 127;

/// Launch credentials for an RTSP session with SS_ENC_AUDIO enabled.
/// The GameStream audio format uses CBC with no authentication tag. Accept
/// datagrams only from the negotiated host and port.
pub struct AudioEncryption {
    pub key: [u8; 16],
    /// Numeric rikeyid, before serialization to network byte order.
    pub key_id: u32,
}

impl Drop for AudioEncryption {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

impl AudioEncryption {
    pub(crate) fn decrypt<'a>(
        &self,
        seq: u16,
        payload: &[u8],
        scratch: &'a mut [u8; MAX_PAYLOAD],
    ) -> Option<&'a [u8]> {
        let mut iv = [0; 16];
        iv[..4].copy_from_slice(&self.key_id.wrapping_add(u32::from(seq)).to_be_bytes());
        cbc::Decryptor::<aes::Aes128>::new((&self.key).into(), &iv.into())
            .decrypt_padded_b2b::<Pkcs7>(payload, scratch)
            .ok()
    }
}

pub(crate) struct Shard<'a> {
    // For parity these identify the last protected audio slot. Parity RTP
    // sequence numbers overlap the next four-packet block.
    pub seq: u16,
    pub time_ms: u32,
    pub ssrc: u32,
    pub index: usize,
    pub bytes: &'a [u8],
}

impl<'a> Shard<'a> {
    pub fn parse(packet: &'a [u8]) -> Option<Self> {
        // Sunshine uses the fixed RTP v2 header, without CSRCs, extensions
        // or RTP padding. All multi-byte fields are in network byte order.
        let (rtp, body) = packet.split_first_chunk::<12>()?;
        if rtp[0] != 0x80 {
            return None;
        }
        let seq = u16::from_be_bytes(rtp[2..4].try_into().ok()?);
        let time_ms = u32::from_be_bytes(rtp[4..8].try_into().ok()?);
        let ssrc = u32::from_be_bytes(rtp[8..12].try_into().ok()?);
        let shard = match rtp[1] & 0x7f {
            AUDIO => Self {
                seq,
                time_ms,
                ssrc,
                index: usize::from(seq % 4),
                bytes: body,
            },
            PARITY => {
                let (fec, bytes) = body.split_first_chunk::<12>()?;
                let base = u16::from_be_bytes([fec[2], fec[3]]);
                let base_ms = u32::from_be_bytes(fec[4..8].try_into().ok()?);
                if time_ms != 0
                    || fec[0] > 1
                    || fec[1] != AUDIO
                    || !base.is_multiple_of(4)
                    || seq != base.wrapping_add(4 + u16::from(fec[0]))
                    || fec[8..12] != rtp[8..12]
                {
                    return None;
                }
                Self {
                    seq: base + 3,
                    time_ms: base_ms.wrapping_add(3 * FRAME_MS),
                    ssrc,
                    index: 4 + usize::from(fec[0]),
                    bytes,
                }
            }
            _ => return None,
        };
        (1..=MAX_PAYLOAD)
            .contains(&shard.bytes.len())
            .then_some(shard)
    }
}
