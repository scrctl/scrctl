//! Sunshine normally uses a self-signed, non-DNS certificate. The PIN
//! exchange authenticates its exact DER, while rustls verifies possession
//! of the corresponding key for each handshake.
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{ResolvesClientCert, Resumption};
use rustls::crypto::{
    WebPkiSupportedAlgorithms, ring::default_provider, verify_tls12_signature,
    verify_tls13_signature,
};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::sign::CertifiedKey;
use rustls::{CertificateError, ClientConfig, DigitallySignedStruct, Error, SignatureScheme};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::{TlsConnector, client::TlsStream};
use x509_cert::{Certificate, der::Decode};

use crate::{Credentials, HostError};

struct PinnedHost {
    leaf: CertificateDer<'static>,
    algorithms: WebPkiSupportedAlgorithms,
}

pub(crate) fn check_validity(leaf: &CertificateDer<'_>, now: UnixTime) -> Result<(), Error> {
    let validity = Certificate::from_der(leaf.as_ref())
        .map_err(|_| Error::InvalidCertificate(CertificateError::BadEncoding))?
        .tbs_certificate
        .validity;
    if now.as_secs() < validity.not_before.to_unix_duration().as_secs() {
        return Err(Error::InvalidCertificate(CertificateError::NotValidYet));
    }
    if now.as_secs() > validity.not_after.to_unix_duration().as_secs() {
        return Err(Error::InvalidCertificate(CertificateError::Expired));
    }
    Ok(())
}

impl fmt::Debug for PinnedHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PinnedHost([redacted])")
    }
}

impl ServerCertVerifier for PinnedHost {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        if leaf != &self.leaf {
            return Err(Error::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            ));
        }
        check_validity(leaf, now)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(message, cert, signature, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(message, cert, signature, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

/// A server-authenticated TLS connection alone is insufficient. Observe the
/// CertificateRequest on this particular connection before sending HTTP.
struct ClientCertificate {
    key: Arc<CertifiedKey>,
    requested: AtomicBool,
}

impl fmt::Debug for ClientCertificate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ClientCertificate([redacted])")
    }
}

impl ResolvesClientCert for ClientCertificate {
    fn resolve(&self, _: &[&[u8]], schemes: &[SignatureScheme]) -> Option<Arc<CertifiedKey>> {
        self.key.key.choose_scheme(schemes)?;
        self.requested.store(true, Ordering::Release);
        Some(self.key.clone())
    }

    fn has_certs(&self) -> bool {
        true
    }
}

pub(crate) async fn authenticate<T: AsyncRead + AsyncWrite + Unpin>(
    stream: T,
    name: &str,
    credentials: &Credentials,
) -> Result<TlsStream<T>, HostError> {
    let name = ServerName::try_from(name.to_owned()).map_err(|_| HostError::InvalidAddress)?;
    let provider = default_provider();
    let verifier = PinnedHost {
        leaf: credentials.server.clone(),
        algorithms: provider.signature_verification_algorithms,
    };
    let client = Arc::new(ClientCertificate {
        key: credentials.client.certified_key()?,
        requested: AtomicBool::new(false),
    });
    let mut config = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|_| HostError::Tls)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_client_cert_resolver(client.clone());
    config.resumption = Resumption::disabled();
    let stream = TlsConnector::from(Arc::new(config))
        .connect(name, stream)
        .await
        .map_err(
            |e| match e.get_ref().and_then(|e| e.downcast_ref::<Error>()) {
                Some(Error::InvalidCertificate(_)) => HostError::HostIdentity,
                Some(Error::AlertReceived(
                    rustls::AlertDescription::AccessDenied
                    | rustls::AlertDescription::UnknownCA
                    | rustls::AlertDescription::BadCertificate
                    | rustls::AlertDescription::CertificateRevoked,
                )) => HostError::Unauthorized,
                _ => HostError::Tls,
            },
        )?;
    if !client.requested.load(Ordering::Acquire) {
        return Err(HostError::Unauthorized);
    }
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::Identity;
    use rustls::server::WebPkiClientVerifier;
    use rustls::sign::SingleCertAndKey;
    use rustls::{RootCertStore, ServerConfig};
    use tokio::io::duplex;
    use tokio_rustls::TlsAcceptor;

    #[test]
    fn pinning_does_not_ignore_certificate_lifetime() {
        let cert = Identity::generate().unwrap().0.cert;
        let validity = Certificate::from_der(cert.as_ref())
            .unwrap()
            .tbs_certificate
            .validity;
        let second = std::time::Duration::from_secs(1);
        let before = UnixTime::since_unix_epoch(validity.not_before.to_unix_duration() - second);
        let after = UnixTime::since_unix_epoch(validity.not_after.to_unix_duration() + second);
        assert!(check_validity(&cert, before).is_err());
        assert!(check_validity(&cert, after).is_err());
    }

    async fn handshake(
        mutual: bool,
        matching: bool,
        version: &'static rustls::SupportedProtocolVersion,
    ) -> Result<(), HostError> {
        let host = Identity::generate().unwrap().0;
        let client = Identity::generate().unwrap().0;
        let credentials = Credentials {
            server: if matching {
                host.cert.clone()
            } else {
                client.cert.clone()
            },
            client,
            http_port: 47989,
            https_port: 47984,
            host_id: "example".into(),
        };
        let provider = Arc::new(default_provider());
        let builder = ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[version])
            .unwrap();
        let builder = if mutual {
            let mut roots = RootCertStore::empty();
            roots.add(credentials.client.cert.clone()).unwrap();
            let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider)
                .build()
                .unwrap();
            builder.with_client_cert_verifier(verifier)
        } else {
            builder.with_no_client_auth()
        };
        let resolver = SingleCertAndKey::from(host.certified_key().unwrap());
        let acceptor = TlsAcceptor::from(Arc::new(builder.with_cert_resolver(Arc::new(resolver))));
        let (client, server) = duplex(16 * 1024);
        let (connected, accepted) = tokio::join!(
            authenticate(client, "test.invalid", &credentials),
            acceptor.accept(server),
        );
        connected?;
        let accepted = accepted.unwrap();
        assert_eq!(
            accepted.get_ref().1.peer_certificates().unwrap(),
            &[credentials.client.cert]
        );
        Ok(())
    }

    #[tokio::test]
    async fn requires_matching_pin_and_client_certificate_request_on_every_connection() {
        for version in [&rustls::version::TLS13, &rustls::version::TLS12] {
            handshake(true, true, version).await.unwrap();
            assert_eq!(
                handshake(false, true, version).await,
                Err(HostError::Unauthorized)
            );
            assert_eq!(
                handshake(true, false, version).await,
                Err(HostError::HostIdentity)
            );
        }
    }
}
