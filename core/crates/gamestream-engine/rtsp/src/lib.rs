//! Sunshine's encrypted RTSP handshake. The launch service supplies the authenticated
//! peer and a fresh key. Only ports may change during transport negotiation.

mod channel;
mod sdp;
mod wire;

use std::{fmt, io, net::SocketAddr, time::Duration};

use sdp::{Capabilities, PACKET_SIZE};
use wire::Client;

const CONTROL_STREAM: &str = "streamid=control/13/0";

/// Eight-bit, 4:2:0 SDR video.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
}

/// Parameters for one launch or resume. Do not reuse a key for another handshake.
pub struct Config<'a> {
    /// The authenticated host's address with the RTSP port returned at launch.
    pub peer: SocketAddr,
    /// The launch URL used the rtspenc scheme. Plain RTSP is rejected.
    pub encrypted: bool,
    pub key: &'a [u8; 16],
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub codec: Codec,
    /// Wall-clock budget shared by all seven requests.
    pub timeout: Duration,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Media {
    pub peer: SocketAddr,
    pub ping_payload: [u8; 16],
    pub encrypted: bool,
}

impl fmt::Debug for Media {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Media")
            .field("peer", &self.peer)
            .field("encrypted", &self.encrypted)
            .finish_non_exhaustive()
    }
}

impl Media {
    /// Send from the receiving socket, with a counter starting at one per stream.
    pub fn ping(&self, sequence: u32) -> [u8; 20] {
        let mut packet = [0; 20];
        packet[..16].copy_from_slice(&self.ping_payload);
        packet[16..].copy_from_slice(&sequence.to_be_bytes());
        packet
    }
}

pub struct Session {
    /// Stereo Opus, 48 kHz, 5 ms per packet.
    pub audio: Media,
    pub video: Media,
    /// Encrypted control v2 over ENet (protocol 13).
    pub control: SocketAddr,
    pub connect_data: u32,
    /// Video packet size in the ANNOUNCE, excluding the RTP and encryption headers.
    pub packet_size: usize,
    /// Sunshine feature flags returned by DESCRIBE.
    pub feature_flags: u32,
}

// Ping payloads and ENet connect data identify a live session. Keep them out
// of diagnostics even when the caller formats the entire negotiation result.
impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session")
            .field("audio", &self.audio)
            .field("video", &self.video)
            .field("control", &self.control)
            .field("packet_size", &self.packet_size)
            .field("feature_flags", &self.feature_flags)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid GameStream configuration: {0}")]
    InvalidConfig(&'static str),
    #[error("RTSP handshake timed out")]
    Timeout,
    #[error("RTSP {method}: {source}")]
    Io {
        method: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("RTSP {method} rejected with status {status}")]
    Rejected { method: &'static str, status: u16 },
    #[error("invalid Sunshine RTSP response: {0}")]
    Protocol(&'static str),
    #[error("Sunshine RTSP response missing header: {0}")]
    MissingHeader(&'static str),
    #[error("GameStream encryption error: {0}")]
    Encryption(&'static str),
    #[error("Sunshine did not advertise {0}")]
    Unsupported(&'static str),
}

/// Negotiate all three streams before opening the ENet and media sockets.
///
/// A fresh launch is needed to retry after any failure. Each RTSP exchange uses
/// its own TCP connection but shares the launch's encryption sequence.
pub fn negotiate(config: &Config<'_>) -> Result<Session, Error> {
    if !config.encrypted {
        return Err(Error::Encryption("rtspenc required"));
    }
    if config.peer.port() == 0
        || config.peer.ip().is_unspecified()
        || config.peer.ip().is_multicast()
    {
        return Err(Error::InvalidConfig("invalid RTSP peer"));
    }
    if ![config.width, config.height]
        .iter()
        .all(|v| (2..=16384).contains(v) && v.is_multiple_of(2))
        || !(1..=1000).contains(&config.fps)
        || !(1..=1_000_000).contains(&config.bitrate_kbps)
    {
        return Err(Error::InvalidConfig("invalid SDR video parameters"));
    }

    let mut client = Client::new(config)?;
    // The local IPv6 interface index is only meaningful to our socket.
    let authority = SocketAddr::new(config.peer.ip(), config.peer.port());
    let url = format!("rtspenc://{authority}");
    client.request("OPTIONS", &url, "")?;
    let description = client.request("DESCRIBE", &url, "")?;
    let caps = Capabilities::parse(&description.body, config.codec)?;

    let audio = client
        .setup("streamid=audio/0/0")?
        .media(config.peer, caps.audio_encrypted())?;
    let video = client
        .setup("streamid=video/0/0")?
        .media(config.peer, caps.video_encrypted())?;
    let control_setup = client.setup(CONTROL_STREAM)?;
    let control = control_setup.endpoint(config.peer)?;
    let connect_data = control_setup
        .header("x-ss-connect-data")?
        .parse()
        .map_err(|_| Error::Protocol("invalid X-SS-Connect-Data"))?;

    let offer = caps.announce(config, video.peer.port(), audio.peer.port());
    client.request("ANNOUNCE", CONTROL_STREAM, &offer)?;
    client.request("PLAY", "/", "")?;
    Ok(Session {
        audio,
        video,
        control,
        connect_data,
        packet_size: PACKET_SIZE,
        feature_flags: caps.features,
    })
}
