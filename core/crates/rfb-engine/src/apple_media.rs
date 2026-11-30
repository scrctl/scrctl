//! UDP transport for the media channels of a direct Apple RFB connection.

use std::io;
use std::net::SocketAddr;

use tokio::net::UdpSocket;

mod srtp;

pub use srtp::{AppleVideoReceiver, AuthenticatedVideoPacket};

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
