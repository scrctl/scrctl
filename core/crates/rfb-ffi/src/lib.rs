//! UniFFI surface for the OpenScreens core.
//!
//! Frontends see a session object, an event stream, input methods and a
//! copy-on-demand framebuffer region accessor.

use std::sync::Arc;

use rfb_codec::Rect as EngineRect;
use rfb_engine::apple_file_transfer as ft;
use rfb_engine::session::{
    AppleFrameUpdateMode, Event as EngineEvent, OpenVpnSettings as EngineOpenVpnSettings, Session,
    SessionConfig as EngineConfig, SshAuthSettings as EngineSshAuth,
    SshSettings as EngineSshSettings, WireGuardSettings as EngineWireGuardSettings,
};

mod frame_pixels;
mod gamestream;
pub use gamestream::{GsApp, GsCatalog, GsConfig, GsError, GsEvent, GsGamepad, GsHost, GsSession};
#[cfg(feature = "mac-hp")]
mod high_performance;
#[cfg(feature = "mac-hp")]
pub use high_performance::{HpEvent, HpSession};
mod tunnel;
pub use tunnel::{
    NetworkCapability, NetworkRoute, NetworkTunnelKind, TunnelSpec, network_tunnel_capabilities,
    open_network_tunnel,
};

uniffi::setup_scaffolding!();

#[derive(Debug, Clone, uniffi::Enum)]
pub enum SshAuthConfig {
    Password {
        password: String,
    },
    PrivateKey {
        pem: String,
        passphrase: Option<String>,
    },
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct SessionConfig {
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
    pub shared: bool,
    pub local_cursor: bool,
    pub quality: u8,
    pub frame_interval_ms: u16,
    /// Full wg-quick text; when set the target is dialled through a userspace
    /// WireGuard tunnel (mutually exclusive with OpenVPN and SSH).
    pub wireguard_config: Option<String>,
    pub wireguard_dns_fallback: bool,
    /// Full `.ovpn` text; when set the target is dialled through a userspace
    /// OpenVPN tunnel (mutually exclusive with WireGuard and SSH).
    pub openvpn_config: Option<String>,
    pub ssh_host: Option<String>,
    pub ssh_port: Option<u16>,
    pub ssh_username: Option<String>,
    pub ssh_auth: Option<SshAuthConfig>,
    pub ssh_host_key_fingerprint: Option<String>,
}

impl From<SessionConfig> for EngineConfig {
    fn from(config: SessionConfig) -> Self {
        let ssh = match (config.ssh_username, config.ssh_auth) {
            (Some(username), Some(auth)) if !username.trim().is_empty() => {
                let auth = match auth {
                    SshAuthConfig::Password { password } => EngineSshAuth::Password(password),
                    SshAuthConfig::PrivateKey { pem, passphrase } => {
                        EngineSshAuth::PrivateKey { pem, passphrase }
                    }
                };
                Some(EngineSshSettings {
                    host: config
                        .ssh_host
                        .filter(|host| !host.trim().is_empty())
                        .unwrap_or_else(|| config.host.clone()),
                    port: config.ssh_port.unwrap_or(22),
                    username,
                    auth,
                    host_key_fingerprint: config.ssh_host_key_fingerprint,
                })
            }
            _ => None,
        };
        Self {
            host: config.host,
            port: config.port,
            username: config.username,
            password: config.password,
            shared: config.shared,
            local_cursor: config.local_cursor,
            quality: config.quality,
            frame_interval_ms: config.frame_interval_ms,
            // Apple servers are detected during the handshake; non-Apple
            // servers keep the standard 3.8 flow.
            apple_session: true,
            apple_frame_updates: AppleFrameUpdateMode::default(),
            continuous_updates: false,
            automatic_frame_updates: false,
            mac_session_choice: None,
            adaptive_dct: true,
            wireguard: config
                .wireguard_config
                .filter(|text| !text.trim().is_empty())
                .map(|wg_quick| EngineWireGuardSettings {
                    wg_quick,
                    dns_fallback: config.wireguard_dns_fallback,
                    connect_timeout_secs: 30,
                }),
            openvpn: config
                .openvpn_config
                .filter(|text| !text.trim().is_empty())
                .map(|profile| EngineOpenVpnSettings {
                    profile,
                    connect_timeout_secs: 30,
                }),
            ssh,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl From<Rect> for EngineRect {
    fn from(rect: Rect) -> Self {
        Self {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
        }
    }
}

impl From<EngineRect> for Rect {
    fn from(rect: EngineRect) -> Self {
        Self {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct SessionSize {
    pub width: u16,
    pub height: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct DisplayScreen {
    pub id: u32,
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub flags: u32,
}

/// One remote item offered by a drag-out (Apple message 0x20).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct RemoteFileInfo {
    /// Original `file://` URL from the remote pasteboard.
    pub url: String,
    /// Absolute POSIX path on the remote computer.
    pub path: String,
    /// Last path component, suitable as a local file name.
    pub name: String,
}

#[derive(Debug, Clone, uniffi::Enum)]
pub enum SessionEvent {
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
    DesktopLayout {
        width: u16,
        height: u16,
        screens: Vec<DisplayScreen>,
    },
    Clipboard {
        text: String,
    },
    /// The Apple server asked for the local clipboard (message 0x14 subtype 2).
    ClipboardRequest,
    Bell,
    ContinuousUpdates {
        live: bool,
    },
    Cursor {
        hotspot_x: u16,
        hotspot_y: u16,
        width: u16,
        height: u16,
        pixels: Vec<u8>,
    },
    SpiceAgent {
        clipboard: bool,
        resize: bool,
        upload: bool,
    },
    SpiceMouseMode {
        absolute: bool,
        can_absolute: bool,
        can_relative: bool,
    },
    PointerPosition {
        x: u16,
        y: u16,
    },
    UploadRequest {
        handle: u32,
        path: String,
    },
    /// Remote file URLs offered by an Apple drag-out sequence.
    DragOutInfo {
        handle: u32,
        files: Vec<RemoteFileInfo>,
    },
    FileTransfer {
        subtype: u16,
        handle: u32,
        payload: Vec<u8>,
    },
    DownloadProgress {
        handle: u32,
        name: Option<String>,
        bytes: u64,
        total: u64,
    },
    DownloadComplete {
        handle: u32,
        files: u32,
        directories: u32,
        bytes: u64,
        error: Option<String>,
    },
    Disconnected {
        kind: SessionFailureKind,
        reason: String,
    },
}

impl From<EngineEvent> for SessionEvent {
    fn from(event: EngineEvent) -> Self {
        match event {
            EngineEvent::Connected {
                width,
                height,
                name,
            } => Self::Connected {
                width,
                height,
                name,
            },
            EngineEvent::Frame { sequence, rects } => Self::Frame {
                sequence,
                rects: rects.into_iter().map(Rect::from).collect(),
            },
            EngineEvent::Resized { width, height } => Self::Resized { width, height },
            EngineEvent::DesktopLayout {
                width,
                height,
                screens,
            } => Self::DesktopLayout {
                width,
                height,
                screens: screens
                    .into_iter()
                    .map(|screen| DisplayScreen {
                        id: screen.id,
                        x: screen.x,
                        y: screen.y,
                        width: screen.width,
                        height: screen.height,
                        flags: screen.flags,
                    })
                    .collect(),
            },
            EngineEvent::Clipboard { text } => Self::Clipboard { text },
            EngineEvent::ClipboardRequest => Self::ClipboardRequest,
            EngineEvent::Bell => Self::Bell,
            EngineEvent::ContinuousUpdates { live } => Self::ContinuousUpdates { live },
            EngineEvent::Cursor(shape) => Self::Cursor {
                hotspot_x: shape.hotspot_x,
                hotspot_y: shape.hotspot_y,
                width: shape.width,
                height: shape.height,
                pixels: shape.pixels,
            },
            EngineEvent::PointerPosition { x, y } => Self::PointerPosition { x, y },
            EngineEvent::UploadRequest { handle, path } => Self::UploadRequest { handle, path },
            EngineEvent::DragOutInfo { handle, files } => Self::DragOutInfo {
                handle,
                files: files
                    .into_iter()
                    .map(|file| RemoteFileInfo {
                        url: file.url,
                        path: file.path,
                        name: file.name,
                    })
                    .collect(),
            },
            EngineEvent::FileTransfer {
                subtype,
                handle,
                payload,
            } => Self::FileTransfer {
                subtype,
                handle,
                payload,
            },
            EngineEvent::DownloadProgress {
                handle,
                name,
                bytes,
                total,
            } => Self::DownloadProgress {
                handle,
                name,
                bytes,
                total,
            },
            EngineEvent::DownloadComplete {
                handle,
                files,
                directories,
                bytes,
                error,
            } => Self::DownloadComplete {
                handle,
                files,
                directories,
                bytes,
                error,
            },
            EngineEvent::Disconnected { kind, reason } => Self::Disconnected {
                kind: kind.into(),
                reason,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, uniffi::Enum)]
pub enum TransferEntryKind {
    File,
    Directory,
    Symlink,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct TransferEntry {
    pub kind: TransferEntryKind,
    pub name: String,
    pub data_size: u64,
    pub resource_size: u64,
    pub mode: u16,
    pub nesting: u16,
    pub created: u32,
    pub accessed: u32,
    pub changed: u32,
    pub modified: u32,
    pub finder_info: Vec<u8>,
    pub link_target: Option<String>,
}

#[derive(Debug, Clone, uniffi::Enum)]
pub enum TransferProgress {
    Ratio { value: f64 },
    Name { name: String },
}

impl TransferEntry {
    fn to_engine(&self) -> Result<ft::Entry<'_>, SessionFailure> {
        if self.finder_info.len() != 32 {
            return Err(SessionFailure::Session {
                kind: SessionFailureKind::InvalidInput,
                reason: "finder_info must be 32 bytes".to_string(),
            });
        }
        let mut finder_info = [0u8; 32];
        finder_info.copy_from_slice(&self.finder_info);
        Ok(ft::Entry {
            kind: match self.kind {
                TransferEntryKind::File => ft::EntryKind::File,
                TransferEntryKind::Directory => ft::EntryKind::Directory,
                TransferEntryKind::Symlink => ft::EntryKind::Symlink,
            },
            name: &self.name,
            data_size: self.data_size,
            resource_size: self.resource_size,
            mode: self.mode,
            nesting: self.nesting,
            created: self.created,
            accessed: self.accessed,
            changed: self.changed,
            modified: self.modified,
            finder_info,
            link_target: self.link_target.as_deref(),
        })
    }
}

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum SessionFailure {
    #[error("{reason}")]
    Session {
        kind: SessionFailureKind,
        reason: String,
    },
}

/// Machine-readable session failure code. Frontends localize on this value;
/// `reason` carries the diagnostic text for logs and unknown codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, uniffi::Enum)]
pub enum SessionFailureKind {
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
    InvalidInput,
    MacSessionChoiceRequired,
    MacCredentialsRequired,
    MacGuestRequestFailed,
}

impl From<rfb_engine::session::FailureKind> for SessionFailureKind {
    fn from(kind: rfb_engine::session::FailureKind) -> Self {
        use rfb_engine::session::FailureKind as Kind;
        match kind {
            Kind::InvalidInput => Self::InvalidInput,
            Kind::MacSessionChoiceRequired => Self::MacSessionChoiceRequired,
            Kind::MacCredentialsRequired => Self::MacCredentialsRequired,
            Kind::MacGuestRequestFailed => Self::MacGuestRequestFailed,
            Kind::Unknown => Self::Unknown,
            Kind::Network => Self::Network,
            Kind::ConnectionRefused => Self::ConnectionRefused,
            Kind::MissingUsername => Self::MissingUsername,
            Kind::MissingPassword => Self::MissingPassword,
            Kind::AuthenticationFailed => Self::AuthenticationFailed,
            Kind::UnsupportedVersion => Self::UnsupportedVersion,
            Kind::UnsupportedSecurityType => Self::UnsupportedSecurityType,
            Kind::Protocol => Self::Protocol,
            Kind::Decode => Self::Decode,
            Kind::Tunnel => Self::Tunnel,
            Kind::SshTunnel => Self::SshTunnel,
            Kind::Closed => Self::Closed,
        }
    }
}

/// Summary of a validated `.ovpn` profile, shown before saving a connection.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct OpenVpnProfileSummary {
    pub remote: String,
    pub proto: String,
    pub cipher: String,
    pub tls_wrap: Option<String>,
}

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum OpenVpnProfileError {
    #[error("{reason}")]
    Invalid { reason: String },
}

/// Parses an `.ovpn` profile without touching the network.
///
/// Profiles must embed the CA, certificate, key and optional tls-auth/tls-crypt
/// material: frontends persist only the text, so external file references
/// would break after import.
#[uniffi::export]
pub fn validate_openvpn_profile(
    text: String,
) -> Result<OpenVpnProfileSummary, OpenVpnProfileError> {
    let config =
        rfb_openvpn::OvpnConfig::parse(&text).map_err(|error| OpenVpnProfileError::Invalid {
            reason: error.to_string(),
        })?;
    if config.ca.inline().is_none() || config.cert.inline().is_none() {
        return Err(OpenVpnProfileError::Invalid {
            reason: "the profile must embed its CA and client certificate".to_string(),
        });
    }
    if config.key.inline().is_none() {
        return Err(OpenVpnProfileError::Invalid {
            reason: "the profile must embed its client key".to_string(),
        });
    }
    if let Some(wrap) = &config.tls_wrap
        && wrap.material.inline().is_none()
    {
        return Err(OpenVpnProfileError::Invalid {
            reason: "tls-auth/tls-crypt must be embedded in the profile".to_string(),
        });
    }
    config
        .load_material()
        .map_err(|error| OpenVpnProfileError::Invalid {
            reason: error.to_string(),
        })?;
    Ok(OpenVpnProfileSummary {
        remote: config.remote().endpoint(),
        proto: config.remote().proto.name().to_string(),
        cipher: config.cipher.name().to_string(),
        tls_wrap: config.tls_wrap.as_ref().map(|wrap| {
            match wrap.mode {
                rfb_openvpn::TlsWrapMode::Auth => "tls-auth",
                rfb_openvpn::TlsWrapMode::Crypt => "tls-crypt",
            }
            .to_string()
        }),
    })
}

/// The Apple session to request if the server offers a selection.
#[derive(uniffi::Enum)]
pub enum MacSessionTarget {
    Personal,
    Shared,
    Guest,
}

/// Cancels the transport even before authentication yields a RemoteSession.
/// Cancellation is sticky so closing just before the first poll also works.
#[derive(uniffi::Object)]
pub struct ConnectionAttempt {
    cancelled: tokio::sync::watch::Sender<bool>,
    apple_frame_updates: AppleFrameUpdateMode,
    continuous_updates: bool,
    automatic_frame_updates: bool,
}

impl ConnectionAttempt {
    fn with_update_mode(
        apple_frame_updates: AppleFrameUpdateMode,
        continuous_updates: bool,
        automatic_frame_updates: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            cancelled: tokio::sync::watch::Sender::new(false),
            apple_frame_updates,
            continuous_updates,
            automatic_frame_updates,
        })
    }
}

/// Parsed once and never serialized to a profile. Only the display address crosses back.
#[derive(uniffi::Object)]
pub struct SpiceViewerFile(spice_engine::Viewer);

#[uniffi::export]
impl SpiceViewerFile {
    #[uniffi::constructor]
    pub fn parse(contents: Vec<u8>) -> Result<Arc<Self>, SessionFailure> {
        Ok(Arc::new(Self(
            spice_engine::Viewer::parse(contents).map_err(spice::failure)?,
        )))
    }
    pub fn address(&self) -> String {
        self.0.address.clone()
    }
    pub fn port(&self) -> u16 {
        self.0.port
    }
    pub fn proxied(&self) -> bool {
        self.0.proxied
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl ConnectionAttempt {
    #[uniffi::constructor]
    pub fn new() -> Arc<Self> {
        Self::with_update_mode(AppleFrameUpdateMode::default(), false, false)
    }

    /// Requests Apple framebuffer data at the rate the decoder can consume it.
    #[uniffi::constructor]
    pub fn with_on_demand_updates() -> Arc<Self> {
        Self::with_update_mode(AppleFrameUpdateMode::OnDemand, false, false)
    }

    #[uniffi::constructor]
    pub fn with_frame_updates(on_demand: bool) -> Arc<Self> {
        Self::with_update_mode(update_mode(on_demand), true, false)
    }

    #[uniffi::constructor]
    pub fn with_automatic_frame_updates() -> Arc<Self> {
        Self::with_update_mode(AppleFrameUpdateMode::OnDemand, true, true)
    }

    pub fn cancel(&self) {
        self.cancelled.send_replace(true);
    }

    pub async fn connect_spice_file(
        &self,
        file: Arc<SpiceViewerFile>,
        view_only: bool,
    ) -> Result<Arc<RemoteSession>, SessionFailure> {
        let mut cancelled = self.cancelled.subscribe();
        tokio::select! {
            biased;
            _=cancelled.wait_for(|value| *value)=>Err(spice::failure(spice_engine::Error::Closed)),
            session=file.0.connect(view_only)=>{
                Ok(Arc::new(RemoteSession{session:Backend::Spice(session.map_err(spice::failure)?)}))
            }
        }
    }

    /// Experimental SPICE 2.2. All channels require verified TLS.
    pub async fn connect_spice(
        &self,
        host: String,
        port: u16,
        ticket: String,
        ca_pem: Option<String>,
        view_only: bool,
    ) -> Result<Arc<RemoteSession>, SessionFailure> {
        let mut cancelled = self.cancelled.subscribe();
        tokio::select! {
            biased;
            _=cancelled.wait_for(|value| *value)=>Err(spice::failure(spice_engine::Error::Closed)),
            session=spice_engine::Session::connect(host,port,ticket,ca_pem.as_deref(),view_only)=>{
                Ok(Arc::new(RemoteSession{session:Backend::Spice(session.map_err(spice::failure)?)}))
            }
        }
    }

    pub async fn connect_spice_via(
        &self,
        route: Arc<NetworkRoute>,
        host: String,
        port: u16,
        ticket: String,
        ca_pem: Option<String>,
        view_only: bool,
    ) -> Result<Arc<RemoteSession>, SessionFailure> {
        let mut cancelled = self.cancelled.subscribe();
        tokio::select! {
            biased;
            _=cancelled.wait_for(|value| *value)=>Err(spice::failure(spice_engine::Error::Closed)),
            session=spice_engine::Session::connect_via(host,port,ticket,ca_pem.as_deref(),view_only,route.0.clone())=>{
                Ok(Arc::new(RemoteSession{session:Backend::Spice(session.map_err(spice::failure)?)}))
            }
        }
    }

    pub async fn connect(
        &self,
        config: SessionConfig,
        target: Option<MacSessionTarget>,
    ) -> Result<Arc<RemoteSession>, SessionFailure> {
        let mut cancelled = self.cancelled.subscribe();
        tokio::select! {
            biased;
            _ = cancelled.wait_for(|value| *value) => Err(to_failure(rfb_engine::session::SessionError::Closed)),
            result = async {
                use rfb_engine::handshake::MacSessionChoice;

                let mut config: EngineConfig = config.into();
                config.apple_frame_updates = self.apple_frame_updates;
                config.continuous_updates = self.continuous_updates;
                config.automatic_frame_updates = self.automatic_frame_updates;
                config.mac_session_choice = target.map(|target| match target {
                    MacSessionTarget::Personal => MacSessionChoice::Personal,
                    MacSessionTarget::Shared => MacSessionChoice::Share,
                    MacSessionTarget::Guest => MacSessionChoice::Guest,
                });
                let session = Session::connect(config).await.map_err(to_failure)?;
                Ok(Arc::new(RemoteSession { session: Backend::Rfb(Arc::new(session), None) }))
            } => result
        }
    }
}

#[derive(uniffi::Record)]
pub struct FrameDiagnostics {
    pub received_updates: u64,
    pub published_updates: u64,
    pub pending_tcp_bytes: Option<u64>,
    pub received_bytes: u64,
    pub coalesced_updates: u64,
    pub live_pause_count: u64,
    pub live_paused: Option<bool>,
    pub recent_pixel_encodings: Vec<String>,
}

#[derive(uniffi::Record)]
pub struct TrafficTotals {
    pub received: u64,
    pub sent: u64,
}
impl From<(u64, u64)> for TrafficTotals {
    fn from((received, sent): (u64, u64)) -> Self {
        Self { received, sent }
    }
}
mod dct_backend;
#[derive(uniffi::Object)]
pub struct RemoteSession {
    session: Backend,
}
mod proxmox;
pub use proxmox::{ProxmoxClient, ProxmoxMachine, proxmox_certificate, proxmox_login};
mod spice;
#[derive(uniffi::Record)]
pub struct SpiceAudioPacket {
    pub time_ms: u32,
    pub sample_rate: u32,
    pub channels: u8,
    pub pcm: Vec<u8>,
}
enum Backend {
    Rfb(
        Arc<Session>,
        Option<tokio::sync::Mutex<tokio::sync::mpsc::Receiver<EngineEvent>>>,
    ),
    Spice(spice_engine::Session),
}
impl RemoteSession {
    fn spice_session(&self) -> Result<&spice_engine::Session, SessionFailure> {
        if let Backend::Spice(s) = &self.session {
            Ok(s)
        } else {
            Err(spice::failure(spice_engine::Error::Input))
        }
    }
    fn rfb(&self) -> Result<&Session, SessionFailure> {
        match &self.session {
            Backend::Rfb(session, _) => Ok(session),
            Backend::Spice(_) => Err(SessionFailure::Session {
                kind: SessionFailureKind::InvalidInput,
                reason: "This control requires an RFB session".into(),
            }),
        }
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl RemoteSession {
    /// Consume a one-shot native backend token; zero selects software.
    pub fn set_dct_backend(&self, token: u64) -> bool {
        let backend = dct_backend::take(token);
        if token != 0 && backend.is_none() {
            return false;
        }
        let Ok(s) = self.rfb() else { return false };
        s.set_dct_backend(backend);
        true
    }

    #[uniffi::constructor]
    pub async fn connect(config: SessionConfig) -> Result<Arc<Self>, SessionFailure> {
        let session = Session::connect(config.into()).await.map_err(to_failure)?;
        Ok(Arc::new(Self {
            session: Backend::Rfb(Arc::new(session), None),
        }))
    }

    #[uniffi::constructor]
    pub async fn connect_requesting_mac_sharing(
        config: SessionConfig,
    ) -> Result<Arc<Self>, SessionFailure> {
        let mut config: EngineConfig = config.into();
        config.mac_session_choice = Some(rfb_engine::handshake::MacSessionChoice::Share);
        let session = Session::connect(config).await.map_err(to_failure)?;
        Ok(Arc::new(Self {
            session: Backend::Rfb(Arc::new(session), None),
        }))
    }

    #[uniffi::constructor]
    pub async fn connect_personal_mac_session(
        config: SessionConfig,
    ) -> Result<Arc<Self>, SessionFailure> {
        let mut config: EngineConfig = config.into();
        config.mac_session_choice = Some(rfb_engine::handshake::MacSessionChoice::Personal);
        let session = Session::connect(config).await.map_err(to_failure)?;
        Ok(Arc::new(Self {
            session: Backend::Rfb(Arc::new(session), None),
        }))
    }

    pub fn traffic_totals(&self) -> TrafficTotals {
        match &self.session {
            Backend::Rfb(s, _) => s.traffic().totals(),
            Backend::Spice(s) => s.traffic(),
        }
        .into()
    }
    pub fn server_name(&self) -> String {
        self.rfb().map_or("SPICE", Session::name).to_owned()
    }

    pub fn size(&self) -> Option<SessionSize> {
        match &self.session {
            Backend::Rfb(s, _) => s.size(),
            Backend::Spice(s) => s.size(),
        }
        .map(|(width, height)| SessionSize { width, height })
    }

    pub async fn disconnect(&self) {
        match &self.session {
            Backend::Rfb(s, _) => s.disconnect().await,
            Backend::Spice(s) => s.disconnect(),
        }
    }

    pub fn set_frame_diagnostics_enabled(&self, enabled: bool) {
        if let Ok(s) = self.rfb() {
            s.set_frame_diagnostics_enabled(enabled);
        }
    }

    pub fn frame_diagnostics(&self) -> Option<FrameDiagnostics> {
        self.rfb()
            .ok()?
            .frame_diagnostics()
            .map(|state| FrameDiagnostics {
                received_updates: state.received_updates,
                published_updates: state.published_updates,
                pending_tcp_bytes: state.pending_tcp_bytes,
                received_bytes: state.received_bytes,
                coalesced_updates: state.coalesced_updates,
                live_pause_count: state.live_pause_count,
                live_paused: state.live_paused,
                recent_pixel_encodings: state.recent_pixel_encodings,
            })
    }

    pub async fn next_event(&self) -> Option<SessionEvent> {
        match &self.session {
            Backend::Rfb(_, Some(events)) => events.lock().await.recv().await.map(Into::into),
            Backend::Rfb(s, None) => s.next_display_event().await.map(Into::into),
            Backend::Spice(s) => s.next_event().await.map(Into::into),
        }
    }

    pub fn supports_spice_audio(&self) -> bool {
        self.spice_session()
            .is_ok_and(spice_engine::Session::supports_audio)
    }
    pub async fn enable_spice_audio(&self, enabled: bool) -> Result<(), SessionFailure> {
        self.spice_session()?
            .enable_audio(enabled)
            .await
            .map_err(spice::failure)
    }
    pub async fn next_spice_audio(&self) -> Option<SpiceAudioPacket> {
        let p = self.spice_session().ok()?.next_audio().await?;
        Some(SpiceAudioPacket {
            time_ms: p.time_ms,
            sample_rate: p.sample_rate,
            channels: p.channels,
            pcm: p.pcm,
        })
    }
    pub async fn start_spice_upload(
        &self,
        id: u32,
        name: String,
        size: u64,
    ) -> Result<(), SessionFailure> {
        self.spice_session()?
            .start_upload(id, name, size)
            .await
            .map_err(spice::failure)
    }
    pub async fn write_spice_upload(&self, id: u32, chunk: Vec<u8>) -> Result<(), SessionFailure> {
        self.spice_session()?
            .write_upload(id, chunk)
            .await
            .map_err(spice::failure)
    }
    pub async fn finish_spice_upload(&self, id: u32) -> Result<(), SessionFailure> {
        self.spice_session()?
            .finish_upload(id)
            .await
            .map_err(spice::failure)
    }
    pub async fn cancel_spice_upload(&self, id: u32) -> Result<(), SessionFailure> {
        self.spice_session()?
            .cancel_upload(id)
            .await
            .map_err(spice::failure)
    }
    pub async fn request_spice_mouse_mode(&self, absolute: bool) -> Result<(), SessionFailure> {
        let Backend::Spice(s) = &self.session else {
            return Err(spice::failure(spice_engine::Error::Input));
        };
        s.request_mouse_mode(absolute).await.map_err(spice::failure)
    }
    pub async fn send_spice_relative(
        &self,
        mask: u8,
        dx: i32,
        dy: i32,
        wheel: i32,
    ) -> Result<(), SessionFailure> {
        let Backend::Spice(s) = &self.session else {
            return Err(spice::failure(spice_engine::Error::Input));
        };
        s.send_relative(mask, dx, dy, wheel)
            .await
            .map_err(spice::failure)
    }
    pub async fn send_pointer(&self, mask: u8, x: u16, y: u16) -> Result<(), SessionFailure> {
        match &self.session {
            Backend::Rfb(s, _) => s.send_pointer(mask, x, y).await.map_err(to_failure),
            Backend::Spice(s) => s.send_pointer(mask, x, y).await.map_err(spice::failure),
        }
    }

    pub async fn send_scroll(
        &self,
        x: u16,
        y: u16,
        steps_x: i32,
        steps_y: i32,
    ) -> Result<(), SessionFailure> {
        match &self.session {
            Backend::Rfb(s, _) => s
                .send_scroll(x, y, steps_x, steps_y)
                .await
                .map_err(to_failure),
            Backend::Spice(s) => s
                .send_scroll(x, y, steps_x, steps_y)
                .await
                .map_err(spice::failure),
        }
    }

    pub async fn send_key(&self, down: bool, keysym: u32) -> Result<(), SessionFailure> {
        match &self.session {
            Backend::Rfb(s, _) => s.send_key(down, keysym).await.map_err(to_failure),
            Backend::Spice(s) => s.send_key(down, keysym).await.map_err(spice::failure),
        }
    }

    /// Returns false for push-only servers. A successful Apple request delivers
    /// the reply through the ordinary Clipboard event.
    pub async fn request_clipboard(&self) -> Result<bool, SessionFailure> {
        if let Backend::Spice(s) = &self.session {
            return s.request_clipboard().await.map_err(spice::failure);
        }
        self.rfb()?.request_clipboard().await.map_err(to_failure)
    }

    pub async fn set_clipboard_sharing(&self, enabled: bool) -> Result<(), SessionFailure> {
        if let Backend::Spice(s) = &self.session {
            return s
                .set_clipboard_sharing(enabled)
                .await
                .map_err(spice::failure);
        }
        self.rfb()?
            .set_clipboard_sharing(enabled)
            .await
            .map_err(to_failure)
    }

    pub async fn send_clipboard(
        &self,
        text: String,
        automatic: bool,
    ) -> Result<(), SessionFailure> {
        if let Backend::Spice(s) = &self.session {
            return s
                .send_clipboard(text, automatic)
                .await
                .map_err(spice::failure);
        }
        self.rfb()?
            .send_clipboard(&text, automatic)
            .await
            .map_err(to_failure)
    }

    pub fn next_transfer_handle(&self) -> u32 {
        self.rfb().map_or(0, Session::next_transfer_handle)
    }

    /// Announces a drag-in with local file URLs and returns once the message is
    /// queued. The server replies with a `SessionEvent::UploadRequest`.
    pub async fn announce_upload(
        &self,
        handle: u32,
        file_urls: Vec<String>,
    ) -> Result<(), SessionFailure> {
        self.rfb()?
            .announce_upload(handle, &file_urls)
            .await
            .map_err(to_failure)
    }

    pub async fn upload_destination(
        &self,
        handle: u32,
        folder: String,
    ) -> Result<(), SessionFailure> {
        self.rfb()?
            .upload_destination(handle, &folder)
            .await
            .map_err(to_failure)
    }

    pub async fn upload_summary(
        &self,
        handle: u32,
        total_bytes: u64,
        files: u32,
        directories: u32,
    ) -> Result<(), SessionFailure> {
        self.rfb()?
            .upload_summary(handle, total_bytes, files, directories)
            .await
            .map_err(to_failure)
    }

    pub async fn upload_entry(
        &self,
        handle: u32,
        entry: TransferEntry,
    ) -> Result<(), SessionFailure> {
        let entry = entry.to_engine()?;
        self.rfb()?
            .upload_entry(handle, &entry)
            .await
            .map_err(to_failure)
    }

    pub async fn upload_data(&self, handle: u32, chunk: Vec<u8>) -> Result<(), SessionFailure> {
        self.rfb()?
            .upload_data(handle, &chunk)
            .await
            .map_err(to_failure)
    }

    pub async fn upload_complete(&self, handle: u32) -> Result<(), SessionFailure> {
        self.rfb()?
            .upload_complete(handle)
            .await
            .map_err(to_failure)
    }

    pub async fn cancel_transfer(&self, handle: u32) -> Result<(), SessionFailure> {
        self.rfb()?
            .cancel_transfer(handle)
            .await
            .map_err(to_failure)
    }

    /// Starts an Apple drag-out sequence (message 0x0E) and returns the handle
    /// used. The server answers with `SessionEvent.DragOutInfo`.
    pub async fn begin_drag_out(&self, handle: Option<u32>) -> Result<u32, SessionFailure> {
        self.rfb()?.begin_drag_out(handle).await.map_err(to_failure)
    }

    pub async fn start_drag_out(&self, handle: u32) -> Result<(), SessionFailure> {
        self.rfb()?.start_drag_out(handle).await.map_err(to_failure)
    }

    pub async fn request_download(&self, handle: u32, path: String) -> Result<(), SessionFailure> {
        self.rfb()?
            .request_download(handle, &path)
            .await
            .map_err(to_failure)
    }

    /// Requests `path` and materialises it below `root`; progress arrives as
    /// `SessionEvent.DownloadProgress` / `DownloadComplete`.
    pub async fn start_download(
        &self,
        handle: u32,
        path: String,
        root: String,
    ) -> Result<(), SessionFailure> {
        self.rfb()?
            .start_download(handle, &path, std::path::PathBuf::from(root))
            .await
            .map_err(to_failure)
    }

    pub async fn request_refresh(&self) -> Result<(), SessionFailure> {
        self.rfb()?.request_refresh().await.map_err(to_failure)
    }

    /// Sets a fixed Tight JPEG quality (0 through 9) and refreshes the
    /// current viewport. The server may ignore the quality hint.
    pub async fn set_quality(&self, level: u8) -> Result<(), SessionFailure> {
        self.rfb()?.set_quality(level).await.map_err(to_failure)
    }

    /// Suspend VNC pixel requests without closing the transport. Keep polling events.
    /// Resuming requests a complete refresh of the latest viewport.
    pub async fn set_frame_updates_paused(&self, paused: bool) -> Result<(), SessionFailure> {
        self.rfb()?
            .set_frame_updates_paused(paused)
            .await
            .map_err(to_failure)
    }

    /// Selects manual delivery without reconnecting.
    pub async fn set_on_demand_updates(&self, enabled: bool) -> Result<(), SessionFailure> {
        self.rfb()?
            .set_frame_updates(update_mode(enabled))
            .await
            .map_err(to_failure)
    }

    pub async fn set_automatic_frame_updates(&self) -> Result<(), SessionFailure> {
        self.rfb()?
            .set_automatic_frame_updates()
            .await
            .map_err(to_failure)
    }

    /// Reports whether the session negotiated Apple's RFB 3.889 variant.
    pub fn is_apple_remote(&self) -> bool {
        self.rfb().is_ok_and(Session::is_apple_remote)
    }

    /// Reports whether the Apple server advertised drag-in support.
    pub fn supports_file_upload(&self) -> bool {
        self.rfb().is_ok_and(Session::supports_file_upload)
    }

    /// Reports whether the Apple server advertised drag-out support.
    pub fn supports_file_download(&self) -> bool {
        self.rfb().is_ok_and(Session::supports_file_download)
    }

    pub fn supports_curtain_mode(&self) -> bool {
        self.rfb().is_ok_and(Session::supports_curtain_mode)
    }

    pub async fn request_curtain_mode(&self, enabled: bool) -> Result<(), SessionFailure> {
        self.rfb()?
            .request_curtain_mode(enabled)
            .await
            .map_err(to_failure)
    }

    pub fn supports_desktop_resize(&self) -> bool {
        match &self.session {
            Backend::Spice(s) => s.supports_desktop_resize(),
            Backend::Rfb(s, _) => s.supports_desktop_resize(),
        }
    }

    pub async fn set_desktop_size(&self, width: u16, height: u16) -> Result<bool, SessionFailure> {
        if let Backend::Spice(s) = &self.session {
            return s
                .set_desktop_size(width, height)
                .await
                .map_err(spice::failure);
        }
        self.rfb()?
            .set_desktop_size(width, height)
            .await
            .map_err(to_failure)
    }

    /// Selects an Apple display by id; `None` shows all displays.
    pub async fn select_display(&self, display_id: Option<u32>) -> Result<(), SessionFailure> {
        self.rfb()?
            .select_display(display_id)
            .await
            .map_err(to_failure)
    }

    /// Restricts incremental update requests to a region and refreshes it.
    /// A zero width or height restores full-screen updates.
    pub async fn set_viewport(
        &self,
        x: u16,
        y: u16,
        width: u16,
        height: u16,
    ) -> Result<(), SessionFailure> {
        let rect = (width > 0 && height > 0).then_some(EngineRect {
            x,
            y,
            width,
            height,
        });
        self.rfb()?.set_viewport(rect).await.map_err(to_failure)
    }

    /// Returns tightly packed BGRA8888 pixels for one framebuffer region.
    pub fn copy_region(&self, rect: Rect) -> Option<Vec<u8>> {
        self.copy_region_scaled(rect, 1)
    }

    /// Returns a region sampled every `scale` pixels for a downscaled display.
    pub fn copy_region_scaled(&self, rect: Rect, scale: u16) -> Option<Vec<u8>> {
        match &self.session {
            Backend::Rfb(s, _) => s.copy_region_scaled(rect.into(), scale),
            Backend::Spice(s) => s.copy_region(rect.into(), scale),
        }
    }

    /// Copies a sampled BGRA region, serializing the pixels in bulk for display.
    fn frame_pixels_scaled(&self, rect: Rect, scale: u16) -> frame_pixels::FramePixels {
        use frame_pixels::FramePixels;
        match &self.session {
            Backend::Rfb(s, _) => FramePixels::prefixed(s.copy_region_with_prefix(
                rect.into(),
                scale,
                &FramePixels::PREFIX,
            )),
            Backend::Spice(s) => FramePixels::from_pixels(s.copy_region(rect.into(), scale)),
        }
    }
}

#[uniffi::export]
pub fn parse_transfer_progress(payload: Vec<u8>) -> Option<TransferProgress> {
    match ft::parse_progress(&payload).ok()? {
        ft::Progress::Ratio(value) => Some(TransferProgress::Ratio { value }),
        ft::Progress::Name(name) => Some(TransferProgress::Name { name }),
    }
}

#[uniffi::export]
pub fn parse_transfer_ack(payload: Vec<u8>) -> Option<String> {
    ft::parse_ack(&payload).ok()
}

#[uniffi::export]
pub fn parse_pasteboard_file_urls(pasteboard: Vec<u8>) -> Vec<String> {
    ft::parse_pasteboard_file_urls(&pasteboard).unwrap_or_default()
}

#[uniffi::export]
pub fn transfer_timestamp_1904(unix_seconds: u64) -> u32 {
    ft::timestamp_1904(unix_seconds)
}

fn to_failure(error: rfb_engine::session::SessionError) -> SessionFailure {
    let kind = rfb_engine::session::FailureKind::classify(&error);
    SessionFailure::Session {
        kind: kind.into(),
        reason: error.to_string(),
    }
}

fn to_ssh_failure(error: rfb_io::SshError) -> SessionFailure {
    SessionFailure::Session {
        kind: SessionFailureKind::InvalidInput,
        reason: error.to_string(),
    }
}

/// A key pair generated by the core for the app's key manager.
#[derive(Debug, Clone, uniffi::Record)]
pub struct GeneratedSshKey {
    pub private_key_pem: String,
    pub public_key_openssh: String,
    pub fingerprint: String,
}

/// Returns the SHA-256 fingerprint of a private key in OpenSSH or PEM format.
#[uniffi::export]
pub fn ssh_key_fingerprint(
    pem: String,
    passphrase: Option<String>,
) -> Result<String, SessionFailure> {
    rfb_io::ssh_private_key_fingerprint(&pem, passphrase.as_deref()).map_err(to_ssh_failure)
}

/// Returns the OpenSSH public key derived from a private key.
#[uniffi::export]
pub fn ssh_public_key(pem: String, passphrase: Option<String>) -> Result<String, SessionFailure> {
    rfb_io::ssh_public_key_from_private(&pem, passphrase.as_deref()).map_err(to_ssh_failure)
}

/// Generates an Ed25519 key pair in OpenSSH format.
#[uniffi::export]
pub fn generate_ssh_key() -> Result<GeneratedSshKey, SessionFailure> {
    rfb_io::generate_ssh_key()
        .map(|generated| GeneratedSshKey {
            private_key_pem: generated.private_key_pem,
            public_key_openssh: generated.public_key_openssh,
            fingerprint: generated.fingerprint,
        })
        .map_err(to_ssh_failure)
}

fn update_mode(on_demand: bool) -> AppleFrameUpdateMode {
    if on_demand {
        AppleFrameUpdateMode::OnDemand
    } else {
        AppleFrameUpdateMode::ServerDriven
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inline_profile(ca: &str, cert: &str, key: &str) -> String {
        format!(
            "client\ndev tun\nproto tcp\nremote vpn.example 1194\n\
             cipher AES-256-GCM\nauth SHA256\n\
             <ca>\n{ca}</ca>\n<cert>\n{cert}</cert>\n<key>\n{key}</key>\n"
        )
    }

    #[test]
    fn validates_inline_openvpn_profile() {
        let text = inline_profile(
            include_str!("../../rfb-openvpn/tests/data/ca.crt"),
            include_str!("../../rfb-openvpn/tests/data/client.crt"),
            include_str!("../../rfb-openvpn/tests/data/client.key"),
        );
        let summary = validate_openvpn_profile(text).expect("the synthetic profile is valid");
        assert_eq!(summary.remote, "vpn.example:1194");
        assert_eq!(summary.proto, "tcp");
        assert_eq!(summary.cipher, "AES-256-GCM");
        assert_eq!(summary.tls_wrap, None);
    }

    #[test]
    fn validates_live_profile_when_present() {
        let Ok(path) = std::env::var("OPENVPN_TEST_PROFILE") else {
            return;
        };
        let text = std::fs::read_to_string(path).expect("the profile must be readable");
        let summary = validate_openvpn_profile(text).expect("the live profile must validate");
        assert!(!summary.remote.is_empty());
    }

    #[test]
    fn rejects_external_openvpn_material() {
        let text = "client\nremote vpn.example 1194\nca ca.crt\ncert client.crt\nkey client.key\ntls-auth ta.key 1\n";
        match validate_openvpn_profile(text.to_owned()) {
            Ok(_) => panic!("file references must be rejected"),
            Err(OpenVpnProfileError::Invalid { reason }) => {
                assert!(reason.contains("embed"), "{reason}");
            }
        }
    }
}

#[cfg(feature = "xdb")]
mod ios;
