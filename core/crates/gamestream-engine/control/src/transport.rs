use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use rusty_enet::{Event, Host, HostSettings, MTU_MAX, Packet, PacketReceived, PeerID, Socket};

use crate::ControlError;

const CHANNELS: usize = 48;
const SERVICE_INTERVAL: Duration = Duration::from_millis(1);
const CLOSE_TIMEOUT: Duration = Duration::from_millis(200);

// Connect the UDP socket to the single negotiated peer. This lets the OS
// filter source addresses and avoids enabling broadcast on a direct link.
pub(super) struct DirectSocket(UdpSocket);

impl Socket for DirectSocket {
    type Address = ();
    type Error = io::Error;

    fn send(&mut self, (): (), bytes: &[u8]) -> io::Result<usize> {
        match self.0.send(bytes) {
            Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(0),
            result => result,
        }
    }

    fn receive(&mut self, buf: &mut [u8; MTU_MAX]) -> io::Result<Option<((), PacketReceived)>> {
        match self.0.recv(buf) {
            Ok(size) => Ok(Some(((), PacketReceived::Complete(size)))),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
}

pub(super) struct Transport {
    pub(super) host: Host<DirectSocket>,
    peer: PeerID,
}

impl Transport {
    pub(super) fn connect(
        remote: SocketAddr,
        connect_data: u32,
        timeout: Duration,
    ) -> Result<Self, ControlError> {
        let start = Instant::now();
        let socket = match remote {
            SocketAddr::V4(_) => UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?,
            SocketAddr::V6(_) => UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0))?,
        };
        socket.connect(remote)?;
        socket.set_nonblocking(true)?;
        // Preserve ENet's time-based connect ID seeding across rapid reconnects,
        // while using a monotonic timer throughout the session.
        let epoch = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        let settings = HostSettings {
            peer_limit: 1,
            channel_limit: CHANNELS,
            time: Box::new(move || epoch + start.elapsed()),
            ..HostSettings::default()
        };
        let mut host = Host::new(DirectSocket(socket), settings).map_err(io::Error::other)?;
        // Limit inbound reassembly to the largest representable control frame.
        host.set_maximum_packet_size(4 + usize::from(u16::MAX))
            .map_err(io::Error::other)?;
        host.set_maximum_waiting_data(256 * 1024)
            .map_err(io::Error::other)?;
        let peer = host
            .connect((), CHANNELS, connect_data)
            .map_err(io::Error::other)?
            .id();
        while start.elapsed() < timeout {
            match host.service()? {
                Some(Event::Connect {
                    peer: connected, ..
                }) => {
                    connected.set_timeout(2, 10_000, 10_000);
                    host.flush();
                    return Ok(Self { host, peer });
                }
                Some(Event::Disconnect { data, .. }) => {
                    return Err(ControlError::ConnectFailed(data));
                }
                _ => thread::sleep(SERVICE_INTERVAL.min(timeout.saturating_sub(start.elapsed()))),
            }
        }
        Err(ControlError::Timeout)
    }

    pub(super) fn send(&mut self, channel: u8, bytes: Vec<u8>) -> Result<(), ControlError> {
        let peer = self.host.peer_mut(self.peer);
        // Some servers negotiate only the general channel.
        let channel = if usize::from(channel) < peer.channel_count() {
            channel
        } else {
            0
        };
        peer.send(channel, &Packet::reliable(bytes))?;
        self.host.flush();
        Ok(())
    }

    pub(super) fn close(&mut self) {
        self.host.peer_mut(self.peer).disconnect_later(0);
        let start = Instant::now();
        while start.elapsed() < CLOSE_TIMEOUT {
            match self.host.service() {
                Err(_) | Ok(Some(Event::Disconnect { .. })) => break,
                Ok(_) => thread::sleep(SERVICE_INTERVAL),
            }
        }
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        // Flush pending ACKs before resetting the peer, including the ACK
        // for a host-initiated termination message.
        self.host.flush();
        self.host.peer_mut(self.peer).disconnect_now(0);
    }
}
