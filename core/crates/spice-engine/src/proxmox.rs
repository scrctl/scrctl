//! Proxmox VE console discovery. Only the verified API origin receives the
//! login, session cookie and CSRF token. No HTTP redirects or disk cookie jar.
use crate::{Error, Result, Viewer, viewer};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Request, body::Bytes, client::conn::http1, header};
use hyper_util::rt::TokioIo;
use rustls::{
    ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme,
    client::{
        WebPkiServerVerifier,
        danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    },
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::time::timeout;
use tokio_rustls::{TlsConnector, client::TlsStream};
use zeroize::Zeroizing;

const LIMIT: Duration = Duration::from_secs(15);
const MAX_BODY: usize = 4 * 1024 * 1024;

#[derive(Debug)]
struct ApiVerifier {
    standard: Arc<WebPkiServerVerifier>,
    pin: Option<String>,
    rejected: OnceLock<String>,
}

fn fingerprint(leaf: &CertificateDer<'_>) -> String {
    Sha256::digest(leaf.as_ref())
        .iter()
        .map(|x| format!("{x:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

impl ServerCertVerifier for ApiVerifier {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        if let Some(pin) = &self.pin {
            if pin == &fingerprint(leaf) {
                return Ok(ServerCertVerified::assertion());
            }
            return Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ));
        }
        self.standard
            .verify_server_cert(leaf, chain, name, ocsp, now)
            .inspect_err(|_| {
                let _ = self.rejected.set(fingerprint(leaf));
            })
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

struct Origin {
    route: crate::Route,
    host: String,
    port: u16,
    tls: TlsConnector,
}

struct Authorization {
    cookie: Zeroizing<String>,
    csrf: Zeroizing<String>,
}

pub struct Client {
    origin: Origin,
    auth: Authorization,
}

pub struct Machine {
    pub vm_id: u32,
    pub name: String,
    pub node: String,
    pub running: bool,
}

fn form(pairs: &[(&str, &str)]) -> String {
    form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs.iter().copied())
        .finish()
}

impl Origin {
    fn new(host: &str, port: u16, pin: Option<String>) -> Result<(Self, Arc<ApiVerifier>)> {
        let host = viewer::host(host)?;
        if port == 0 || pin.as_ref().is_some_and(|p| p.len() != 95) {
            return Err(Error::Configuration);
        }
        let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let standard =
            WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
                .build()
                .map_err(|_| Error::Certificate)?;
        let verifier = Arc::new(ApiVerifier {
            standard,
            pin,
            rejected: OnceLock::new(),
        });
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|_| Error::Configuration)?
            .dangerous()
            .with_custom_certificate_verifier(verifier.clone())
            .with_no_client_auth();
        Ok((
            Self {
                route: crate::Route::Direct,
                host,
                port,
                tls: TlsConnector::from(Arc::new(config)),
            },
            verifier,
        ))
    }

    async fn connect(&self) -> Result<TlsStream<crate::BoxedTransport>> {
        let name = ServerName::try_from(self.host.clone()).map_err(|_| Error::Configuration)?;
        let tcp = crate::dial(&self.route, &self.host, self.port).await?;
        self.tls.connect(name, tcp).await.map_err(|_| Error::Tls)
    }

    async fn request(
        &self,
        path: &str,
        body: Option<String>,
        auth: Option<&Authorization>,
    ) -> Result<Value> {
        timeout(LIMIT, self.exchange(path, body, auth))
            .await
            .map_err(|_| Error::Timeout)?
    }

    async fn exchange(
        &self,
        path: &str,
        body: Option<String>,
        auth: Option<&Authorization>,
    ) -> Result<Value> {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let mut builder = Request::builder()
            .uri(format!("/api2/json/{path}"))
            .header(header::HOST, format!("{host}:{}", self.port))
            .header(header::CONNECTION, "close")
            .header(header::ACCEPT, "application/json");
        if body.is_some() {
            builder = builder
                .method("POST")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        }
        if let Some(auth) = auth {
            builder = builder.header(header::COOKIE, auth.cookie.as_str());
            if body.is_some() {
                builder = builder.header("CSRFPreventionToken", auth.csrf.as_str());
            }
        }
        let request = builder
            .body(Full::new(Bytes::from(body.unwrap_or_default())))
            .map_err(|_| Error::Protocol)?;
        let stream = self.connect().await?;
        let (mut tx, conn) = http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|_| Error::Protocol)?;
        // Drive the HTTP connection only for the lifetime of this request.
        let read = async move {
            let response = tx
                .send_request(request)
                .await
                .map_err(|_| Error::Protocol)?;
            match response.status().as_u16() {
                200 => {}
                401 => return Err(Error::Authentication),
                _ => return Err(Error::Protocol),
            }
            let bytes = Limited::new(response.into_body(), MAX_BODY)
                .collect()
                .await
                .map_err(|_| Error::Protocol)?
                .to_bytes();
            let mut json: Value = serde_json::from_slice(&bytes).map_err(|_| Error::Protocol)?;
            json.get_mut("data")
                .filter(|v| !v.is_null())
                .map(Value::take)
                .ok_or(Error::Protocol)
        };
        tokio::pin!(read);
        tokio::select! {
            result=&mut read=>result,
            _=conn=>read.await,
        }
    }
}

/// The probe sends no HTTP request. A rejected certificate stops the handshake.
pub async fn certificate(host: &str, port: u16) -> Result<String> {
    certificate_via(host, port, crate::Route::Direct).await
}
pub async fn certificate_via(host: &str, port: u16, route: crate::Route) -> Result<String> {
    let (mut origin, verifier) = Origin::new(host, port, None)?;
    origin.route = route;
    match timeout(LIMIT, origin.connect())
        .await
        .map_err(|_| Error::Timeout)?
    {
        Ok(_) => Ok(String::new()),
        Err(e) => verifier.rejected.get().cloned().ok_or(e),
    }
}

fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key]
        .as_str()
        .filter(|s| !s.is_empty() && !s.contains(['\r', '\n', '\0']))
        .ok_or(Error::Protocol)
}

fn number(value: &Value) -> Result<u32> {
    value
        .as_u64()
        .and_then(|x| u32::try_from(x).ok())
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|x| *x > 0)
        .ok_or(Error::Protocol)
}

fn authorization(data: &Value) -> Result<Authorization> {
    let ticket = field(data, "ticket")?;
    if !ticket.starts_with("PVE:")
        || ticket.starts_with("PVE:tfa!")
        || data["NeedTFA"].as_bool() == Some(true)
        || data["NeedTFA"].as_u64() == Some(1)
        || ticket.contains(';')
    {
        return Err(Error::Authentication);
    }
    Ok(Authorization {
        cookie: Zeroizing::new(format!("PVEAuthCookie={ticket}")),
        csrf: Zeroizing::new(field(data, "CSRFPreventionToken")?.into()),
    })
}

fn machines(data: &Value) -> Result<Vec<Machine>> {
    let mut machines = Vec::new();
    for row in data.as_array().ok_or(Error::Protocol)? {
        if row["type"] != "qemu"
            || matches!(&row["template"], Value::Bool(true))
            || row["template"] == 1
            || row["template"] == "1"
        {
            continue;
        }
        let vm_id = number(&row["vmid"])?;
        let node = field(row, "node")?;
        if !node.starts_with(|c: char| c.is_ascii_alphanumeric())
            || !node
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        {
            return Err(Error::Protocol);
        }
        let name = row["name"]
            .as_str()
            .filter(|s| !s.trim().is_empty() && !s.contains(char::is_control))
            .map(str::to_owned)
            .unwrap_or_else(|| format!("VM {vm_id}"));
        machines.push(Machine {
            vm_id,
            node: node.into(),
            name,
            running: row["status"] == "running",
        });
    }
    machines.sort_by_key(|m| m.vm_id);
    Ok(machines)
}

fn console(host: &str, data: &Value) -> Result<Viewer> {
    let mut entries = std::collections::HashMap::new();
    for key in ["type", "host", "proxy", "host-subject", "password"] {
        entries.insert(key, field(data, key)?);
    }
    let port = number(&data["tls-port"])?.to_string();
    entries.insert("tls-port", &port);
    entries.insert(
        "ca",
        data["ca"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(Error::Protocol)?,
    );
    let viewer = Viewer::from_entries(entries)?;
    if !viewer.proxied || !viewer.address.eq_ignore_ascii_case(host) {
        return Err(Error::Protocol);
    }
    Ok(viewer)
}

impl Client {
    pub async fn login(
        host: &str,
        port: u16,
        username: &str,
        password: String,
        pin: Option<String>,
    ) -> Result<Self> {
        Self::login_via(host, port, username, password, pin, crate::Route::Direct).await
    }
    pub async fn login_via(
        host: &str,
        port: u16,
        username: &str,
        password: String,
        pin: Option<String>,
        route: crate::Route,
    ) -> Result<Self> {
        let password = Zeroizing::new(password);
        let (mut origin, _) = Origin::new(host, port, pin)?;
        origin.route = route;
        if !username
            .rsplit_once('@')
            .is_some_and(|(user, realm)| !user.is_empty() && !realm.is_empty())
            || password.is_empty()
        {
            return Err(Error::Configuration);
        }
        let body = form(&[("username", username), ("password", &password)]);
        drop(password);
        let data = origin.request("access/ticket", Some(body), None).await?;
        Ok(Self {
            origin,
            auth: authorization(&data)?,
        })
    }

    pub async fn machines(&self) -> Result<Vec<Machine>> {
        machines(
            &self
                .origin
                .request("cluster/resources?type=vm", None, Some(&self.auth))
                .await?,
        )
    }

    pub async fn open_console(&self, vm_id: u32) -> Result<Viewer> {
        // A saved VM may have migrated. Always resolve its current node first.
        let machine = self
            .machines()
            .await?
            .into_iter()
            .find(|m| m.vm_id == vm_id && m.running)
            .ok_or(Error::Protocol)?;
        let path = format!("nodes/{}/qemu/{vm_id}/spiceproxy", machine.node);
        let body = form(&[("proxy", &self.origin.host)]);
        console(
            &self.origin.host,
            &self
                .origin
                .request(&path, Some(body), Some(&self.auth))
                .await?,
        )?
        .with_route(self.origin.route.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn inventory_excludes_containers_templates_and_invalid_nodes() {
        let v = machines(&json!([
            {"type":"lxc"},
            {"type":"qemu","template":1},
            {"type":"qemu","template":true},
            {"type":"qemu","node":"node-2","vmid":"120","name":"Windows","status":"running"},
            {"type":"qemu","node":"node-1","vmid":110,"status":"stopped"}
        ]))
        .unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].name, "VM 110");
        assert!(!v[0].running);
        assert_eq!(v[1].name, "Windows");
        assert!(v[1].running);
        for node in ["..", "node/path", "node?bad", "node\r\n"] {
            assert!(machines(&json!([{"type":"qemu","node":node,"vmid":100}])).is_err());
        }
    }
    #[test]
    fn never_use_a_challenge_or_malformed_cookie_as_a_session() {
        for ticket in ["PVE:tfa!test", "PVE:x;other=y", "PVE:x\r\n", "invalid"] {
            assert!(authorization(&json!({"ticket":ticket,"CSRFPreventionToken":"test"})).is_err());
        }
        assert!(
            authorization(
                &json!({"ticket":"PVE:challenge","NeedTFA":1,"CSRFPreventionToken":"test"})
            )
            .is_err()
        );
        assert!(Origin::new("https://pve/path", 8006, None).is_err());
        assert!(Origin::new("localhost", 0, None).is_err());
    }
}
