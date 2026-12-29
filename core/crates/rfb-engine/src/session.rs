//! RFB client session: handshake, framebuffer updates, input and events.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use bytes::{Buf, BytesMut};
pub use rfb_codec::{CursorShape, Rect};
use rfb_codec::{DecodeError, Decoder, Framebuffer};
use rfb_io::route::open_tunnel;
pub use rfb_io::route::{OpenVpnSettings, SshAuthSettings, SshSettings, WireGuardSettings};
use rfb_proto::apple_media::{MediaControl, SingleVideoConfiguration};
use rfb_proto::encoding::Encoding;
use rfb_proto::messages::{
    client_cut_text, framebuffer_update_request, key_event, pointer_event, set_encodings,
    set_pixel_format,
};
use rfb_proto::pixel_format::PixelFormat;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::apple_cursor::AppleCursorCache;
use crate::apple_displays;
use crate::apple_download::{DownloadEvent as AppleDownloadEvent, DownloadTransfer};
use crate::apple_file_transfer::{self, MAX_TRANSFER_PAYLOAD, RemoteFile};
use crate::apple_input;
use crate::apple_media::{AppleMediaSockets, DirectEndpoints};
use crate::extended_clipboard as ext;
use crate::frame_policy::{AppleBacklog, AutomaticFrames, BACKLOG_INTERVAL, LivePacing};
use crate::handshake::{self, ClientConfig, HandshakeError};
use crate::quality::AdaptiveQuality;

const EVENT_CHANNEL_CAPACITY: usize = 32;
const COMMAND_CHANNEL_CAPACITY: usize = 64;
const APPLE_DCT_STARTUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
const APPLE_UPDATE_REARM_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);
// Apple may consume an incremental request without returning a frame when
// the only dirty area lies outside the viewport.
const APPLE_PULL_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);
const APPLE_PULL_REFRESH_AFTER: std::time::Duration = std::time::Duration::from_secs(2);
const APPLE_AUTO_TRANSFER_CHECK: std::time::Duration = std::time::Duration::from_millis(250);
const APPLE_AUTO_TRANSFER_MIN_BYTES: u64 = 64 * 1024;
const CONTINUOUS_PRESSURE_WINDOW: std::time::Duration = std::time::Duration::from_millis(180);
const CONTINUOUS_MAX_SAMPLE_GAP: std::time::Duration = std::time::Duration::from_millis(300);
const CONTINUOUS_STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const READ_CHUNK: usize = 64 * 1024;
const MAX_CUT_TEXT_LEN: usize = 16 * 1024 * 1024;

/// Apple client version/capability message captured from Screens 5. The
/// trailing part is a capability bitmask; the server only reads the leading
/// constants and feature fields in practice.
const APPLE_CLIENT_VERSION: [u8; 66] = [
    0x21, 0x00, 0x00, 0x3e, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0a, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00,
    0x00, 0x00, 0xb0, 0x00, 0x08, 0x03, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00,
];

/// Encodings advertised to the server, most preferred first. The TightVNC
/// JPEG quality pseudo-encoding is inserted per session, before these move
/// on to pseudo-encodings.
const BASE_ENCODINGS: [i32; 9] = [
    Encoding::Tight.to_id(),
    Encoding::Zrle.to_id(),
    Encoding::Hextile.to_id(),
    Encoding::CopyRect.to_id(),
    Encoding::Raw.to_id(),
    Encoding::Zlib.to_id(),
    Encoding::DesktopSize.to_id(),
    Encoding::ExtendedDesktopSize.to_id(),
    Encoding::LastRect.to_id(),
];

/// Wire size of one screen entry in an ExtendedDesktopSize payload.
const DESKTOP_SCREEN_LEN: usize = 16;

/// TightVNC quality levels are advertised as -23 (best) through -32 (worst).
fn tight_quality_id(quality: u8) -> i32 {
    -23 - i32::from(9u8.saturating_sub(quality.min(9)))
}

fn encodings(local_cursor: bool, quality: u8, apple: bool, adaptive_dct: bool) -> Vec<i32> {
    let mut ids = BASE_ENCODINGS.to_vec();
    ids.push(tight_quality_id(quality));
    if local_cursor {
        ids.push(Encoding::Cursor.to_id());
        ids.push(Encoding::PointerPos.to_id());
        if apple {
            ids.push(Encoding::AppleCursor.to_id());
        }
    }
    if apple {
        // Apple's display-list pseudo-encodings. The macOS server sends the
        // display records only when they are advertised.
        ids.push(Encoding::AppleDesktopInfo.to_id());
        ids.push(Encoding::AppleDesktopInfo2.to_id());
    } else {
        ids.push(Encoding::ExtendedClipboard.to_id());
    }
    if adaptive_dct {
        // Put DCT first so the server actually selects it; otherwise Tight is
        // preferred and the decoder above is never exercised.
        ids.insert(0, Encoding::AppleAdaptiveDct.to_id());
    }
    ids
}

/// Controls the update stream when an Apple RFB session is negotiated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AppleFrameUpdateMode {
    /// Enable Apple's continuous updates when local cursor support is active.
    #[default]
    ServerDriven,
    /// Pull pixels after decoding each update and subscribe separately to cursor shapes.
    OnDemand,
}

#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
    pub shared: bool,
    /// Advertise the Cursor pseudo-encoding and draw the pointer client-side.
    pub local_cursor: bool,
    /// Tight JPEG quality, 0 (smallest) to 9 (best).
    pub quality: u8,
    /// Minimum delay between incremental update requests, in milliseconds.
    /// Zero requests the next update as soon as the previous one arrived.
    pub frame_interval_ms: u16,
    /// Negotiate Apple's RFB 3.889 extension handshake when available.
    pub apple_session: bool,
    /// Delivery policy for Apple framebuffer updates. Cursor encodings are independent.
    pub apple_frame_updates: AppleFrameUpdateMode,
    /// Offer standard RFB ContinuousUpdates and Fence to non-Apple servers.
    pub continuous_updates: bool,
    /// Start with incremental requests and adapt the negotiated delivery mode.
    pub automatic_frame_updates: bool,
    /// User selection when a Mac offers another logged-in session.
    pub mac_session_choice: Option<handshake::MacSessionChoice>,
    /// Advertise and decode Apple Adaptive DCT (encoding 1011).
    pub adaptive_dct: bool,
    /// Route the target connection through a userspace WireGuard tunnel.
    /// Mutually exclusive with `openvpn` and `ssh`.
    pub wireguard: Option<WireGuardSettings>,
    /// Route the target connection through a userspace OpenVPN tunnel.
    /// Mutually exclusive with `wireguard` and `ssh`.
    pub openvpn: Option<OpenVpnSettings>,
    pub ssh: Option<SshSettings>,
}

impl SessionConfig {
    pub fn new(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
            username: None,
            password: None,
            shared: true,
            local_cursor: false,
            quality: 9,
            frame_interval_ms: 16,
            apple_session: false,
            apple_frame_updates: AppleFrameUpdateMode::default(),
            continuous_updates: false,
            automatic_frame_updates: false,
            mac_session_choice: None,
            adaptive_dct: false,
            wireguard: None,
            openvpn: None,
            ssh: None,
        }
    }
}

/// One screen of a server desktop layout, as reported by the
/// ExtendedDesktopSize pseudo-encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayScreen {
    pub id: u32,
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub flags: u32,
}

/// Pixel origin from Apple's `0x451` display layout. For a selected
/// display with scaled backing pixels, the server applies its own transform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DisplayOrigin {
    id: u32,
    x: i32,
    y: i32,
    scaled: bool,
}

#[derive(Debug, Default)]
struct DisplayState {
    // Only populated by a standard ExtendedDesktopSize, never Apple DisplayInfo.
    single: Option<DisplayScreen>,
    pending: Option<PendingResize>,
    origins: Vec<DisplayOrigin>,
    selected: Option<u32>,
}

#[derive(Debug)]
struct PendingResize {
    size: (u16, u16),
    result: oneshot::Sender<bool>,
    forwarded: bool,
}

/// Machine-readable classification of a session failure. Frontends localize on
/// this value; the human-readable reason stays available for logs and for
/// failures the enum cannot classify.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FailureKind {
    #[default]
    Unknown,
    Network,
    ConnectionRefused,
    MissingUsername,
    MissingPassword,
    AuthenticationFailed,
    UnsupportedVersion,
    UnsupportedSecurityType,
    Protocol,
    Decode,
    Tunnel,
    SshTunnel,
    Closed,
    MacSessionChoiceRequired,
    MacCredentialsRequired,
    MacGuestRequestFailed,
    InvalidInput,
}

impl FailureKind {
    pub fn classify(error: &SessionError) -> Self {
        match error {
            SessionError::Io(_) => Self::Network,
            SessionError::InvalidInput(_) => Self::InvalidInput,
            SessionError::Handshake(error) => match error {
                HandshakeError::MacSessionChoiceRequired => Self::MacSessionChoiceRequired,
                HandshakeError::MacCredentialsRequired => Self::MacCredentialsRequired,
                HandshakeError::MacGuestRequestFailed => Self::MacGuestRequestFailed,
                HandshakeError::Io(_) => Self::Network,
                HandshakeError::Protocol(_) | HandshakeError::ServerNameTooLong(_) => {
                    Self::Protocol
                }
                HandshakeError::ConnectionRefused(_) => Self::ConnectionRefused,
                HandshakeError::UnsupportedVersion(_) => Self::UnsupportedVersion,
                HandshakeError::UnsupportedSecurityType(_) => Self::UnsupportedSecurityType,
                HandshakeError::MissingUsername => Self::MissingUsername,
                HandshakeError::MissingPassword => Self::MissingPassword,
                HandshakeError::AuthenticationFailed(_) => Self::AuthenticationFailed,
            },
            SessionError::Decode(_) => Self::Decode,
            SessionError::Protocol(_) => Self::Protocol,
            SessionError::Tunnel(_) => Self::Tunnel,
            SessionError::Ssh(_) => Self::SshTunnel,
            SessionError::Closed => Self::Closed,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Connected {
        width: u16,
        height: u16,
        name: String,
    },
    Frame {
        sequence: u64,
        rects: Vec<Rect>,
    },
    Resized {
        width: u16,
        height: u16,
    },
    /// The server described a new desktop layout (ExtendedDesktopSize
    /// pseudo-encoding). The framebuffer has already been resized.
    DesktopLayout {
        width: u16,
        height: u16,
        screens: Vec<DisplayScreen>,
    },
    Clipboard {
        text: String,
    },
    /// The server asked the client for its local clipboard (Apple message
    /// `0x14` subtype 2). Frontends should read the platform pasteboard and
    /// call [`Session::send_clipboard`] when shared clipboard is enabled.
    ClipboardRequest,
    Bell,
    /// The connection supports live delivery and reports the current delivery mode.
    ContinuousUpdates {
        live: bool,
    },
    /// A client-side cursor bitmap (Cursor pseudo-encoding).
    Cursor(CursorShape),
    /// The server moved the pointer (PointerPos pseudo-encoding), in
    /// framebuffer pixels.
    PointerPosition {
        x: u16,
        y: u16,
    },
    /// The server asks the client to upload files into `path` (Apple drag-in).
    UploadRequest {
        handle: u32,
        path: String,
    },
    /// The server answered a drag-out sequence (message `0x20`) with the
    /// remote file URLs currently on its drag pasteboard.
    DragOutInfo {
        handle: u32,
        files: Vec<RemoteFile>,
    },
    /// A message 34 container from the server (download flow, progress, ack).
    FileTransfer {
        subtype: u16,
        handle: u32,
        payload: Vec<u8>,
    },
    /// Progress of an engine-managed download.
    DownloadProgress {
        handle: u32,
        name: Option<String>,
        bytes: u64,
        total: u64,
    },
    /// A download reached a terminal state; `error` is set on failure.
    DownloadComplete {
        handle: u32,
        files: u32,
        directories: u32,
        bytes: u64,
        error: Option<String>,
    },
    Disconnected {
        kind: FailureKind,
        reason: String,
    },
}

#[derive(Debug)]
pub enum SessionError {
    InvalidInput(&'static str),
    Io(io::Error),
    Handshake(HandshakeError),
    Decode(DecodeError),
    Protocol(&'static str),
    Tunnel(String),
    Ssh(rfb_io::SshError),
    Closed,
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(message) => f.write_str(message),
            Self::Io(error) => write!(f, "I/O error: {error}"),
            Self::Handshake(error) => write!(f, "handshake failed: {error}"),
            Self::Decode(error) => write!(f, "decode failed: {error:?}"),
            Self::Protocol(message) => write!(f, "protocol error: {message}"),
            Self::Tunnel(message) => write!(f, "tunnel failed: {message}"),
            Self::Ssh(error) => write!(f, "SSH tunnel failed: {error}"),
            Self::Closed => f.write_str("connection closed"),
        }
    }
}

impl std::error::Error for SessionError {}

impl From<io::Error> for SessionError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<HandshakeError> for SessionError {
    fn from(error: HandshakeError) -> Self {
        Self::Handshake(error)
    }
}

impl From<DecodeError> for SessionError {
    fn from(error: DecodeError) -> Self {
        Self::Decode(error)
    }
}

impl From<rfb_io::SshError> for SessionError {
    fn from(error: rfb_io::SshError) -> Self {
        Self::Ssh(error)
    }
}

// Apple message 11 is shared by the explicit action and remote change notices.
fn apple_clipboard_request() -> Vec<u8> {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .saturating_sub(978_307_200) as u32;
    let mut message = vec![0x0b, 0, 0, 0];
    message.extend_from_slice(&seconds.to_le_bytes());
    message
}

#[derive(Default)]
struct ClipboardState {
    sharing: bool,
    last_received: Option<String>,
    last_sent: Option<Vec<u8>>,
    extended: ExtendedPeer,
}

// A server REQUEST can only obtain the exact text explicitly offered by the
// client. It must never trigger a fresh read of the OS pasteboard.
#[derive(Default)]
struct ExtendedPeer {
    flags: u32,
    max_text: u32,
    offer: Option<Vec<u8>>,
    remote_text: bool,
    waiting_for_notify: bool,
}

impl ExtendedPeer {
    fn supports(&self, bits: u32) -> bool {
        self.flags & bits == bits
    }

    fn request(&mut self) -> Option<Vec<u8>> {
        if !self.supports(ext::TEXT | ext::PROVIDE) {
            return None;
        }
        if self.remote_text {
            return Some(ext::request());
        }
        if self.supports(ext::PEEK | ext::NOTIFY) {
            self.waiting_for_notify = true;
            return Some(ext::peek());
        }
        None
    }
}

impl ClipboardState {
    fn remote_changed(&mut self, text: bool) {
        self.extended.offer = None;
        self.extended.remote_text = text;
        self.last_sent = None;
    }

    fn handle_extended(&mut self, msg: ext::Message) -> Option<Vec<u8>> {
        use ext::Message;
        match msg {
            Message::Caps { flags, max_text } => {
                // The server repeats CAPS after SetEncodings (e.g. quality
                // changes). Preserve any pending transfer on renegotiation.
                if self.extended.flags != flags {
                    self.extended = ExtendedPeer {
                        flags,
                        ..Default::default()
                    };
                    self.last_sent = None;
                }
                self.extended.max_text = max_text;
                Some(ext::caps())
            }
            _ if !self.extended.supports(ext::TEXT) => None,
            Message::Notify { text } => {
                self.remote_changed(text);
                let manual = std::mem::take(&mut self.extended.waiting_for_notify);
                (text && (self.sharing || manual) && self.extended.supports(ext::PROVIDE))
                    .then(ext::request)
            }
            Message::Request { text: true } => self.extended.offer.clone(),
            Message::Peek if self.extended.supports(ext::NOTIFY) => {
                Some(ext::notify(self.extended.offer.is_some()))
            }
            _ => None,
        }
    }
}

enum WriteCommand {
    Bytes(Vec<u8>),
    Close,
}

/// Serializes display requests from the UI and the reader. Encoding changes
/// and their refresh share a single writer command.
struct FrameRequests {
    paused: bool,
    viewport: Option<Rect>,
    adaptive: Option<AdaptiveQuality>,
    level: u8,
    local_cursor: bool,
    apple_session: bool,
    apple_frame_updates: AppleFrameUpdateMode,
    adaptive_dct_available: bool,
    offer_dct: bool,
    offer_media: bool,
    apple_auto_update: bool,
    apple_draining: bool,
    live_pacing: LivePacing,
    offer_continuous: bool,
    continuous: ContinuousState,
}

impl FrameRequests {
    fn wants_dct(level: u8, available: bool) -> bool {
        available && level == 9
    }

    fn advertised_encodings(&self, level: u8, offer_dct: bool) -> Vec<i32> {
        let mut encodings = encodings(self.local_cursor, level, self.apple_session, offer_dct);
        if self.offer_media {
            encodings.insert(0, Encoding::AppleMediaControl.to_id());
        }
        if self.offer_continuous {
            encodings.extend([Encoding::Fence.to_id(), Encoding::ContinuousUpdates.to_id()]);
        }
        encodings
    }

    fn area(&self, (width, height): (u16, u16)) -> Rect {
        self.viewport
            .and_then(|rect| clamp_rect(rect, width, height))
            .unwrap_or(Rect {
                x: 0,
                y: 0,
                width,
                height,
            })
    }

    fn request(&self, incremental: bool, size: (u16, u16)) -> [u8; 10] {
        let rect = self.area(size);
        framebuffer_update_request(incremental, rect.x, rect.y, rect.width, rect.height)
    }

    fn resume_standard_updates(&mut self, live: bool, size: (u16, u16)) -> [u8; 10] {
        if live {
            self.continuous = ContinuousState::Live;
            continuous_update_request(true, self.area(size))
        } else {
            self.continuous = ContinuousState::Pull;
            self.request(true, size)
        }
    }

    // The reader owns policy transitions. Keep consuming replies already on
    // the wire, but withdraw any subscription and never reissue pending pulls.
    fn pause_packet(&mut self, paused: bool, size: (u16, u16), has_frame: bool) -> Vec<u8> {
        self.paused = paused;
        self.apple_draining = false;
        let mut packet = Vec::new();
        if paused {
            if self.continuous == ContinuousState::Live {
                packet.extend_from_slice(&continuous_update_request(false, self.area(size)));
            }
            if self.continuous != ContinuousState::Unconfirmed {
                // A late EndOfContinuousUpdates is now just an acknowledgement.
                self.continuous = ContinuousState::Pull;
            }
        } else {
            packet.extend_from_slice(&self.request(false, size));
            if has_frame
                && self.continuous == ContinuousState::Pull
                && self.apple_frame_updates == AppleFrameUpdateMode::ServerDriven
            {
                packet.extend_from_slice(&self.resume_standard_updates(true, size));
            }
            self.apple_auto_update = self.local_cursor && has_frame;
        }
        if self.apple_auto_update
            && (!paused || self.apple_frame_updates == AppleFrameUpdateMode::ServerDriven)
        {
            packet.extend_from_slice(&self.apple_auto_request(self.area(size)));
        }
        packet
    }

    fn apple_auto_request(&self, area: Rect) -> [u8; 16] {
        match self.apple_frame_updates {
            AppleFrameUpdateMode::ServerDriven if !self.paused && !self.apple_draining => {
                apple_auto_update_request(area, self.live_pacing.interval_us())
            }
            _ => {
                // An empty area keeps cursor messages enabled without subscribing
                // to the viewport. Some Macs pad it to a small pixel tile, so
                // put a lower bound on the interval between unsolicited tiles.
                apple_auto_update_request(
                    Rect {
                        x: 0,
                        y: 0,
                        width: 0,
                        height: 0,
                    },
                    10_000_000,
                )
            }
        }
    }
}

struct ApplePullRecovery {
    area: Rect,
    phase: ApplePullRecoveryPhase,
}

enum ApplePullRecoveryPhase {
    Armed(tokio::time::Instant),
    WaitingForChange(Vec<[u8; 3]>),
}

impl ApplePullRecovery {
    fn track(pull: &mut Option<Self>, area: Rect, now: tokio::time::Instant) -> &mut Self {
        if pull.as_ref().is_some_and(|state| state.area != area) {
            *pull = None;
        }
        pull.get_or_insert_with(|| Self {
            area,
            phase: ApplePullRecoveryPhase::Armed(now + APPLE_PULL_REFRESH_AFTER),
        })
    }

    fn observe_pixels(&mut self, now: tokio::time::Instant, framebuffer: &Mutex<Framebuffer>) {
        if let ApplePullRecoveryPhase::WaitingForChange(before) = &self.phase {
            // Re-encoding a static picture can vary slightly and can span
            // multiple messages. Sample only while waiting for recovery.
            let after = self.sample(framebuffer);
            let changed = before
                .iter()
                .zip(&after)
                .filter(|(old, new)| {
                    old.iter()
                        .zip(new.iter())
                        .any(|(a, b)| a.abs_diff(*b) >= 24)
                })
                .take(2)
                .count();
            if changed < before.len().min(2) || before.is_empty() {
                return;
            }
        }
        self.phase = ApplePullRecoveryPhase::Armed(now + APPLE_PULL_REFRESH_AFTER);
    }

    fn incremental_retry(
        &mut self,
        now: tokio::time::Instant,
        framebuffer: &Mutex<Framebuffer>,
    ) -> bool {
        if matches!(self.phase, ApplePullRecoveryPhase::Armed(deadline) if now >= deadline) {
            self.phase = ApplePullRecoveryPhase::WaitingForChange(self.sample(framebuffer));
            return false;
        }
        true
    }

    fn sample(&self, framebuffer: &Mutex<Framebuffer>) -> Vec<[u8; 3]> {
        let framebuffer = framebuffer.lock().expect("framebuffer lock");
        let Some(area) = clamp_rect(self.area, framebuffer.width(), framebuffer.height()) else {
            return Vec::new();
        };
        let step = usize::from(area.width.max(area.height).div_ceil(128).max(1));
        let stride = usize::from(framebuffer.width()) * 4;
        let x = usize::from(area.x);
        let y = usize::from(area.y);
        let width = usize::from(area.width);
        let height = usize::from(area.height);
        let mut sample = Vec::with_capacity(width.div_ceil(step) * height.div_ceil(step));
        for row in (y..y + height).step_by(step) {
            for column in (x..x + width).step_by(step) {
                let i = row * stride + column * 4;
                let pixels = framebuffer.pixels();
                sample.push([pixels[i], pixels[i + 1], pixels[i + 2]]);
            }
        }
        sample
    }
}

fn apple_auto_update_request(rect: Rect, interval_us: u32) -> [u8; 16] {
    // Apple AutoFrameBufferUpdate, version 1.
    let mut packet = [9, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    packet[4..8].copy_from_slice(&interval_us.to_be_bytes());
    packet[8..10].copy_from_slice(&rect.x.to_be_bytes());
    packet[10..12].copy_from_slice(&rect.y.to_be_bytes());
    packet[12..14].copy_from_slice(&rect.width.to_be_bytes());
    packet[14..16].copy_from_slice(&rect.height.to_be_bytes());
    packet
}

#[derive(Default, PartialEq, Eq)]
enum ContinuousState {
    #[default]
    Unconfirmed,
    Pull,
    Live,
    Draining,
    Stopping,
}

fn continuous_update_request(enable: bool, rect: Rect) -> [u8; 10] {
    let mut packet = framebuffer_update_request(enable, rect.x, rect.y, rect.width, rect.height);
    packet[0] = 150;
    packet
}

const PIXEL_ENCODING_WINDOW: std::time::Duration = std::time::Duration::from_secs(1);
const PIXEL_ENCODINGS: [(Encoding, &str); 8] = [
    (Encoding::AppleAdaptiveDct, "Adaptive DCT"),
    (Encoding::Zrle, "ZRLE"),
    (Encoding::Tight, "Tight"),
    (Encoding::Hextile, "Hextile"),
    (Encoding::Zlib, "Zlib"),
    (Encoding::Rre, "RRE"),
    (Encoding::Raw, "Raw"),
    (Encoding::CopyRect, "CopyRect"),
];

fn pixel_encoding_bit(encoding: Encoding) -> u8 {
    PIXEL_ENCODINGS
        .iter()
        .position(|&(candidate, _)| candidate == encoding)
        .map_or(0, |index| 1 << index)
}

/// Session measurements. Rates are derived from two snapshots.
pub struct FrameDiagnostics {
    pub received_updates: u64,
    pub published_updates: u64,
    pub pending_tcp_bytes: Option<u64>,
    /// Bytes read from the RFB stream after the handshake.
    pub received_bytes: u64,
    pub coalesced_updates: u64,
    /// Pause transitions since connection, including time with diagnostics off.
    pub live_pause_count: u64,
    /// Current pause state for an active live subscription.
    pub live_paused: Option<bool>,
    /// Encodings that wrote pixels in the most recent second.
    pub recent_pixel_encodings: Vec<String>,
}

#[derive(Default)]
struct DiagnosticCounters {
    // Shared by the reader and display consumer even when metrics are off.
    // Zero means the current pixel stream is not Adaptive DCT.
    latest_dct_base: AtomicU64,
    enabled: AtomicBool,
    received: AtomicU64,
    published: AtomicU64,
    traffic: rfb_io::traffic::Traffic,
    coalesced_updates: AtomicU64,
    live_pause_count: AtomicU64,
    pixel_encoding_times: Mutex<[Option<std::time::Instant>; PIXEL_ENCODINGS.len()]>,
    #[cfg(any(
        target_os = "android",
        target_os = "ios",
        target_os = "macos",
        target_os = "linux",
        windows
    ))]
    socket: Mutex<Option<rustix::fd::OwnedFd>>,
}

impl DiagnosticCounters {
    fn pending_tcp_bytes(&self) -> Option<u64> {
        #[cfg(any(
            target_os = "android",
            target_os = "ios",
            target_os = "macos",
            target_os = "linux",
            windows
        ))]
        let pending_tcp_bytes = self
            .socket
            .lock()
            .ok()
            .and_then(|socket| rustix::io::ioctl_fionread(socket.as_ref()?).ok());
        #[cfg(not(any(
            target_os = "android",
            target_os = "ios",
            target_os = "macos",
            target_os = "linux",
            windows
        )))]
        let pending_tcp_bytes = None;
        pending_tcp_bytes
    }

    fn snapshot(&self) -> Option<FrameDiagnostics> {
        if !self.enabled.load(Ordering::Relaxed) {
            return None;
        }
        Some(FrameDiagnostics {
            received_updates: self.received.load(Ordering::Relaxed),
            published_updates: self.published.load(Ordering::Relaxed),
            pending_tcp_bytes: self.pending_tcp_bytes(),
            received_bytes: self.traffic.received.load(Ordering::Relaxed),
            coalesced_updates: self.coalesced_updates.load(Ordering::Relaxed),
            live_pause_count: self.live_pause_count.load(Ordering::Relaxed),
            live_paused: None,
            recent_pixel_encodings: self.recent_pixel_encodings(),
        })
    }

    fn record_pixel_encodings(&self, mask: u8) {
        if mask == 0 {
            return;
        }
        if let Ok(mut times) = self.pixel_encoding_times.lock() {
            let now = std::time::Instant::now();
            for (index, time) in times.iter_mut().enumerate() {
                if mask & (1 << index) != 0 {
                    *time = Some(now);
                }
            }
        }
    }

    fn recent_pixel_encodings(&self) -> Vec<String> {
        let Ok(times) = self.pixel_encoding_times.lock() else {
            return Vec::new();
        };
        let now = std::time::Instant::now();
        PIXEL_ENCODINGS
            .iter()
            .zip(times.iter())
            .filter_map(|((_, name), time)| {
                time.filter(|time| now.duration_since(*time) < PIXEL_ENCODING_WINDOW)
                    .map(|_| (*name).to_owned())
            })
            .collect()
    }
}

enum FrameCommand {
    Mode(FrameUpdateChange),
    Pause(bool, oneshot::Sender<()>),
}

struct FrameUpdateChange {
    mode: AppleFrameUpdateMode,
    automatic: bool,
    applied: Option<oneshot::Sender<()>>,
}

/// The decoder keeps a single current framebuffer. A display consumer that
/// falls behind only needs the union of damage since its last delivery.
struct EventReceiver {
    queue: mpsc::Receiver<Event>,
    deferred: Option<Event>,
    last_delivery: Option<tokio::time::Instant>,
    refinement_window: std::time::Duration,
}

impl EventReceiver {
    async fn next(&mut self) -> Option<Event> {
        if let Some(event) = self.deferred.take() {
            return Some(event);
        }
        self.queue.recv().await
    }

    async fn next_display(
        &mut self,
        diagnostics: &DiagnosticCounters,
        pace: bool,
    ) -> Option<Event> {
        use tokio::time::{Instant, timeout_at};
        let first = self.next().await?;
        if !matches!(first, Event::Frame { .. }) {
            self.last_delivery = None;
            return Some(first);
        }

        // Never hold a fresh DCT base for later refinements. Batch the
        // refinement burst against the previous delivery, so time already
        // spent rendering counts towards the window. Keep the previous
        // short burst policy for other live encodings.
        let base = diagnostics.latest_dct_base.load(Ordering::Relaxed);
        let mut deadline = self.last_delivery.filter(|_| pace).and_then(|last| {
            if base == 0 {
                (last.elapsed() < std::time::Duration::from_millis(6))
                    .then(|| last + std::time::Duration::from_millis(8))
            } else if matches!(&first, Event::Frame { sequence, .. } if *sequence > base) {
                Some(last + self.refinement_window)
            } else {
                None
            }
        });
        // Keep the accumulated damage in the receiver across awaits: cancelling
        // a foreign-language poll must not consume a partial desktop update.
        self.deferred = Some(first);
        let mut following = None;
        for _ in 1..EVENT_CHANNEL_CAPACITY {
            let next = match self.queue.try_recv() {
                Ok(event) => event,
                Err(mpsc::error::TryRecvError::Disconnected) => break,
                Err(mpsc::error::TryRecvError::Empty) => {
                    let Some(end) = deadline.filter(|end| *end > Instant::now()) else {
                        break;
                    };
                    let Ok(Some(event)) = timeout_at(end, self.queue.recv()).await else {
                        break;
                    };
                    event
                }
            };
            let Some(Event::Frame { sequence, rects }) = &mut self.deferred else {
                unreachable!()
            };
            match next {
                Event::Frame {
                    sequence: newer,
                    rects: damage,
                } if rects.len() + damage.len() <= 64 => {
                    for rect in damage {
                        merge_damage(rects, rect);
                    }
                    *sequence = newer;
                    if deadline.is_some()
                        && diagnostics.latest_dct_base.load(Ordering::Relaxed) != base
                    {
                        deadline = None;
                    }
                    if diagnostics.enabled.load(Ordering::Relaxed) {
                        diagnostics
                            .coalesced_updates
                            .fetch_add(1, Ordering::Relaxed);
                    }
                }
                // Never cross a layout, cursor or other non-frame event, or
                // grow the per-delivery list beyond the existing damage budget.
                other => {
                    following = Some(other);
                    break;
                }
            }
        }
        self.last_delivery = pace.then(Instant::now);
        std::mem::replace(&mut self.deferred, following)
    }
}

// Merge only gap-free spans. Do not introduce extra pixels between
// separated text updates or across a layout/cursor boundary.
fn merge_damage(rects: &mut Vec<Rect>, mut rect: Rect) {
    if rects.iter().any(|&old| contains_rect(old, rect)) {
        return;
    }
    rects.retain(|&old| {
        if contains_rect(rect, old) {
            return false;
        }
        let (x, y) = (old.x.min(rect.x), old.y.min(rect.y));
        let right = (u32::from(old.x) + u32::from(old.width))
            .max(u32::from(rect.x) + u32::from(rect.width));
        let bottom = (u32::from(old.y) + u32::from(old.height))
            .max(u32::from(rect.y) + u32::from(rect.height));
        let w = right - u32::from(x);
        let h = bottom - u32::from(y);
        if old.y == rect.y
            && old.height == rect.height
            && w <= u32::from(old.width) + u32::from(rect.width)
            && let Ok(width) = u16::try_from(w)
        {
            rect.x = x;
            rect.width = width;
            return false;
        }
        if old.x == rect.x
            && old.width == rect.width
            && h <= u32::from(old.height) + u32::from(rect.height)
            && let Ok(height) = u16::try_from(h)
        {
            rect.y = y;
            rect.height = height;
            return false;
        }
        true
    });
    rects.push(rect);
}

fn contains_rect(outer: Rect, inner: Rect) -> bool {
    outer.x <= inner.x
        && outer.y <= inner.y
        && u32::from(outer.x) + u32::from(outer.width)
            >= u32::from(inner.x) + u32::from(inner.width)
        && u32::from(outer.y) + u32::from(outer.height)
            >= u32::from(inner.y) + u32::from(inner.height)
}

type DctProvider = Arc<Mutex<Box<dyn rfb_codec::dct_backend::DctBackend>>>;
type DctSelection = Arc<Mutex<Option<DctProvider>>>;

/// A connected RFB session.
pub struct Session {
    dct_selection: DctSelection,
    frame_update_changes: mpsc::Sender<FrameCommand>,
    commands: mpsc::Sender<WriteCommand>,
    events: AsyncMutex<EventReceiver>,
    apple_media_control: broadcast::WeakSender<Vec<u8>>,
    encrypted_media: bool,
    virtual_display_media: bool,
    direct_endpoints: Option<DirectEndpoints>,
    diagnostics: Arc<DiagnosticCounters>,
    framebuffer: Arc<Mutex<Framebuffer>>,
    frame_requests: Arc<AsyncMutex<FrameRequests>>,
    displays: Arc<Mutex<DisplayState>>,
    input_key: Option<[u8; 16]>,
    apple_session: bool,
    apple_keyboard: AsyncMutex<apple_input::AppleKeyboard>,
    /// The server advertised `serverCanReceivePasteboard` (feature bit 32), so
    /// clipboard text is sent as Apple message `0x1F` instead of ClientCutText.
    apple_pasteboard: bool,
    file_upload: bool,
    file_download: bool,
    supports_curtain_mode: bool,
    apple_clipboard_integration: bool,
    apple_client_version_sent: AtomicBool,
    input_clock: std::time::Instant,
    last_input_us: AtomicU64,
    transfer_handle: AtomicU32,
    clipboard: Arc<Mutex<ClipboardState>>,
    downloads: Arc<Mutex<HashMap<u32, DownloadTransfer>>>,
    name: String,
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
}

impl crate::apple_media::AppleMediaStartup {
    /// Both commands must be advertised for this experimental single-display path.
    pub fn supports_virtual_display_media(&self) -> bool {
        self.session.virtual_display_media
    }

    /// Send only after the caller has selected High Performance.
    /// A successful enqueue is not an acceptance.
    pub async fn request_virtual_display(
        &self,
        display: &rfb_proto::apple_display::SingleSdrDisplay<'_>,
    ) -> Result<(), SessionError> {
        if !self.supports_virtual_display_media() {
            return Err(SessionError::InvalidInput(
                "server did not advertise both Apple display and media configuration",
            ));
        }
        let mut packet = display.encode().ok_or(SessionError::InvalidInput(
            "invalid Apple virtual display modes",
        ))?;
        // Keep the display command and media preference together on the wire.
        // Hold the lock so concurrent quality changes cannot withdraw it.
        let mut requests = self.session.frame_requests.lock().await;
        let mut encodings = requests.advertised_encodings(requests.level, requests.offer_dct);
        if !requests.offer_media {
            encodings.insert(0, Encoding::AppleMediaControl.to_id());
        }
        if self.session.encrypted_media {
            self.session.send(packet).await?;
            self.session.send(set_encodings(&encodings)).await?;
        } else {
            packet.extend_from_slice(&set_encodings(&encodings));
            self.session.send(packet).await?;
        }
        requests.offer_media = true;
        Ok(())
    }
}

impl From<rfb_io::route::RouteError> for SessionError {
    fn from(error: rfb_io::route::RouteError) -> Self {
        use rfb_io::route::RouteError;
        match error {
            RouteError::Conflict => {
                Self::Protocol("WireGuard, OpenVPN and SSH tunnels cannot be combined")
            }
            RouteError::Io(e) => Self::Io(e),
            RouteError::Tunnel(e) => Self::Tunnel(e),
            RouteError::Ssh(e) => Self::Ssh(e),
        }
    }
}

impl Session {
    pub fn set_dct_backend(&self, provider: Option<Box<dyn rfb_codec::dct_backend::DctBackend>>) {
        *self.dct_selection.lock().unwrap_or_else(|e| e.into_inner()) =
            provider.map(|p| Arc::new(Mutex::new(p)));
    }

    pub async fn connect(config: SessionConfig) -> Result<Self, SessionError> {
        Self::connect_inner(config, None).await
    }

    pub(crate) async fn connect_inner(
        config: SessionConfig,
        media: Option<broadcast::Sender<Vec<u8>>>,
    ) -> Result<Self, SessionError> {
        let diagnostics = Arc::new(DiagnosticCounters::default());
        let mut direct_endpoints = None;
        let stream: rfb_io::BoxedTransport = if let Some(route) = open_tunnel(
            config.wireguard.as_ref(),
            config.openvpn.as_ref(),
            config.ssh.as_ref(),
        )
        .await?
        {
            if !route
                .capabilities()
                .contains(&rfb_io::route::Capability::TcpStream)
            {
                return Err(SessionError::Protocol("VNC requires TCP"));
            }
            route.tcp(&config.host, config.port).await?
        } else {
            let stream = rfb_io::connect_tcp(&config.host, config.port).await?;
            direct_endpoints = stream
                .local_addr()
                .ok()
                .zip(stream.peer_addr().ok())
                .map(|(local, peer)| DirectEndpoints { local, peer });
            #[cfg(any(
                target_os = "android",
                target_os = "ios",
                target_os = "macos",
                target_os = "linux",
                windows
            ))]
            {
                use rustix::fd::AsFd as _;
                // The duplicate permits a nonblocking FIONREAD without
                // interrupting an in-progress read or the decoder.
                *diagnostics.socket.lock().expect("new diagnostic socket") =
                    stream.as_fd().try_clone_to_owned().ok();
            }
            Box::new(stream)
        };
        Self::connect_with_diagnostics(stream, config, diagnostics, direct_endpoints, media, false)
            .await
    }

    pub(crate) async fn connect_encrypted_media(
        config: SessionConfig,
        sender: broadcast::Sender<Vec<u8>>,
        route: &rfb_io::route::Route,
    ) -> Result<Self, SessionError> {
        if !matches!(route, rfb_io::route::Route::Direct) {
            let stream = route.tcp(&config.host, config.port).await?;
            return Self::connect_with_diagnostics(
                stream,
                config,
                Arc::default(),
                None,
                Some(sender),
                true,
            )
            .await;
        }
        // An initial network permission prompt on macOS can cause EHOSTUNREACH.
        // Retry only opening the socket, never the account handshake.
        let mut attempts = 0;
        let socket = loop {
            match rfb_io::connect_tcp(&config.host, config.port).await {
                Err(err)
                    if cfg!(target_os = "macos")
                        && err.kind() == io::ErrorKind::HostUnreachable
                        && attempts < 4 =>
                {
                    attempts += 1;
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
                result => break result?,
            }
        };
        let endpoints = DirectEndpoints {
            local: socket.local_addr()?,
            peer: socket.peer_addr()?,
        };
        Self::connect_with_diagnostics(
            socket,
            config,
            Arc::default(),
            Some(endpoints),
            Some(sender),
            true,
        )
        .await
    }

    pub(crate) async fn connect_media_stream<T>(
        stream: T,
        config: SessionConfig,
        media: broadcast::Sender<Vec<u8>>,
    ) -> Result<Self, SessionError>
    where
        T: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        Self::connect_with_diagnostics(stream, config, Arc::default(), None, Some(media), false)
            .await
    }

    pub async fn connect_stream<T>(stream: T, config: SessionConfig) -> Result<Self, SessionError>
    where
        T: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        Self::connect_with_diagnostics(stream, config, Arc::default(), None, None, false).await
    }

    async fn connect_with_diagnostics<T>(
        mut stream: T,
        config: SessionConfig,
        diagnostics: Arc<DiagnosticCounters>,
        direct_endpoints: Option<DirectEndpoints>,
        media: Option<broadcast::Sender<Vec<u8>>>,
        encrypted: bool,
    ) -> Result<Self, SessionError>
    where
        T: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let handshake = handshake::perform(
            &mut stream,
            &ClientConfig {
                username: config.username.clone(),
                password: config.password.clone(),
                shared: config.shared,
                apple_session: config.apple_session,
                mac_session_choice: config.mac_session_choice,
            },
        )
        .await?;
        let mut input_key = handshake.input_key;
        let apple_session = handshake.version.major == 3 && handshake.version.minor == 889;
        if media.is_some() && !apple_session {
            return Err(SessionError::Protocol("expected Apple RFB for media"));
        }
        let apple_pasteboard = handshake
            .server_init
            .apple_features
            .map(|features| features.server_can_receive_pasteboard())
            .unwrap_or(false);

        let width = handshake.server_init.width;
        let height = handshake.server_init.height;
        let name = handshake.server_init.name.clone();
        let framebuffer = Arc::new(Mutex::new(Framebuffer::new(width, height)));
        let level = config.quality.min(9);
        let dct_available = config.adaptive_dct && apple_session;
        let offer_dct = FrameRequests::wants_dct(level, dct_available);
        let frame_requests = Arc::new(AsyncMutex::new(FrameRequests {
            paused: false,
            viewport: None,
            adaptive: Some(AdaptiveQuality::new(
                config.quality,
                std::time::Instant::now(),
            )),
            level,
            local_cursor: config.local_cursor && apple_session,
            apple_session,
            apple_frame_updates: if config.automatic_frame_updates {
                AppleFrameUpdateMode::OnDemand
            } else {
                config.apple_frame_updates
            },
            adaptive_dct_available: dct_available,
            offer_dct,
            offer_media: false,
            apple_auto_update: false,
            apple_draining: false,
            live_pacing: LivePacing::default(),
            offer_continuous: config.continuous_updates && !apple_session,
            continuous: ContinuousState::Unconfirmed,
        }));
        let displays = Arc::new(Mutex::new(DisplayState::default()));
        let downloads = Arc::new(Mutex::new(HashMap::new()));
        let clipboard = Arc::new(Mutex::new(ClipboardState::default()));

        let records = if encrypted {
            let key = input_key
                .as_ref()
                .ok_or(SessionError::Protocol("missing Apple account session"))?;
            Some(
                crate::apple_media::record::negotiate(&mut stream, key, &APPLE_CLIENT_VERSION)
                    .await?,
            )
        } else {
            None
        };
        let (read_half, write_half) = tokio::io::split(stream);
        let (read_half, tx) = match records {
            Some(active) => {
                input_key = Some(*active.input);
                (
                    MediaReader::Encrypted(Box::new(crate::apple_media::record::Reader::new(
                        read_half, active.rx,
                    ))),
                    Some(Box::new(active.tx)),
                )
            }
            None => (MediaReader::Plain(read_half), None),
        };
        let bytes_read = diagnostics.traffic.received.clone();
        let ready_bytes = Arc::new(AtomicU64::new(0));
        let (command_tx, command_rx) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);
        let (event_tx, event_rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let (frame_update_changes, mode_changes) = mpsc::channel(1);
        let apple_media_control = media.unwrap_or_else(|| broadcast::channel(8).0);

        let writer = tokio::spawn(writer_task(
            write_half,
            command_rx,
            diagnostics.traffic.clone(),
            tx,
        ));

        if !encrypted {
            let mut initial = Vec::new();
            if apple_session {
                // Screens sends its Apple capability message before SetEncodings;
                // the server uses it to decide whether Apple codecs are allowed.
                initial.extend_from_slice(&APPLE_CLIENT_VERSION);
            }
            initial.extend_from_slice(&set_pixel_format(&PixelFormat::bgra8888()));
            initial.extend_from_slice(&set_encodings(
                &frame_requests
                    .lock()
                    .await
                    .advertised_encodings(level, offer_dct),
            ));
            initial.extend_from_slice(&framebuffer_update_request(false, 0, 0, width, height));
            command_tx
                .send(WriteCommand::Bytes(initial))
                .await
                .map_err(|_| SessionError::Closed)?;
        }

        let dct_selection = DctSelection::default();
        let reader = tokio::spawn(reader_task(
            CountingReader {
                inner: read_half,
                counter: bytes_read.clone(),
                ready_bytes: ready_bytes.clone(),
            },
            command_tx.clone(),
            framebuffer.clone(),
            event_tx.clone(),
            width,
            height,
            name.clone(),
            std::time::Duration::from_millis(u64::from(config.frame_interval_ms)),
            frame_requests.clone(),
            mode_changes,
            dct_selection.clone(),
            displays.clone(),
            apple_session,
            dct_available,
            bytes_read.clone(),
            ready_bytes,
            config.automatic_frame_updates,
            diagnostics.clone(),
            downloads.clone(),
            clipboard.clone(),
            apple_media_control.clone(),
        ));

        let session = Self {
            dct_selection,
            frame_update_changes,
            commands: command_tx,
            events: AsyncMutex::new(EventReceiver {
                queue: event_rx,
                deferred: None,
                last_delivery: None,
                refinement_window: std::time::Duration::from_millis(u64::from(
                    config.frame_interval_ms.min(16),
                )),
            }),
            apple_media_control: apple_media_control.downgrade(),
            encrypted_media: encrypted,
            virtual_display_media: apple_session
                && handshake
                    .server_init
                    .apple_features
                    .is_some_and(|features| features.supports_virtual_display_media()),
            direct_endpoints,
            diagnostics,
            framebuffer,
            frame_requests,
            displays,
            input_key,
            apple_session,
            apple_pasteboard,
            file_upload: apple_session
                && handshake
                    .server_init
                    .apple_features
                    .is_some_and(|features| features.supports_file_upload()),
            file_download: apple_session
                && handshake
                    .server_init
                    .apple_features
                    .is_some_and(|features| features.supports_file_download()),
            supports_curtain_mode: apple_session
                && handshake
                    .server_init
                    .apple_features
                    .is_some_and(|features| features.feature_bits & (1 << 51) != 0),
            apple_clipboard_integration: handshake
                .server_init
                .apple_features
                .is_some_and(|features| features.has_clipboard_integration()),
            apple_client_version_sent: AtomicBool::new(apple_session),
            apple_keyboard: AsyncMutex::default(),
            input_clock: std::time::Instant::now(),
            last_input_us: AtomicU64::new(0),
            transfer_handle: AtomicU32::new(1),
            clipboard,
            downloads,
            name,
            reader,
            writer,
        };
        if apple_session {
            // Screens announces its Apple capabilities right after the
            // handshake; the server then enables its vendor extensions
            // (display layouts, input encryption, drag and drop).
            let _ = session.ensure_apple_client_version().await;
        }
        Ok(session)
    }

    /// Subscribes to length-validated bodies parsed by
    /// [`rfb_proto::apple_media::MediaControl::parse`]. Subscribe before
    /// sending an offer so that a fast server answer cannot be missed.
    pub fn subscribe_apple_media(&self) -> broadcast::Receiver<Vec<u8>> {
        self.apple_media_control
            .upgrade()
            .map_or_else(|| broadcast::channel(1).1, |sender| sender.subscribe())
    }

    /// Binds the fixed UDP ports from a media notification on the same local
    /// address as the authenticated TCP stream. Stream-only transports cannot
    /// supply the endpoints this requires.
    pub async fn bind_apple_media_sockets(
        &self,
        notification: MediaControl<'_>,
    ) -> Result<AppleMediaSockets, SessionError> {
        let MediaControl::Notification {
            audio_port,
            video_port,
        } = notification
        else {
            return Err(SessionError::InvalidInput(
                "expected Apple media notification",
            ));
        };
        let Some(endpoints) = self.direct_endpoints.filter(|_| self.apple_session) else {
            return Err(SessionError::InvalidInput(
                "Apple media sockets require a direct Apple connection",
            ));
        };
        Ok(endpoints.bind_media(audio_port, video_port).await?)
    }

    /// Sends a media backend's single-video offer on an established Apple
    /// session. A successful send does not imply that the server accepted it.
    pub async fn configure_apple_media(
        &self,
        configuration: &SingleVideoConfiguration<'_>,
    ) -> Result<(), SessionError> {
        if !self.apple_session {
            return Err(SessionError::InvalidInput(
                "Apple media requires an Apple session",
            ));
        }
        let packet = configuration.encode().ok_or(SessionError::InvalidInput(
            "Apple media configuration is too large",
        ))?;
        self.send(packet).await
    }

    pub fn has_input_encryption(&self) -> bool {
        self.input_key.is_some()
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn size(&self) -> Option<(u16, u16)> {
        let framebuffer = self.framebuffer.lock().ok()?;
        Some((framebuffer.width(), framebuffer.height()))
    }

    /// Copies a framebuffer region out as tightly packed BGRA8888.
    pub fn copy_region(&self, rect: Rect) -> Option<Vec<u8>> {
        let framebuffer = self.framebuffer.lock().ok()?;
        copy_region_from(&framebuffer, rect)
    }

    /// Copies a region sampled every `scale` pixels, for clients that render a
    /// downscaled framebuffer. The returned size covers the display pixels
    /// whose sample point falls inside `rect`.
    pub fn copy_region_scaled(&self, rect: Rect, scale: u16) -> Option<Vec<u8>> {
        let framebuffer = self.framebuffer.lock().ok()?;
        copy_region_scaled_from(&framebuffer, rect, scale)
    }

    /// Return a pixel region with space for a transport-specific header.
    pub fn copy_region_with_prefix(
        &self,
        rect: Rect,
        scale: u16,
        prefix: &[u8],
    ) -> Option<Vec<u8>> {
        let framebuffer = self.framebuffer.lock().ok()?;
        rfb_codec::copy_region_with_prefix(&framebuffer, rect, scale, prefix)
    }

    /// Wake pending event consumers and finish the writer after accepted input.
    /// A stalled TCP peer must not keep the transport alive indefinitely.
    pub async fn disconnect(&self) {
        self.reader.abort();
        #[cfg(any(
            target_os = "android",
            target_os = "ios",
            target_os = "macos",
            target_os = "linux",
            windows
        ))]
        if let Ok(mut socket) = self.diagnostics.socket.lock() {
            socket.take();
        }
        let drain = async {
            let _ = self.commands.send(WriteCommand::Close).await;
            self.commands.closed().await;
        };
        if tokio::time::timeout(std::time::Duration::from_secs(1), drain)
            .await
            .is_err()
        {
            self.writer.abort();
        }
    }

    pub fn traffic(&self) -> rfb_io::traffic::Traffic {
        self.diagnostics.traffic.clone()
    }

    /// Returns whether a live update subscription is active.
    pub async fn frame_updates_live(&self) -> bool {
        let requests = self.frame_requests.lock().await;
        if requests.paused {
            return false;
        }
        if requests.apple_session {
            requests.apple_auto_update
                && requests.apple_frame_updates == AppleFrameUpdateMode::ServerDriven
        } else {
            matches!(requests.continuous, ContinuousState::Live)
        }
    }

    pub fn set_frame_diagnostics_enabled(&self, enabled: bool) {
        self.diagnostics.enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn frame_diagnostics(&self) -> Option<FrameDiagnostics> {
        let mut snapshot = self.diagnostics.snapshot()?;
        snapshot.live_paused =
            self.frame_requests
                .try_lock()
                .ok()
                .and_then(|requests| match requests.continuous {
                    _ if requests.paused => Some(true),
                    _ if requests.apple_auto_update
                        && requests.apple_frame_updates == AppleFrameUpdateMode::ServerDriven =>
                    {
                        Some(requests.apple_draining)
                    }
                    ContinuousState::Draining => Some(true),
                    ContinuousState::Live => Some(false),
                    _ => None,
                });
        Some(snapshot)
    }

    pub async fn next_event(&self) -> Option<Event> {
        self.events.lock().await.next().await
    }

    /// Coalesces queued pixel updates for consumers drawing the latest desktop.
    pub async fn next_display_event(&self) -> Option<Event> {
        let pace = self.apple_session
            && self.frame_requests.try_lock().is_ok_and(|requests| {
                requests.apple_auto_update
                    && requests.apple_frame_updates == AppleFrameUpdateMode::ServerDriven
            });
        self.events
            .lock()
            .await
            .next_display(&self.diagnostics, pace)
            .await
    }

    pub async fn send_pointer(&self, mask: u8, x: u16, y: u16) -> Result<(), SessionError> {
        if self.apple_session && self.input_key.is_some() {
            let (x, y) = self.desktop_pointer_position(x, y);
            return self.send_apple_pointer(mask, x, y).await;
        }
        self.send(pointer_event(mask, x, y).to_vec()).await
    }

    /// Translates a framebuffer-local position into the desktop space Apple's
    /// encrypted pointer events use while one display is selected.
    fn desktop_pointer_position(&self, x: u16, y: u16) -> (u16, u16) {
        match self.displays.lock() {
            Ok(displays) => apple_desktop_pointer(x, y, displays.selected, &displays.origins),
            Err(_) => (x, y),
        }
    }

    /// Sends wheel clicks at a framebuffer position. Positive Y scrolls down,
    /// positive X scrolls right. Each click is a press/release of RFB buttons
    /// 4–7, matching what Screen Sharing and common VNC servers accept.
    pub async fn send_scroll(
        &self,
        x: u16,
        y: u16,
        steps_x: i32,
        steps_y: i32,
    ) -> Result<(), SessionError> {
        self.send_scroll_with_buttons(0, x, y, steps_x, steps_y)
            .await
    }

    /// Scroll without changing the state of the physical mouse buttons.
    pub async fn send_scroll_with_buttons(
        &self,
        mask: u8,
        x: u16,
        y: u16,
        steps_x: i32,
        steps_y: i32,
    ) -> Result<(), SessionError> {
        let steps_x = steps_x.clamp(-32, 32);
        let steps_y = steps_y.clamp(-32, 32);
        for _ in 0..steps_y.unsigned_abs() {
            let button = if steps_y > 0 { 1 << 4 } else { 1 << 3 };
            self.send_pointer(mask | button, x, y).await?;
            self.send_pointer(mask, x, y).await?;
        }
        for _ in 0..steps_x.unsigned_abs() {
            let button = if steps_x > 0 { 1 << 6 } else { 1 << 5 };
            self.send_pointer(mask | button, x, y).await?;
            self.send_pointer(mask, x, y).await?;
        }
        Ok(())
    }

    pub async fn send_key(&self, down: bool, keysym: u32) -> Result<(), SessionError> {
        if self.apple_session
            && let Some(key) = self.input_key
        {
            let mut keyboard = self.apple_keyboard.lock().await;
            let permit = self
                .commands
                .reserve()
                .await
                .map_err(|_| SessionError::Closed)?;
            let mut bytes = Vec::new();
            for (keysym, down) in keyboard.transitions(keysym, down) {
                if let Some(message) =
                    apple_input::apple_key_message(&key, keysym, down, self.next_input_delta_us())
                {
                    bytes.extend_from_slice(&message);
                } else {
                    bytes.extend_from_slice(&key_event(down, keysym));
                }
            }
            if !bytes.is_empty() {
                permit.send(WriteCommand::Bytes(bytes));
            }
            return Ok(());
        }
        self.send(key_event(down, keysym).to_vec()).await
    }

    fn next_input_delta_us(&self) -> u32 {
        let now = self.input_clock.elapsed().as_micros() as u64;
        let previous = self.last_input_us.swap(now, Ordering::Relaxed);
        u32::try_from(now.saturating_sub(previous)).unwrap_or(u32::MAX)
    }

    /// Sends an encrypted Apple pointer event (RFB 3.889). Requires an Apple
    /// authentication key; callers should only use it on Apple sessions with
    /// server support for Apple input events.
    pub async fn send_apple_pointer(&self, mask: u8, x: u16, y: u16) -> Result<(), SessionError> {
        let Some(key) = self.input_key else {
            return Err(SessionError::Protocol("Apple input key unavailable"));
        };
        let delta = self.next_input_delta_us();
        let message = rfb_proto::apple_auth::encrypt_apple_pointer_event(&key, x, y, mask, delta);
        self.send(message.to_vec()).await
    }

    /// Turning off automatic sharing also revokes any pending text offers.
    pub async fn set_clipboard_sharing(&self, enabled: bool) -> Result<(), SessionError> {
        let request = {
            let mut clipboard = self.clipboard.lock().expect("clipboard lock");
            let request = enabled
                && !clipboard.sharing
                && clipboard.extended.remote_text
                && clipboard.extended.supports(ext::PROVIDE);
            clipboard.sharing = enabled;
            clipboard.last_received = None;
            clipboard.last_sent = None;
            clipboard.extended.offer = None;
            clipboard.extended.waiting_for_notify = false;
            request
        };
        if request {
            self.send(ext::request()).await?;
        }
        if self.apple_clipboard_integration {
            // VNCKit configureAutomaticPasteboardEnabled: (1 = on, 2 = off).
            self.send(vec![0x15, 0, 0, if enabled { 1 } else { 2 }, 0, 0, 0, 0])
                .await?;
        }
        Ok(())
    }

    /// Requests a fresh pasteboard on Apple RFB 3.889. Standard RFB only pushes
    /// ServerCutText. VNCKit's requestPasteboardContent sends message 11 with
    /// whole seconds since Apple's 2001 reference date in native little endian.
    pub async fn request_clipboard(&self) -> Result<bool, SessionError> {
        if !self.apple_session {
            let packet = self
                .clipboard
                .lock()
                .expect("clipboard lock")
                .extended
                .request();
            if let Some(packet) = packet {
                self.send(packet).await?;
                return Ok(true);
            }
            return Ok(false);
        }
        self.send(apple_clipboard_request()).await?;
        Ok(true)
    }

    /// Sends clipboard text. Apple servers that advertise
    /// `serverCanReceivePasteboard` receive message `0x1F` with a pasteboard
    /// archive. Standard RFB uses Latin-1 until Extended Clipboard CAPS arrive.
    ///
    /// Explicit sends always reach the host, including when sharing is off.
    pub async fn send_clipboard(&self, text: &str, automatic: bool) -> Result<(), SessionError> {
        // RFC 6143 cut text uses Latin-1 and LF. Keep Apple's UTF-8 archive
        // byte-for-byte faithful to the original text, including line endings.
        let normalized;
        let text = if !self.apple_pasteboard && text.contains('\r') {
            normalized = text.replace("\r\n", "\n").replace('\r', "\n");
            &normalized
        } else {
            text
        };
        let extended = self
            .clipboard
            .lock()
            .expect("clipboard lock")
            .extended
            .supports(ext::TEXT);
        let mut message = if self.apple_pasteboard {
            apple_input::client_pasteboard_message(text)
        } else if extended {
            ext::provide(text).map_err(SessionError::InvalidInput)?
        } else {
            let bytes: Result<Vec<_>, _> =
                text.chars().map(|c| u8::try_from(u32::from(c))).collect();
            client_cut_text(&bytes.map_err(|_| {
                SessionError::InvalidInput("This server's clipboard supports only Latin-1 text.")
            })?)
        };
        {
            let mut clipboard = self.clipboard.lock().expect("clipboard lock");
            if automatic
                && (!clipboard.sharing
                    || clipboard.last_received.as_deref() == Some(text)
                    || clipboard.extended.offer.as_ref() == Some(&message)
                    || clipboard.last_sent.as_ref() == Some(&message))
            {
                return Ok(());
            }
            if extended {
                let peer = &mut clipboard.extended;
                if peer.supports(ext::NOTIFY | ext::REQUEST) {
                    // QEMU and TigerVNC advertise zero unsolicited bytes:
                    // notify now and provide UTF-8 only on a later request.
                    peer.offer = Some(message.clone());
                    if !peer.supports(ext::PROVIDE) || ext::text_size(text) > peer.max_text as usize
                    {
                        message = ext::notify(true);
                    }
                } else if !(peer.supports(ext::PROVIDE)
                    && ext::text_size(text) <= peer.max_text as usize)
                {
                    return Err(SessionError::InvalidInput(
                        "Remote clipboard cannot receive this text.",
                    ));
                }
                peer.remote_text = false;
                peer.waiting_for_notify = false;
            }
            if clipboard.sharing {
                clipboard.last_received = None;
                clipboard.last_sent = clipboard.extended.offer.is_none().then(|| message.clone());
            }
        }
        self.send(message).await
    }

    pub(crate) async fn paste_apple_text(&self, text: &str) -> Result<(), SessionError> {
        if !self.apple_pasteboard {
            return Err(SessionError::InvalidInput("Apple pasteboard unavailable."));
        }
        self.send(apple_input::client_pasteboard_message(text))
            .await?;
        self.send_key(true, 0xffeb).await?;
        self.send_key(true, u32::from(b'v')).await?;
        self.send_key(false, u32::from(b'v')).await?;
        self.send_key(false, 0xffeb).await
    }

    /// Restricts incremental update requests to a framebuffer region and asks
    /// the server for that region right away. `None` restores full-screen
    /// updates.
    pub async fn set_viewport(&self, rect: Option<Rect>) -> Result<(), SessionError> {
        let mut requests = self.frame_requests.lock().await;
        let (width, height) = self.size().ok_or(SessionError::Closed)?;
        let rect = rect.and_then(|rect| clamp_rect(rect, width, height));
        if requests.paused {
            requests.viewport = rect;
            return Ok(());
        }
        let area = rect.unwrap_or(Rect {
            x: 0,
            y: 0,
            width,
            height,
        });
        let mut packet =
            framebuffer_update_request(false, area.x, area.y, area.width, area.height).to_vec();
        if requests.apple_auto_update {
            packet.extend_from_slice(&requests.apple_auto_request(area));
        }
        if requests.continuous == ContinuousState::Live {
            packet.extend_from_slice(&continuous_update_request(true, area));
        }
        self.send(packet).await?;
        requests.viewport = rect;
        Ok(())
    }

    /// Stop requesting pixels without cancelling a partial read or closing
    /// the connection. The caller should continue draining session events.
    pub async fn set_frame_updates_paused(&self, paused: bool) -> Result<(), SessionError> {
        let (applied, result) = oneshot::channel();
        self.frame_update_changes
            .send(FrameCommand::Pause(paused, applied))
            .await
            .map_err(|_| SessionError::Closed)?;
        result.await.map_err(|_| SessionError::Closed)
    }

    /// Changes Apple's framebuffer subscription on this connection.
    pub async fn set_apple_frame_updates(
        &self,
        mode: AppleFrameUpdateMode,
    ) -> Result<(), SessionError> {
        if !self.apple_session || !self.frame_requests.lock().await.local_cursor {
            return Err(SessionError::InvalidInput(
                "Apple frame update switching is unavailable",
            ));
        }
        self.change_frame_updates(mode, false).await
    }

    /// Change delivery using the negotiated Apple or standard RFB mechanism.
    pub async fn set_frame_updates(&self, mode: AppleFrameUpdateMode) -> Result<(), SessionError> {
        if self.apple_session {
            return self.set_apple_frame_updates(mode).await;
        }
        {
            let mut requests = self.frame_requests.lock().await;
            if requests.continuous == ContinuousState::Unconfirmed {
                if mode == AppleFrameUpdateMode::ServerDriven {
                    return Err(SessionError::InvalidInput(
                        "ContinuousUpdates was not negotiated",
                    ));
                }
                requests.apple_frame_updates = mode;
            }
        }
        self.change_frame_updates(mode, false).await
    }

    pub async fn set_automatic_frame_updates(&self) -> Result<(), SessionError> {
        self.change_frame_updates(AppleFrameUpdateMode::OnDemand, true)
            .await
    }

    async fn change_frame_updates(
        &self,
        mode: AppleFrameUpdateMode,
        automatic: bool,
    ) -> Result<(), SessionError> {
        let (applied, result) = oneshot::channel();
        self.frame_update_changes
            .send(FrameCommand::Mode(FrameUpdateChange {
                mode,
                automatic,
                applied: Some(applied),
            }))
            .await
            .map_err(|_| SessionError::Closed)?;
        result.await.map_err(|_| SessionError::Closed)
    }

    /// Applies a fixed quality preset and refreshes the current viewport.
    /// High restores Adaptive DCT on eligible Apple sessions. Other presets
    /// use a fixed Tight JPEG quality hint.
    pub async fn set_quality(&self, level: u8) -> Result<(), SessionError> {
        if level > 9 {
            return Err(SessionError::InvalidInput(
                "Tight JPEG quality must be in 0..=9",
            ));
        }
        let mut requests = self.frame_requests.lock().await;
        let size = self.size().ok_or(SessionError::Closed)?;
        // Lower presets temporarily withdraw Adaptive DCT. Keep its decoder
        // available so High can re-advertise it and decode updates in flight.
        let offer_dct = FrameRequests::wants_dct(level, requests.adaptive_dct_available);
        let encodings = requests.advertised_encodings(level, offer_dct);
        let mut packet = set_encodings(&encodings);
        if !requests.paused {
            packet.extend_from_slice(&requests.request(false, size));
        }
        self.send(packet).await?;
        requests.level = level;
        requests.offer_dct = offer_dct;
        requests.adaptive = None;
        Ok(())
    }

    pub fn is_apple_remote(&self) -> bool {
        self.apple_session
    }

    pub fn supports_file_upload(&self) -> bool {
        self.file_upload
    }

    pub fn supports_file_download(&self) -> bool {
        self.file_download
    }

    /// Sends Apple's client version/capability message (id 33). Screens sends
    /// it right after the handshake; the macOS server uses it to enable its
    /// vendor extensions, including drag-and-drop file transfer.
    pub async fn send_apple_client_version(&self) -> Result<(), SessionError> {
        self.send(APPLE_CLIENT_VERSION.to_vec()).await
    }

    async fn ensure_apple_client_version(&self) -> Result<(), SessionError> {
        if self.apple_client_version_sent.swap(true, Ordering::Relaxed) {
            return Ok(());
        }
        self.send_apple_client_version().await
    }

    pub fn supports_curtain_mode(&self) -> bool {
        self.supports_curtain_mode
    }

    /// Screens 5.9 VNCKit uses message 12 with a big-endian action and UTF-8
    /// byte count. A successful send only queues the request.
    pub async fn request_curtain_mode(&self, enabled: bool) -> Result<(), SessionError> {
        if !self.supports_curtain_mode {
            return Err(SessionError::Protocol(
                "server does not support Curtain Mode",
            ));
        }
        let message = if enabled { &b"OpenScreens"[..] } else { &[] };
        let mut packet = vec![12, 0, 0, u8::from(!enabled)];
        packet.extend_from_slice(&(message.len() as u16).to_be_bytes());
        packet.extend_from_slice(message);
        self.send(packet).await
    }

    /// Only a confirmed, single-screen RFB layout can be resized without
    /// removing other heads. Servers may still refuse individual requests.
    pub fn supports_desktop_resize(&self) -> bool {
        !self.apple_session && self.displays.lock().is_ok_and(|d| d.single.is_some())
    }

    /// Wait for the applied size. An asynchronous acknowledgement alone
    /// (QEMU result 4) is not a confirmation.
    pub async fn set_desktop_size(&self, width: u16, height: u16) -> Result<bool, SessionError> {
        if self.apple_session
            || !(320..=8192).contains(&width)
            || !(200..=8192).contains(&height)
            || u32::from(width) * u32::from(height) > 16_777_216
        {
            return Err(SessionError::InvalidInput("unsupported desktop size"));
        }
        let (reply, received) = oneshot::channel();
        let packet = {
            let mut state = self.displays.lock().map_err(|_| SessionError::Closed)?;
            let screen = state
                .single
                .ok_or(SessionError::InvalidInput("single RFB screen required"))?;
            // A timed-out caller has dropped its receiver. A forwarded
            // request may never be applied, so allow an explicit retry.
            if state
                .pending
                .as_ref()
                .is_some_and(|p| !p.result.is_closed())
            {
                return Ok(false);
            }
            if (screen.width, screen.height) == (width, height) {
                return Ok(true);
            }
            state.pending = Some(PendingResize {
                size: (width, height),
                result: reply,
                forwarded: false,
            });
            rfb_proto::messages::set_desktop_size(width, height, screen.id, screen.flags)
        };
        self.send(packet.to_vec()).await?;
        // No request IDs on the wire. A positive reply only confirms
        // the exact dimensions requested; a timeout stops auto-fit.
        Ok(matches!(
            tokio::time::timeout(std::time::Duration::from_secs(6), received).await,
            Ok(Ok(true))
        ))
    }

    /// Selects an Apple display (message 13). `None` selects all displays.
    pub async fn select_display(&self, display_id: Option<u32>) -> Result<(), SessionError> {
        if !self.apple_session {
            return Err(SessionError::Protocol(
                "display selection requires an Apple session",
            ));
        }
        self.send(apple_file_transfer::select_display_message(display_id).to_vec())
            .await?;
        if let Ok(mut displays) = self.displays.lock() {
            displays.selected = display_id;
        }
        Ok(())
    }

    pub async fn request_refresh(&self) -> Result<(), SessionError> {
        let requests = self.frame_requests.lock().await;
        let size = self.size().ok_or(SessionError::Closed)?;
        if requests.paused {
            return Ok(());
        }
        self.send(requests.request(false, size).to_vec()).await
    }

    /// Allocates the next Apple file transfer handle.
    pub fn next_transfer_handle(&self) -> u32 {
        self.transfer_handle.fetch_add(1, Ordering::Relaxed)
    }

    /// Announces a drag-in with local file URLs (message 32). The server
    /// answers with an [`Event::UploadRequest`] carrying the destination
    /// folder and the same handle.
    pub async fn announce_upload(
        &self,
        handle: u32,
        file_urls: &[String],
    ) -> Result<(), SessionError> {
        let urls: Vec<&str> = file_urls.iter().map(String::as_str).collect();
        self.send(apple_file_transfer::drag_in_message(handle, &urls))
            .await?;
        // macOS Screen Sharing completes the drag-in when the pointer performs
        // a drop over the session; without it the server never sends the
        // upload request (0x1E). Apple sessions carry the pointer encrypted.
        if self.apple_session && self.input_key.is_some() {
            self.ensure_apple_client_version().await?;
            let (width, height) = self.size().ok_or(SessionError::Closed)?;
            // Virtual desktops often open with a window covering the centre.
            // Aim near the lower left, clear of the Dock and menu bar. The
            // server must still supply the actual destination before upload.
            let (x, y) = if self.encrypted_media {
                (width / 10, height - height / 5)
            } else {
                (width / 2, height / 2)
            };
            self.send_pointer(0, x, y).await?;
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            for offset in [0u16, 20, 40, 60] {
                let drop_x = x.saturating_add(offset).min(width.saturating_sub(1));
                self.send_pointer(1, drop_x, y).await?;
                tokio::time::sleep(std::time::Duration::from_millis(120)).await;
            }
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let drop_x = x.saturating_add(60).min(width.saturating_sub(1));
            self.send_pointer(0, drop_x, y).await?;
        }
        Ok(())
    }

    pub async fn upload_destination(&self, handle: u32, folder: &str) -> Result<(), SessionError> {
        self.send(apple_file_transfer::upload_destination(handle, folder).encode())
            .await
    }

    pub async fn upload_summary(
        &self,
        handle: u32,
        total_bytes: u64,
        files: u32,
        directories: u32,
    ) -> Result<(), SessionError> {
        self.send(
            apple_file_transfer::upload_summary(handle, total_bytes, files, directories).encode(),
        )
        .await
    }

    pub async fn upload_entry(
        &self,
        handle: u32,
        entry: &apple_file_transfer::Entry<'_>,
    ) -> Result<(), SessionError> {
        let container = apple_file_transfer::upload_entry(handle, entry)
            .map_err(|_| SessionError::Protocol("invalid file transfer entry"))?;
        self.send(container.encode()).await
    }

    pub async fn upload_data(&self, handle: u32, chunk: &[u8]) -> Result<(), SessionError> {
        let container = apple_file_transfer::upload_data(handle, chunk)
            .map_err(|_| SessionError::Protocol("file transfer chunk too large"))?;
        self.send(container.encode()).await
    }

    pub async fn upload_complete(&self, handle: u32) -> Result<(), SessionError> {
        self.send(apple_file_transfer::upload_complete(handle).encode())
            .await
    }

    pub async fn cancel_transfer(&self, handle: u32) -> Result<(), SessionError> {
        let result = self
            .send(apple_file_transfer::transfer_cancel(handle).encode())
            .await;
        if let Ok(mut downloads) = self.downloads.lock() {
            downloads.remove(&handle);
        }
        result
    }

    /// Requests `path` from the server and writes the received tree below
    /// `root`. Progress and completion arrive as events; `handle` must be
    /// unique per concurrent download.
    pub async fn start_download(
        &self,
        handle: u32,
        path: &str,
        root: PathBuf,
    ) -> Result<(), SessionError> {
        {
            let mut downloads = self
                .downloads
                .lock()
                .map_err(|_| SessionError::Protocol("download lock poisoned"))?;
            downloads.insert(handle, DownloadTransfer::new(root));
        }
        if let Err(error) = self.request_download(handle, path).await {
            if let Ok(mut downloads) = self.downloads.lock() {
                downloads.remove(&handle);
            }
            return Err(error);
        }
        Ok(())
    }

    /// Starts a drag-out sequence (message `0x0E`) and asks the server for its
    /// drag pasteboard. The server answers asynchronously with an
    /// [`Event::DragOutInfo`]. Returns the handle used; a transfer handle is
    /// allocated when `handle` is `None`.
    pub async fn begin_drag_out(&self, handle: Option<u32>) -> Result<u32, SessionError> {
        let handle = handle.unwrap_or_else(|| self.next_transfer_handle());
        self.send(apple_file_transfer::drag_out_start(handle))
            .await?;
        Ok(handle)
    }

    /// Starts a drag-out sequence with an explicit handle.
    pub async fn start_drag_out(&self, handle: u32) -> Result<(), SessionError> {
        self.begin_drag_out(Some(handle)).await.map(|_| ())
    }

    pub async fn request_download(&self, handle: u32, path: &str) -> Result<(), SessionError> {
        self.send(apple_file_transfer::download_request(handle, path).encode())
            .await
    }

    #[cfg(feature = "portable-media")]
    pub(crate) async fn resize_hp(
        &self,
        mode: rfb_proto::apple_display::DisplayMode,
        dynamic_resolution: bool,
    ) -> Result<(), SessionError> {
        let display = rfb_proto::apple_display::SingleSdrDisplay {
            modes: &[mode],
            dynamic_resolution,
        };
        self.send(
            display
                .encode()
                .ok_or(SessionError::InvalidInput("invalid size"))?,
        )
        .await
    }
    async fn send(&self, bytes: Vec<u8>) -> Result<(), SessionError> {
        self.commands
            .send(WriteCommand::Bytes(bytes))
            .await
            .map_err(|_| SessionError::Closed)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.reader.abort();
        self.writer.abort();
    }
}

async fn writer_task<W>(
    mut write: W,
    mut commands: mpsc::Receiver<WriteCommand>,
    traffic: rfb_io::traffic::Traffic,
    mut cipher: Option<Box<crate::apple_media::record::Direction>>,
) where
    W: AsyncWrite + Unpin,
{
    while let Some(WriteCommand::Bytes(bytes)) = commands.recv().await {
        let record;
        let payload = if let Some(tx) = &mut cipher {
            let Ok(sealed) = tx.seal(&bytes) else { break };
            record = sealed;
            record.as_slice()
        } else {
            bytes.as_slice()
        };
        if write.write_all(payload).await.is_err() {
            break;
        }
        traffic.send(payload.len());
    }
    let _ = write.shutdown().await;
}

/// Keep ordinary VNC on its original concrete reader, without an extra
/// heap allocation or a dynamic dispatch per read.
enum MediaReader<R> {
    Plain(R),
    Encrypted(Box<crate::apple_media::record::Reader<R>>),
}
impl<R: AsyncRead + Unpin> AsyncRead for MediaReader<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(r) => Pin::new(r).poll_read(cx, out),
            Self::Encrypted(r) => Pin::new(r).poll_read(cx, out),
        }
    }
}

struct CountingReader<R> {
    inner: R,
    counter: Arc<AtomicU64>,
    // Successful bytes since the last transport read that had to wait.
    ready_bytes: Arc<AtomicU64>,
}

impl<R: AsyncRead + Unpin> AsyncRead for CountingReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.as_mut().get_mut();
        let before = buf.filled().len();
        let result = Pin::new(&mut this.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &result {
            let read = buf.filled().len().saturating_sub(before);
            this.counter.fetch_add(read as u64, Ordering::Relaxed);
            this.ready_bytes.fetch_add(read as u64, Ordering::Relaxed);
        } else if result.is_pending() {
            this.ready_bytes.store(0, Ordering::Relaxed);
        }
        result
    }
}

struct ReaderState {
    apple_session: bool,
    dct_selection: DctSelection,
    apple_cursors: AppleCursorCache,
    buffer: BytesMut,
    decoder: Decoder,
    framebuffer: Arc<Mutex<Framebuffer>>,
    displays: Arc<Mutex<DisplayState>>,
    pixel_format: PixelFormat,
    dct: Option<rfb_codec::apple_dct::AdaptiveDctDecoder>,
    dct_active: bool,
    // Standard encodings can write pixels outside the DCT backing store.
    dct_needs_seed: bool,
    dct_failed: bool,
    diagnostics: Arc<DiagnosticCounters>,
    full_refresh: bool,
    refresh_on_first_layout: bool,
    refresh_on_first_tables: bool,
    apple_layout_received: bool,
    downloads: Arc<Mutex<HashMap<u32, DownloadTransfer>>>,
    commands: mpsc::Sender<WriteCommand>,
    clipboard: Arc<Mutex<ClipboardState>>,
    apple_media_control: broadcast::Sender<Vec<u8>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DctStartup {
    FirstFrame,
    FallbackFrame,
    Retry,
    Done,
}

#[derive(Default)]
struct DctPayloadProgress {
    retry_deadline: Mutex<Option<tokio::time::Instant>>,
}

impl DctPayloadProgress {
    fn received_bytes(&self) {
        *self.retry_deadline.lock().expect("DCT progress lock") =
            Some(tokio::time::Instant::now() + APPLE_DCT_STARTUP_TIMEOUT);
    }

    fn deadline(&self) -> Option<tokio::time::Instant> {
        *self.retry_deadline.lock().expect("DCT progress lock")
    }

    fn reset(&self) {
        *self.retry_deadline.lock().expect("DCT progress lock") = None;
    }
}

#[allow(clippy::too_many_arguments)]
async fn reader_task<R>(
    mut read: R,
    commands: mpsc::Sender<WriteCommand>,
    framebuffer: Arc<Mutex<Framebuffer>>,
    events: mpsc::Sender<Event>,
    width: u16,
    height: u16,
    name: String,
    frame_interval: std::time::Duration,
    frame_requests: Arc<AsyncMutex<FrameRequests>>,
    mut mode_changes: mpsc::Receiver<FrameCommand>,
    dct_selection: DctSelection,
    displays: Arc<Mutex<DisplayState>>,
    apple_session: bool,
    adaptive_dct: bool,
    bytes_read: Arc<AtomicU64>,
    ready_bytes: Arc<AtomicU64>,
    automatic_frame_updates: bool,
    diagnostics: Arc<DiagnosticCounters>,
    downloads: Arc<Mutex<HashMap<u32, DownloadTransfer>>>,
    clipboard: Arc<Mutex<ClipboardState>>,
    apple_media_control: broadcast::Sender<Vec<u8>>,
) where
    R: AsyncRead + Unpin,
{
    if events
        .send(Event::Connected {
            width,
            height,
            name,
        })
        .await
        .is_err()
    {
        return;
    }

    let dct_startup_deadline = tokio::time::sleep(APPLE_DCT_STARTUP_TIMEOUT);
    tokio::pin!(dct_startup_deadline);
    let mut dct_startup = if frame_requests.lock().await.offer_dct {
        DctStartup::FirstFrame
    } else {
        DctStartup::Done
    };
    let dct_payload_progress = DctPayloadProgress::default();
    let transport = diagnostics.clone();
    let mut state = ReaderState {
        apple_session,
        dct_selection,
        apple_cursors: AppleCursorCache::default(),
        buffer: BytesMut::with_capacity(READ_CHUNK),
        decoder: Decoder::new(),
        framebuffer: framebuffer.clone(),
        displays,
        pixel_format: PixelFormat::bgra8888(),
        dct: None,
        dct_active: adaptive_dct,
        dct_needs_seed: false,
        dct_failed: false,
        diagnostics,
        full_refresh: false,
        refresh_on_first_layout: apple_session,
        refresh_on_first_tables: adaptive_dct,
        apple_layout_received: false,
        downloads,
        commands: commands.clone(),
        clipboard,
        apple_media_control,
    };
    let mut sequence = 0u64;
    let mut last_request: Option<std::time::Instant> = None;
    let mut last_request_size = (width, height);
    let mut pull_bootstrapped = false;
    let mut deferred_pull = false;
    let mut pull_recovery: Option<ApplePullRecovery> = None;
    let mut last_bytes = bytes_read.load(Ordering::Relaxed);
    let mut automatic = AutomaticFrames::new(automatic_frame_updates, tokio::time::Instant::now());
    let mut automatic_target = None;
    let mut apple_backlog = AppleBacklog::default();
    let mut backlog_tick = tokio::time::interval(BACKLOG_INTERVAL);
    backlog_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut continuous_pressure = None;
    let mut continuous_stop_deadline = None;
    let mut continuous_can_drain = true;

    let pixel_update_in_flight = AtomicBool::new(false);
    let mut transfer_sample_bytes = last_bytes;
    let transfer_check_deadline = tokio::time::sleep(APPLE_AUTO_TRANSFER_CHECK);
    tokio::pin!(transfer_check_deadline);

    let auto_update_deadline = tokio::time::sleep(APPLE_UPDATE_REARM_INTERVAL);
    tokio::pin!(auto_update_deadline);
    let mut auto_update_armed = false;
    let mut updates_paused = false;
    let mut pull = apple_session
        && frame_requests.lock().await.apple_frame_updates == AppleFrameUpdateMode::OnDemand;
    let pull_retry_interval = APPLE_PULL_RETRY_INTERVAL.max(frame_interval);
    let pull_retry_deadline = tokio::time::sleep(pull_retry_interval);
    tokio::pin!(pull_retry_deadline);

    'read: loop {
        let previous_sequence = sequence;
        let previous_bytes = bytes_read.load(Ordering::Relaxed);
        let message = {
            let dct_progress = matches!(dct_startup, DctStartup::FirstFrame | DctStartup::Retry)
                .then_some(&dct_payload_progress);
            // Keep tracking across the read in which Auto switches to live.
            let watch_transfer = apple_session && (automatic.is_enabled() || !pull);
            if watch_transfer {
                pixel_update_in_flight.store(false, Ordering::Relaxed);
            }
            let has_frame = sequence > 0;
            let bytes_at_boundary = state
                .buffer
                .is_empty()
                .then(|| bytes_read.load(Ordering::Relaxed));
            let buffered_at_boundary = state.buffer.len() as u64;
            let progress_area = pull_recovery.as_ref().map(|recovery| recovery.area);
            let receive = read_message(
                &mut read,
                &mut state,
                &events,
                &mut sequence,
                progress_area,
                dct_progress,
                watch_transfer.then_some(&pixel_update_in_flight),
            );
            tokio::pin!(receive);
            // Keep polling the same read after a timer fires. It may have
            // already consumed part of an update.
            loop {
                tokio::select! {
                    message = &mut receive => break message,
                    Some(change) = async {
                        if let Some(mode) = automatic_target.take() {
                            // An explicit mode selection takes priority over this recommendation.
                            return Some(mode_changes.try_recv().unwrap_or(FrameCommand::Mode(FrameUpdateChange {
                                mode,
                                automatic: true,
                                applied: None,
                            })));
                        }
                        mode_changes.recv().await
                    } => {
                        let mut requests = frame_requests.lock().await;
                        let change = match change {
                            FrameCommand::Mode(change) => change,
                            FrameCommand::Pause(paused, applied) => {
                                if paused == updates_paused {
                                    let _ = applied.send(());
                                    continue;
                                }
                                let size = {
                                    let fb = framebuffer.lock().expect("framebuffer lock");
                                    (fb.width(), fb.height())
                                };
                                let packet = requests.pause_packet(paused, size, has_frame);
                                if !packet.is_empty() && commands.send(WriteCommand::Bytes(packet)).await.is_err() {
                                    break 'read;
                                }
                                updates_paused = paused;
                                continuous_stop_deadline = None;
                                continuous_pressure = None;
                                apple_backlog = AppleBacklog::default();
                                deferred_pull = false;
                                pull_recovery = None;
                                if !paused {
                                    let now = tokio::time::Instant::now();
                                    automatic = AutomaticFrames::new(automatic.is_enabled(), now);
                                    backlog_tick.reset();
                                    auto_update_armed = requests.apple_auto_update;
                                    pull_bootstrapped = pull && has_frame;
                                    last_request = Some(std::time::Instant::now());
                                    last_request_size = size;
                                    transfer_sample_bytes = bytes_read.load(Ordering::Relaxed);
                                    transfer_check_deadline.as_mut().reset(now + APPLE_AUTO_TRANSFER_CHECK);
                                    dct_startup_deadline.as_mut().reset(now + APPLE_DCT_STARTUP_TIMEOUT);
                                    auto_update_deadline.as_mut().reset(now + APPLE_UPDATE_REARM_INTERVAL);
                                    pull_retry_deadline.as_mut().reset(now + pull_retry_interval);
                                }
                                // Negotiation and explicit mode changes can arrive while paused.
                                let notify = !paused && (auto_update_armed || requests.continuous != ContinuousState::Unconfirmed);
                                let live = (auto_update_armed && !pull) || requests.continuous == ContinuousState::Live;
                                drop(requests);
                                let _ = applied.send(());
                                if notify && events.send(Event::ContinuousUpdates { live }).await.is_err() {
                                    break 'read;
                                }
                                continue;
                            }
                        };
                        continuous_pressure = None;
                        if change.applied.is_some() {
                            automatic = AutomaticFrames::new(change.automatic, tokio::time::Instant::now());
                        }
                        if updates_paused {
                            requests.apple_frame_updates = change.mode;
                            pull = apple_session && change.mode == AppleFrameUpdateMode::OnDemand;
                            if let Some(applied) = change.applied { let _ = applied.send(()); }
                            continue;
                        }
                        if !apple_session {
                            requests.apple_frame_updates = change.mode;
                            let size = {
                                let framebuffer = framebuffer.lock().expect("framebuffer lock");
                                (framebuffer.width(), framebuffer.height())
                            };
                            let target_live = change.mode == AppleFrameUpdateMode::ServerDriven;
                            if requests.continuous == ContinuousState::Pull && target_live && has_frame {
                                let packet = continuous_update_request(true, requests.area(size));
                                if commands.send(WriteCommand::Bytes(packet.to_vec())).await.is_err() {
                                    break 'read;
                                }
                                requests.continuous = ContinuousState::Live;
                                last_request_size = size;
                                drop(requests);
                                if let Some(applied) = change.applied { let _ = applied.send(()); }
                                if events.send(Event::ContinuousUpdates { live: true }).await.is_err() {
                                    break 'read;
                                }
                            } else {
                                if requests.continuous == ContinuousState::Live && !target_live {
                                    let packet = continuous_update_request(false, requests.area(size));
                                    if commands.send(WriteCommand::Bytes(packet.to_vec())).await.is_err() {
                                        break 'read;
                                    }
                                    requests.continuous = ContinuousState::Stopping;
                                }
                                if let Some(applied) = change.applied { let _ = applied.send(()); }
                            }
                            continue;
                        }
                        let changed = change.mode != requests.apple_frame_updates
                            || (change.automatic && (requests.apple_draining || requests.live_pacing.interval_us() != 0));
                        if changed {
                            apple_backlog = AppleBacklog::default();
                            requests.apple_draining = false;
                            requests.live_pacing = LivePacing::default();
                            requests.apple_frame_updates = change.mode;
                            pull = change.mode == AppleFrameUpdateMode::OnDemand;
                            automatic.clear_transfer_pressure();
                            transfer_sample_bytes = bytes_read.load(Ordering::Relaxed);
                            transfer_check_deadline.as_mut().reset(
                                tokio::time::Instant::now() + APPLE_AUTO_TRANSFER_CHECK,
                            );
                            pull_bootstrapped = pull && has_frame;
                            deferred_pull = false;
                            pull_recovery = None;
                            if auto_update_armed {
                                let size = {
                                    let framebuffer = framebuffer.lock().expect("framebuffer lock");
                                    (framebuffer.width(), framebuffer.height())
                                };
                                let mut packet = requests.apple_auto_request(requests.area(size)).to_vec();
                                let drain_current_update = pull && (buffered_at_boundary > 0
                                    || transport.pending_tcp_bytes().unwrap_or_default() > 0
                                    || (watch_transfer
                                        && pixel_update_in_flight.load(Ordering::Relaxed)));
                                deferred_pull = drain_current_update;
                                if !drain_current_update {
                                    packet.extend_from_slice(&requests.request(false, size));
                                    last_request = Some(std::time::Instant::now());
                                    last_request_size = size;
                                }
                                // Disable pixel push immediately. For a pressure-driven
                                // downgrade, the current read will request the next
                                // incremental update after its in-flight pixels finish.
                                if commands.send(WriteCommand::Bytes(packet)).await.is_err() {
                                    break 'read;
                                }
                                auto_update_deadline.as_mut().reset(
                                    tokio::time::Instant::now() + APPLE_UPDATE_REARM_INTERVAL,
                                );
                            }
                            pull_retry_deadline.as_mut().reset(
                                tokio::time::Instant::now() + pull_retry_interval,
                            );
                        }
                        drop(requests);
                        if let Some(applied) = change.applied { let _ = applied.send(()); }
                        if changed && auto_update_armed
                            && events.send(Event::ContinuousUpdates { live: !pull }).await.is_err()
                        {
                            break 'read;
                        }
                    }
                    _ = async {
                        if let Some(deadline) = continuous_stop_deadline {
                            tokio::time::sleep_until(deadline).await;
                        }
                    }, if continuous_stop_deadline.is_some() => {
                        let mut requests = frame_requests.lock().await;
                        // Some implementations advertise the extension yet omit the
                        // stop acknowledgement. Resume once and avoid further drains.
                        continuous_stop_deadline = None;
                        continuous_can_drain = false;
                        let size = {
                            let framebuffer = framebuffer.lock().expect("framebuffer lock");
                            (framebuffer.width(), framebuffer.height())
                        };
                        let live = requests.apple_frame_updates == AppleFrameUpdateMode::ServerDriven;
                        let packet = requests.resume_standard_updates(live, size);
                        if commands.send(WriteCommand::Bytes(packet.to_vec())).await.is_err() {
                            break 'read;
                        }
                        drop(requests);
                        if !live && events.send(Event::ContinuousUpdates { live: false }).await.is_err() {
                            break 'read;
                        }
                    }
                    _ = backlog_tick.tick(), if !updates_paused && apple_session && auto_update_armed && !pull => {
                        // A partial message already being read is not a backlog.
                        // The decoder may have consumed its input buffer since the
                        // last boundary. Never keep counting that stale snapshot.
                        let queued = transport.pending_tcp_bytes().unwrap_or_default();
                        let waiting = EVENT_CHANNEL_CAPACITY - events.capacity();
                        let mut requests = frame_requests.lock().await;
                        let now = tokio::time::Instant::now();
                        let transition = apple_backlog.observe(
                            now,
                            bytes_read.load(Ordering::Relaxed),
                            queued,
                            waiting,
                            requests.apple_draining,
                        );
                        if automatic.is_enabled() {
                            if transition && automatic_target.is_none() {
                                automatic_target = automatic.demote_for_backlog(tokio::time::Instant::now());
                            }
                            continue;
                        }
                        // Keep the user's live preference and the cursor subscription.
                        // Apple sends no stop acknowledgement. Resume only at low water.
                        let pace_changed = !requests.apple_draining
                            && requests.live_pacing.update(now, &apple_backlog, queued, waiting, transition);
                        if !transition && !pace_changed {
                            continue;
                        }
                        if transition {
                            requests.apple_draining = !requests.apple_draining;
                        }
                        let size = {
                            let fb = framebuffer.lock().expect("framebuffer lock");
                            (fb.width(), fb.height())
                        };
                        let mut packet = requests.apple_auto_request(requests.area(size)).to_vec();
                        if requests.apple_draining {
                            transport.live_pause_count.fetch_add(1, Ordering::Relaxed);
                        } else if transition {
                            packet.extend_from_slice(&requests.request(true, size));
                        }
                        if commands.send(WriteCommand::Bytes(packet)).await.is_err() {
                            break 'read;
                        }
                    }
                    _ = &mut transfer_check_deadline,
                        if !updates_paused && watch_transfer && auto_update_armed && !pull
                            && automatic.is_enabled() && automatic_target.is_none() =>
                    {
                        let now = tokio::time::Instant::now();
                        let received = bytes_read.load(Ordering::Relaxed);
                        let pressured = pixel_update_in_flight.load(Ordering::Relaxed)
                            && received.saturating_sub(transfer_sample_bytes) >= APPLE_AUTO_TRANSFER_MIN_BYTES;
                        transfer_sample_bytes = received;
                        automatic_target = automatic.observe_transfer_pressure(now, pressured);
                        transfer_check_deadline.as_mut().reset(now + APPLE_AUTO_TRANSFER_CHECK);
                    }
                    _ = &mut dct_startup_deadline,
                        if !updates_paused && matches!(dct_startup, DctStartup::FirstFrame | DctStartup::Retry) =>
                    {
                        if let Some(deadline) = dct_payload_progress.deadline()
                            && deadline > tokio::time::Instant::now()
                        {
                            // Defer fallback while the first DCT base is arriving,
                            // but keep a deadline for a payload that stops mid-rectangle.
                            dct_startup_deadline.as_mut().reset(deadline);
                            continue;
                        }
                        let mut requests = frame_requests.lock().await;
                        let first_attempt = dct_startup == DctStartup::FirstFrame;
                        dct_startup = DctStartup::Done;
                        if requests.offer_dct {
                            if first_attempt {
                                requests.adaptive_dct_available = false;
                                dct_startup = DctStartup::FallbackFrame;
                            }
                            requests.offer_dct = false;
                            let size = {
                                let framebuffer = framebuffer.lock().expect("framebuffer lock");
                                (framebuffer.width(), framebuffer.height())
                            };
                            let mut packet =
                                set_encodings(&requests.advertised_encodings(requests.level, false));
                            packet.extend_from_slice(&requests.request(false, size));
                            if commands.send(WriteCommand::Bytes(packet)).await.is_err() {
                                break 'read;
                            }
                        }
                    }
                    _ = &mut auto_update_deadline, if !updates_paused && auto_update_armed => {
                        let requests = frame_requests.lock().await;
                        let size = {
                            let framebuffer = framebuffer.lock().expect("framebuffer lock");
                            (framebuffer.width(), framebuffer.height())
                        };
                        let packet = requests.apple_auto_request(requests.area(size)).to_vec();
                        if commands.send(WriteCommand::Bytes(packet)).await.is_err() {
                            break 'read;
                        }
                        auto_update_deadline.as_mut().reset(
                            tokio::time::Instant::now() + APPLE_UPDATE_REARM_INTERVAL,
                        );
                    }
                    _ = &mut pull_retry_deadline, if !updates_paused && pull_bootstrapped => {
                        // Only renew a request while idle at the message boundary.
                        // Receiving a partial update must not build a queue of pulls.
                        if bytes_at_boundary == Some(bytes_read.load(Ordering::Relaxed))
                            && transport.pending_tcp_bytes().unwrap_or_default() == 0 {
                            let requests = frame_requests.lock().await;
                            let size = {
                                let framebuffer = framebuffer.lock().expect("framebuffer lock");
                                (framebuffer.width(), framebuffer.height())
                            };
                            let now = tokio::time::Instant::now();
                            deferred_pull = false;
                            let recovery =
                                ApplePullRecovery::track(&mut pull_recovery, requests.area(size), now);
                            let packet = requests.request(recovery.incremental_retry(now, &framebuffer), size).to_vec();
                            if commands.send(WriteCommand::Bytes(packet)).await.is_err() {
                                break 'read;
                            }
                            last_request = Some(std::time::Instant::now());
                            last_request_size = size;
                        }
                        pull_retry_deadline.as_mut().reset(
                            tokio::time::Instant::now() + pull_retry_interval,
                        );
                    }
                }
            }
        };
        match message {
            Ok(ServerMessage::EndOfContinuousUpdates) => {
                let mut requests = frame_requests.lock().await;
                if !requests.offer_continuous {
                    continue;
                }
                if updates_paused {
                    requests.continuous = ContinuousState::Pull;
                    continue;
                }
                let stopped = requests.continuous == ContinuousState::Stopping;
                let draining = requests.continuous == ContinuousState::Draining;
                if !stopped && !draining && requests.continuous != ContinuousState::Unconfirmed {
                    continue;
                }
                let Some(size) = state.size() else { break };
                let live = sequence > 0
                    && requests.apple_frame_updates == AppleFrameUpdateMode::ServerDriven;
                if draining {
                    continuous_stop_deadline = None;
                    ready_bytes.store(0, Ordering::Relaxed);
                }
                let packet = if live || stopped || draining {
                    Some(requests.resume_standard_updates(live, size))
                } else {
                    requests.continuous = ContinuousState::Pull;
                    None
                };
                if let Some(packet) = packet
                    && commands
                        .send(WriteCommand::Bytes(packet.to_vec()))
                        .await
                        .is_err()
                {
                    break;
                }
                if (!draining || !live)
                    && events
                        .send(Event::ContinuousUpdates { live })
                        .await
                        .is_err()
                {
                    break;
                }
            }
            Ok(message) => {
                let first_frame = previous_sequence == 0 && sequence > 0;
                if apple_session && automatic.is_enabled() && sequence != previous_sequence {
                    automatic.clear_transfer_pressure();
                }
                if !state.dct_active
                    || (dct_startup == DctStartup::FirstFrame && first_frame)
                    || (dct_startup == DctStartup::Retry
                        && matches!(message, ServerMessage::Framebuffer { dct_base: true, .. }))
                {
                    dct_startup = DctStartup::Done;
                }
                if updates_paused {
                    // In-flight frames still update the decoder and framebuffer.
                    // No automatic policy samples or follow-up requests until resume.
                    continue;
                }
                let unread = if pull {
                    transport.pending_tcp_bytes().unwrap_or_default()
                } else {
                    0
                };
                let queued = pull && (!state.buffer.is_empty() || unread > 0);
                if sequence != previous_sequence {
                    if let ServerMessage::Framebuffer {
                        pull_progress: true,
                        ..
                    } = message
                        && let Some(recovery) = &mut pull_recovery
                    {
                        recovery.observe_pixels(tokio::time::Instant::now(), &framebuffer);
                    }
                    let bytes = bytes_read
                        .load(Ordering::Relaxed)
                        .saturating_sub(previous_bytes);
                    let ahead = ready_bytes.load(Ordering::Relaxed).saturating_sub(bytes);
                    let pressured = unread >= READ_CHUNK as u64
                        || state.buffer.len() >= READ_CHUNK
                        || ahead >= (READ_CHUNK * 2) as u64
                        || events.capacity() <= EVENT_CHANNEL_CAPACITY - 4;
                    let auto_sample = automatic.is_enabled()
                        && (message != ServerMessage::CursorOrRefinementOnly || !pull)
                        && automatic_target.is_none()
                        && (!apple_session || !pull || dct_startup == DctStartup::Done)
                        && bytes >= 1_024;
                    let manual_standard =
                        !automatic.is_enabled() && !apple_session && continuous_can_drain;
                    if auto_sample || manual_standard {
                        let mut requests = frame_requests.lock().await;
                        if auto_sample {
                            let mode = if auto_update_armed {
                                Some(requests.apple_frame_updates)
                            } else {
                                match requests.continuous {
                                    ContinuousState::Pull => Some(AppleFrameUpdateMode::OnDemand),
                                    ContinuousState::Live => {
                                        Some(AppleFrameUpdateMode::ServerDriven)
                                    }
                                    _ => None,
                                }
                            };
                            if let Some(mode) = mode {
                                automatic_target =
                                    automatic.observe(tokio::time::Instant::now(), mode, pressured);
                            }
                        } else if requests.continuous == ContinuousState::Live && pressured {
                            let now = tokio::time::Instant::now();
                            let (start, latest) = continuous_pressure.get_or_insert((now, now));
                            if now.duration_since(*latest) > CONTINUOUS_MAX_SAMPLE_GAP {
                                *start = now;
                            }
                            *latest = now;
                            if now.duration_since(*start) >= CONTINUOUS_PRESSURE_WINDOW {
                                let Some(size) = state.size() else { break };
                                let pause = continuous_update_request(false, requests.area(size));
                                if commands
                                    .send(WriteCommand::Bytes(pause.to_vec()))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                                requests.continuous = ContinuousState::Draining;
                                state
                                    .diagnostics
                                    .live_pause_count
                                    .fetch_add(1, Ordering::Relaxed);
                                continuous_pressure = None;
                                continuous_stop_deadline = Some(now + CONTINUOUS_STOP_TIMEOUT);
                            }
                        } else {
                            continuous_pressure = None;
                        }
                    }
                }
                // A bell, cursor or refinement can be the last buffered message.
                if (deferred_pull && !queued)
                    || (message != ServerMessage::Other
                        && !(pull_bootstrapped && message == ServerMessage::CursorOrRefinementOnly))
                {
                    let standard_pull =
                        frame_requests.lock().await.continuous != ContinuousState::Live;
                    // Buffered updates are already in flight. Drain them at decoder
                    // speed and issue one pull at the tail, not one per stale frame.
                    let defer_pull = pull && pull_bootstrapped && queued;
                    if !defer_pull
                        && (!auto_update_armed || pull)
                        && standard_pull
                        && !frame_interval.is_zero()
                        && let Some(last) = last_request
                    {
                        let elapsed = last.elapsed();
                        if elapsed < frame_interval {
                            tokio::time::sleep(frame_interval - elapsed).await;
                        }
                    }
                    let mut requests = frame_requests.lock().await;
                    let Some(size) = state.size() else { break };
                    let now = std::time::Instant::now();
                    let total_bytes = bytes_read.load(Ordering::Relaxed);
                    let update_bytes = total_bytes.saturating_sub(last_bytes);
                    last_bytes = total_bytes;
                    let mut changed = false;
                    // A timeout did not invalidate the decoder. Once the fallback
                    // produces pixels, make one automatic retry at high quality.
                    let mut retry_dct = false;
                    if first_frame && state.dct_active {
                        requests.adaptive_dct_available = true;
                        if dct_startup == DctStartup::FallbackFrame {
                            dct_startup = DctStartup::Done;
                            if requests.level == 9 && !requests.offer_dct {
                                requests.offer_dct = true;
                                retry_dct = true;
                                changed = true;
                                dct_startup = DctStartup::Retry;
                                dct_payload_progress.reset();
                                dct_startup_deadline
                                    .as_mut()
                                    .reset(tokio::time::Instant::now() + APPLE_DCT_STARTUP_TIMEOUT);
                            }
                        }
                    }
                    if std::mem::take(&mut state.dct_failed) {
                        requests.adaptive_dct_available = false;
                        changed = std::mem::replace(&mut requests.offer_dct, false);
                    }
                    if let Some(level) = requests
                        .adaptive
                        .as_mut()
                        .and_then(|adaptive| adaptive.observe(now, update_bytes))
                    {
                        requests.level = level;
                        changed = true;
                    }
                    let mut packet = if changed {
                        set_encodings(
                            &requests.advertised_encodings(requests.level, requests.offer_dct),
                        )
                    } else {
                        Vec::new()
                    };
                    let apple_layout = std::mem::take(&mut state.apple_layout_received);
                    let start_auto = !auto_update_armed && requests.local_cursor && sequence > 0;
                    let arm_auto = start_auto || (auto_update_armed && (apple_layout || changed));
                    // The first Apple update may cover only part of the screen.
                    // Refresh the full viewport once, and again if its size changes.
                    let pull_refresh =
                        pull && ((!pull_bootstrapped && sequence > 0) || size != last_request_size);
                    pull_bootstrapped |= pull && sequence > 0;
                    let full_refresh = std::mem::take(&mut state.full_refresh)
                        || arm_auto
                        || pull_refresh
                        || retry_dct;
                    let start_continuous = sequence > 0
                        && requests.continuous == ContinuousState::Pull
                        && requests.apple_frame_updates == AppleFrameUpdateMode::ServerDriven;
                    let standard_live =
                        start_continuous || requests.continuous == ContinuousState::Live;
                    if start_continuous || (standard_live && size != last_request_size) {
                        packet.extend_from_slice(&continuous_update_request(
                            true,
                            requests.area(size),
                        ));
                        last_request_size = size;
                    }
                    let request_pixels = full_refresh
                        || (pull && !defer_pull)
                        || (!auto_update_armed
                            && !standard_live
                            && !matches!(
                                requests.continuous,
                                ContinuousState::Stopping | ContinuousState::Draining
                            ));
                    deferred_pull = defer_pull && !request_pixels;
                    if request_pixels {
                        packet.extend_from_slice(&requests.request(!full_refresh, size));
                    }
                    if arm_auto {
                        packet.extend_from_slice(&requests.apple_auto_request(requests.area(size)));
                    }
                    if !packet.is_empty()
                        && commands.send(WriteCommand::Bytes(packet)).await.is_err()
                    {
                        break;
                    }
                    if request_pixels {
                        last_request = Some(std::time::Instant::now());
                        last_request_size = size;
                        if pull {
                            let now = tokio::time::Instant::now();
                            if full_refresh {
                                pull_recovery = None;
                            } else {
                                ApplePullRecovery::track(
                                    &mut pull_recovery,
                                    requests.area(size),
                                    now,
                                );
                            }
                            pull_retry_deadline
                                .as_mut()
                                .reset(now + pull_retry_interval);
                        }
                    }
                    if arm_auto {
                        auto_update_armed = true;
                        requests.apple_auto_update = true;
                        auto_update_deadline
                            .as_mut()
                            .reset(tokio::time::Instant::now() + APPLE_UPDATE_REARM_INTERVAL);
                    }
                    if start_continuous {
                        requests.continuous = ContinuousState::Live;
                        drop(requests);
                        if events
                            .send(Event::ContinuousUpdates { live: true })
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
            Err(SessionError::Closed) => {
                let _ = events
                    .send(Event::Disconnected {
                        kind: FailureKind::Closed,
                        reason: "connection closed".to_owned(),
                    })
                    .await;
                return;
            }
            Err(error) => {
                let kind = FailureKind::classify(&error);
                let _ = events
                    .send(Event::Disconnected {
                        kind,
                        reason: error.to_string(),
                    })
                    .await;
                return;
            }
        }
    }
}

impl ReaderState {
    fn received_clipboard(&self, text: &str) {
        let mut clipboard = self.clipboard.lock().expect("clipboard lock");
        clipboard.remote_changed(false);
        clipboard.extended.waiting_for_notify = false;
        if clipboard.sharing {
            clipboard.last_received = Some(text.to_owned());
        }
    }

    fn size(&self) -> Option<(u16, u16)> {
        let framebuffer = self.framebuffer.lock().ok()?;
        Some((framebuffer.width(), framebuffer.height()))
    }
}

#[derive(PartialEq, Eq)]
enum ServerMessage {
    Framebuffer { pull_progress: bool, dct_base: bool },
    CursorOrRefinementOnly,
    EndOfContinuousUpdates,
    Other,
}

async fn read_message<R>(
    read: &mut R,
    state: &mut ReaderState,
    events: &mpsc::Sender<Event>,
    sequence: &mut u64,
    progress_area: Option<Rect>,
    dct_progress: Option<&DctPayloadProgress>,
    pixel_update_in_flight: Option<&AtomicBool>,
) -> Result<ServerMessage, SessionError>
where
    R: AsyncRead + Unpin,
{
    fill_buffer(read, &mut state.buffer, 1).await?;
    let message_type = state.buffer[0];
    state.buffer.advance(1);

    match message_type {
        0 => {
            return handle_framebuffer_update(
                read,
                state,
                events,
                sequence,
                progress_area,
                dct_progress,
                pixel_update_in_flight,
            )
            .await;
        }
        1 => skip_colour_map(read, state).await?,
        2 => {
            events
                .send(Event::Bell)
                .await
                .map_err(|_| SessionError::Closed)?;
        }
        3 => handle_server_cut_text(read, state, events).await?,
        0x14 => {
            // macOS misc status: padding followed by big-endian u16
            // length, family and command. Command 2 is LocalPasteboardChanged.
            // The server sends only a notice; fetch the new text on demand.
            fill_buffer(read, &mut state.buffer, 7).await?;
            let status = state.buffer.split_to(7);
            if status[..] == [0, 0, 4, 0, 1, 0, 2] {
                let enabled =
                    state.apple_session && state.clipboard.lock().expect("clipboard lock").sharing;
                if enabled {
                    state
                        .commands
                        .send(WriteCommand::Bytes(apple_clipboard_request()))
                        .await
                        .map_err(|_| SessionError::Closed)?;
                }
            } else if status[..6] == [0, 4, 0, 4, 0, 1] {
                // Preserve the previous one-byte subtype layout separately.
                match status[6] {
                    2 => events
                        .send(Event::ClipboardRequest)
                        .await
                        .map_err(|_| SessionError::Closed)?,
                    // The server asks again for the last pasteboard (VNCKit
                    // replays its `savedPasteboard` and clears it).
                    3 => {
                        let replay = state
                            .clipboard
                            .lock()
                            .ok()
                            .and_then(|clipboard| clipboard.last_sent.clone());
                        if let Some(message) = replay {
                            state
                                .commands
                                .send(WriteCommand::Bytes(message))
                                .await
                                .map_err(|_| SessionError::Closed)?;
                        }
                    }
                    // 4, 0xB, 0xC are keepalive/debug notifications.
                    _ => {}
                }
            }
        }
        0x1e => handle_upload_request(read, state, events).await?,
        0x1f => {
            // Apple pasteboard: 16-byte header, compressed payload.
            fill_buffer(read, &mut state.buffer, 15).await?;
            let len = u32::from_be_bytes([
                state.buffer[11],
                state.buffer[12],
                state.buffer[13],
                state.buffer[14],
            ]) as usize;
            if len > MAX_TRANSFER_PAYLOAD {
                return Err(SessionError::Protocol("pasteboard payload too large"));
            }
            let mut message = Vec::with_capacity(16 + len);
            message.push(0x1f);
            message.extend_from_slice(&state.buffer[..15]);
            state.buffer.advance(15);
            fill_buffer(read, &mut state.buffer, len).await?;
            message.extend_from_slice(&state.buffer[..len]);
            state.buffer.advance(len);
            if let Ok(pasteboard) = apple_input::parse_server_pasteboard(&message)
                && let Some(text) = pasteboard.text
                && !text.is_empty()
            {
                state.received_clipboard(&text);
                events
                    .send(Event::Clipboard { text })
                    .await
                    .map_err(|_| SessionError::Closed)?;
            }
        }
        0x20 => handle_drag_info(read, state, events).await?,
        0x22 => handle_file_transfer(read, state, events).await?,
        150 => return Ok(ServerMessage::EndOfContinuousUpdates),
        248 => {
            // Fence requests contain at most 64 opaque bytes. Echo the
            // payload and honour the two block flags in stream order.
            fill_buffer(read, &mut state.buffer, 8).await?;
            let flags = u32::from_be_bytes(state.buffer[3..7].try_into().unwrap());
            let len = usize::from(state.buffer[7]);
            state.buffer.advance(8);
            if len > 64 {
                return Err(SessionError::Protocol("Fence payload too large"));
            }
            fill_buffer(read, &mut state.buffer, len).await?;
            let payload = state.buffer.split_to(len);
            if flags & 0x8000_0000 != 0 {
                let mut packet = vec![248, 0, 0, 0];
                packet.extend_from_slice(&(flags & 3).to_be_bytes());
                packet.push(len as u8);
                packet.extend_from_slice(&payload);
                state
                    .commands
                    .send(WriteCommand::Bytes(packet))
                    .await
                    .map_err(|_| SessionError::Closed)?;
            }
        }
        _ => return Err(SessionError::Protocol("unknown server message")),
    }

    Ok(ServerMessage::Other)
}

const APPLE_DISPLAY_RECORD_LEN: usize = 28;

async fn handle_upload_request<R>(
    read: &mut R,
    state: &mut ReaderState,
    events: &mpsc::Sender<Event>,
) -> Result<(), SessionError>
where
    R: AsyncRead + Unpin,
{
    fill_buffer(read, &mut state.buffer, 11).await?;
    let handle = u32::from_be_bytes([
        state.buffer[3],
        state.buffer[4],
        state.buffer[5],
        state.buffer[6],
    ]);
    let path_len = u32::from_be_bytes([
        state.buffer[7],
        state.buffer[8],
        state.buffer[9],
        state.buffer[10],
    ]) as usize;
    state.buffer.advance(11);
    if path_len > MAX_TRANSFER_PAYLOAD {
        return Err(SessionError::Protocol("file transfer path too long"));
    }
    fill_buffer(read, &mut state.buffer, path_len).await?;
    let path = std::str::from_utf8(&state.buffer[..path_len])
        .map_err(|_| SessionError::Protocol("invalid upload path"))?
        .to_string();
    state.buffer.advance(path_len);
    events
        .send(Event::UploadRequest { handle, path })
        .await
        .map_err(|_| SessionError::Closed)
}

async fn handle_drag_info<R>(
    read: &mut R,
    state: &mut ReaderState,
    events: &mpsc::Sender<Event>,
) -> Result<(), SessionError>
where
    R: AsyncRead + Unpin,
{
    fill_buffer(read, &mut state.buffer, 15).await?;
    let chunk_len = u32::from_be_bytes([
        state.buffer[11],
        state.buffer[12],
        state.buffer[13],
        state.buffer[14],
    ]) as usize;
    if chunk_len > MAX_TRANSFER_PAYLOAD {
        return Err(SessionError::Protocol("drag info payload too large"));
    }
    let mut message = Vec::with_capacity(16 + chunk_len);
    message.push(apple_file_transfer::MSG_DRAG_INFO);
    message.extend_from_slice(&state.buffer[..15]);
    state.buffer.advance(15);
    fill_buffer(read, &mut state.buffer, chunk_len).await?;
    message.extend_from_slice(&state.buffer[..chunk_len]);
    state.buffer.advance(chunk_len);
    // The complete notification has been consumed. If its pasteboard cannot
    // be decoded, finish the drag without files and keep reading the session.
    let handle = (&message[4..8]).get_u32();
    let files = apple_file_transfer::parse_drag_info(&message)
        .map(|(info, _)| apple_file_transfer::remote_files_from_pasteboard(&info.pasteboard))
        .unwrap_or_default();
    events
        .send(Event::DragOutInfo { handle, files })
        .await
        .map_err(|_| SessionError::Closed)
}

async fn handle_file_transfer<R>(
    read: &mut R,
    state: &mut ReaderState,
    events: &mpsc::Sender<Event>,
) -> Result<(), SessionError>
where
    R: AsyncRead + Unpin,
{
    fill_buffer(read, &mut state.buffer, 13).await?;
    let length = u32::from_be_bytes([
        state.buffer[1],
        state.buffer[2],
        state.buffer[3],
        state.buffer[4],
    ]) as usize;
    if length < 8 {
        return Err(SessionError::Protocol("invalid file transfer length"));
    }
    let payload_len = length - 8;
    if payload_len > MAX_TRANSFER_PAYLOAD {
        return Err(SessionError::Protocol("file transfer payload too large"));
    }
    let mut message = Vec::with_capacity(14 + payload_len);
    message.push(apple_file_transfer::MSG_FILE_TRANSFER);
    message.extend_from_slice(&state.buffer[..13]);
    state.buffer.advance(13);
    fill_buffer(read, &mut state.buffer, payload_len).await?;
    message.extend_from_slice(&state.buffer[..payload_len]);
    state.buffer.advance(payload_len);
    let (container, _) = apple_file_transfer::Container::parse(&message)
        .map_err(|_| SessionError::Protocol("invalid file transfer message"))?;

    let mut download_events = Vec::new();
    let mut consumed = false;
    {
        let mut downloads = state
            .downloads
            .lock()
            .map_err(|_| SessionError::Protocol("download lock poisoned"))?;
        let mut finished = false;
        if let Some(transfer) = downloads.get_mut(&container.handle) {
            consumed = true;
            match transfer.handle_message(container.subtype, container.handle, &container.payload) {
                Ok(AppleDownloadEvent::EntryStarted { path, .. })
                | Ok(AppleDownloadEvent::DataReceived { path, .. }) => {
                    download_events.push(Event::DownloadProgress {
                        handle: container.handle,
                        name: Some(path.display().to_string()),
                        bytes: transfer.bytes_received(),
                        total: transfer
                            .summary()
                            .map(|summary| summary.total_bytes)
                            .unwrap_or(0),
                    });
                }
                Ok(AppleDownloadEvent::Summary(_))
                | Ok(AppleDownloadEvent::SymlinkSkipped { .. }) => {}
                Ok(AppleDownloadEvent::Completed(stats)) => {
                    download_events.push(Event::DownloadComplete {
                        handle: container.handle,
                        files: stats.files,
                        directories: stats.directories,
                        bytes: stats.bytes_written,
                        error: None,
                    });
                    finished = true;
                }
                Ok(AppleDownloadEvent::Cancelled) => {
                    download_events.push(Event::DownloadComplete {
                        handle: container.handle,
                        files: 0,
                        directories: 0,
                        bytes: 0,
                        error: Some("cancelled".to_string()),
                    });
                    finished = true;
                }
                Err(error) => {
                    download_events.push(Event::DownloadComplete {
                        handle: container.handle,
                        files: 0,
                        directories: 0,
                        bytes: 0,
                        error: Some(error.to_string()),
                    });
                    finished = true;
                }
            }
        }
        if finished {
            downloads.remove(&container.handle);
        }
    }

    for event in download_events {
        events.send(event).await.map_err(|_| SessionError::Closed)?;
    }
    if consumed {
        return Ok(());
    }

    events
        .send(Event::FileTransfer {
            subtype: container.subtype,
            handle: container.handle,
            payload: container.payload,
        })
        .await
        .map_err(|_| SessionError::Closed)
}

async fn handle_framebuffer_update<R>(
    read: &mut R,
    state: &mut ReaderState,
    events: &mpsc::Sender<Event>,
    sequence: &mut u64,
    progress_area: Option<Rect>,
    dct_progress: Option<&DctPayloadProgress>,
    pixel_update_in_flight: Option<&AtomicBool>,
) -> Result<ServerMessage, SessionError>
where
    R: AsyncRead + Unpin,
{
    fill_buffer(read, &mut state.buffer, 3).await?;
    let rect_count = u16::from_be_bytes([state.buffer[1], state.buffer[2]]);
    state.buffer.advance(3);

    let mut damaged = Vec::with_capacity(usize::from(rect_count));
    let mut completed_backend: Option<DctProvider> = None;
    let mut resized = None;
    let mut layout = None;
    let collect_encodings = state.diagnostics.enabled.load(Ordering::Relaxed);
    let mut pixel_encodings = 0;
    let mut received_dct_tables = false;
    let mut dct_base = false;
    let mut pull_progress = false;
    let mut cursor_or_refinement_only = rect_count != 0;

    for _ in 0..rect_count {
        fill_buffer(read, &mut state.buffer, 12).await?;
        let x = u16::from_be_bytes([state.buffer[0], state.buffer[1]]);
        let y = u16::from_be_bytes([state.buffer[2], state.buffer[3]]);
        let width = u16::from_be_bytes([state.buffer[4], state.buffer[5]]);
        let height = u16::from_be_bytes([state.buffer[6], state.buffer[7]]);
        let encoding = i32::from_be_bytes([
            state.buffer[8],
            state.buffer[9],
            state.buffer[10],
            state.buffer[11],
        ]);
        state.buffer.advance(12);

        let encoding = Encoding::from_id(encoding);
        if encoding == Encoding::LastRect {
            break;
        }

        if state.apple_session && encoding == Encoding::AppleMediaControl {
            if (x, y, width, height) != (0, 0, 0, 0) {
                return Err(SessionError::Protocol(
                    "invalid Apple media control rectangle",
                ));
            }
            // The two-byte length excludes itself. The native client
            // requires at least six bytes of media control body.
            fill_buffer(read, &mut state.buffer, 2).await?;
            let body_len = usize::from(u16::from_be_bytes([state.buffer[0], state.buffer[1]]));
            if body_len < 6 {
                return Err(SessionError::Protocol("short Apple media control message"));
            }
            let payload_len = 2 + body_len;
            fill_buffer(read, &mut state.buffer, payload_len).await?;
            if state.apple_media_control.receiver_count() != 0 {
                let _ = state
                    .apple_media_control
                    .send(state.buffer[2..payload_len].to_vec());
            }
            state.buffer.advance(payload_len);
            if rect_count == 1 {
                return Ok(ServerMessage::Other);
            }
            continue;
        }

        cursor_or_refinement_only &= matches!(
            encoding,
            Encoding::AppleAdaptiveDct
                | Encoding::AppleCursor
                | Encoding::Cursor
                | Encoding::XCursor
                | Encoding::PointerPos
        );

        // A later pixel write or layout change invalidates an earlier native frame.
        if !matches!(
            encoding,
            Encoding::AppleCursor | Encoding::Cursor | Encoding::XCursor | Encoding::PointerPos
        ) {
            completed_backend = None;
        }
        if encoding == Encoding::DesktopSize {
            {
                let mut framebuffer = state
                    .framebuffer
                    .lock()
                    .map_err(|_| SessionError::Protocol("framebuffer lock poisoned"))?;
                state.dct_needs_seed |=
                    (framebuffer.width(), framebuffer.height()) != (width, height);
                framebuffer.resize(width, height);
            }
            let mut displays = state.displays.lock().map_err(|_| SessionError::Closed)?;
            displays.single = None;
            displays.pending = None;
            resized = Some((width, height));
            continue;
        }

        if encoding == Encoding::ExtendedDesktopSize {
            // One byte of screen count followed by three padding bytes.
            fill_buffer(read, &mut state.buffer, 4).await?;
            let screen_count = state.buffer[0];
            state.buffer.advance(4);
            let payload_len = usize::from(screen_count) * DESKTOP_SCREEN_LEN;
            fill_buffer(read, &mut state.buffer, payload_len).await?;
            let screens = parse_desktop_screens(&state.buffer[..payload_len], screen_count)?;
            state.buffer.advance(payload_len);
            // RFB -308 uses x for the reason and y for the result. On
            // failure the other fields are undefined. Consume, never apply.
            if x == 1 && y != 0 {
                let mut displays = state.displays.lock().map_err(|_| SessionError::Closed)?;
                if y == 4 {
                    if let Some(pending) = &mut displays.pending {
                        pending.forwarded = true;
                    }
                } else if let Some(pending) = displays.pending.take() {
                    let _ = pending.result.send(false);
                }
                continue;
            }
            let (new_width, new_height) = if width != 0 && height != 0 {
                (width, height)
            } else {
                // Some servers only include dimensions in the screen records.
                let mut bounds = (0, 0);
                for screen in &screens {
                    bounds.0 = bounds.0.max(
                        screen
                            .x
                            .checked_add(screen.width)
                            .ok_or(SessionError::Protocol("invalid screen width"))?,
                    );
                    bounds.1 = bounds.1.max(
                        screen
                            .y
                            .checked_add(screen.height)
                            .ok_or(SessionError::Protocol("invalid screen height"))?,
                    );
                }
                if bounds.0 == 0 || bounds.1 == 0 {
                    return Err(SessionError::Protocol("missing desktop dimensions"));
                }
                bounds
            };
            {
                let mut framebuffer = state
                    .framebuffer
                    .lock()
                    .map_err(|_| SessionError::Protocol("framebuffer lock poisoned"))?;
                state.dct_needs_seed |=
                    (framebuffer.width(), framebuffer.height()) != (new_width, new_height);
                framebuffer.resize(new_width, new_height);
            }
            {
                let mut displays = state.displays.lock().map_err(|_| SessionError::Closed)?;
                displays.single = match screens.as_slice() {
                    [screen]
                        if (screen.x, screen.y, screen.width, screen.height)
                            == (0, 0, new_width, new_height) =>
                    {
                        Some(*screen)
                    }
                    _ => None,
                };
                if let Some(pending) = &displays.pending
                    && (x == 1 || (pending.forwarded && (new_width, new_height) == pending.size))
                    && let Some(pending) = displays.pending.take()
                {
                    let accepted =
                        displays.single.is_some() && (new_width, new_height) == pending.size;
                    state.full_refresh |= accepted;
                    let _ = pending.result.send(accepted);
                }
            }
            layout = Some((new_width, new_height, screens));
            continue;
        }

        if encoding == Encoding::AppleDesktopInfo {
            fill_buffer(read, &mut state.buffer, 10).await?;
            let count = usize::from(u16::from_be_bytes([state.buffer[8], state.buffer[9]]));
            let payload_len = 10 + count.saturating_mul(APPLE_DISPLAY_RECORD_LEN);
            fill_buffer(read, &mut state.buffer, payload_len).await?;
            let payload = state.buffer[..payload_len].to_vec();
            state.buffer.advance(payload_len);
            if let Ok(info) = apple_displays::parse_apple_desktop_info(&payload) {
                state.apple_layout_received = true;
                {
                    let mut framebuffer = state
                        .framebuffer
                        .lock()
                        .map_err(|_| SessionError::Protocol("framebuffer lock poisoned"))?;
                    state.dct_needs_seed |=
                        (framebuffer.width(), framebuffer.height()) != (info.width, info.height);
                    framebuffer.resize(info.width, info.height);
                }
                layout = Some((
                    info.width,
                    info.height,
                    info.displays
                        .iter()
                        .map(|display| DisplayScreen {
                            id: display.id,
                            x: 0,
                            y: 0,
                            width: display.width,
                            height: display.height,
                            flags: display.flags,
                        })
                        .collect(),
                ));
            }
            continue;
        }

        if encoding == Encoding::AppleDesktopInfo2 {
            fill_buffer(read, &mut state.buffer, 2).await?;
            let declared = usize::from(u16::from_be_bytes([state.buffer[0], state.buffer[1]]));
            let payload_len = 2 + declared;
            fill_buffer(read, &mut state.buffer, payload_len).await?;
            let payload = state.buffer[..payload_len].to_vec();
            state.buffer.advance(payload_len);
            if let Ok(info) = apple_displays::parse_apple_desktop_info2(&payload) {
                state.apple_layout_received = true;
                {
                    let mut framebuffer = state
                        .framebuffer
                        .lock()
                        .map_err(|_| SessionError::Protocol("framebuffer lock poisoned"))?;
                    state.dct_needs_seed |=
                        (framebuffer.width(), framebuffer.height()) != (info.width, info.height);
                    framebuffer.resize(info.width, info.height);
                }
                if let Ok(mut displays) = state.displays.lock() {
                    displays.origins = info
                        .displays
                        .iter()
                        .map(|display| DisplayOrigin {
                            id: display.id,
                            x: i32::from(display.pixel_rect.left),
                            y: i32::from(display.pixel_rect.top),
                            scaled: (1..display.pixel_rect.width())
                                .contains(&display.point_rect.width())
                                || (1..display.pixel_rect.height())
                                    .contains(&display.point_rect.height()),
                        })
                        .collect();
                    if let Some(selected) = displays.selected
                        && !info.displays.iter().any(|display| display.id == selected)
                    {
                        displays.selected = None;
                    }
                }
                layout = Some((
                    info.width,
                    info.height,
                    info.displays
                        .iter()
                        .map(|display| DisplayScreen {
                            id: display.id,
                            x: 0,
                            y: 0,
                            width: display.pixel_rect.width(),
                            height: display.pixel_rect.height(),
                            flags: display.flags,
                        })
                        .collect(),
                ));
            }
            continue;
        }

        if encoding == Encoding::AppleAdaptiveDct {
            fill_buffer(read, &mut state.buffer, 4).await?;
            let length = u32::from_be_bytes([
                state.buffer[0],
                state.buffer[1],
                state.buffer[2],
                state.buffer[3],
            ]) as usize;
            if length > MAX_TRANSFER_PAYLOAD {
                return Err(SessionError::Protocol("adaptive DCT payload too large"));
            }
            state.buffer.advance(4);
            let base_progress = if state.dct_active
                && length != 0
                && (dct_progress.is_some() || pixel_update_in_flight.is_some())
            {
                fill_buffer(read, &mut state.buffer, 1).await?;
                if state.buffer[0] == 0 {
                    if let Some(in_flight) = pixel_update_in_flight {
                        in_flight.store(true, Ordering::Relaxed);
                    }
                    dct_progress
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(progress) = base_progress {
                progress.received_bytes();
                while state.buffer.len() < length {
                    read_more(read, &mut state.buffer).await?;
                    progress.received_bytes();
                }
            } else {
                fill_buffer(read, &mut state.buffer, length).await?;
            }
            let payload = state.buffer.split_to(length);
            let kind = payload.first().copied();
            let refinement = kind == Some(1);
            cursor_or_refinement_only &= refinement && state.dct_active;
            if !state.dct_active {
                continue;
            }

            let Some((frame_width, frame_height)) = state.size() else {
                return Err(SessionError::Protocol("adaptive DCT without framebuffer"));
            };
            let decoder = state.dct.get_or_insert_with(|| {
                rfb_codec::apple_dct::AdaptiveDctDecoder::new(
                    frame_width,
                    frame_height,
                    state.pixel_format,
                )
            });
            decoder.resize(frame_width, frame_height);
            let rect = Rect {
                x,
                y,
                width,
                height,
            };
            let full_frame = rect
                == (Rect {
                    x: 0,
                    y: 0,
                    width: frame_width,
                    height: frame_height,
                });
            let prepared = if refinement && state.dct_needs_seed {
                let visible = state.framebuffer.lock().map_err(|_| SessionError::Closed)?;
                decoder.prepare_refinement(rect, visible.pixels())
            } else {
                Ok(())
            };
            let result = prepared.and_then(|()| {
                if full_frame && kind == Some(0) {
                    let provider = state
                        .dct_selection
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    if let Some(provider) = provider {
                        let (damage, ready) = {
                            let mut b = provider.lock().unwrap_or_else(|e| e.into_inner());
                            decoder.decode_with_backend(&payload, rect, b.as_mut())?
                        };
                        if ready {
                            completed_backend = Some(provider);
                        }
                        return Ok(damage);
                    }
                }
                decoder.decode_message_damage(&payload, rect)
            });
            match result {
                Ok(damage) => {
                    received_dct_tables |= kind == Some(2);
                    // A full base rectangle replaces both framebuffers. A full
                    // refinement seeded them above before changing any tiles.
                    if full_frame && kind != Some(2) {
                        state.dct_needs_seed = false;
                    }
                    if let Some(damage) = damage {
                        dct_base |= kind == Some(0);
                        let stride = usize::from(frame_width) * 4;
                        let source = decoder.framebuffer();
                        let mut framebuffer =
                            state.framebuffer.lock().map_err(|_| SessionError::Closed)?;
                        let pixels = framebuffer.pixels_mut();
                        let regions = if refinement && !decoder.refinement_damage().is_empty() {
                            decoder.refinement_damage()
                        } else {
                            std::slice::from_ref(&damage)
                        };
                        for region in regions {
                            let row_bytes = usize::from(region.width) * 4;
                            for row in 0..usize::from(region.height) {
                                let offset = (usize::from(region.y) + row) * stride
                                    + usize::from(region.x) * 4;
                                pixels[offset..offset + row_bytes]
                                    .copy_from_slice(&source[offset..offset + row_bytes]);
                            }
                        }
                        drop(framebuffer);
                        if damaged.len() + regions.len() <= 64 {
                            for &region in regions {
                                merge_damage(&mut damaged, region);
                            }
                        } else {
                            damaged.push(damage);
                        }
                        if collect_encodings {
                            pixel_encodings |= pixel_encoding_bit(encoding);
                        }
                        // Apple can keep refining an old image during a stall.
                        pull_progress |= !refinement
                            && progress_area.is_some_and(|area| rects_overlap(area, damage));
                    }
                }
                Err(_) => {
                    cursor_or_refinement_only = false;
                    state.dct = None;
                    state.dct_active = false;
                    state.dct_failed = true;
                    state.full_refresh = true;
                }
            }
            continue;
        }

        if encoding == Encoding::AppleCursor {
            let rect = Rect {
                x,
                y,
                width,
                height,
            };
            fill_buffer(read, &mut state.buffer, 8).await?;
            let id = state.buffer.get_u32();
            let compressed_len = state.buffer.get_u32() as usize;
            if compressed_len > crate::apple_cursor::MAX_COMPRESSED_SIZE {
                return Err(SessionError::Protocol("Mac cursor payload too large"));
            }
            fill_buffer(read, &mut state.buffer, compressed_len).await?;
            let payload = state.buffer.split_to(compressed_len);
            if let Some(shape) = state.apple_cursors.update(id, rect, &payload) {
                events
                    .send(Event::Cursor(shape))
                    .await
                    .map_err(|_| SessionError::Closed)?;
            }
            continue;
        }

        if encoding == Encoding::Cursor {
            let rect = Rect {
                x,
                y,
                width,
                height,
            };
            decode_cursor_shape(read, state, rect, events).await?;
            continue;
        }

        if encoding == Encoding::XCursor {
            skip_cursor(read, state, width, height, encoding).await?;
            continue;
        }

        if encoding == Encoding::PointerPos {
            // PointerPos stores coordinates in the rectangle header and has no payload.
            events
                .send(Event::PointerPosition { x, y })
                .await
                .map_err(|_| SessionError::Closed)?;
            continue;
        }

        let rect = Rect {
            x,
            y,
            width,
            height,
        };
        if let Some(in_flight) = pixel_update_in_flight {
            in_flight.store(true, Ordering::Relaxed);
        }
        decode_rect(read, state, rect, encoding).await?;
        state.dct_needs_seed = true;
        if let Some(decoder) = &mut state.dct {
            decoder.invalidate_region(rect);
        }
        if collect_encodings {
            pixel_encodings |= pixel_encoding_bit(encoding);
        }
        pull_progress |= progress_area.is_some_and(|area| rects_overlap(area, rect));
        damaged.push(rect);
    }

    if let Some((width, height)) = resized {
        events
            .send(Event::Resized { width, height })
            .await
            .map_err(|_| SessionError::Closed)?;
    }

    if *sequence == 0 && damaged.is_empty() {
        // DisplayInfo and quantisation tables can each consume a separate
        // full request. An idle desktop need never answer an incremental one.
        // Consume both one-shots when they arrive in the same update.
        let first_layout = layout.as_ref().is_some_and(|(w, h, _)| *w > 0 && *h > 0)
            && std::mem::take(&mut state.refresh_on_first_layout);
        let first_tables =
            received_dct_tables && std::mem::take(&mut state.refresh_on_first_tables);
        state.full_refresh |= first_layout || first_tables;
    }

    if let Some((width, height, screens)) = layout {
        events
            .send(Event::DesktopLayout {
                width,
                height,
                screens,
            })
            .await
            .map_err(|_| SessionError::Closed)?;
    }

    let diagnostics_enabled = state.diagnostics.enabled.load(Ordering::Relaxed);
    if diagnostics_enabled {
        state.diagnostics.received.fetch_add(1, Ordering::Relaxed);
        state.diagnostics.record_pixel_encodings(pixel_encodings);
    }
    if !damaged.is_empty() {
        *sequence = sequence.wrapping_add(1);
        if let Some(backend) = completed_backend {
            backend
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .publish(*sequence);
        }
        if state.apple_session && !cursor_or_refinement_only {
            state
                .diagnostics
                .latest_dct_base
                .store(if dct_base { *sequence } else { 0 }, Ordering::Relaxed);
        }
        events
            .send(Event::Frame {
                sequence: *sequence,
                rects: damaged,
            })
            .await
            .map_err(|_| SessionError::Closed)?;
        if diagnostics_enabled {
            state.diagnostics.published.fetch_add(1, Ordering::Relaxed);
        }
    }

    Ok(if cursor_or_refinement_only {
        ServerMessage::CursorOrRefinementOnly
    } else {
        ServerMessage::Framebuffer {
            pull_progress,
            dct_base,
        }
    })
}

/// Parses the screen entries of an ExtendedDesktopSize payload (the bytes
/// following the screen count and resize reason). Payloads that are shorter or
/// longer than `screen_count * 16` bytes are rejected as protocol errors.
fn parse_desktop_screens(
    payload: &[u8],
    screen_count: u8,
) -> Result<Vec<DisplayScreen>, SessionError> {
    let expected = usize::from(screen_count) * DESKTOP_SCREEN_LEN;
    if payload.len() < expected {
        return Err(SessionError::Protocol(
            "truncated extended desktop size payload",
        ));
    }
    if payload.len() > expected {
        return Err(SessionError::Protocol(
            "trailing bytes in extended desktop size payload",
        ));
    }

    Ok(payload
        .as_chunks::<DESKTOP_SCREEN_LEN>()
        .0
        .iter()
        .map(|screen| DisplayScreen {
            id: u32::from_be_bytes([screen[0], screen[1], screen[2], screen[3]]),
            x: u16::from_be_bytes([screen[4], screen[5]]),
            y: u16::from_be_bytes([screen[6], screen[7]]),
            width: u16::from_be_bytes([screen[8], screen[9]]),
            height: u16::from_be_bytes([screen[10], screen[11]]),
            flags: u32::from_be_bytes([screen[12], screen[13], screen[14], screen[15]]),
        })
        .collect())
}

async fn decode_rect<R>(
    read: &mut R,
    state: &mut ReaderState,
    rect: Rect,
    encoding: Encoding,
) -> Result<(), SessionError>
where
    R: AsyncRead + Unpin,
{
    let mut tiles = rfb_codec::HextileProgress::default();
    loop {
        let result = {
            let mut framebuffer = state
                .framebuffer
                .lock()
                .map_err(|_| SessionError::Protocol("framebuffer lock poisoned"))?;
            if encoding == Encoding::Hextile {
                state.decoder.decode_hextile(
                    &mut framebuffer,
                    rect,
                    &state.buffer,
                    state.pixel_format,
                    &mut tiles,
                )
            } else {
                state.decoder.decode(
                    &mut framebuffer,
                    rect,
                    encoding,
                    &state.buffer,
                    state.pixel_format,
                )
            }
        };

        match result {
            Ok(consumed) => {
                state.buffer.advance(consumed);
                return Ok(());
            }
            Err(DecodeError::Incomplete) => read_more(read, &mut state.buffer).await?,
            Err(error) => return Err(SessionError::Decode(error)),
        }
    }
}

async fn decode_cursor_shape<R>(
    read: &mut R,
    state: &mut ReaderState,
    rect: Rect,
    events: &mpsc::Sender<Event>,
) -> Result<(), SessionError>
where
    R: AsyncRead + Unpin,
{
    loop {
        match rfb_codec::decode_cursor(rect, &state.buffer, state.pixel_format) {
            Ok((shape, consumed)) => {
                state.buffer.advance(consumed);
                events
                    .send(Event::Cursor(shape))
                    .await
                    .map_err(|_| SessionError::Closed)?;
                return Ok(());
            }
            Err(DecodeError::Incomplete) => read_more(read, &mut state.buffer).await?,
            Err(error) => return Err(SessionError::Decode(error)),
        }
    }
}

async fn skip_cursor<R>(
    read: &mut R,
    state: &mut ReaderState,
    width: u16,
    height: u16,
    encoding: Encoding,
) -> Result<(), SessionError>
where
    R: AsyncRead + Unpin,
{
    let pixels = usize::from(width) * usize::from(height);
    let total = if encoding == Encoding::XCursor {
        6 + width.div_ceil(8) as usize * usize::from(height)
    } else {
        pixels * 4 + width.div_ceil(8) as usize * usize::from(height)
    };
    skip_bytes(read, &mut state.buffer, total).await
}

async fn skip_colour_map<R>(read: &mut R, state: &mut ReaderState) -> Result<(), SessionError>
where
    R: AsyncRead + Unpin,
{
    fill_buffer(read, &mut state.buffer, 5).await?;
    let count = u16::from_be_bytes([state.buffer[3], state.buffer[4]]);
    state.buffer.advance(5);
    skip_bytes(read, &mut state.buffer, usize::from(count) * 6).await
}

async fn handle_server_cut_text<R>(
    read: &mut R,
    state: &mut ReaderState,
    events: &mpsc::Sender<Event>,
) -> Result<(), SessionError>
where
    R: AsyncRead + Unpin,
{
    fill_buffer(read, &mut state.buffer, 7).await?;
    let signed = i32::from_be_bytes(state.buffer[3..7].try_into().unwrap());
    state.buffer.advance(7);
    let length = signed.unsigned_abs() as usize;
    let text = if signed < 0 {
        if state.apple_session || length > ext::MAX_PAYLOAD {
            return Err(SessionError::Protocol("invalid extended clipboard length"));
        }
        fill_buffer(read, &mut state.buffer, length).await?;
        let decoded = ext::decode(&state.buffer.split_to(length));
        let Ok(msg) = decoded else {
            // A malformed but fully framed clipboard must not end a desktop session.
            return Ok(());
        };
        if let ext::Message::Provide(Some(text)) = msg {
            if !state
                .clipboard
                .lock()
                .expect("clipboard lock")
                .extended
                .supports(ext::TEXT | ext::PROVIDE)
            {
                return Ok(());
            }
            text
        } else {
            let reply = state
                .clipboard
                .lock()
                .expect("clipboard lock")
                .handle_extended(msg);
            if let Some(packet) = reply {
                state
                    .commands
                    .send(WriteCommand::Bytes(packet))
                    .await
                    .map_err(|_| SessionError::Closed)?;
            }
            return Ok(());
        }
    } else {
        if length > MAX_CUT_TEXT_LEN {
            return Err(SessionError::Protocol("cut text too long"));
        }
        fill_buffer(read, &mut state.buffer, length).await?;
        state
            .buffer
            .split_to(length)
            .iter()
            .copied()
            .map(char::from)
            .collect()
    };
    state.received_clipboard(&text);
    events
        .send(Event::Clipboard { text })
        .await
        .map_err(|_| SessionError::Closed)
}

async fn skip_bytes<R>(
    read: &mut R,
    buffer: &mut BytesMut,
    count: usize,
) -> Result<(), SessionError>
where
    R: AsyncRead + Unpin,
{
    fill_buffer(read, buffer, count).await?;
    buffer.advance(count);
    Ok(())
}

async fn fill_buffer<R>(
    read: &mut R,
    buffer: &mut BytesMut,
    needed: usize,
) -> Result<(), SessionError>
where
    R: AsyncRead + Unpin,
{
    while buffer.len() < needed {
        read_more(read, buffer).await?;
    }
    Ok(())
}

async fn read_more<R>(read: &mut R, buffer: &mut BytesMut) -> Result<(), SessionError>
where
    R: AsyncRead + Unpin,
{
    buffer.reserve(READ_CHUNK);
    let read_bytes = read.read_buf(buffer).await?;
    if read_bytes == 0 {
        return Err(SessionError::Closed);
    }
    Ok(())
}

fn rects_overlap(a: Rect, b: Rect) -> bool {
    let (ax, ay, bx, by) = (
        u32::from(a.x),
        u32::from(a.y),
        u32::from(b.x),
        u32::from(b.y),
    );
    ax < bx + u32::from(b.width)
        && bx < ax + u32::from(a.width)
        && ay < by + u32::from(b.height)
        && by < ay + u32::from(a.height)
}

fn clamp_rect(rect: Rect, width: u16, height: u16) -> Option<Rect> {
    if rect.width == 0 || rect.height == 0 || rect.x >= width || rect.y >= height {
        return None;
    }
    Some(Rect {
        x: rect.x,
        y: rect.y,
        width: rect.width.min(width - rect.x),
        height: rect.height.min(height - rect.y),
    })
}

/// Maps a single-screen pointer event into the coordinate space required by
/// Apple Screen Sharing. On a scaled display, the server expects local backing
/// pixels and applies the display's scale and origin itself.
fn apple_desktop_pointer(
    x: u16,
    y: u16,
    selected: Option<u32>,
    origins: &[DisplayOrigin],
) -> (u16, u16) {
    let Some(selected) = selected else {
        return (x, y);
    };
    let Some(origin) = origins.iter().find(|origin| origin.id == selected) else {
        return (x, y);
    };
    if origin.scaled {
        return (x, y);
    }
    // Apple's message stores each coordinate in 16 bits; displays left of or
    // above the primary one carry negative desktop coordinates, which VNCKit
    // also sends as wrapped 16-bit values.
    (
        (i32::from(x) + origin.x) as i16 as u16,
        (i32::from(y) + origin.y) as i16 as u16,
    )
}

use rfb_codec::{copy_region_from, copy_region_scaled_from};

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn backlog_observes_unread_bytes_without_consuming_them() {
        use rustix::fd::AsFd as _;
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut sender = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut receiver, _) = listener.accept().unwrap();
        let counters = DiagnosticCounters::default();
        *counters.socket.lock().unwrap() = Some(receiver.as_fd().try_clone_to_owned().unwrap());
        sender.write_all(&[42]).unwrap();
        let mut byte = [0];
        assert_eq!(receiver.peek(&mut byte).unwrap(), 1);
        assert_eq!(counters.pending_tcp_bytes(), Some(1));
        receiver.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [42]);
        assert_eq!(counters.pending_tcp_bytes(), Some(0));
    }

    #[test]
    fn apple_pull_refreshes_once_until_viewport_pixels_change() {
        let area = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 6,
        };
        let framebuffer = Mutex::new(Framebuffer::new(16, 6));
        let now = tokio::time::Instant::now();
        let mut recovery = None;
        let state = ApplePullRecovery::track(&mut recovery, area, now);
        assert!(state.incremental_retry(now, &framebuffer));
        let stalled = now + APPLE_PULL_REFRESH_AFTER;
        assert!(!state.incremental_retry(stalled, &framebuffer));

        // Neither an unchanged refresh response, minor recompression
        // differences, nor noise outside the viewport should re-arm recovery.
        let refreshed = stalled + APPLE_PULL_REFRESH_AFTER;
        state.observe_pixels(refreshed, &framebuffer);
        {
            let mut frame = framebuffer.lock().unwrap();
            frame.pixels_mut()[0..8].fill(3);
            frame.pixels_mut()[32..40].fill(255);
        }
        state.observe_pixels(refreshed, &framebuffer);
        assert!(state.incremental_retry(refreshed, &framebuffer));

        framebuffer.lock().unwrap().pixels_mut()[0..8].fill(255);
        state.observe_pixels(refreshed, &framebuffer);
        assert!(!state.incremental_retry(refreshed + APPLE_PULL_REFRESH_AFTER, &framebuffer));

        let changed = Rect { x: 8, ..area };
        let changed_at = refreshed + APPLE_PULL_REFRESH_AFTER;
        let state = ApplePullRecovery::track(&mut recovery, changed, changed_at);
        assert!(state.incremental_retry(changed_at, &framebuffer));
        assert!(!state.incremental_retry(changed_at + APPLE_PULL_REFRESH_AFTER, &framebuffer));
    }

    #[tokio::test]
    async fn rejects_combined_tunnels() {
        let mut config = SessionConfig::new("10.24.11.1", 5900);
        config.openvpn = Some(OpenVpnSettings {
            profile: "client\nremote vpn.example 1194\n".to_owned(),
            connect_timeout_secs: 1,
        });
        config.ssh = Some(SshSettings {
            host: "10.24.11.1".to_owned(),
            port: 22,
            username: "probe".to_owned(),
            auth: SshAuthSettings::Password("secret".to_owned()),
            host_key_fingerprint: None,
        });
        match Session::connect(config).await {
            Ok(_) => panic!("combined tunnels must be rejected"),
            Err(SessionError::Protocol(message)) => {
                assert!(message.contains("cannot be combined"), "{message}");
            }
            Err(error) => panic!("unexpected error: {error}"),
        }
    }

    #[tokio::test]
    async fn rejects_invalid_openvpn_profile() {
        let mut config = SessionConfig::new("10.24.11.1", 5900);
        config.openvpn = Some(OpenVpnSettings {
            profile: "this is not a profile\n".to_owned(),
            connect_timeout_secs: 1,
        });
        match Session::connect(config).await {
            Ok(_) => panic!("an invalid profile must be rejected"),
            Err(SessionError::Tunnel(message)) => {
                assert!(message.contains("invalid OpenVPN profile"), "{message}");
            }
            Err(error) => panic!("unexpected error: {error}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn live_dct_batches_only_refinements_and_wakes_for_new_base() {
        use tokio::time::{Duration, Instant, timeout};
        let (send, queue) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let diagnostics = DiagnosticCounters::default();
        let mut rx = EventReceiver {
            queue,
            deferred: None,
            last_delivery: None,
            refinement_window: Duration::from_millis(16),
        };
        let frame = |sequence| Event::Frame {
            sequence,
            rects: vec![Rect {
                x: 2,
                y: 0,
                width: 32,
                height: 16,
            }],
        };
        let start = Instant::now();
        for seq in [1, 2] {
            diagnostics.latest_dct_base.store(seq, Ordering::Relaxed);
            send.try_send(frame(seq)).unwrap();
            assert_eq!(rx.next_display(&diagnostics, true).await, Some(frame(seq)));
            assert_eq!(start.elapsed(), Duration::ZERO);
        }
        tokio::time::advance(Duration::from_millis(9)).await;
        send.try_send(frame(3)).unwrap();
        send.try_send(frame(4)).unwrap();
        assert_eq!(rx.next_display(&diagnostics, true).await, Some(frame(4)));
        assert_eq!(start.elapsed(), Duration::from_millis(16));
        send.try_send(frame(5)).unwrap();
        let publish = async {
            tokio::time::sleep(Duration::from_millis(2)).await;
            diagnostics.latest_dct_base.store(6, Ordering::Relaxed);
            send.try_send(frame(6)).unwrap();
        };
        let (got, ()) = tokio::join!(
            timeout(
                Duration::from_millis(5),
                rx.next_display(&diagnostics, true)
            ),
            publish
        );
        assert_eq!(got.unwrap(), Some(frame(6)));
        send.try_send(frame(7)).unwrap();
        send.try_send(Event::Bell).unwrap();
        assert_eq!(rx.next_display(&diagnostics, true).await, Some(frame(7)));
        assert_eq!(rx.next_display(&diagnostics, true).await, Some(Event::Bell));
        assert_eq!(start.elapsed(), Duration::from_millis(18));
    }

    #[tokio::test]
    async fn display_delivery_keeps_latest_damage_without_crossing_a_resize() {
        let (send, queue) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let diagnostics = DiagnosticCounters::default();
        diagnostics.enabled.store(true, Ordering::Relaxed);
        let mut receive = EventReceiver {
            queue,
            deferred: None,
            last_delivery: None,
            refinement_window: std::time::Duration::ZERO,
        };
        let left = Rect {
            x: 0,
            y: 0,
            width: 10,
            height: 20,
        };
        let whole = Rect {
            x: 0,
            y: 0,
            width: 20,
            height: 20,
        };
        let distinct = Rect { x: 25, ..left };
        let frame = |sequence, rects| Event::Frame { sequence, rects };
        let resize = Event::Resized {
            width: 100,
            height: 100,
        };

        for event in [
            frame(1, vec![left]),
            frame(2, vec![whole]),
            frame(3, vec![distinct]),
            frame(4, vec![left]),
            resize.clone(),
            frame(5, vec![left]),
            frame(6, vec![whole]),
        ] {
            send.try_send(event).unwrap();
        }

        assert_eq!(
            receive.next_display(&diagnostics, false).await,
            Some(frame(4, vec![whole, distinct]))
        );
        assert_eq!(diagnostics.snapshot().unwrap().coalesced_updates, 3);
        assert_eq!(
            receive.next_display(&diagnostics, false).await,
            Some(resize)
        );
        assert_eq!(
            receive.next_display(&diagnostics, false).await,
            Some(frame(6, vec![whole]))
        );
        assert_eq!(diagnostics.snapshot().unwrap().coalesced_updates, 4);
    }

    #[test]
    fn merging_screen_damage_does_not_cover_gaps() {
        let mut dirty = Vec::new();
        let tile = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 8,
        };
        merge_damage(&mut dirty, tile);
        merge_damage(&mut dirty, Rect { x: 16, ..tile });
        assert_eq!(dirty.len(), 2);
        merge_damage(&mut dirty, Rect { x: 8, ..tile });
        assert_eq!(dirty, [Rect { width: 24, ..tile }]);
        merge_damage(
            &mut dirty,
            Rect {
                width: 24,
                y: 8,
                ..tile
            },
        );
        assert_eq!(
            dirty,
            [Rect {
                width: 24,
                height: 16,
                ..tile
            }]
        );
        merge_damage(
            &mut dirty,
            Rect {
                x: 16,
                y: 16,
                ..tile
            },
        );
        assert_eq!(dirty.len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn live_delivery_groups_bursts_without_stranding_final_damage() {
        use tokio::time::{Duration, Instant, timeout};
        let (send, queue) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let diagnostics = DiagnosticCounters::default();
        let mut rx = EventReceiver {
            queue,
            deferred: None,
            last_delivery: None,
            refinement_window: std::time::Duration::ZERO,
        };
        let rect = |x| Rect {
            x,
            y: 0,
            width: 2,
            height: 1,
        };
        let frame = |sequence, rects| Event::Frame { sequence, rects };
        let start = Instant::now();
        send.try_send(frame(1, vec![rect(1)])).unwrap();
        assert_eq!(
            rx.next_display(&diagnostics, true).await,
            Some(frame(1, vec![rect(1)]))
        );
        assert_eq!(start.elapsed(), Duration::ZERO);

        send.try_send(frame(2, vec![rect(2)])).unwrap();
        assert!(
            timeout(
                Duration::from_millis(2),
                rx.next_display(&diagnostics, true)
            )
            .await
            .is_err()
        );
        send.try_send(frame(3, vec![rect(3)])).unwrap();
        assert_eq!(
            rx.next_display(&diagnostics, true).await,
            Some(frame(
                3,
                vec![Rect {
                    width: 3,
                    ..rect(2)
                }]
            ))
        );
        assert_eq!(start.elapsed(), Duration::from_millis(8));

        // Non-pixel events end a burst immediately without reordering.
        send.try_send(frame(4, vec![rect(4)])).unwrap();
        send.try_send(Event::Bell).unwrap();
        assert_eq!(
            rx.next_display(&diagnostics, true).await,
            Some(frame(4, vec![rect(4)]))
        );
        assert_eq!(rx.next_display(&diagnostics, true).await, Some(Event::Bell));
        assert_eq!(start.elapsed(), Duration::from_millis(8));
        send.try_send(frame(5, vec![rect(5)])).unwrap();
        rx.next_display(&diagnostics, true).await.unwrap();
        tokio::time::advance(Duration::from_millis(20)).await;
        let idle = Instant::now();
        send.try_send(frame(6, vec![rect(6)])).unwrap();
        assert_eq!(
            rx.next_display(&diagnostics, true).await,
            Some(frame(6, vec![rect(6)]))
        );
        assert_eq!(idle.elapsed(), Duration::ZERO);
    }

    #[test]
    fn maps_quality_to_tight_pseudo_encoding() {
        assert_eq!(tight_quality_id(9), -23);
        assert_eq!(tight_quality_id(6), -26);
        assert_eq!(tight_quality_id(0), -32);
        assert_eq!(tight_quality_id(12), -23);
    }

    #[test]
    fn advertises_quality_and_cursor_encodings() {
        let ids = encodings(false, 6, false, false);
        assert_eq!(ids.len(), 11);
        assert!(ids.contains(&-26));
        assert!(ids.contains(&Encoding::ExtendedClipboard.to_id()));
        assert!(ids.contains(&Encoding::ExtendedDesktopSize.to_id()));

        let ids = encodings(true, 3, false, false);
        assert_eq!(ids.len(), 13);
        assert!(ids.contains(&-29));
        assert!(ids.contains(&Encoding::Cursor.to_id()));
        assert!(ids.contains(&Encoding::PointerPos.to_id()));

        let ids = encodings(false, 6, true, false);
        assert_eq!(ids.len(), 12);
        assert!(!ids.contains(&Encoding::ExtendedClipboard.to_id()));
        assert!(ids.contains(&Encoding::AppleDesktopInfo.to_id()));
        assert!(ids.contains(&Encoding::AppleDesktopInfo2.to_id()));
    }

    #[test]
    fn maps_pointer_into_selected_display_space() {
        let origins = [
            DisplayOrigin {
                id: 1,
                x: 0,
                y: 0,
                scaled: false,
            },
            DisplayOrigin {
                id: 2,
                x: 6016,
                y: 0,
                scaled: false,
            },
            DisplayOrigin {
                id: 3,
                x: 0,
                y: 3384,
                scaled: false,
            },
        ];

        // All displays selected: the framebuffer already covers the desktop.
        assert_eq!(apple_desktop_pointer(100, 200, None, &origins), (100, 200));
        assert_eq!(
            apple_desktop_pointer(100, 200, Some(1), &origins),
            (100, 200)
        );
        // A display right of or below the primary one needs its origin added.
        assert_eq!(
            apple_desktop_pointer(100, 200, Some(2), &origins),
            (6116, 200)
        );
        assert_eq!(
            apple_desktop_pointer(100, 200, Some(3), &origins),
            (100, 3584)
        );
        assert_eq!(apple_desktop_pointer(0, 0, Some(2), &origins), (6016, 0));
        // An id the current layout no longer lists leaves the point alone.
        assert_eq!(
            apple_desktop_pointer(100, 200, Some(9), &origins),
            (100, 200)
        );
    }

    #[test]
    fn sends_single_scaled_display_pointer_in_local_pixels() {
        let origins = [DisplayOrigin {
            id: 1,
            x: 1904,
            y: 3384,
            scaled: true,
        }];

        assert_eq!(
            apple_desktop_pointer(1028, 642, Some(1), &origins),
            (1028, 642)
        );
        assert_eq!(
            apple_desktop_pointer(4111, 2569, Some(1), &origins),
            (4111, 2569)
        );
    }

    #[test]
    fn wraps_negative_display_origin() {
        let origins = [DisplayOrigin {
            id: 4,
            x: -1920,
            y: -1080,
            scaled: false,
        }];
        assert_eq!(
            apple_desktop_pointer(5, 7, Some(4), &origins),
            (-1915i16 as u16, -1073i16 as u16)
        );
    }

    #[test]
    fn classifies_session_failures() {
        use crate::handshake::HandshakeError;

        assert_eq!(
            FailureKind::classify(&SessionError::Handshake(HandshakeError::MissingUsername)),
            FailureKind::MissingUsername
        );
        assert_eq!(
            FailureKind::classify(&SessionError::Handshake(HandshakeError::MissingPassword)),
            FailureKind::MissingPassword
        );
        assert_eq!(
            FailureKind::classify(&SessionError::Handshake(HandshakeError::ConnectionRefused(
                "refused".to_owned()
            ))),
            FailureKind::ConnectionRefused
        );
        assert_eq!(
            FailureKind::classify(&SessionError::Protocol("bad message")),
            FailureKind::Protocol
        );
        assert_eq!(
            FailureKind::classify(&SessionError::Closed),
            FailureKind::Closed
        );
    }

    fn screen_bytes(screens: &[(u32, u16, u16, u16, u16, u32)]) -> Vec<u8> {
        let mut out = Vec::new();
        for &(id, x, y, width, height, flags) in screens {
            out.extend_from_slice(&id.to_be_bytes());
            out.extend_from_slice(&x.to_be_bytes());
            out.extend_from_slice(&y.to_be_bytes());
            out.extend_from_slice(&width.to_be_bytes());
            out.extend_from_slice(&height.to_be_bytes());
            out.extend_from_slice(&flags.to_be_bytes());
        }
        out
    }

    #[test]
    fn parses_extended_desktop_screen_entries() {
        let payload = screen_bytes(&[(7, 0, 0, 1920, 1080, 1), (9, 1920, 0, 1280, 1024, 0)]);
        let screens = parse_desktop_screens(&payload, 2).unwrap();
        assert_eq!(
            screens,
            vec![
                DisplayScreen {
                    id: 7,
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    flags: 1
                },
                DisplayScreen {
                    id: 9,
                    x: 1920,
                    y: 0,
                    width: 1280,
                    height: 1024,
                    flags: 0
                },
            ]
        );
        assert!(parse_desktop_screens(&[], 0).unwrap().is_empty());
    }

    #[test]
    fn rejects_malformed_extended_desktop_payloads() {
        let payload = screen_bytes(&[(1, 0, 0, 800, 600, 0)]);
        assert!(matches!(
            parse_desktop_screens(&payload[..payload.len() - 1], 1),
            Err(SessionError::Protocol(_))
        ));
        assert!(matches!(
            parse_desktop_screens(&payload, 2),
            Err(SessionError::Protocol(_))
        ));
        let mut trailing = payload.clone();
        trailing.push(0);
        assert!(matches!(
            parse_desktop_screens(&trailing, 1),
            Err(SessionError::Protocol(_))
        ));
    }

    #[test]
    fn copy_region_scaled_samples_pixels() {
        let mut framebuffer = Framebuffer::new(4, 4);
        for y in 0..4u8 {
            for x in 0..4u8 {
                let offset = (usize::from(y) * 4 + usize::from(x)) * 4;
                framebuffer.pixels_mut()[offset..offset + 4].copy_from_slice(&[x, y, 7, 255]);
            }
        }

        let full = copy_region_scaled_from(
            &framebuffer,
            Rect {
                x: 0,
                y: 0,
                width: 4,
                height: 4,
            },
            2,
        )
        .unwrap();
        assert_eq!(full.len(), 2 * 2 * 4);
        assert_eq!(&full[0..4], &[0, 0, 7, 255]);
        assert_eq!(&full[4..8], &[2, 0, 7, 255]);
        assert_eq!(&full[8..12], &[0, 2, 7, 255]);
        assert_eq!(&full[12..16], &[2, 2, 7, 255]);

        let odd = copy_region_scaled_from(
            &framebuffer,
            Rect {
                x: 1,
                y: 1,
                width: 3,
                height: 3,
            },
            2,
        )
        .unwrap();
        assert_eq!(odd.len(), 2 * 2 * 4);
        assert_eq!(&odd[0..4], &[0, 0, 7, 255]);
        assert_eq!(&odd[12..16], &[2, 2, 7, 255]);
    }

    #[test]
    fn copy_region_validates_bounds() {
        let framebuffer = Framebuffer::new(10, 10);
        assert!(
            copy_region_from(
                &framebuffer,
                Rect {
                    x: 0,
                    y: 0,
                    width: 10,
                    height: 10
                }
            )
            .is_some()
        );
        assert!(
            copy_region_from(
                &framebuffer,
                Rect {
                    x: 5,
                    y: 5,
                    width: 6,
                    height: 1
                }
            )
            .is_none()
        );
        assert!(
            copy_region_from(
                &framebuffer,
                Rect {
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 1
                }
            )
            .is_none()
        );
    }
}
