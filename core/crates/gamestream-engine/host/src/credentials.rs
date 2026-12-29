use std::fmt;
use std::sync::Arc;

use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, PKCS_ECDSA_P256_SHA256};
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair};
use rustls::crypto::ring::default_provider;
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use rustls::sign::CertifiedKey;
use sha2::{Digest, Sha256};
use x509_cert::{Certificate, der::Decode};
use zeroize::Zeroizing;

use crate::{HostError, random, xml::valid_id};

const SCHEMA: &[u8] = b"GSHP\x01";
pub(crate) const MAX_CERT: usize = 16 * 1024;
const MAX_PRIVATE_KEY: usize = 1024;

#[derive(Clone)]
pub(crate) struct Identity {
    pub id: [u8; 8],
    pub cert: CertificateDer<'static>,
    key: Zeroizing<Vec<u8>>,
}

impl Identity {
    pub fn generate() -> Result<(Self, String), HostError> {
        let key = Zeroizing::new(
            KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(|_| HostError::Crypto)?,
        );
        let mut params = CertificateParams::default();
        params.distinguished_name = DistinguishedName::new();
        params
            .distinguished_name
            .push(DnType::CommonName, "Scrctl GameStream");
        let cert = params.self_signed(&key).map_err(|_| HostError::Crypto)?;
        let pem = cert.pem().replace("\r\n", "\n");
        let id = Self {
            id: random()?,
            cert: cert.into(),
            key: Zeroizing::new(key.serialize_der()),
        };
        Ok((id, pem))
    }

    pub fn sign(&self, secret: &[u8; 16]) -> Result<ring::signature::Signature, HostError> {
        let rng = SystemRandom::new();
        let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &self.key, &rng)
            .map_err(|_| HostError::Crypto)?;
        key.sign(&rng, secret).map_err(|_| HostError::Crypto)
    }

    pub fn certified_key(&self) -> Result<Arc<CertifiedKey>, HostError> {
        let key = PrivatePkcs8KeyDer::from(self.key.to_vec());
        let certified =
            CertifiedKey::from_der(vec![self.cert.clone()], key.into(), &default_provider())
                .map_err(|_| HostError::InvalidCredentials)?;
        certified
            .keys_match()
            .map_err(|_| HostError::InvalidCredentials)?;
        Ok(Arc::new(certified))
    }
}

/// One client identity and the authenticated server leaf it is bound to.
/// Keep the exported bytes in platform secret storage. They contain a private key.
#[derive(Clone)]
pub struct Credentials {
    pub(crate) client: Identity,
    pub(crate) server: CertificateDer<'static>,
    pub(crate) http_port: u16,
    pub(crate) https_port: u16,
    pub(crate) host_id: String,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Credentials([redacted])")
    }
}

impl Credentials {
    pub fn host_id(&self) -> &str {
        &self.host_id
    }

    pub fn fingerprint(&self) -> String {
        hex::encode(Sha256::digest(self.server.as_ref()))
    }

    /// Versioned opaque bytes, **not encrypted**. Zeroize the returned buffer
    /// after securely persisting it. No PIN or session key is stored.
    pub fn export(&self) -> Vec<u8> {
        let fields = [
            self.host_id.as_bytes(),
            self.server.as_ref(),
            self.client.cert.as_ref(),
            self.client.key.as_slice(),
        ];
        let mut data = Vec::with_capacity(
            SCHEMA.len() + 12 + fields.iter().map(|v| 2 + v.len()).sum::<usize>(),
        );
        data.extend_from_slice(SCHEMA);
        data.extend_from_slice(&self.http_port.to_be_bytes());
        data.extend_from_slice(&self.https_port.to_be_bytes());
        data.extend_from_slice(&self.client.id);
        for field in fields {
            // All fields have smaller bounds enforced at generation and import.
            data.extend_from_slice(&(field.len() as u16).to_be_bytes());
            data.extend_from_slice(field);
        }
        data
    }

    /// Read a complete bundle retrieved from trusted platform storage.
    pub fn import(data: &[u8]) -> Result<Self, HostError> {
        Self::decode(data).ok_or(HostError::InvalidCredentials)
    }

    fn decode(data: &[u8]) -> Option<Self> {
        fn take<const N: usize>(data: &mut &[u8]) -> Option<[u8; N]> {
            data.split_off(..N)?.try_into().ok()
        }
        fn read<'a>(data: &mut &'a [u8], max: usize) -> Option<&'a [u8]> {
            let size = usize::from(u16::from_be_bytes(take(data)?));
            if size == 0 || size > max {
                return None;
            }
            data.split_off(..size)
        }
        let mut data = data.strip_prefix(SCHEMA)?;
        let http_port = u16::from_be_bytes(take(&mut data)?);
        let https_port = u16::from_be_bytes(take(&mut data)?);
        let id = take(&mut data)?;
        let host_id = str::from_utf8(read(&mut data, 128)?).ok()?;
        if http_port == 0 || https_port == 0 || http_port == https_port || !valid_id(host_id) {
            return None;
        }
        let server = CertificateDer::from(read(&mut data, MAX_CERT)?.to_vec());
        let cert = CertificateDer::from(read(&mut data, MAX_CERT)?.to_vec());
        let key = Zeroizing::new(read(&mut data, MAX_PRIVATE_KEY)?.to_vec());
        if !data.is_empty() {
            return None;
        }
        for leaf in [&server, &cert] {
            Certificate::from_der(leaf.as_ref()).ok()?;
            webpki::EndEntityCert::try_from(leaf).ok()?;
        }
        let client = Identity { id, cert, key };
        client.certified_key().ok()?;
        Some(Self {
            client,
            server,
            http_port,
            https_port,
            host_id: host_id.to_owned(),
        })
    }
}
