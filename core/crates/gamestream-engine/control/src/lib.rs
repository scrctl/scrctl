//! Direct, reliable GameStream control for Sunshine with SS_ENC_CONTROL_V2.
//!
//! After RTSP PLAY, connect control before sending the first A/V pings. The
//! session owner drives ENet with [`ControlChannel::poll`] throughout streaming.

mod gamepad;
mod input;
mod transport;
mod wire;

use std::io;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

pub use gamepad::GamepadState;
use rusty_enet::Event;
use thiserror::Error;
use transport::Transport;
use wire::ControlCipher;

const GENERAL: u8 = 0;
const URGENT: u8 = 1;
const IDR: u16 = 0x0302;
const START: u16 = 0x0307;
const PING: u16 = 0x0200;
const PING_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Error)]
pub enum ControlError {
    #[error("GameStream control socket failed: {0}")]
    Io(#[from] io::Error),
    #[error("ENet control handshake timed out")]
    Timeout,
    #[error("ENet control peer disconnected during handshake ({0:#010x})")]
    ConnectFailed(u32),
    #[error("GameStream control channel is closed")]
    Closed,
    #[error("could not queue an ENet control message: {0}")]
    Send(#[from] rusty_enet::error::PeerSendError),
    #[error("invalid encrypted GameStream control frame")]
    InvalidFrame,
    #[error("GameStream control authentication failed")]
    Authentication,
    #[error("GameStream control encryption failed")]
    Encryption,
    #[error("GameStream control sequence exhausted, a new session key is required")]
    SequenceExhausted,
    #[error("invalid GameStream input: {0}")]
    InvalidInput(&'static str),
}

/// Both events end the control session. A host reason is an authenticated
/// GameStream code, while disconnect data comes from the ENet transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlEvent {
    Terminated { reason: u32 },
    Disconnected { data: u32 },
}

/// A single direct connection. No worker threads or global ENet state.
pub struct ControlChannel {
    session: Option<Session>,
    last_ping: Instant,
}

struct Session {
    transport: Transport,
    cipher: ControlCipher,
    announced_gamepads: u16,
}

impl ControlChannel {
    /// Use the control SETUP address and X-SS-Connect-Data. Each launch/resume
    /// must supply a fresh RI key since its control sequence starts at zero.
    pub fn connect(
        remote: SocketAddr,
        connect_data: u32,
        session_key: &[u8; 16],
        timeout: Duration,
    ) -> Result<Self, ControlError> {
        let transport = Transport::connect(remote, connect_data, timeout)?;
        let session = Session {
            transport,
            cipher: ControlCipher::new(session_key),
            announced_gamepads: 0,
        };
        let mut channel = Self {
            session: Some(session),
            last_ping: Instant::now(),
        };
        // The startup IDR and Start B share the ordered general channel.
        channel.send(GENERAL, IDR, &[0, 0])?;
        channel.send(GENERAL, START, &[0])?;
        channel.ping()?;
        Ok(channel)
    }

    /// Call every few milliseconds to receive events, service retransmissions
    /// and send control keepalives. Bounded work keeps the media loop responsive.
    pub fn poll(&mut self) -> Result<Option<ControlEvent>, ControlError> {
        let session = self.session()?;
        for _ in 0..32 {
            let event = match session.transport.host.service()? {
                Some(Event::Disconnect { data, .. }) => Some(ControlEvent::Disconnected { data }),
                Some(Event::Receive { packet, .. }) => session.cipher.receive(packet.data())?,
                Some(Event::Connect { .. }) => continue,
                None => break,
            };
            if let Some(end) = event {
                self.session = None;
                return Ok(Some(end));
            }
        }
        if self.last_ping.elapsed() >= PING_INTERVAL {
            self.ping()?;
        }
        Ok(None)
    }

    /// Ask for an independent frame after unrecoverable video loss.
    pub fn request_idr(&mut self) -> Result<(), ControlError> {
        self.send(URGENT, IDR, &[0, 0])
    }

    /// Allow up to 200 ms for reliable delivery, then release the socket and
    /// key schedule. This does not cancel the host app.
    pub fn close(&mut self) {
        if let Some(mut session) = self.session.take() {
            session.transport.close();
        }
    }

    fn session(&mut self) -> Result<&mut Session, ControlError> {
        self.session.as_mut().ok_or(ControlError::Closed)
    }

    fn ping(&mut self) -> Result<(), ControlError> {
        self.send(GENERAL, PING, &[4, 0, 0, 0, 0, 0, 0, 0])?;
        self.last_ping = Instant::now();
        Ok(())
    }

    fn send(&mut self, channel: u8, kind: u16, payload: &[u8]) -> Result<(), ControlError> {
        let session = self.session()?;
        let packet = session.cipher.seal(kind, payload)?;
        session.transport.send(channel, packet)
    }
}
