//! No desktop protocol or target credentials are needed to establish a tunnel.
use super::{
    EngineOpenVpnSettings, EngineSshAuth, EngineSshSettings, EngineWireGuardSettings,
    ProxmoxClient, SessionFailure, SshAuthConfig, spice, to_failure,
};
use rfb_io::route::{Capability, TunnelKind, open_tunnel};
use std::sync::Arc;

#[derive(uniffi::Enum)]
pub enum NetworkTunnelKind {
    Ssh,
    WireGuard,
    OpenVpn,
}

#[derive(uniffi::Enum)]
pub enum NetworkCapability {
    TcpStream,
    UdpDatagrams,
}

#[uniffi::export]
pub fn network_tunnel_capabilities(kind: NetworkTunnelKind) -> Vec<NetworkCapability> {
    let tunnel = match kind {
        NetworkTunnelKind::Ssh => TunnelKind::Ssh,
        NetworkTunnelKind::WireGuard => TunnelKind::WireGuard,
        NetworkTunnelKind::OpenVpn => TunnelKind::OpenVpn,
    };
    tunnel
        .capabilities()
        .iter()
        .map(|capability| match capability {
            Capability::TcpStream => NetworkCapability::TcpStream,
            Capability::UdpDatagrams => NetworkCapability::UdpDatagrams,
        })
        .collect()
}

#[derive(uniffi::Enum)]
pub enum TunnelSpec {
    WireGuard {
        profile: String,
    },
    OpenVpn {
        profile: String,
    },
    Ssh {
        host: String,
        port: u16,
        username: String,
        auth: SshAuthConfig,
        fingerprint: Option<String>,
    },
}

#[derive(uniffi::Object)]
pub struct NetworkRoute(pub(crate) rfb_io::route::Route);

#[uniffi::export(async_runtime = "tokio")]
pub async fn open_network_tunnel(spec: TunnelSpec) -> Result<Arc<NetworkRoute>, SessionFailure> {
    let route = match spec {
        TunnelSpec::WireGuard { profile } => {
            open_tunnel(
                Some(&EngineWireGuardSettings {
                    wg_quick: profile,
                    dns_fallback: false,
                    connect_timeout_secs: 30,
                }),
                None,
                None,
            )
            .await
        }
        TunnelSpec::OpenVpn { profile } => {
            open_tunnel(
                None,
                Some(&EngineOpenVpnSettings {
                    profile,
                    connect_timeout_secs: 30,
                }),
                None,
            )
            .await
        }
        TunnelSpec::Ssh {
            host,
            port,
            username,
            auth,
            fingerprint,
        } => {
            let auth = match auth {
                SshAuthConfig::Password { password } => EngineSshAuth::Password(password),
                SshAuthConfig::PrivateKey { pem, passphrase } => {
                    EngineSshAuth::PrivateKey { pem, passphrase }
                }
            };
            open_tunnel(
                None,
                None,
                Some(&EngineSshSettings {
                    host,
                    port,
                    username,
                    auth,
                    host_key_fingerprint: fingerprint,
                }),
            )
            .await
        }
    }
    .map_err(|e| to_failure(e.into()))?
    .ok_or_else(|| spice::failure(spice_engine::Error::Tunnel))?;
    Ok(Arc::new(NetworkRoute(route)))
}

#[uniffi::export(async_runtime = "tokio")]
impl NetworkRoute {
    pub async fn certificate(&self, host: String, port: u16) -> Result<String, SessionFailure> {
        spice_engine::proxmox::certificate_via(&host, port, self.0.clone())
            .await
            .map_err(spice::failure)
    }
    pub async fn login(
        &self,
        host: String,
        port: u16,
        username: String,
        password: String,
        fingerprint: Option<String>,
    ) -> Result<Arc<ProxmoxClient>, SessionFailure> {
        let client = spice_engine::proxmox::Client::login_via(
            &host,
            port,
            &username,
            password,
            fingerprint,
            self.0.clone(),
        )
        .await
        .map_err(spice::failure)?;
        Ok(Arc::new(ProxmoxClient(client)))
    }
}
