use aes::Aes256;
use aes::cipher::{InnerIvInit, KeyInit, KeyIvInit, StreamCipher};
use ctr::Ctr128BE;
use hmac::{Hmac, Mac};
use sha1::Sha1;
use zeroize::Zeroizing;

type Aes256Ctr = Ctr128BE<Aes256>;
type HmacSha1 = Hmac<Sha1>;

const TAG_LEN: usize = 10;
const RTP_HEADER_LEN: usize = 12;
const RTCP_HEADER_LEN: usize = 8;
const RTCP_INDEX_LEN: usize = 4;
const RTP_MAX_INDEX: u64 = (1 << 48) - 1;

pub enum AuthenticatedVideoPacket<'a> {
    Rtp(&'a [u8]),
    Rtcp(&'a [u8]),
}

/// Outbound video feedback for this negotiation only. Never share the
/// receiver's key material or reuse an index under the same sending key.
pub struct VideoFeedback {
    sender: u32,
    source: u32,
    rtcp: TrafficKeys,
    index: u32,
}

impl VideoFeedback {
    pub fn new(sender: u32, source: u32, key: &[u8; 32], salt: &[u8; 14]) -> Option<Self> {
        if sender == 0 || source == 0 || sender == source {
            return None;
        }
        Some(Self {
            sender,
            source,
            rtcp: TrafficKeys::derive(key, salt, 3),
            index: 0,
        })
    }

    /// RFC 4585 6.3.1 PLI in reduced-size SRTCP.
    pub fn picture_loss(&mut self) -> Option<Vec<u8>> {
        let mut packet = vec![0x81, 206, 0, 2];
        packet.extend(self.sender.to_be_bytes());
        packet.extend(self.source.to_be_bytes());
        self.protect(packet)
    }

    /// Compound RR + SDES. The random session SSRC is also an ephemeral
    /// CNAME, never the user's account or device name. Share PLI's index.
    #[cfg(feature = "portable-media")]
    pub(super) fn receiver_report(&mut self, blocks: &[u8]) -> Option<Vec<u8>> {
        if !blocks.len().is_multiple_of(24) || !(24..=96).contains(&blocks.len()) {
            return None;
        }
        let count = (blocks.len() / 24) as u8;
        let mut packet = vec![0x80 | count, 201, 0, 1 + 6 * count];
        packet.extend(self.sender.to_be_bytes());
        packet.extend_from_slice(blocks);
        packet.extend([0x81, 202, 0, 4]);
        packet.extend(self.sender.to_be_bytes());
        packet.extend([1, 8]);
        packet.extend(format!("{:08x}", self.sender).as_bytes());
        packet.extend([0, 0]);
        self.protect(packet)
    }

    #[cfg(feature = "portable-media")]
    pub(super) fn app(&mut self, name: [u8; 4], payload: &[u8]) -> Option<Vec<u8>> {
        if !matches!(payload.len(), 4 | 20) {
            return None;
        }
        let mut packet = vec![0x80, 204, 0, 2 + (payload.len() / 4) as u8];
        packet.extend(self.sender.to_be_bytes());
        packet.extend(name);
        packet.extend_from_slice(payload);
        self.protect(packet)
    }

    fn protect(&mut self, mut packet: Vec<u8>) -> Option<Vec<u8>> {
        if self.index >= 1 << 31 {
            return None;
        }
        let index = self.index;
        self.index += 1;
        self.rtcp.apply_ctr(
            self.sender,
            u64::from(index),
            &mut packet[RTCP_HEADER_LEN..],
        );
        packet.extend((index | (1 << 31)).to_be_bytes());
        let tag = self.rtcp.mac(&packet).finalize().into_bytes();
        packet.extend_from_slice(&tag[..TAG_LEN]);
        Some(packet)
    }
}

/// Receive context for one source using AES_256_CM_HMAC_SHA1_80 with the
/// default key derivation rate and no master key identifier.
pub struct AppleVideoReceiver {
    ssrc: u32,
    payload_type: u8,
    rtp: TrafficKeys,
    rtcp: TrafficKeys,
    rtp_replay: ReplayWindow,
    tile_limit: usize,
    tiles: Vec<(u32, ReplayWindow)>,
    rtcp_replay: ReplayWindow,
}

impl AppleVideoReceiver {
    /// Uses the negotiated server-to-viewer master key and salt for this source.
    /// Payload types 64–95 are unavailable when RTP and RTCP share a socket.
    pub fn new(
        ssrc: u32,
        payload_type: u8,
        master_key: &[u8; 32],
        master_salt: &[u8; 14],
    ) -> Option<Self> {
        if payload_type > 127 || (64..=95).contains(&payload_type) {
            return None;
        }
        Some(Self {
            ssrc,
            payload_type,
            rtp: TrafficKeys::derive(master_key, master_salt, 0),
            rtcp: TrafficKeys::derive(master_key, master_salt, 3),
            rtp_replay: ReplayWindow::default(),
            tile_limit: 1,
            tiles: Vec::new(),
            rtcp_replay: ReplayWindow::default(),
        })
    }

    pub(super) fn set_tile_count(&mut self, count: usize) {
        self.tile_limit = count;
    }

    /// Authenticates a datagram before modifying its buffer or replay state.
    /// Returned packets exclude the authentication tag and SRTCP index.
    pub fn open<'a>(&mut self, datagram: &'a mut [u8]) -> Option<AuthenticatedVideoPacket<'a>> {
        if datagram.len() < RTP_HEADER_LEN + TAG_LEN || datagram[0] >> 6 != 2 {
            return None;
        }
        let (packet, tag) = datagram.split_at_mut(datagram.len() - TAG_LEN);
        if (192..=223).contains(&packet[1]) {
            return self
                .open_rtcp(packet, tag)
                .map(AuthenticatedVideoPacket::Rtcp);
        }
        self.open_rtp(packet, tag)
            .map(AuthenticatedVideoPacket::Rtp)
    }

    fn open_rtp<'a>(&mut self, packet: &'a mut [u8], tag: &[u8]) -> Option<&'a [u8]> {
        if packet[1] & 0x7f != self.payload_type {
            return None;
        }
        let mut header_len = RTP_HEADER_LEN + usize::from(packet[0] & 0xf) * 4;
        if packet[0] & 0x10 != 0 {
            let extension = packet.get(header_len..header_len + 4)?;
            header_len += 4 + usize::from(read_u16(extension, 2)) * 4;
        }
        if header_len > packet.len() {
            return None;
        }
        // A secondary tile can share the negotiated keys but never replay state.
        // Do not reserve a slot until authentication succeeds.
        let source = read_u32(packet, 8);
        if source.wrapping_sub(self.ssrc) >= self.tile_limit as u32 {
            return None;
        }
        let mut initial = ReplayWindow::default();
        let mut new_source = false;
        let replay = if source == self.ssrc {
            &mut self.rtp_replay
        } else if let Some(i) = self.tiles.iter().position(|(id, _)| *id == source) {
            &mut self.tiles[i].1
        } else if self.tiles.len() + 1 < self.tile_limit && source != 0 {
            new_source = true;
            &mut initial
        } else {
            return None;
        };
        let index = replay.estimate_rtp_index(read_u16(packet, 2))?;
        if !replay.accepts(index) {
            return None;
        }
        let roc = (index >> 16) as u32;
        let mut mac = self.rtp.mac(packet);
        mac.update(&roc.to_be_bytes());
        mac.verify_truncated_left(tag).ok()?;
        self.rtp.apply_ctr(source, index, &mut packet[header_len..]);
        replay.record(index);
        if new_source {
            self.tiles.push((source, initial));
        }
        Some(packet)
    }

    fn open_rtcp<'a>(&mut self, packet: &'a mut [u8], tag: &[u8]) -> Option<&'a [u8]> {
        let body_len = packet.len() - RTCP_INDEX_LEN;
        let first_len = (usize::from(read_u16(packet, 2)) + 1) * 4;
        if first_len < RTCP_HEADER_LEN
            || first_len > body_len
            || read_u32(packet, 4) != self.ssrc
            || !body_len.is_multiple_of(4)
        {
            return None;
        }
        let index_word = read_u32(packet, body_len);
        let index = u64::from(index_word & 0x7fff_ffff);
        if !self.rtcp_replay.accepts(index) {
            return None;
        }
        self.rtcp.mac(packet).verify_truncated_left(tag).ok()?;
        if index_word >> 31 != 0 {
            self.rtcp
                .apply_ctr(self.ssrc, index, &mut packet[RTCP_HEADER_LEN..body_len]);
        }
        self.rtcp_replay.record(index);
        Some(&packet[..body_len])
    }
}

struct TrafficKeys {
    cipher: Aes256,
    mac: Zeroizing<[u8; 20]>,
    salt: Zeroizing<[u8; 14]>,
}

impl TrafficKeys {
    fn derive(master_key: &[u8; 32], master_salt: &[u8; 14], label: u8) -> Self {
        // RFC 3711 section 4.3 and RFC 6188 section 3. At KDR zero the
        // 48-bit derivation index is zero, leaving just the label to XOR.
        let derive = |label, output: &mut [u8]| {
            let mut iv = [0; 16];
            iv[..14].copy_from_slice(master_salt);
            iv[7] ^= label;
            Aes256Ctr::new(master_key.into(), (&iv).into()).apply_keystream(output);
        };
        let mut encryption = Zeroizing::new([0; 32]);
        let mut mac = Zeroizing::new([0; 20]);
        let mut salt = Zeroizing::new([0; 14]);
        derive(label, &mut encryption[..]);
        derive(label + 1, &mut mac[..]);
        derive(label + 2, &mut salt[..]);
        Self {
            cipher: Aes256::new((&*encryption).into()),
            mac,
            salt,
        }
    }

    fn mac(&self, packet: &[u8]) -> HmacSha1 {
        let mut mac = <HmacSha1 as Mac>::new_from_slice(&self.mac[..]).expect("fixed HMAC key");
        mac.update(packet);
        mac
    }

    fn apply_ctr(&self, ssrc: u32, index: u64, ciphertext: &mut [u8]) {
        // RFC 3711 section 4.1.1. The final two bytes count AES blocks.
        let mut iv = [0; 16];
        iv[..14].copy_from_slice(&self.salt[..]);
        for (byte, value) in iv[4..8].iter_mut().zip(ssrc.to_be_bytes()) {
            *byte ^= value;
        }
        for (byte, value) in iv[8..14].iter_mut().zip(&index.to_be_bytes()[2..]) {
            *byte ^= value;
        }
        let counter = ctr::CtrCore::inner_iv_init(self.cipher.clone(), (&iv).into());
        Aes256Ctr::from_core(counter).apply_keystream(ciphertext);
    }
}

#[derive(Default)]
struct ReplayWindow {
    highest: Option<u64>,
    seen: u64,
}

impl ReplayWindow {
    fn estimate_rtp_index(&self, sequence: u16) -> Option<u64> {
        let Some(highest) = self.highest else {
            return Some(u64::from(sequence));
        };
        let latest_sequence = highest as u16;
        let delta = i64::from(sequence) - i64::from(latest_sequence);
        let delta = match delta {
            ..=-32769 => delta + 65536,
            32769.. => delta - 65536,
            _ => delta,
        };
        highest
            .checked_add_signed(delta)
            .filter(|&index| index <= RTP_MAX_INDEX)
    }

    fn accepts(&self, index: u64) -> bool {
        let Some(distance) = self.highest.and_then(|highest| highest.checked_sub(index)) else {
            return true;
        };
        distance < u64::from(u64::BITS) && self.seen & (1 << distance) == 0
    }

    fn record(&mut self, index: u64) {
        if let Some(highest) = self.highest {
            if highest >= index {
                self.seen |= 1 << (highest - index);
                return;
            }
            self.seen = u32::try_from(index - highest)
                .ok()
                .and_then(|distance| self.seen.checked_shl(distance))
                .unwrap_or(0);
        }
        self.highest = Some(index);
        self.seen |= 1;
    }
}

fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes([bytes[offset], bytes[offset + 1]])
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(bytes[offset..offset + 4].try_into().expect("four bytes"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apple_media::AppleVideoStream;
    use std::time::Duration;
    use tokio::net::UdpSocket;
    use tokio::time::timeout;

    #[test]
    fn picture_loss_indication_uses_outbound_key_and_unique_index() {
        let mut sender = VideoFeedback::new(9, 17, &[1; 32], &[2; 14]).unwrap();
        let mut peer = AppleVideoReceiver::new(9, 100, &[1; 32], &[2; 14]).unwrap();
        let mut other = AppleVideoReceiver::new(9, 100, &[3; 32], &[4; 14]).unwrap();
        for index in [0u32, 1, 2] {
            let mut packet = sender.picture_loss().unwrap();
            assert_eq!(packet.len(), 26);
            assert_eq!(read_u32(&packet, 12), index | (1 << 31));
            assert!(other.open(&mut packet).is_none());
            let mut duplicate = packet.clone();
            let Some(AuthenticatedVideoPacket::Rtcp(body)) = peer.open(&mut packet) else {
                panic!()
            };
            assert_eq!(body, &[0x81, 206, 0, 2, 0, 0, 0, 9, 0, 0, 0, 17]);
            assert!(peer.open(&mut duplicate).is_none());
        }
        sender.index = 0x7fff_ffff;
        assert!(sender.picture_loss().is_some());
        assert!(sender.picture_loss().is_none());
    }

    #[test]
    fn tile_slots_require_authentication_and_have_independent_replay_windows() {
        let mut receiver = AppleVideoReceiver::new(7, 100, &[3; 32], &[4; 14]).unwrap();
        let keys = TrafficKeys::derive(&[3; 32], &[4; 14], 0);
        let packet = |src: u8| {
            let mut bytes = vec![0x80, 100, 0, 1, 0, 0, 0, 1, 0, 0, 0, src, 40];
            keys.apply_ctr(src.into(), 1, &mut bytes[12..]);
            let mut mac = keys.mac(&bytes);
            mac.update(&[0; 4]);
            bytes.extend_from_slice(&mac.finalize().into_bytes()[..TAG_LEN]);
            bytes
        };
        assert!(receiver.open(&mut packet(8)).is_none());
        receiver.set_tile_count(2);
        let mut bad = packet(8);
        bad[12] ^= 1;
        assert!(receiver.open(&mut bad).is_none());
        for id in [8, 7] {
            let mut raw = packet(id);
            let Some(AuthenticatedVideoPacket::Rtp(data)) = receiver.open(&mut raw) else {
                panic!()
            };
            assert_eq!(data[12], 40);
            assert!(receiver.open(&mut packet(id)).is_none());
        }
        assert!(receiver.open(&mut packet(9)).is_none());
    }

    #[tokio::test]
    async fn udp_stream_reorders_authenticated_packets_and_flushes_on_silence() {
        let tx = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let rx = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        tx.connect(rx.local_addr().unwrap()).await.unwrap();
        rx.connect(tx.local_addr().unwrap()).await.unwrap();
        // Synthetic loopback stream. No session material or external peer.
        let receiver = AppleVideoReceiver::new(7, 100, &[3; 32], &[4; 14]).unwrap();
        let keys = TrafficKeys::derive(&[3; 32], &[4; 14], 0);
        let mut stream = AppleVideoStream::new(rx, receiver, Duration::from_millis(20));
        for (sequence, damaged) in [
            (1, false),
            (3, false),
            (2, true),
            (2, false),
            (3, false),
            (5, false),
        ] {
            let mut data = vec![
                0x80, 100, 0, sequence, 0, 0, 0, 1, 0, 0, 0, 7, 40, 1, sequence,
            ];
            keys.apply_ctr(7, sequence.into(), &mut data[12..]);
            let mut mac = keys.mac(&data);
            mac.update(&[0; 4]);
            data.extend_from_slice(&mac.finalize().into_bytes()[..TAG_LEN]);
            if damaged {
                data[12] ^= 1;
            }
            tx.send(&data).await.unwrap();
        }
        for expected in [1, 2, 3, 5] {
            let packet = timeout(Duration::from_secs(2), stream.recv())
                .await
                .unwrap()
                .unwrap();
            let AuthenticatedVideoPacket::Rtp(data) = packet else {
                panic!("expected RTP")
            };
            assert_eq!(data[3], expected);
            assert_eq!(&data[12..], &[40, 1, expected]);
        }
    }
}
