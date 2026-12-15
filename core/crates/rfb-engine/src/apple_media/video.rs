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
    socket: UdpSocket,
    receiver: AppleVideoReceiver,
    order: Reorder,
    buffer: Vec<u8>,
}

impl AppleVideoStream {
    pub fn new(socket: UdpSocket, receiver: AppleVideoReceiver, max_wait: Duration) -> Self {
        Self {
            socket,
            receiver,
            order: Reorder {
                next: None,
                pending: Vec::new(),
                max_wait,
            },
            buffer: vec![0; 65_535],
        }
    }

    /// Invalid packets never enter the queue. The normal in-order path borrows
    /// the receive buffer, copying only when a packet has to wait for a gap.
    pub async fn recv(&mut self) -> io::Result<AuthenticatedVideoPacket<'_>> {
        loop {
            if let Some(packet) = self.order.take_ready(Instant::now()) {
                self.buffer[..packet.len()].copy_from_slice(&packet);
                return Ok(AuthenticatedVideoPacket::Rtp(&self.buffer[..packet.len()]));
            }
            let receive = self.socket.recv(&mut self.buffer);
            let size = match self.order.deadline() {
                Some(until) => match timeout_at(until, receive).await {
                    Ok(result) => result?,
                    Err(_) => continue,
                },
                None => receive.await?,
            };
            match self.receiver.open(&mut self.buffer[..size]) {
                None => continue,
                Some(AuthenticatedVideoPacket::Rtcp(packet)) => {
                    let len = packet.len();
                    return Ok(AuthenticatedVideoPacket::Rtcp(&self.buffer[..len]));
                }
                Some(AuthenticatedVideoPacket::Rtp(packet)) => {
                    if self.order.accept_now(packet, Instant::now()) {
                        let len = packet.len();
                        return Ok(AuthenticatedVideoPacket::Rtp(&self.buffer[..len]));
                    }
                }
            }
        }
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
