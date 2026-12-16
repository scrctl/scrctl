//! One-shot virt-viewer files. A Proxmox host is a routing token, never a DNS name.
use crate::{Error, Result, Session, wire::Endpoint};
use rustls::{
    ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme,
    client::{
        WebPkiServerVerifier,
        danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
        verify_server_cert_signed_by_trust_anchor,
    },
    pki_types::{CertificateDer, ServerName, UnixTime},
    server::ParsedCertificate,
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use x509_cert::{Certificate, der::Decode};
use zeroize::Zeroizing;

pub struct Viewer {
    pub address: String,
    pub port: u16,
    pub proxied: bool,
    endpoint: Mutex<Option<Endpoint>>,
}

pub(crate) struct Proxy {
    address: String,
    port: u16,
    target: Zeroizing<String>,
}

fn port(s: &str) -> Result<u16> {
    s.parse::<u16>()
        .ok()
        .filter(|v| *v > 0)
        .ok_or(Error::Configuration)
}

pub(crate) fn host(s: &str) -> Result<String> {
    let s = s
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(s);
    ServerName::try_from(s).map_err(|_| Error::Configuration)?;
    Ok(s.into())
}

impl Viewer {
    pub fn parse(bytes: Vec<u8>) -> Result<Self> {
        let bytes = Zeroizing::new(bytes);
        if bytes.len() > 256 * 1024 || bytes.contains(&0) {
            return Err(Error::Configuration);
        }
        let text = std::str::from_utf8(&bytes).map_err(|_| Error::Configuration)?;
        let mut entries = HashMap::new();
        let mut section = false;
        for line in text.trim_start_matches('\u{feff}').lines() {
            let line = line.trim_start();
            if line.is_empty() || line.starts_with(['#', ';']) {
                continue;
            }
            if !section && line.trim_end() == "[virt-viewer]" {
                section = true;
                continue;
            }
            if !section || line.starts_with('[') {
                return Err(Error::Configuration);
            }
            let (key, value) = line.split_once('=').ok_or(Error::Configuration)?;
            if entries.insert(key.trim_end(), value.trim_start()).is_some() {
                return Err(Error::Configuration);
            }
        }
        Self::from_entries(entries)
    }

    pub(crate) fn from_entries(entries: HashMap<&str, &str>) -> Result<Self> {
        let get = |k: &str| {
            entries
                .get(k)
                .copied()
                .filter(|s| !s.is_empty())
                .ok_or(Error::Configuration)
        };
        if get("type")? != "spice" {
            return Err(Error::Configuration);
        }
        let tls_port = port(get("tls-port")?)?;
        let ca = entries.get("ca").map(|s| s.replace("\\n", "\n"));
        let ticket = entries.get("password").copied().unwrap_or_default();
        let subject = entries.get("host-subject").copied();
        let (address, endpoint_port, proxy) = if let Some(proxy) = entries.get("proxy") {
            let (hostname, p) = proxy
                .strip_prefix("http://")
                .and_then(|s| s.rsplit_once(':'))
                .ok_or(Error::Configuration)?;
            let address = host(hostname)?;
            let p = port(p)?;
            let target = get("host")?;
            if !target.starts_with("pvespiceproxy:")
                || target.len() > 1024
                || !target
                    .bytes()
                    .all(|v| v.is_ascii_alphanumeric() || b":.-_".contains(&v))
                || ca.is_none()
                || subject.is_none()
                || ticket.is_empty()
            {
                return Err(Error::Configuration);
            }
            let proxy = Proxy {
                address: address.clone(),
                port: p,
                target: Zeroizing::new(format!("{target}:{tls_port}")),
            };
            (address, p, Some(proxy))
        } else {
            (host(get("host")?)?, tls_port, None)
        };
        let proxied = proxy.is_some();
        let endpoint = Endpoint::from_viewer(
            address.clone(),
            tls_port,
            ticket.into(),
            ca.as_deref(),
            subject,
            proxy,
        )?;
        Ok(Self {
            address,
            port: endpoint_port,
            proxied,
            endpoint: Mutex::new(Some(endpoint)),
        })
    }

    pub(crate) fn with_route(mut self, route: crate::Route) -> Result<Self> {
        self.endpoint
            .get_mut()
            .map_err(|_| Error::Closed)?
            .as_mut()
            .ok_or(Error::Closed)?
            .route = route;
        Ok(self)
    }

    pub async fn connect(&self, view_only: bool) -> Result<Session> {
        let ep = self
            .endpoint
            .lock()
            .map_err(|_| Error::Closed)?
            .take()
            .ok_or(Error::Closed)?;
        Session::connect_endpoint(ep, view_only).await
    }
}

impl Proxy {
    pub(crate) async fn open(&self, route: &crate::Route) -> Result<crate::BoxedTransport> {
        let mut tcp = crate::dial(route, &self.address, self.port).await?;
        let t = self.target.as_str();
        let req = Zeroizing::new(format!("CONNECT {t} HTTP/1.1\r\nHost: {t}\r\n\r\n"));
        tcp.write_all(req.as_bytes()).await?;
        // A rejected CONNECT may include an error body in the same read.
        // Stop at the first header delimiter, including across read boundaries.
        const MAX_HEADER: usize = 16 * 1024;
        let mut header = Vec::with_capacity(512);
        let mut buf = [0; 512];
        loop {
            let limit = buf.len().min(MAX_HEADER - header.len());
            if limit == 0 {
                return Err(Error::Protocol);
            }
            let n = tcp.read(&mut buf[..limit]).await?;
            if n == 0 {
                return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
            }
            let start = header.len().saturating_sub(3);
            header.extend_from_slice(&buf[..n]);
            if let Some(i) = header[start..].windows(4).position(|w| w == b"\r\n\r\n") {
                let end = start + i + 4;
                check_connect_response(&header[..end])?;
                // On success the TLS peer must wait for our ClientHello.
                if end != header.len() {
                    return Err(Error::Protocol);
                }
                break;
            }
        }
        Ok(tcp)
    }
}

fn check_connect_response(header: &[u8]) -> Result<()> {
    let line = header
        .split(|b| *b == b'\r')
        .next()
        .ok_or(Error::Protocol)?;
    let mut fields = line.split(|b| *b == b' ');
    if !matches!(fields.next(), Some(b"HTTP/1.1" | b"HTTP/1.0")) {
        return Err(Error::Protocol);
    }
    // PVE spiceproxy reports invalid routing tickets as HTTP 401. Only
    // explicit ticket rejection should cause a new console to be issued.
    match fields.next() {
        Some(b"200") => Ok(()),
        Some(b"401") => Err(Error::Proxy),
        Some(b"502" | b"503" | b"504") => {
            Err(std::io::Error::other("SPICE proxy unavailable").into())
        }
        _ => Err(Error::Protocol),
    }
}

// Proxmox authenticates the server by its full certificate subject, in X509_NAME_oneline
// order. Verify the chain, validity and server EKU with WebPKI before matching the DN.
#[derive(Debug)]
struct SubjectVerifier {
    roots: Arc<RootCertStore>,
    standard: Arc<WebPkiServerVerifier>,
    expected: String,
}
impl ServerCertVerifier for SubjectVerifier {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _name: &ServerName<'_>,
        _ocsp: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        let provider = rustls::crypto::ring::default_provider();
        verify_server_cert_signed_by_trust_anchor(
            &ParsedCertificate::try_from(leaf)?,
            &self.roots,
            intermediates,
            now,
            provider.signature_verification_algorithms.all,
        )?;
        let subject = Certificate::from_der(leaf.as_ref())
            .map_err(|_| rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding))?
            .tbs_certificate
            .subject;
        if !subject
            .0
            .iter()
            .map(ToString::to_string)
            .eq(self.expected.split(',').map(str::to_owned))
        {
            return Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::NotValidForName,
            ));
        }
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        s: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.standard.verify_tls12_signature(m, c, s)
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        s: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.standard.verify_tls13_signature(m, c, s)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.standard.supported_verify_schemes()
    }
}

pub(crate) fn tls(roots: RootCertStore, subject: Option<&str>) -> Result<ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|_| Error::Configuration)?;
    if let Some(subject) = subject {
        if subject.is_empty() || subject.len() > 4096 {
            return Err(Error::Certificate);
        }
        let roots = Arc::new(roots);
        let standard = WebPkiServerVerifier::builder_with_provider(roots.clone(), provider)
            .build()
            .map_err(|_| Error::Certificate)?;
        let verifier = SubjectVerifier {
            roots,
            standard,
            expected: subject.to_string(),
        };
        let mut cfg = builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth();
        cfg.enable_sni = false;
        Ok(cfg)
    } else {
        Ok(builder.with_root_certificates(roots).with_no_client_auth())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_only_tls_viewers() {
        let ok = "[virt-viewer]\r\ntype=spice\r\nhost=localhost\r\ntls-port=5901\r\npassword=sample==\r\n";
        let file = Viewer::parse(ok.as_bytes().to_vec()).unwrap();
        assert_eq!(file.address, "localhost");
        assert_eq!(file.port, 5901);
        assert!(!file.proxied);
        for invalid in [
            ok.replace("tls-port", "port"),
            ok.replace("spice", "vnc"),
            ok.replace("5901", "0"),
            format!("{ok}host=other"),
            format!("{ok}proxy=http://proxy:3128"),
            ok.replace("localhost", "localhost\rjunk"),
            format!("{ok}[another]\n"),
        ] {
            assert!(Viewer::parse(invalid.into_bytes()).is_err());
        }
        assert!(Viewer::parse(vec![b' '; 256 * 1024 + 1]).is_err());
    }

    #[test]
    fn only_invalid_proxy_tickets_request_renewal() {
        assert!(check_connect_response(b"HTTP/1.0 200 OK\r\n\r\n").is_ok());
        for line in ["HTTP/1.1 403 Forbidden", "bad 401", "HTTP/1.1 4010", ""] {
            assert!(matches!(
                check_connect_response(line.as_bytes()),
                Err(Error::Protocol)
            ));
        }
        assert!(matches!(
            check_connect_response(b"HTTP/1.1 502 Bad Gateway\r\n\r\n"),
            Err(Error::Network(_))
        ));
    }

    #[tokio::test]
    async fn refuses_proxy_denial_before_tls() {
        assert_proxy_denial(b"HTTP/1.1 401 Unauthorized\r\n\r\n").await;
    }

    #[tokio::test]
    async fn recognizes_ticket_rejection_with_inline_error_body() {
        assert_proxy_denial(
            b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 14\r\n\r\ninvalid ticket",
        )
        .await;
    }

    #[tokio::test]
    async fn recognizes_rejection_across_header_read_boundary() {
        let mut response =
            b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 14\r\nX-Padding: ".to_vec();
        response.resize(510, b'x');
        response.extend_from_slice(b"\r\n\r\ninvalid ticket");
        assert_proxy_denial(&response).await;
    }

    async fn assert_proxy_denial(response: &[u8]) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = Proxy {
            address: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
            target: Zeroizing::new("pvespiceproxy:sample:5901".into()),
        };
        let (result, ()) = tokio::join!(proxy.open(&crate::Route::Direct), async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut req = [0; 512];
            assert!(stream.read(&mut req).await.unwrap() > 0);
            stream.write_all(response).await.unwrap();
        });
        assert!(matches!(result, Err(Error::Proxy)));
    }
}
