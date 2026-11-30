//! Apple RFB media control messages for a single-video connection.

const CONFIGURATION_MESSAGE: u8 = 0x1c;
const CONFIGURATION_VERSION: u16 = 3;
const FIXED_PACKET_LEN: usize = 0xdc;
pub const KEY_RECORD_LEN: usize = 0x2e;

/// Opaque transport parameters and directional key records created by the
/// media backend. Their internal format is independent of the RFB envelope.
pub struct MediaOffer<'a> {
    /// Directional key records in native wire order.
    pub key_records: &'a [[u8; KEY_RECORD_LEN]; 2],
    pub parameters: &'a [u8],
}

/// The native version 3 layout includes an audio offer before the first
/// video offer, including when only video is presented.
pub struct SingleVideoConfiguration<'a> {
    pub flags: u32,
    pub session_id: [u8; 16],
    pub audio: MediaOffer<'a>,
    pub video: MediaOffer<'a>,
}

impl SingleVideoConfiguration<'_> {
    /// Returns no packet if the configuration cannot fit its wire lengths.
    pub fn encode(&self) -> Option<Vec<u8>> {
        let audio_len = u16::try_from(self.audio.parameters.len()).ok()?;
        let video_len = u16::try_from(self.video.parameters.len()).ok()?;
        let packet_len = FIXED_PACKET_LEN + usize::from(audio_len) + usize::from(video_len);
        // The native writer's total length and the declared body length
        // must both fit 16 bits. The declaration excludes the first four bytes.
        let declared_len = u16::try_from(packet_len).ok()? - 4;

        let mut packet = Vec::with_capacity(packet_len);
        packet.extend_from_slice(&[CONFIGURATION_MESSAGE, 0]);
        packet.extend_from_slice(&declared_len.to_be_bytes());
        packet.extend_from_slice(&CONFIGURATION_VERSION.to_be_bytes());
        packet.extend_from_slice(&self.flags.to_be_bytes());
        packet.extend_from_slice(&audio_len.to_be_bytes());
        packet.extend_from_slice(&video_len.to_be_bytes());
        packet.extend_from_slice(&[0; 6]); // Lengths for video offers 2–4.
        packet.extend_from_slice(&self.session_id);
        for offer in [&self.audio, &self.video] {
            packet.extend_from_slice(offer.key_records.as_flattened());
            packet.extend_from_slice(offer.parameters);
        }
        Some(packet)
    }
}

/// The three media-control messages carried inside encoding 1010.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaControl<'a> {
    Notification {
        audio_port: u16,
        video_port: u16,
    },
    Answer {
        flags: u32,
        audio: &'a [u8],
        video: &'a [u8],
        second_video: &'a [u8],
    },
    Error {
        flags: u32,
        error_type: u32,
        subcode: i32,
    },
    Unsupported {
        kind: u16,
        version: u16,
    },
}

impl<'a> MediaControl<'a> {
    /// Decodes the body after the outer two-byte length. Answer blobs stay
    /// opaque and borrow the received buffer.
    pub fn parse(body: &'a [u8]) -> Option<Self> {
        if body.len() < 6 {
            return None;
        }
        let kind = read_u16(body, 0);
        let version = read_u16(body, 2);
        match (kind, version) {
            (1, 1) => {
                if body.len() < 36 {
                    return None;
                }
                Some(Self::Notification {
                    audio_port: read_u16(body, 8),
                    video_port: read_u16(body, 14),
                })
            }
            (2, 2) => {
                const ANSWER_HEADER_LEN: usize = 18;
                let (header, blobs) = body.split_at_checked(ANSWER_HEADER_LEN)?;
                let (audio, blobs) = blobs.split_at_checked(usize::from(read_u16(header, 8)))?;
                let (video, blobs) = blobs.split_at_checked(usize::from(read_u16(header, 10)))?;
                let second_video = blobs.get(..usize::from(read_u16(header, 12)))?;
                Some(Self::Answer {
                    flags: read_u32(header, 4),
                    audio,
                    video,
                    second_video,
                })
            }
            (3, 1) => {
                if body.len() < 16 {
                    return None;
                }
                Some(Self::Error {
                    flags: read_u32(body, 4),
                    error_type: read_u32(body, 8),
                    subcode: read_u32(body, 12) as i32,
                })
            }
            _ => Some(Self::Unsupported { kind, version }),
        }
    }
}

fn read_u16(data: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes(data[offset..offset + 2].try_into().unwrap())
}

fn read_u32(data: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(data[offset..offset + 4].try_into().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncated_video_answer_is_rejected() {
        let mut body = [0; 20];
        body[..4].copy_from_slice(&[0, 2, 0, 2]);
        body[10..12].copy_from_slice(&3u16.to_be_bytes());
        assert_eq!(MediaControl::parse(&body), None);
    }

    #[test]
    fn parses_native_media_error_body() {
        let mut body = [0; 16];
        body[..4].copy_from_slice(&[0, 3, 0, 1]);
        body[8..12].copy_from_slice(&3u32.to_be_bytes());
        body[12..16].copy_from_slice(&(-1i32).to_be_bytes());
        assert_eq!(
            MediaControl::parse(&body),
            Some(MediaControl::Error {
                flags: 0,
                error_type: 3,
                subcode: -1,
            })
        );
    }
}
