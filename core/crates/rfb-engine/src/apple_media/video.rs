use std::io;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::time::{Instant, timeout_at};

use super::{AppleVideoReceiver, AuthenticatedVideoPacket};

// There is no point waiting for a sequence outside the SRTP replay window.
const WINDOW: u16 = 64;

/// One connected video socket, one negotiated source. RTP packets are returned
/// in sequence order; RTCP is delivered immediately without consuming a number.
/// A lost packet is visible to the depacketizer as a gap, never renumbered.
pub struct AppleVideoStream {
    pub(crate) traffic: rfb_io::traffic::Traffic,
    socket: Input,
    tiled: bool,
    tiles: Option<Box<TileOrder>>,
    receiver: AppleVideoReceiver,
    #[cfg(feature = "portable-media")]
    pub(super) reports: Option<super::reports::Reports>,
    order: Reorder,
    buffer: Vec<u8>,
}

enum Input {
    Udp(UdpSocket),
    #[cfg(feature = "portable-media")]
    Tunnel(rfb_io::route::Datagram),
    Framed {
        reader: Box<dyn tokio::io::AsyncRead + Send + Unpin>,
        bytes: bytes::BytesMut,
    },
}

impl Input {
    // Keep partial length/payload across cancellation by the RFB event loop.
    async fn recv(&mut self, out: &mut [u8]) -> io::Result<usize> {
        use bytes::Buf;
        use tokio::io::AsyncReadExt;
        match self {
            Self::Udp(socket) => socket.recv(out).await,
            #[cfg(feature = "portable-media")]
            Self::Tunnel(socket) => socket.recv(out).await,
            Self::Framed { reader, bytes } => loop {
                if bytes.len() >= 2 {
                    let n = usize::from(u16::from_be_bytes([bytes[0], bytes[1]]));
                    if n == 0 || n > out.len() {
                        return Err(io::Error::other("invalid media length"));
                    }
                    if bytes.len() >= n + 2 {
                        out[..n].copy_from_slice(&bytes[2..2 + n]);
                        bytes.advance(2 + n);
                        return Ok(n);
                    }
                }
                bytes.reserve(4096);
                if reader.read_buf(bytes).await? == 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
            },
        }
    }
}

impl AppleVideoStream {
    pub fn new(socket: UdpSocket, receiver: AppleVideoReceiver, max_wait: Duration) -> Self {
        Self::with_input(Input::Udp(socket), receiver, max_wait)
    }

    /// Repair short per-source gaps without interleaving the fragments of
    /// different strips. Unresolved gaps stay visible to the HEVC assembler.
    pub fn udp_tiles(
        socket: UdpSocket,
        receiver: AppleVideoReceiver,
        count: usize,
    ) -> io::Result<Self> {
        Self::tile_stream(Input::Udp(socket), receiver, count)
    }

    #[cfg(feature = "portable-media")]
    pub(super) fn tunneled(
        socket: rfb_io::route::Datagram,
        receiver: AppleVideoReceiver,
        tiled: bool,
    ) -> io::Result<Self> {
        let input = Input::Tunnel(socket);
        if tiled {
            Self::tile_stream(input, receiver, 4)
        } else {
            Ok(Self::with_input(input, receiver, Duration::from_millis(12)))
        }
    }

    fn tile_stream(
        input: Input,
        mut receiver: AppleVideoReceiver,
        count: usize,
    ) -> io::Result<Self> {
        if !(2..=4).contains(&count) {
            return Err(io::Error::other("unsupported tile count"));
        }
        receiver.set_tile_count(count);
        let mut stream = Self::with_input(input, receiver, Duration::ZERO);
        stream.tiled = true;
        stream.tiles = Some(Box::default());
        Ok(stream)
    }

    pub async fn send_feedback(&self, packet: &[u8]) -> io::Result<()> {
        if packet.len() != 26 || !packet.starts_with(&[0x81, 206, 0, 2]) {
            return Err(io::Error::other("invalid video feedback"));
        }
        self.send_control(packet).await
    }

    pub(super) async fn send_control(&self, packet: &[u8]) -> io::Result<()> {
        let sent = match &self.socket {
            Input::Udp(socket) => socket.send(packet).await?,
            #[cfg(feature = "portable-media")]
            Input::Tunnel(socket) => socket.send(packet).await?,
            Input::Framed { .. } => return Err(io::Error::other("expected UDP media")),
        };
        self.traffic.send(sent);
        if sent != packet.len() {
            return Err(io::Error::other("incomplete feedback"));
        }
        Ok(())
    }

    /// A stream of SRTP datagrams, each preceded by a big-endian u16 length.
    pub fn framed(
        reader: impl tokio::io::AsyncRead + Send + Unpin + 'static,
        receiver: AppleVideoReceiver,
        max_wait: Duration,
    ) -> Self {
        Self::with_input(
            Input::Framed {
                reader: Box::new(reader),
                bytes: bytes::BytesMut::new(),
            },
            receiver,
            max_wait,
        )
    }

    fn with_input(socket: Input, receiver: AppleVideoReceiver, max_wait: Duration) -> Self {
        Self {
            socket,
            traffic: Default::default(),
            tiled: false,
            tiles: None,
            receiver,
            #[cfg(feature = "portable-media")]
            reports: None,
            order: Reorder {
                next: None,
                pending: Vec::new(),
                max_wait,
            },
            buffer: vec![0; 65_535],
        }
    }

    /// An ordered pipe multiplexing up to four separately sequenced tiles.
    /// Do not reorder independent sources against a shared sequence number.
    pub fn framed_tiles(
        reader: impl tokio::io::AsyncRead + Send + Unpin + 'static,
        mut receiver: AppleVideoReceiver,
        count: usize,
    ) -> io::Result<Self> {
        if !(2..=4).contains(&count) {
            return Err(io::Error::other("unsupported tile count"));
        }
        receiver.set_tile_count(count);
        let mut stream = Self::framed(reader, receiver, Duration::ZERO);
        stream.tiled = true;
        Ok(stream)
    }

    /// Invalid packets never enter the queue. The normal in-order path borrows
    /// the receive buffer, copying only when a packet has to wait for a gap.
    pub async fn recv(&mut self) -> io::Result<AuthenticatedVideoPacket<'_>> {
        loop {
            let now = Instant::now();
            let ready = match self.tiles.as_mut() {
                Some(tiles) => tiles.take_ready(now),
                None => self.order.take_ready(now),
            };
            if let Some(packet) = ready {
                self.buffer[..packet.len()].copy_from_slice(&packet);
                return Ok(AuthenticatedVideoPacket::Rtp(&self.buffer[..packet.len()]));
            }
            let receive = self.socket.recv(&mut self.buffer);
            let deadline = match self.tiles.as_ref() {
                Some(tiles) => tiles.deadline(),
                None => self.order.deadline(),
            };
            let size = match deadline {
                Some(until) => match timeout_at(until, receive).await {
                    Ok(result) => result?,
                    Err(_) => continue,
                },
                None => receive.await?,
            };
            self.traffic.receive(size);
            match self.receiver.open(&mut self.buffer[..size]) {
                None => continue,
                Some(AuthenticatedVideoPacket::Rtcp(packet)) => {
                    #[cfg(feature = "portable-media")]
                    if let Some(stats) = &mut self.reports {
                        stats.rtcp(packet, Instant::now());
                    }
                    let len = packet.len();
                    return Ok(AuthenticatedVideoPacket::Rtcp(&self.buffer[..len]));
                }
                Some(AuthenticatedVideoPacket::Rtp(packet)) => {
                    #[cfg(feature = "portable-media")]
                    if let Some(stats) = &mut self.reports {
                        stats.rtp(packet, Instant::now());
                    }
                    let deliver = match self.tiles.as_mut() {
                        Some(tiles) => tiles.accept_now(packet, Instant::now()),
                        None => self.tiled || self.order.accept_now(packet, Instant::now()),
                    };
                    if deliver {
                        let len = packet.len();
                        return Ok(AuthenticatedVideoPacket::Rtp(&self.buffer[..len]));
                    }
                }
            }
        }
    }
}

/// Authenticated UDP only. There are at most four consecutive SSRCs, so
/// their low two bits are unique even across a u32 wrap. Preserve sparse
/// updates: never wait for a lane unless a fragment or sequence is missing.
#[derive(Default)]
struct TileOrder {
    next: [Option<u16>; 4],
    active: Option<usize>,
    pending: Vec<Pending>,
}

impl TileOrder {
    fn lane(packet: &[u8]) -> usize {
        usize::from(packet[11] & 3)
    }

    fn delivered(&mut self, packet: &[u8], seq: u16) {
        let lane = Self::lane(packet);
        self.next[lane] = Some(seq.wrapping_add(1));
        self.active = (packet[1] & 128 == 0).then_some(lane);
    }

    fn accept_now(&mut self, packet: &[u8], now: Instant) -> bool {
        let lane = Self::lane(packet);
        let sequence = u16::from_be_bytes([packet[2], packet[3]]);
        let delta = sequence.wrapping_sub(self.next[lane].unwrap_or(sequence));
        if delta >= 0x8000 {
            return false;
        }
        if self.pending.is_empty() && self.active.is_none_or(|a| a == lane) && delta == 0 {
            self.delivered(packet, sequence);
            return true;
        }
        self.pending.push(Pending {
            sequence,
            arrived: now,
            data: packet.to_vec(),
        });
        false
    }

    fn deadline(&self) -> Option<Instant> {
        self.pending
            .first()?
            .arrived
            .checked_add(Duration::from_millis(12))
    }

    fn take_ready(&mut self, now: Instant) -> Option<Vec<u8>> {
        let first = Self::lane(&self.pending.first()?.data);
        // An unrelated SSRC cannot evict an active fragment from its
        // authentication replay window. Keep a separate absolute queue cap.
        let expired = self.pending.len() >= 4 * usize::from(WINDOW) || self.deadline()? <= now;
        let lane = match self.active {
            Some(active) if self.pending.iter().any(|p| Self::lane(&p.data) == active) => active,
            Some(_) if !expired => return None,
            _ => first,
        };
        let expected = self.next[lane];
        let mut packets = self
            .pending
            .iter()
            .enumerate()
            .filter(|(_, p)| Self::lane(&p.data) == lane);
        let (mut index, head) = packets.next()?;
        // A new lane can already contain several packets while waiting
        // behind another strip. Its first arrival need not be its first
        // sequence. Anchor at that arrival and compare across u16 wrap.
        let anchor = expected.unwrap_or(head.sequence);
        let offset = |p: &Pending| p.sequence.wrapping_sub(anchor) as i16;
        let mut nearest = offset(head);
        let mut furthest = nearest;
        for (i, p) in packets {
            let delta = offset(p);
            furthest = furthest.max(delta);
            if delta < nearest {
                index = i;
                nearest = delta;
            }
        }
        if !expired && expected.is_some() && nearest != 0 && furthest < WINDOW as i16 {
            return None;
        }
        let packet = self.pending.remove(index);
        self.delivered(&packet.data, packet.sequence);
        Some(packet.data)
    }
}

struct Pending {
    sequence: u16,
    arrived: Instant,
    data: Vec<u8>,
}

struct Reorder {
    next: Option<u16>,
    pending: Vec<Pending>,
    max_wait: Duration,
}

impl Reorder {
    // The receiver has already validated the header and removed duplicates.
    fn accept_now(&mut self, packet: &[u8], now: Instant) -> bool {
        let sequence = u16::from_be_bytes([packet[2], packet[3]]);
        let delta = sequence.wrapping_sub(self.next.unwrap_or(sequence));
        if delta == 0 {
            self.next = Some(sequence.wrapping_add(1));
            true
        } else {
            if delta < 0x8000 {
                self.pending.push(Pending {
                    sequence,
                    arrived: now,
                    data: packet.to_vec(),
                });
            }
            false
        }
    }

    fn deadline(&self) -> Option<Instant> {
        self.pending
            .iter()
            .map(|p| p.arrived)
            .min()?
            .checked_add(self.max_wait)
    }

    fn take_ready(&mut self, now: Instant) -> Option<Vec<u8>> {
        let next = self.next?;
        if self.pending.is_empty() {
            return None;
        }
        let distance = |p: &Pending| p.sequence.wrapping_sub(next);
        let index = (0..self.pending.len()).min_by_key(|&i| distance(&self.pending[i]))?;
        if distance(&self.pending[index]) > 0
            && self.pending.iter().all(|p| distance(p) < WINDOW)
            && self.deadline().is_some_and(|until| now < until)
        {
            return None;
        }
        let packet = self.pending.swap_remove(index);
        self.next = Some(packet.sequence.wrapping_add(1));
        Some(packet.data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_split_read_preserves_framing() {
        use tokio::io::AsyncWriteExt;
        let (reader, mut writer) = tokio::io::duplex(64);
        let mut input = Input::Framed {
            reader: Box::new(reader),
            bytes: bytes::BytesMut::new(),
        };
        let mut out = [0; 8];
        writer.write_all(&[0, 3, 11]).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(10), input.recv(&mut out))
                .await
                .is_err()
        );
        writer.write_all(&[12, 13, 0, 1, 14, 0, 0]).await.unwrap();
        assert_eq!(input.recv(&mut out).await.unwrap(), 3);
        assert_eq!(&out[..3], &[11, 12, 13]);
        assert_eq!(input.recv(&mut out).await.unwrap(), 1);
        assert_eq!(out[0], 14);
        assert!(input.recv(&mut out).await.is_err());
    }

    fn strip(ssrc: u8, seq: u16, marker: bool) -> Vec<u8> {
        let [a, b] = seq.to_be_bytes();
        vec![
            128,
            if marker { 228 } else { 100 },
            a,
            b,
            0,
            0,
            0,
            1,
            0,
            0,
            0,
            ssrc,
        ]
    }

    #[test]
    fn tiled_gap_can_span_a_lane_boundary_and_sequence_wrap() {
        let now = Instant::now();
        let mut q = TileOrder::default();
        assert!(q.accept_now(&strip(7, 65535, false), now));
        let next_lane = strip(9, 630, true);
        let end = strip(7, 1, true);
        let mid = strip(7, 0, false);
        assert!(!q.accept_now(&next_lane, now));
        assert_eq!(q.take_ready(now), None);
        assert!(!q.accept_now(&end, now));
        assert_eq!(q.take_ready(now), None);
        assert!(!q.accept_now(&mid, now));
        assert_eq!(q.take_ready(now), Some(mid));
        assert_eq!(q.take_ready(now), Some(end));
        assert_eq!(q.take_ready(now), Some(next_lane));
        assert_eq!(q.deadline(), None);
        assert!(q.accept_now(&strip(9, 631, true), now));
    }

    #[test]
    fn tiled_loss_times_out_without_rewriting_or_returning_late_packets() {
        let now = Instant::now();
        let mut q = TileOrder::default();
        assert!(q.accept_now(&strip(7, 1, false), now));
        let after = strip(7, 3, true);
        assert!(!q.accept_now(&after, now));
        let deadline = q.deadline().unwrap();
        assert_eq!(q.take_ready(deadline), Some(after));
        assert!(!q.accept_now(&strip(7, 2, true), deadline));
        assert_eq!(q.deadline(), None);
        assert!(q.accept_now(&strip(7, 4, false), deadline));
        for i in 0..WINDOW {
            assert!(!q.accept_now(&strip(8, i, true), deadline));
        }
        assert_eq!(q.take_ready(deadline), None);
        assert!(!q.accept_now(&strip(7, 5, true), deadline));
        assert_eq!(q.take_ready(deadline), Some(strip(7, 5, true)));
        for i in 0..WINDOW {
            assert_eq!(q.take_ready(deadline), Some(strip(8, i, true)));
        }
    }

    #[test]
    fn first_queued_strip_is_ordered_even_across_wrap() {
        let now = Instant::now();
        let mut q = TileOrder::default();
        assert!(q.accept_now(&strip(0, 1, false), now));
        for p in [strip(1, 0, true), strip(1, 65535, false), strip(0, 2, true)] {
            assert!(!q.accept_now(&p, now));
        }
        assert_eq!(q.take_ready(now), Some(strip(0, 2, true)));
        assert_eq!(q.take_ready(now), Some(strip(1, 65535, false)));
        assert_eq!(q.take_ready(now), Some(strip(1, 0, true)));
        assert_eq!(q.take_ready(now), None);
        assert!(q.accept_now(&strip(1, 1, true), now));
    }

    #[test]
    fn tiled_missing_packet_leaves_replay_window_or_hits_memory_cap() {
        let now = Instant::now();
        let mut q = TileOrder::default();
        assert!(q.accept_now(&strip(0, 0, false), now));
        assert!(!q.accept_now(&strip(0, WINDOW, false), now));
        assert_eq!(q.take_ready(now), None);
        assert!(!q.accept_now(&strip(0, WINDOW + 1, false), now));
        assert_eq!(q.take_ready(now), Some(strip(0, WINDOW, false)));
        assert_eq!(q.take_ready(now), Some(strip(0, WINDOW + 1, false)));
        for i in 0..4 * WINDOW {
            assert!(!q.accept_now(&strip(1, i, true), now));
        }
        assert_eq!(q.take_ready(now), Some(strip(1, 0, true)));
    }

    #[test]
    fn simulated_two_hours_of_interleaved_strips_and_delayed_markers() {
        let mut now = Instant::now();
        let mut q = TileOrder::default();
        for tick in 0..(2 * 3600 * 60u32) {
            let n = (tick as u16).wrapping_mul(2);
            for lane in [0, 2] {
                assert!(q.accept_now(&strip(lane, n, false), now));
                let end = strip(lane, n.wrapping_add(1), true);
                let other = strip(lane + 1, tick as u16, true);
                assert!(!q.accept_now(&other, now));
                assert_eq!(q.take_ready(now), None);
                let later = now + Duration::from_millis(11);
                assert!(!q.accept_now(&end, later));
                assert_eq!(q.take_ready(later), Some(end));
                assert_eq!(q.take_ready(later), Some(other));
            }
            assert!(q.deadline().is_none());
            now += Duration::from_nanos(16_666_667);
        }
    }

    fn order() -> Reorder {
        Reorder {
            next: None,
            pending: Vec::new(),
            max_wait: Duration::from_millis(10),
        }
    }

    fn packet(sequence: u16) -> Vec<u8> {
        let [hi, lo] = sequence.to_be_bytes();
        vec![0x80, 100, hi, lo]
    }

    #[test]
    fn in_order_and_wrapped_reordering() {
        let mut order = order();
        let now = Instant::now();
        assert!(order.accept_now(&packet(65534), now));
        assert!(!order.accept_now(&packet(1), now));
        assert!(!order.accept_now(&packet(0), now));
        assert_eq!(order.take_ready(now), None);
        assert!(order.accept_now(&packet(65535), now));
        assert_eq!(order.take_ready(now), Some(packet(0)));
        assert_eq!(order.take_ready(now), Some(packet(1)));
        assert!(order.accept_now(&packet(2), now));
        assert!(order.pending.is_empty());
    }

    #[test]
    fn later_packets_do_not_extend_a_gap() {
        let mut order = order();
        let now = Instant::now();
        let end = now + order.max_wait;
        assert!(order.accept_now(&packet(5), now));
        assert!(!order.accept_now(&packet(8), now));
        assert!(!order.accept_now(&packet(7), end - Duration::from_millis(1)));
        assert_eq!(order.deadline(), Some(end));
        assert_eq!(order.take_ready(end), Some(packet(7)));
        assert!(!order.accept_now(&packet(6), end));
        assert_eq!(order.take_ready(end), Some(packet(8)));
        assert_eq!(order.deadline(), None);
    }

    #[test]
    fn replay_window_bounds_wait_even_before_deadline() {
        let mut order = order();
        let now = Instant::now();
        assert!(order.accept_now(&packet(0), now));
        for seq in 2..=WINDOW {
            assert!(!order.accept_now(&packet(seq), now));
            assert!(order.take_ready(now).is_none());
        }
        assert!(!order.accept_now(&packet(WINDOW + 1), now));
        assert_eq!(order.take_ready(now), Some(packet(2)));
    }
}
