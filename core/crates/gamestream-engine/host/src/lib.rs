//! A direct, deadline-bound client for Sunshine's GameStream host service.
//! Discovery is untrusted. Only an explicit PIN pairing creates credentials,
//! and all subsequent calls require both a pinned host certificate and mTLS.
//! Dropping a request cancels its local network I/O. No operation ever sends
//! a request to end a running application.
//!
//! See [Sunshine's NVHTTP documentation](https://docs.lizardbyte.dev/projects/sunshine/master/namespacenvhttp.html)
//! for the pairing phases and GameStream request semantics.
mod address;
mod credentials;
mod error;
mod http;
mod pair;
mod tls;
mod xml;

#[cfg(test)]
mod tests;

use std::fmt;
use std::net::{IpAddr, SocketAddr};

use zeroize::{Zeroize, Zeroizing};

pub use address::{DEFAULT_HTTP_PORT, HostAddress};
pub use credentials::Credentials;
pub use error::HostError;
pub use pair::generate_pin;

use http::{REQUEST_TIMEOUT, START_TIMEOUT};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerInfo {
    pub hostname: String,
    pub unique_id: String,
    pub app_version: String,
    pub https_port: u16,
    pub paired: bool,
    /// Zero if the host has no running application.
    pub current_game: u32,
    pub codec_support: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct App {
    pub id: u32,
    pub title: String,
    pub hdr_supported: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaunchConfig {
    pub app_id: u32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub host_audio: bool,
    /// The current client requires true. Plaintext is never selected as a fallback.
    pub encrypted_rtsp: bool,
}

pub struct LaunchResult {
    /// Host-provided metadata only. Use peer for the connection.
    pub session_url: String,
    pub peer_ip: IpAddr,
    pub peer: SocketAddr,
    pub encrypted: bool,
    pub ri_key: [u8; 16],
    pub ri_key_id: u32,
}

impl fmt::Debug for LaunchResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LaunchResult")
            .field("encrypted", &self.encrypted)
            .finish_non_exhaustive()
    }
}

impl Drop for LaunchResult {
    fn drop(&mut self) {
        self.ri_key.zeroize();
        self.ri_key_id.zeroize();
    }
}

#[derive(Clone, Debug)]
pub struct HostClient {
    address: HostAddress,
}

impl HostClient {
    pub fn new(address: HostAddress) -> Self {
        Self { address }
    }

    /// Unauthenticated host metadata. Even if the HTTP service claims a
    /// successful pairing, this call always returns paired=false.
    pub async fn probe(&self) -> Result<ServerInfo, HostError> {
        self.probe_with_peer().await.map(|(info, _)| info)
    }

    async fn probe_with_peer(&self) -> Result<(ServerInfo, SocketAddr), HostError> {
        let (response, peer) = self
            .fetch(None, None, "/serverinfo", REQUEST_TIMEOUT)
            .await?;
        Ok((
            response.root.server_info(self.address.http_port(), false)?,
            peer,
        ))
    }

    /// Confirm the persisted client is still authorized by this exact host.
    pub async fn server_info(&self, credentials: &Credentials) -> Result<ServerInfo, HostError> {
        self.authenticated_info(credentials, None).await
    }

    async fn authenticated_info(
        &self,
        credentials: &Credentials,
        peer: Option<SocketAddr>,
    ) -> Result<ServerInfo, HostError> {
        let path = format!(
            "/serverinfo?uniqueid={}",
            hex::encode(credentials.client.id)
        );
        let (response, _) = self
            .fetch(Some(credentials), peer, &path, REQUEST_TIMEOUT)
            .await?;
        let info = response.root.server_info(self.address.http_port(), true)?;
        if info.unique_id != credentials.host_id || info.https_port != credentials.https_port {
            return Err(HostError::HostIdentity);
        }
        if !info.paired {
            return Err(HostError::Unauthorized);
        }
        Ok(info)
    }

    pub async fn applist(&self, credentials: &Credentials) -> Result<Vec<App>, HostError> {
        let path = format!("/applist?uniqueid={}", hex::encode(credentials.client.id));
        let (response, _) = self
            .fetch(Some(credentials), None, &path, REQUEST_TIMEOUT)
            .await?;
        Ok(response.apps)
    }

    /// Start the selected application exactly once. Never retries as a resume.
    pub async fn launch(
        &self,
        credentials: &Credentials,
        config: &LaunchConfig,
    ) -> Result<LaunchResult, HostError> {
        self.start(credentials, config, false).await
    }

    /// Explicitly rejoin the existing application with new session keys.
    pub async fn resume(
        &self,
        credentials: &Credentials,
        config: &LaunchConfig,
    ) -> Result<LaunchResult, HostError> {
        self.start(credentials, config, true).await
    }

    async fn start(
        &self,
        credentials: &Credentials,
        config: &LaunchConfig,
        resume: bool,
    ) -> Result<LaunchResult, HostError> {
        if !config.encrypted_rtsp {
            return Err(HostError::EncryptionRequired);
        }
        if !(1..=i32::MAX as u32).contains(&config.app_id)
            || ![config.width, config.height]
                .iter()
                .all(|d| (2..=16384).contains(d) && d.is_multiple_of(2))
            || !(1..=1000).contains(&config.fps)
        {
            return Err(HostError::InvalidLaunch);
        }
        let (operation, success) = if resume {
            ("resume", "resume")
        } else {
            ("launch", "gamesession")
        };
        let key = Zeroizing::new(random::<16>()?);
        let key_id = u32::from_be_bytes(random()?) & i32::MAX as u32;
        let key_hex = Zeroizing::new(hex::encode(*key));
        let path = Zeroizing::new(format!(
            "/{operation}?uniqueid={}&appid={}&mode={}x{}x{}&additionalStates=1&sops=0&corever=1\
             &rikey={}&rikeyid={key_id}&localAudioPlayMode={}&surroundAudioInfo=196610\
             &remoteControllersBitmap=0&gcmap=0&hdrMode=0",
            hex::encode(credentials.client.id),
            config.app_id,
            config.width,
            config.height,
            config.fps,
            key_hex.as_str(),
            u8::from(config.host_audio),
        ));
        let (response, mut peer) = self
            .fetch(Some(credentials), None, &path, START_TIMEOUT)
            .await?;
        if response.root.required(success)? != "1" {
            return Err(HostError::InvalidResponse);
        }
        let session_url = response.root.required("sessionUrl0")?;
        peer.set_port(address::session_port(session_url)?);
        Ok(LaunchResult {
            session_url: session_url.to_owned(),
            peer_ip: peer.ip(),
            peer,
            encrypted: true,
            ri_key: *key,
            ri_key_id: key_id,
        })
    }
}

fn random<const N: usize>() -> Result<[u8; N], HostError> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|_| HostError::Crypto)?;
    Ok(bytes)
}
