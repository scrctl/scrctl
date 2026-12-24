//! UDP transport for the media channels of a direct Apple RFB connection.

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use rfb_proto::apple_media::{MediaControl, SingleVideoConfiguration};
use tokio::net::UdpSocket;
use tokio::sync::broadcast;

use crate::session::{Event, Session, SessionConfig, SessionError};

#[cfg(feature = "portable-media")]
mod app_feedback;
#[cfg(feature = "portable-media")]
mod stall;
#[cfg(feature = "portable-media")]
pub mod negotiation;
pub(crate) mod record;
#[cfg(feature = "portable-media")]
mod reports;
pub mod sdr;
mod srtp;
mod video;
#[cfg(feature = "portable-media")]
pub mod viewer;
pub mod viewer_input;

pub use srtp::{AppleVideoReceiver, AuthenticatedVideoPacket, VideoFeedback};
pub use video::AppleVideoStream;

/// Connected datagram sockets for the two negotiated media ports. The caller
/// must authenticate and decrypt media before giving it to a decoder.
pub struct AppleMediaSockets {
    pub audio: UdpSocket,
    pub video: UdpSocket,
}

#[derive(Clone, Copy)]
pub(crate) struct DirectEndpoints {
    pub local: SocketAddr,
    pub peer: SocketAddr,
}

impl DirectEndpoints {
    pub async fn bind_media(
        self,
        audio_port: u16,
        video_port: u16,
    ) -> io::Result<AppleMediaSockets> {
        if audio_port == 0 || video_port == 0 || audio_port == video_port {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid Apple media ports",
            ));
        }
        let audio = self.bind_media_port(audio_port).await?;
        let video = self.bind_media_port(video_port).await?;
        // A scene change can burst several 4K strips while the decoder
        // is still consuming the previous picture. Reserve headroom before
        // negotiation, without adding a playback delay or changing audio.
        #[cfg(any(target_os = "macos", target_os = "android"))]
        reserve_video_burst(&video);
        Ok(AppleMediaSockets { audio, video })
    }

    async fn bind_media_port(self, port: u16) -> io::Result<UdpSocket> {
        // Preserve the address and IPv6 scope of the TCP connection. Apple
        // sends media to the fixed local port rather than echoing to an
        // ephemeral source port learned from an outgoing datagram.
        let mut local = self.local;
        let mut peer = self.peer;
        local.set_port(port);
        peer.set_port(port);
        let socket = UdpSocket::bind(local).await?;
        socket.connect(peer).await?;
        Ok(socket)
    }
}

#[cfg(any(target_os = "macos", target_os = "android"))]
fn reserve_video_burst(video: &UdpSocket) {
    let socket = socket2::SockRef::from(video);
    let Ok(previous) = socket.recv_buffer_size() else {
        return;
    };
    // Operating systems can impose different per-socket limits.
    // Retain the OS default if no larger request is accepted.
    for bytes in [4 << 20, 2 << 20, 1 << 20] {
        if previous >= bytes || socket.set_recv_buffer_size(bytes).is_ok() {
            break;
        }
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "android")))]
#[tokio::test]
async fn video_burst_reservation_keeps_existing_capacity() {
    let video = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let socket = socket2::SockRef::from(&video);
    let initial = socket.recv_buffer_size().unwrap();
    reserve_video_burst(&video);
    let reserved = socket.recv_buffer_size().unwrap();
    assert!(reserved >= initial);
    reserve_video_burst(&video);
    assert_eq!(socket.recv_buffer_size().unwrap(), reserved);
}

/// A direct Apple session with an inbox registered before the RFB reader starts.
/// The media backend must still arrange the virtual display and supply its offers.
pub struct AppleMediaStartup {
    pub session: std::sync::Arc<Session>,
    inbox: broadcast::Receiver<Vec<u8>>,
    on_event: Option<Box<dyn FnMut(Event) + Send>>,
}

/// Media was requested by the server. Both UDP ports are reserved.
pub struct AppleMediaReady<S = AppleMediaSockets> {
    startup: AppleMediaStartup,
    notification: Vec<u8>,
    sockets: S,
}

/// Answer parameters are opaque until the media backend validates them.
pub struct SingleVideoAnswer {
    pub flags: u32,
    pub audio: Vec<u8>,
    pub video: Vec<u8>,
}

pub struct AppleMediaConnection<S = AppleMediaSockets> {
    pub session: std::sync::Arc<Session>,
    pub sockets: S,
    pub answer: SingleVideoAnswer,
    pub control: broadcast::Receiver<Vec<u8>>,
}

#[derive(Debug)]
pub enum StartupError {
    Session(SessionError),
    Timeout,
    Lagged(u64),
    Rejected {
        flags: u32,
        error_type: u32,
        subcode: i32,
    },
    InvalidControl,
}

impl From<SessionError> for StartupError {
    fn from(error: SessionError) -> Self {
        Self::Session(error)
    }
}

impl AppleMediaStartup {
    /// Explicit type-30 media transport. Only for a trusted LAN: legacy
    /// Apple DH does not authenticate the server like a pinned SSH host.
    pub async fn connect_encrypted(config: SessionConfig) -> Result<Self, SessionError> {
        Self::connect_encrypted_via(config, &rfb_io::route::Route::Direct).await
    }

    pub(crate) async fn connect_encrypted_via(
        config: SessionConfig,
        route: &rfb_io::route::Route,
    ) -> Result<Self, SessionError> {
        use rfb_io::route::Capability;
        if ![Capability::TcpStream, Capability::UdpDatagrams]
            .iter()
            .all(|c| route.capabilities().contains(c))
        {
            return Err(SessionError::InvalidInput("media requires TCP and UDP"));
        }
        if !config.apple_session
            || !config
                .host
                .parse::<std::net::Ipv4Addr>()
                .is_ok_and(|addr| addr.is_private())
            || config.mac_session_choice != Some(crate::handshake::MacSessionChoice::Personal)
            || config.ssh.is_some()
            || config.wireguard.is_some()
            || config.openvpn.is_some()
        {
            return Err(SessionError::InvalidInput("expected Apple account session"));
        }
        let (sender, inbox) = broadcast::channel(8);
        let session = Session::connect_encrypted_media(config, sender, route).await?;
        Ok(Self {
            session: session.into(),
            inbox,
            on_event: None,
        })
    }

    pub async fn connect(config: SessionConfig) -> Result<Self, SessionError> {
        if !config.apple_session
            || config.ssh.is_some()
            || config.wireguard.is_some()
            || config.openvpn.is_some()
        {
            return Err(SessionError::InvalidInput(
                "media requires a direct Apple connection",
            ));
        }
        let (sender, inbox) = broadcast::channel(8);
        let session = Session::connect_inner(config, Some(sender)).await?;
        Ok(Self {
            session: session.into(),
            inbox,
            on_event: None,
        })
    }

    /// Caller owns the protected transport (e.g. a host-verified SSH channel).
    /// Use prepare_with for its distinct media path. Never fall back to direct TCP.
    pub async fn over_stream<T>(stream: T, config: SessionConfig) -> Result<Self, SessionError>
    where
        T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
    {
        if !config.apple_session
            || config.ssh.is_some()
            || config.wireguard.is_some()
            || config.openvpn.is_some()
        {
            return Err(SessionError::InvalidInput(
                "expected standalone Apple stream",
            ));
        }
        let (sender, inbox) = broadcast::channel(8);
        let session = Session::connect_media_stream(stream, config, sender).await?;
        Ok(Self {
            session: session.into(),
            inbox,
            on_event: None,
        })
    }

    /// Drain ordinary events during both notification and answer waits. Keep
    /// the handler nonblocking. Without it, events remain queued for the GUI.
    pub fn with_event_handler(mut self, handler: impl FnMut(Event) + Send + 'static) -> Self {
        self.on_event = Some(Box::new(handler));
        self
    }

    /// Reserve both ports before sending an offer. One budget covers the
    /// notification, configuration write and answer. Cancellation drops the session and sockets.
    pub async fn start(
        self,
        offer: &SingleVideoConfiguration<'_>,
        budget: Duration,
    ) -> Result<AppleMediaConnection, StartupError> {
        tokio::time::timeout(budget, async move {
            self.prepare().await?.configure(offer).await
        })
        .await
        .map_err(|_| StartupError::Timeout)?
    }

    /// Wait for the server notice and reserve ports without sending any offer.
    /// Callers using this separately from start() must apply their own deadline.
    pub async fn prepare(self) -> Result<AppleMediaReady, StartupError> {
        self.prepare_with(async |session, audio_port, video_port| {
            session
                .bind_apple_media_sockets(MediaControl::Notification {
                    audio_port,
                    video_port,
                })
                .await
        })
        .await
    }

    /// Bind the two channels under the caller's startup deadline, before sending
    /// any offer. Relays must not inspect or change the encrypted payload.
    pub async fn prepare_with<S>(
        mut self,
        bind: impl AsyncFnOnce(&Session, u16, u16) -> Result<S, SessionError>,
    ) -> Result<AppleMediaReady<S>, StartupError> {
        let body = self.receive().await?;
        let MediaControl::Notification {
            audio_port,
            video_port,
        } = control(&body)?
        else {
            return Err(StartupError::InvalidControl);
        };
        if audio_port == 0 || video_port == 0 || audio_port == video_port {
            return Err(StartupError::InvalidControl);
        }
        let sockets = bind(&self.session, audio_port, video_port).await?;
        Ok(AppleMediaReady {
            startup: self,
            notification: body,
            sockets,
        })
    }

    async fn receive(&mut self) -> Result<Vec<u8>, StartupError> {
        let Some(handler) = &mut self.on_event else {
            return self.inbox.recv().await.map_err(control_error);
        };
        loop {
            tokio::select! {
                biased;
                result = self.inbox.recv() => return result.map_err(control_error),
                event = self.session.next_event() => handler(event.ok_or(SessionError::Closed)?),
            }
        }
    }
}

fn control_error(error: broadcast::error::RecvError) -> StartupError {
    match error {
        broadcast::error::RecvError::Closed => StartupError::Session(SessionError::Closed),
        broadcast::error::RecvError::Lagged(n) => StartupError::Lagged(n),
    }
}

impl<S> AppleMediaReady<S> {
    /// Send the offer and wait for the answer under the caller's deadline.
    pub async fn configure(
        self,
        offer: &SingleVideoConfiguration<'_>,
    ) -> Result<AppleMediaConnection<S>, StartupError> {
        let Self {
            mut startup,
            notification,
            sockets,
        } = self;
        startup.session.configure_apple_media(offer).await?;
        // During a virtual display transition macOS can reinitialize media
        // before the answer. Ignore only the identical, already validated
        // notice. Keep the bound sockets, original offer and caller deadline.
        let body = loop {
            let body = startup.receive().await?;
            if body != notification {
                break body;
            }
        };
        let MediaControl::Answer {
            flags,
            audio,
            video,
            second_video: [],
        } = control(&body)?
        else {
            return Err(StartupError::InvalidControl);
        };
        if video.is_empty() {
            return Err(StartupError::InvalidControl);
        }
        Ok(AppleMediaConnection {
            session: startup.session,
            sockets,
            answer: SingleVideoAnswer {
                flags,
                audio: audio.to_vec(),
                video: video.to_vec(),
            },
            control: startup.inbox,
        })
    }
}

fn control(body: &[u8]) -> Result<MediaControl<'_>, StartupError> {
    match MediaControl::parse(body) {
        Some(MediaControl::Error {
            flags,
            error_type,
            subcode,
        }) => Err(StartupError::Rejected {
            flags,
            error_type,
            subcode,
        }),
        Some(msg) => Ok(msg),
        None => Err(StartupError::InvalidControl),
    }
}
