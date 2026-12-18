//! SPICE 2.2 link and mini-header framing. A separate verified TLS connection
//! is required for every channel, including inputs and cursor.
use crate::{Error, Result};
use rsa::{Oaep, RsaPublicKey, pkcs8::DecodePublicKey};
use rustls::{RootCertStore, pki_types::ServerName};
use std::{sync::Arc, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_rustls::{TlsConnector, client::TlsStream};
use zeroize::Zeroizing;

fn display_caps(avc: bool) -> u32 {
    // Sized streams, monitors, LZ4, preferred compression and multi-codec MJPEG.
    let base = 1 | (1 << 1) | (1 << 5) | (1 << 6) | (1 << 8) | (1 << 9);
    if avc { base | (1 << 11) } else { base }
}

#[test]
fn avc_is_optional_and_mjpeg_always_available() {
    assert_eq!(display_caps(true) ^ display_caps(false), 1 << 11);
    assert_ne!(display_caps(false) & (1 << 9), 0);
}

pub(crate) struct Endpoint {
    pub traffic: rfb_io::traffic::Traffic,
    pub(crate) route: crate::Route,
    host: String,
    port: u16,
    ticket: Zeroizing<Vec<u8>>,
    tls: TlsConnector,
    proxy: Option<crate::viewer::Proxy>,
}

impl Endpoint {
    pub fn new(host: String, port: u16, ticket: String, ca: Option<&str>) -> Result<Self> {
        Self::from_viewer(host, port, ticket, ca, None, None)
    }
    pub fn from_viewer(
        host: String,
        port: u16,
        ticket: String,
        ca: Option<&str>,
        subject: Option<&str>,
        proxy: Option<crate::viewer::Proxy>,
    ) -> Result<Self> {
        let mut ticket = Zeroizing::new(ticket.into_bytes());
        if ticket.len() > 85 || ticket.contains(&0) || port == 0 || host.trim().is_empty() {
            return Err(Error::Configuration);
        }
        ticket.push(0);
        let mut roots = RootCertStore::empty();
        if let Some(ca) = ca {
            if ca.len() > 1024 * 1024 {
                return Err(Error::Certificate);
            }
            for cert in rustls_pemfile::certs(&mut ca.as_bytes()) {
                roots
                    .add(cert.map_err(|_| Error::Certificate)?)
                    .map_err(|_| Error::Certificate)?;
            }
            if roots.is_empty() {
                return Err(Error::Certificate);
            }
        } else {
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        }
        let cfg = crate::viewer::tls(roots, subject)?;
        Ok(Self {
            traffic: Default::default(),
            route: crate::Route::Direct,
            proxy,
            host,
            port,
            ticket,
            tls: TlsConnector::from(Arc::new(cfg)),
        })
    }

    pub async fn link(&self, session: u32, kind: u8, id: u8) -> Result<Channel> {
        tokio::time::timeout(Duration::from_secs(12), self.open(session, kind, id))
            .await
            .map_err(|_| Error::Timeout)?
    }

    async fn open(&self, session: u32, kind: u8, id: u8) -> Result<Channel> {
        let name = ServerName::try_from(self.host.clone()).map_err(|_| Error::Configuration)?;
        let tcp = match &self.proxy {
            Some(proxy) => proxy.open(&self.route).await?,
            None => crate::dial(&self.route, &self.host, self.port).await?,
        };

        let mut io = self
            .tls
            .connect(name, self.traffic.wrap(tcp))
            .await
            .map_err(|_| Error::Tls)?;
        let mut req = b"REDQ".to_vec();
        for value in [2u32, 2, 26, session] {
            req.extend(value.to_le_bytes());
        }
        req.extend([kind, id]);
        // common: explicit auth selection, SPICE ticket and mini headers.
        // display: monitor configuration and preferred compression.
        // Probe off the async runtime once. A failed or unsupported device
        // must not offer H.264 or send a preferred-codec request for it.
        #[cfg(target_os = "android")]
        let avc = kind == 2
            && tokio::task::spawn_blocking(spice_android_video::available)
                .await
                .unwrap_or(false);
        #[cfg(not(target_os = "android"))]
        let avc = kind == 2 && cfg!(target_vendor = "apple");
        let caps = match kind {
            1 => 1 << 2, // SPICE_MAIN_CAP_AGENT_CONNECTED_TOKENS
            2 => display_caps(avc),
            _ => 0,
        };
        for value in [1u32, 1, 18, 11, caps] {
            req.extend(value.to_le_bytes());
        }
        io.write_all(&req).await?;
        let mut header = [0; 16];
        io.read_exact(&mut header).await?;
        if &header[..4] != b"REDQ" || u32_at(&header, 4)? != 2 {
            return Err(Error::Version);
        }
        let len = u32_at(&header, 12)? as usize;
        if !(178..=65536).contains(&len) {
            return Err(Error::Protocol);
        }
        let mut reply = vec![0; len];
        io.read_exact(&mut reply).await?;
        if u32_at(&reply, 0)? != 0 {
            return Err(Error::Protocol);
        }
        let common = u32_at(&reply, 166)? as usize;
        let specific = u32_at(&reply, 170)? as usize;
        let offset = u32_at(&reply, 174)? as usize;
        if offset < 178
            || offset > len
            || common == 0
            || common > (len - offset) / 4
            || specific > (len - offset) / 4 - common
        {
            return Err(Error::Protocol);
        }
        let flags = u32_at(&reply, offset)?;
        if flags & 11 != 11 {
            return Err(Error::Version);
        }
        let peer_caps = if specific > 0 {
            u32_at(&reply, offset + 4 * common)?
        } else {
            0
        };
        // RSA-OAEP/SHA-1 is the SPICE ticket format inside the verified TLS tunnel.
        let key = RsaPublicKey::from_public_key_der(&reply[4..166]).map_err(|_| Error::Protocol)?;
        let encrypted = key
            .encrypt(&mut rand::rng(), Oaep::<sha1::Sha1>::new(), &self.ticket)
            .map_err(|_| Error::Protocol)?;
        if encrypted.len() != 128 {
            return Err(Error::Protocol);
        }
        io.write_u32_le(1).await?;
        io.write_all(&encrypted).await?;
        match io.read_u32_le().await? {
            0 => (),
            7 => return Err(Error::Authentication), // SPICE_LINK_ERR_PERMISSION_DENIED
            _ => return Err(Error::Protocol),
        }
        let (io, writer) = tokio::io::split(io);
        Ok(Channel {
            io,
            writer: Writer(Arc::new(tokio::sync::Mutex::new(writer))),
            peer_caps,
            avc,
            window: 0,
            left: 0,
            kind,
        })
    }
}

pub(crate) struct Channel {
    io: tokio::io::ReadHalf<TlsStream<crate::BoxedTransport>>,
    pub writer: Writer,
    pub peer_caps: u32,
    pub avc: bool,
    window: u32,
    left: u32,
    kind: u8,
}

#[derive(Clone)]
pub(crate) struct Writer(
    Arc<tokio::sync::Mutex<tokio::io::WriteHalf<TlsStream<crate::BoxedTransport>>>>,
);
impl Writer {
    pub async fn send(&self, id: u16, body: &[u8]) -> Result<()> {
        let mut data = Vec::with_capacity(body.len() + 6);
        data.extend(id.to_le_bytes());
        data.extend((body.len() as u32).to_le_bytes());
        data.extend(body);
        self.0.lock().await.write_all(&data).await?;
        Ok(())
    }
}
impl Channel {
    // A pending write borrows just the synchronized writer, never the read half.
    pub fn send<'a>(
        &'a self,
        id: u16,
        body: &'a [u8],
    ) -> impl Future<Output = Result<()>> + Send + 'a {
        self.writer.send(id, body)
    }
    pub async fn next(&mut self) -> Result<(u16, Vec<u8>)> {
        loop {
            let id = self.io.read_u16_le().await?;
            let size = self.io.read_u32_le().await? as usize;
            let max = if self.kind == 2 {
                64 * 1024 * 1024 + 65536
            } else {
                1024 * 1024
            };
            if size > max {
                return Err(Error::Protocol);
            }
            let mut body = vec![0; size];
            self.io.read_exact(&mut body).await?;
            if self.left > 0 {
                self.left -= 1;
                if self.left == 0 {
                    self.send(2, &[]).await?;
                    self.left = self.window;
                }
            }
            match id {
                3 => {
                    self.window = u32_at(&body, 4)?;
                    self.left = self.window;
                    self.send(1, &body[..4]).await?;
                }
                4 => self.send(3, body.get(..12).ok_or(Error::Protocol)?).await?,
                6 => return Err(Error::Closed),
                5 | 7 => (),
                101.. => return Ok((id, body)),
                _ => return Err(Error::Unsupported(id)),
            }
        }
    }
}

pub fn u32_at(b: &[u8], i: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(
        b.get(i..)
            .and_then(|v| v.first_chunk())
            .copied()
            .ok_or(Error::Protocol)?,
    ))
}
pub fn u16_at(b: &[u8], i: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(
        b.get(i..)
            .and_then(|v| v.first_chunk())
            .copied()
            .ok_or(Error::Protocol)?,
    ))
}
