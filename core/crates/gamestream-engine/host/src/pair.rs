//! GameStream PIN exchange. The host receives the PIN out of band, entered
//! by its user. The HTTP certificate is provisional until the signed proof,
//! matching challenge hash and pinned TLS handshake have all succeeded.
use std::net::SocketAddr;
use std::time::Duration;

use aes::Aes128;
use aes::cipher::{Block, BlockDecrypt, BlockEncrypt, KeyInit};
use rustls::pki_types::CertificateDer;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use x509_cert::{Certificate, der::Decode};
use zeroize::{Zeroize, Zeroizing};

use crate::credentials::{Identity, MAX_CERT};
use crate::http::{PIN_TIMEOUT, REQUEST_TIMEOUT};
use crate::xml::Fields;
use crate::{Credentials, HostClient, HostError, random};

/// Generate a uniformly distributed four-digit PIN, including leading zeros.
/// Display locally during pairing only. Do not log or persist it.
pub fn generate_pin() -> Result<String, HostError> {
    loop {
        let value = u16::from_be_bytes(random()?);
        if value < 60_000 {
            return Ok(format!("{:04}", value % 10_000));
        }
    }
}

impl HostClient {
    /// Start one pairing. While this is pending the user enters the displayed
    /// PIN in Sunshine. Dropping the future aborts local I/O and never revokes
    /// any client on the host.
    pub async fn pair(&self, pin: &str) -> Result<Credentials, HostError> {
        if pin.len() != 4 || !pin.bytes().all(|b| b.is_ascii_digit()) {
            return Err(HostError::InvalidPin);
        }
        let (info, peer) = self.probe_with_peer().await?;
        let (client, pem) = Identity::generate()?;
        let salt: [u8; 16] = random()?;
        let cipher = pin_cipher(&salt, pin)?;
        let exchange = Exchange {
            host: self,
            peer,
            id: hex::encode(client.id),
        };
        let request = format!(
            "phrase=getservercert&salt={}&clientcert={}",
            hex::encode(salt),
            hex::encode(pem)
        );
        let cert = exchange.step(&request, None, PIN_TIMEOUT).await?;
        let server = server_certificate(cert.required("plaincert")?)?;

        let challenge = Zeroizing::new(random::<16>()?);
        let mut encrypted = *challenge;
        encrypt(&cipher, &mut encrypted);
        let reply = exchange
            .step(
                &format!("clientchallenge={}", hex::encode(encrypted)),
                None,
                REQUEST_TIMEOUT,
            )
            .await?;
        let mut response = Zeroizing::new([0u8; 48]);
        hex::decode_to_slice(
            reply.required("challengeresponse")?,
            response.as_mut_slice(),
        )
        .map_err(|_| HostError::InvalidResponse)?;
        decrypt(&cipher, &mut response);
        let (host_hash, host_challenge) = response.split_at(32);

        let secret = Zeroizing::new(random::<16>()?);
        let mut proof = proof_digest(host_challenge, &client.cert, &secret)?;
        encrypt(&cipher, &mut proof);
        let reply = exchange
            .step(
                &format!("serverchallengeresp={}", hex::encode(*proof)),
                None,
                REQUEST_TIMEOUT,
            )
            .await?;
        let signed = decode_hex(reply.required("pairingsecret")?, 16 + 1024)?;
        verify_host(&server, &challenge, host_hash, &signed)?;

        // Never release the client pairing secret to an unverified peer.
        let signature = client.sign(&secret)?;
        let mut signed = Zeroizing::new(Vec::with_capacity(16 + signature.as_ref().len()));
        signed.extend_from_slice(secret.as_slice());
        signed.extend_from_slice(signature.as_ref());
        let mut request = Zeroizing::new(String::from("clientpairingsecret="));
        request.push_str(&Zeroizing::new(hex::encode(&*signed)));
        exchange.step(&request, None, REQUEST_TIMEOUT).await?;

        let credentials = Credentials {
            client,
            server,
            http_port: self.address.http_port(),
            https_port: info.https_port,
            host_id: info.unique_id,
        };
        exchange
            .step("phrase=pairchallenge", Some(&credentials), REQUEST_TIMEOUT)
            .await?;
        self.authenticated_info(&credentials, Some(peer)).await?;
        Ok(credentials)
    }
}

struct Exchange<'a> {
    host: &'a HostClient,
    peer: SocketAddr,
    id: String,
}

impl Exchange<'_> {
    async fn step(
        &self,
        params: &str,
        auth: Option<&Credentials>,
        limit: Duration,
    ) -> Result<Fields, HostError> {
        let path = Zeroizing::new(format!(
            "/pair?uniqueid={}&devicename=Scrctl&updateState=1&{params}",
            self.id,
        ));
        let (reply, _) = self.host.fetch(auth, Some(self.peer), &path, limit).await?;
        if reply.root.required("paired")? != "1" {
            return Err(HostError::PairingRejected);
        }
        Ok(reply.root)
    }
}

fn decode_hex(value: &str, maximum: usize) -> Result<Zeroizing<Vec<u8>>, HostError> {
    if value.len() > maximum * 2 {
        return Err(HostError::TooLarge);
    }
    hex::decode(value)
        .map(Zeroizing::new)
        .map_err(|_| HostError::InvalidResponse)
}

fn server_certificate(encoded: &str) -> Result<CertificateDer<'static>, HostError> {
    let pem = decode_hex(encoded, MAX_CERT * 2)?;
    let mut input = pem.as_slice();
    let mut certificates = rustls_pemfile::certs(&mut input);
    let der = certificates
        .next()
        .and_then(Result::ok)
        .ok_or(HostError::InvalidHostProof)?;
    if der.len() > MAX_CERT || certificates.next().is_some() {
        return Err(HostError::InvalidHostProof);
    }
    webpki::EndEntityCert::try_from(&der).map_err(|_| HostError::InvalidHostProof)?;
    crate::tls::check_validity(&der, rustls::pki_types::UnixTime::now())
        .map_err(|_| HostError::InvalidHostProof)?;
    Ok(der)
}

fn pin_cipher(salt: &[u8; 16], pin: &str) -> Result<Aes128, HostError> {
    let mut hash = Sha256::new()
        .chain_update(salt)
        .chain_update(pin.as_bytes())
        .finalize();
    let result = Aes128::new_from_slice(&hash[..16]).map_err(|_| HostError::Crypto);
    hash.as_mut_slice().zeroize();
    result
}

// GameStream defines whole, unpadded AES blocks only for this PIN exchange.
fn encrypt<const N: usize>(cipher: &Aes128, bytes: &mut [u8; N]) {
    for chunk in bytes.as_chunks_mut::<16>().0 {
        let mut block = Block::<Aes128>::from(*chunk);
        cipher.encrypt_block(&mut block);
        *chunk = block.into();
    }
}

fn decrypt(cipher: &Aes128, bytes: &mut [u8; 48]) {
    for chunk in bytes.as_chunks_mut::<16>().0 {
        let mut block = Block::<Aes128>::from(*chunk);
        cipher.decrypt_block(&mut block);
        *chunk = block.into();
    }
}

fn proof_digest(
    challenge: &[u8],
    cert: &CertificateDer<'_>,
    secret: &[u8; 16],
) -> Result<Zeroizing<[u8; 32]>, HostError> {
    let cert = Certificate::from_der(cert.as_ref()).map_err(|_| HostError::InvalidHostProof)?;
    let signature = cert
        .signature
        .as_bytes()
        .ok_or(HostError::InvalidHostProof)?;
    Ok(Zeroizing::new(
        Sha256::new()
            .chain_update(challenge)
            .chain_update(signature)
            .chain_update(secret)
            .finalize()
            .into(),
    ))
}

fn verify_host(
    cert: &CertificateDer<'_>,
    challenge: &[u8; 16],
    hash: &[u8],
    signed: &[u8],
) -> Result<(), HostError> {
    let (secret, signature) = signed
        .split_first_chunk::<16>()
        .ok_or(HostError::InvalidHostProof)?;
    let expected = proof_digest(challenge, cert, secret)?;
    if !bool::from(expected.as_slice().ct_eq(hash)) {
        return Err(HostError::InvalidHostProof);
    }
    let host = webpki::EndEntityCert::try_from(cert).map_err(|_| HostError::InvalidHostProof)?;
    let algorithms = [
        webpki::ring::RSA_PKCS1_2048_8192_SHA256,
        webpki::ring::ECDSA_P256_SHA256,
        webpki::ring::ECDSA_P384_SHA256,
    ];
    if !algorithms
        .iter()
        .any(|alg| host.verify_signature(*alg, secret, signature).is_ok())
    {
        return Err(HostError::InvalidHostProof);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pins_are_always_exactly_four_ascii_digits() {
        for _ in 0..64 {
            let pin = generate_pin().unwrap();
            assert_eq!(pin.len(), 4);
            assert!(pin.bytes().all(|b| b.is_ascii_digit()));
        }
    }

    #[test]
    fn pin_exchange_matches_independent_synthetic_blocks_including_leading_zeros() {
        // Synthetic vector generated with Python hashlib and cryptography.
        let salt = std::array::from_fn(|i| i as u8);
        let cipher = pin_cipher(&salt, "0073").unwrap();
        let plain: [u8; 48] = std::array::from_fn(|i| i as u8);
        let mut blocks = plain;
        encrypt(&cipher, &mut blocks);
        assert_eq!(
            hex::encode(blocks),
            concat!(
                "b53063c33ddf152190eb20858501f84a",
                "a1d705c289f596a278c460ab23999da6",
                "07506d9aa796df065c839c66b41faa6f"
            )
        );
        decrypt(&cipher, &mut blocks);
        assert_eq!(blocks, plain);
    }

    #[test]
    fn p256_proof_requires_both_signature_and_matching_challenge() {
        let (host, pem) = Identity::generate().unwrap();
        let certificate = server_certificate(&hex::encode(&pem)).unwrap();
        let challenge = [0x87; 16];
        let secret = [0x24; 16];
        let hash = proof_digest(&challenge, &certificate, &secret).unwrap();
        let sig = host.sign(&secret).unwrap();
        let mut signed = secret.to_vec();
        signed.extend_from_slice(sig.as_ref());
        verify_host(&certificate, &challenge, hash.as_slice(), &signed).unwrap();

        assert_eq!(
            verify_host(&certificate, &challenge, &[0; 32], &signed),
            Err(HostError::InvalidHostProof)
        );
        assert_eq!(
            verify_host(&certificate, &challenge, hash.as_slice(), &[0; 15]),
            Err(HostError::InvalidHostProof)
        );
        signed[16] ^= 1;
        assert_eq!(
            verify_host(&certificate, &challenge, hash.as_slice(), &signed),
            Err(HostError::InvalidHostProof)
        );
        assert!(server_certificate(&hex::encode(pem.repeat(2))).is_err());
        assert!(server_certificate("00112233").is_err());
    }
}
