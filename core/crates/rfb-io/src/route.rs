//! A route owns the established network path, never the application protocol.
//! Clones open independent streams over the same tunnel.
use crate::{
    BoxedTransport, HostKeyPolicy, SshAuth, SshError, TunnelDialer, TunnelOptions,
    ssh::SshConnection,
};
use std::{sync::Arc, time::Duration};

/// Userspace WireGuard settings for reaching a remote target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireGuardSettings {
    /// Full wg-quick style configuration text (`[Interface]`/`[Peer]`).
    pub wg_quick: String,
    /// Fall back to the system resolver when the tunnel DNS fails.
    pub dns_fallback: bool,
    /// TCP handshake timeout for inner connections, in seconds.
    pub connect_timeout_secs: u64,
}

/// Userspace OpenVPN settings for reaching a remote target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenVpnSettings {
    /// Full `.ovpn` client profile text with inline certificates and keys.
    pub profile: String,
    /// TCP handshake timeout for the inner connection, in seconds.
    pub connect_timeout_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshSettings {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth: SshAuthSettings,
    /// Optional SHA-256 host-key fingerprint; when empty the first key is
    /// accepted (TOFU pinning is surfaced by the frontend later).
    pub host_key_fingerprint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SshAuthSettings {
    Password(String),
    PrivateKey {
        pem: String,
        passphrase: Option<String>,
    },
}

pub async fn open_tunnel(
    wireguard: Option<&WireGuardSettings>,
    openvpn: Option<&OpenVpnSettings>,
    ssh: Option<&SshSettings>,
) -> Result<Option<Route>, RouteError> {
    let tunnel_count = [wireguard.is_some(), openvpn.is_some(), ssh.is_some()]
        .into_iter()
        .filter(|active| *active)
        .count();
    if tunnel_count > 1 {
        return Err(RouteError::Conflict);
    }

    if let Some(wg) = wireguard {
        return Ok(Some(
            Route::wireguard(
                &wg.wg_quick,
                wg.dns_fallback,
                Duration::from_secs(wg.connect_timeout_secs.max(1)),
            )
            .await?,
        ));
    }
    if let Some(vpn) = openvpn {
        return Ok(Some(
            Route::openvpn(
                &vpn.profile,
                Duration::from_secs(vpn.connect_timeout_secs.max(1)),
            )
            .await?,
        ));
    }
    if let Some(ssh) = ssh {
        let host_key = match ssh.host_key_fingerprint.as_deref() {
            Some(fingerprint) if !fingerprint.trim().is_empty() => {
                HostKeyPolicy::PinSha256(fingerprint.trim().to_owned())
            }
            _ => HostKeyPolicy::AcceptAny,
        };
        let auth = match &ssh.auth {
            SshAuthSettings::Password(password) => SshAuth::Password(password.clone()),
            SshAuthSettings::PrivateKey { pem, passphrase } => SshAuth::PrivateKeyData {
                pem: pem.clone(),
                passphrase: passphrase.clone(),
            },
        };
        let session = SshConnection::start(&ssh.host, ssh.port, &ssh.username, &auth, &host_key)
            .await
            .map_err(RouteError::Ssh)?;
        return Ok(Some(Route::Ssh(Arc::new(session))));
    }
    Ok(None)
}

#[derive(Clone)]
pub enum Route {
    Direct,
    Ssh(Arc<SshConnection>),
    WireGuard(TunnelDialer),
    OpenVpn(Arc<rfb_openvpn::Tunnel>),
}

#[derive(Debug)]
pub enum RouteError {
    Conflict,
    Io(std::io::Error),
    Ssh(SshError),
    Tunnel(String),
}

/// Only application traffic carried inside the tunnel counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capability {
    TcpStream,
    UdpDatagrams,
}

/// A tunnel can be queried before resolving credentials or opening a socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TunnelKind {
    Ssh,
    WireGuard,
    OpenVpn,
}

impl TunnelKind {
    pub fn capabilities(self) -> &'static [Capability] {
        match self {
            Self::Ssh => &[Capability::TcpStream],
            Self::WireGuard => &[Capability::TcpStream, Capability::UdpDatagrams],
            Self::OpenVpn => &[Capability::TcpStream, Capability::UdpDatagrams],
        }
    }
}

pub use rfb_datagram::Datagram;

impl Route {
    /// Connected, symmetric UDP. Direct sessions must retain their TCP source interface.
    pub async fn tunnel_udp(
        &self,
        peer: std::net::Ipv4Addr,
        port: u16,
    ) -> std::io::Result<Datagram> {
        match self {
            Self::WireGuard(dialer) => dialer.tunnel.bind_udp(peer, port).await,
            Self::OpenVpn(tunnel) => tunnel.bind_udp(peer, port).await,
            Self::Ssh(_) | Self::Direct => Err(std::io::ErrorKind::Unsupported.into()),
        }
    }

    pub fn capabilities(&self) -> &'static [Capability] {
        match self {
            Self::Direct => &[Capability::TcpStream, Capability::UdpDatagrams],
            Self::Ssh(_) => TunnelKind::Ssh.capabilities(),
            Self::WireGuard(_) => TunnelKind::WireGuard.capabilities(),
            Self::OpenVpn(_) => TunnelKind::OpenVpn.capabilities(),
        }
    }
    pub async fn wireguard(
        text: &str,
        dns_fallback: bool,
        connect_timeout: Duration,
    ) -> Result<Self, RouteError> {
        let options = TunnelOptions {
            dns_fallback,
            connect_timeout,
        };
        TunnelDialer::start(text, options)
            .await
            .map(Self::WireGuard)
            .map_err(|e| RouteError::Tunnel(e.to_string()))
    }
    pub async fn openvpn(text: &str, connect_timeout: Duration) -> Result<Self, RouteError> {
        let profile = rfb_openvpn::OvpnConfig::parse(text)
            .map_err(|e| RouteError::Tunnel(format!("invalid OpenVPN profile: {e}")))?;
        let options = rfb_openvpn::TunnelOptions {
            connect_timeout,
            ..Default::default()
        };
        let tunnel = rfb_openvpn::Tunnel::connect(profile, options)
            .await
            .map_err(|e| RouteError::Tunnel(e.to_string()))?;
        Ok(Self::OpenVpn(tunnel))
    }

    pub async fn tcp(&self, host: &str, port: u16) -> Result<BoxedTransport, RouteError> {
        match self {
            Self::Direct => Ok(Box::new(
                crate::connect_tcp(host, port)
                    .await
                    .map_err(RouteError::Io)?,
            )),
            Self::Ssh(client) => client.open(host, port).await.map_err(RouteError::Ssh),
            Self::WireGuard(dialer) => dialer
                .dial_tcp(host, port)
                .await
                .map_err(|e| RouteError::Tunnel(e.to_string())),
            Self::OpenVpn(tunnel) => Ok(Box::new(
                tunnel
                    .connect_tcp(host, port)
                    .await
                    .map_err(|e| RouteError::Tunnel(e.to_string()))?,
            )),
        }
    }
}
