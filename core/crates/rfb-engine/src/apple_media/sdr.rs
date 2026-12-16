//! Set up the video transport once for each negotiated SDR session.
//! The caller supplies the media format only. Directional records never
//! cross the decoder or negotiation adapter boundary.
use super::{
    AppleMediaConnection, AppleMediaReady, AppleVideoReceiver, SingleVideoAnswer, StartupError,
    VideoFeedback,
};
use rfb_proto::apple_media::{KEY_RECORD_LEN, MediaOffer, SingleVideoConfiguration};
use std::io;
use zeroize::Zeroizing;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    Single,
    FourStrips,
}

#[derive(Debug, PartialEq, Eq)]
pub struct VideoParameters {
    pub local_ssrc: u32,
    pub remote_ssrc: u32,
    pub payload_type: u8,
    pub layout: Layout,
}

pub struct SdrSession<S> {
    pub connection: AppleMediaConnection<S>,
    pub video: VideoParameters,
    pub receiver: AppleVideoReceiver,
    pub feedback: VideoFeedback,
}

impl<S> AppleMediaReady<S> {
    /// Negotiate a fresh single-display stream without a child process.
    /// The outer transport is responsible for its own deadline.
    #[cfg(feature = "portable-media")]
    pub async fn negotiate_sdr(self, layout: Layout) -> Result<SdrSession<S>, StartupError> {
        let n = super::negotiation::Negotiation::new(layout).ok_or(StartupError::InvalidControl)?;
        self.configure_sdr(&n.audio, &n.video, |answer| {
            n.accept(&answer.audio, &answer.video)
        })
        .await
    }

    /// Also used by the desktop reference negotiator in development builds.
    pub async fn configure_sdr(
        self,
        audio: &[u8],
        video: &[u8],
        accept: impl FnOnce(&SingleVideoAnswer) -> Option<VideoParameters>,
    ) -> Result<SdrSession<S>, StartupError> {
        let random = |out: &mut [u8]| {
            getrandom::fill(out).map_err(|_| {
                crate::session::SessionError::Io(io::Error::other("media randomness unavailable"))
            })
        };
        let mut keys = Zeroizing::new([[[0u8; KEY_RECORD_LEN]; 2]; 2]);
        random(keys.as_flattened_mut().as_flattened_mut())?;
        let mut id = [0; 16];
        random(&mut id)?;
        id[6] = (id[6] & 15) | 0x40;
        id[8] = (id[8] & 63) | 0x80;
        let connection = self
            .configure(&SingleVideoConfiguration {
                session_id: id,
                flags: 1,
                audio: MediaOffer {
                    key_records: &keys[0],
                    parameters: audio,
                },
                video: MediaOffer {
                    key_records: &keys[1],
                    parameters: video,
                },
            })
            .await?;
        let video = accept(&connection.answer).ok_or(StartupError::InvalidControl)?;
        let [outbound, inbound] = &keys[1];
        let receiver = AppleVideoReceiver::new(
            video.remote_ssrc,
            video.payload_type,
            inbound.first_chunk().unwrap(),
            inbound.last_chunk().unwrap(),
        )
        .ok_or(StartupError::InvalidControl)?;
        let feedback = VideoFeedback::new(
            video.local_ssrc,
            video.remote_ssrc,
            outbound.first_chunk().unwrap(),
            outbound.last_chunk().unwrap(),
        )
        .ok_or(StartupError::InvalidControl)?;
        Ok(SdrSession {
            connection,
            video,
            receiver,
            feedback,
        })
    }
}
