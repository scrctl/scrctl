//! Sunshine control v2. All lengths exclude their own four-byte message
//! header. The outer length includes the sequence, tag and encrypted message.

use aes_gcm::{AeadInOut, Aes128Gcm, KeyInit};

use crate::{ControlError, ControlEvent};

const ENCRYPTED: u16 = 0x0001;
const TERMINATE: u16 = 0x0109;
const PREFIX: usize = 4 + 4 + 16; // outer header, sequence, authentication tag

pub(super) struct ControlCipher {
    aes: Aes128Gcm,
    next: Option<u32>,
}

fn nonce(seq: [u8; 4], origin: u8) -> [u8; 12] {
    let mut iv = [0; 12];
    iv[..4].copy_from_slice(&seq);
    iv[10..].copy_from_slice(&[origin, b'C']);
    iv
}

impl ControlCipher {
    pub(super) fn new(key: &[u8; 16]) -> Self {
        Self {
            aes: Aes128Gcm::new(key.into()),
            next: Some(0),
        }
    }

    pub(super) fn seal(&mut self, kind: u16, payload: &[u8]) -> Result<Vec<u8>, ControlError> {
        let size = u16::try_from(payload.len()).map_err(|_| ControlError::InvalidFrame)?;
        let outer_size = size
            .checked_add(PREFIX as u16)
            .ok_or(ControlError::InvalidFrame)?;
        let seq = self.next.ok_or(ControlError::SequenceExhausted)?;
        // Consume once even when the subsequent encrypt or send fails.
        self.next = seq.checked_add(1);
        let mut frame = Vec::with_capacity(4 + usize::from(outer_size));
        frame.extend_from_slice(&ENCRYPTED.to_le_bytes());
        frame.extend_from_slice(&outer_size.to_le_bytes());
        frame.extend_from_slice(&seq.to_le_bytes());
        frame.resize(PREFIX, 0);
        frame.extend_from_slice(&kind.to_le_bytes());
        frame.extend_from_slice(&size.to_le_bytes());
        frame.extend_from_slice(payload);
        let iv = nonce(seq.to_le_bytes(), b'C');
        let tag = self
            .aes
            .encrypt_inout_detached(&iv.into(), &[], (&mut frame[PREFIX..]).into())
            .map_err(|_| ControlError::Encryption)?;
        frame[8..PREFIX].copy_from_slice(&tag);
        Ok(frame)
    }

    pub(super) fn receive(&self, bytes: &[u8]) -> Result<Option<ControlEvent>, ControlError> {
        let (kind, body) = message(bytes)?;
        if kind != ENCRYPTED {
            return Err(ControlError::InvalidFrame);
        }
        let (seq, body) = body
            .split_first_chunk::<4>()
            .ok_or(ControlError::InvalidFrame)?;
        let (tag, ciphertext) = body
            .split_first_chunk::<16>()
            .ok_or(ControlError::InvalidFrame)?;
        let mut plaintext = ciphertext.to_vec();
        let iv = nonce(*seq, b'H');
        self.aes
            .decrypt_inout_detached(&iv.into(), &[], plaintext.as_mut_slice().into(), tag.into())
            .map_err(|_| ControlError::Authentication)?;
        let (kind, payload) = message(&plaintext)?;
        match kind {
            TERMINATE => {
                let code = payload.try_into().map_err(|_| ControlError::InvalidFrame)?;
                Ok(Some(ControlEvent::Terminated {
                    reason: u32::from_be_bytes(code),
                }))
            }
            ENCRYPTED => Err(ControlError::InvalidFrame),
            // HDR and controller feedback are authenticated but not consumed.
            _ => Ok(None),
        }
    }
}

fn message(bytes: &[u8]) -> Result<(u16, &[u8]), ControlError> {
    let [a, b, c, d, payload @ ..] = bytes else {
        return Err(ControlError::InvalidFrame);
    };
    if usize::from(u16::from_le_bytes([*c, *d])) != payload.len() {
        return Err(ControlError::InvalidFrame);
    }
    Ok((u16::from_le_bytes([*a, *b]), payload))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Independent fixed vectors made with Node crypto (AES-128-GCM, no AAD).
    const END: &str = "01001c00efcdab89c6f27546374ef64541e8061ba137784afe3bc3e7835aaba0";

    fn cipher() -> ControlCipher {
        ControlCipher::new(&std::array::from_fn(|i| i as u8 * 0x11))
    }

    #[test]
    fn client_and_host_use_distinct_nonce_domains() {
        let mut cipher = cipher();
        let idr = cipher.seal(0x0302, &[0, 0]).unwrap();
        assert_eq!(
            hex::encode(&idr),
            "01001a0000000000d93cfa82a8b8a7511d3a4c632d046312649f36ffddf7"
        );
        assert!(matches!(
            cipher.receive(&idr),
            Err(ControlError::Authentication)
        ));
        cipher.next = Some(0x0123_4567);
        let ping = cipher.seal(0x0200, &[4, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        assert_eq!(
            hex::encode(ping),
            "0100200067452301f8e17972a5c8b24645bd9885d2ec016af5a3fafe6e8e75716a4af7b7"
        );
        assert_eq!(
            cipher.receive(&hex::decode(END).unwrap()).unwrap(),
            Some(ControlEvent::Terminated {
                reason: 0x1234_5678
            })
        );
    }

    #[test]
    fn rejects_truncation_tampering_and_invalid_inner_lengths() {
        let cipher = cipher();
        let bytes = hex::decode(END).unwrap();
        for i in 0..bytes.len() {
            assert!(cipher.receive(&bytes[..i]).is_err());
            let mut changed = bytes.clone();
            changed[i] ^= 1;
            assert!(cipher.receive(&changed).is_err());
        }
        for sample in [
            "0901040080030023", // unencrypted termination
            "01001a00030000004bf5e4745094576b870d02d5505d46bac42b77c4e258", // short reason
            "01001a0004000000b609c66e9adb13975a2e473b381e5b706dc81f40d8a8", // wrong inner length
        ] {
            assert!(matches!(
                cipher.receive(&hex::decode(sample).unwrap()),
                Err(ControlError::InvalidFrame)
            ));
        }
    }

    #[test]
    fn refuses_sequence_wrap_and_overlength_output() {
        let mut cipher = cipher();
        assert!(matches!(
            cipher.seal(0x0206, &vec![0; u16::MAX as usize]),
            Err(ControlError::InvalidFrame)
        ));
        cipher.next = Some(u32::MAX);
        assert!(cipher.seal(0x0302, &[0, 0]).is_ok());
        assert!(matches!(
            cipher.seal(0x0302, &[0, 0]),
            Err(ControlError::SequenceExhausted)
        ));
    }
}
