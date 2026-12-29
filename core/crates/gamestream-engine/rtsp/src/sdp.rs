use crate::{Codec, Config, Error};

// Fits under a 1280-byte path MTU including encrypted video and IPv6 headers.
pub(crate) const PACKET_SIZE: usize = 1024;

const CONTROL_V2: u32 = 1;
const VIDEO: u32 = 2;
const AUDIO: u32 = 4;

pub(crate) struct Capabilities {
    pub features: u32,
    encryption: u32,
}

impl Capabilities {
    pub fn parse(sdp: &str, codec: Codec) -> Result<Self, Error> {
        let mut features = None;
        let mut supported = None;
        let mut requested = None;
        let mut hevc = false;
        let mut stereo = false;
        for line in sdp.lines().map(str::trim) {
            // Sunshine's HEVC probe marker is a bare line, outside an SDP attribute.
            if line == "sprop-parameter-sets=AAAAAU" {
                hevc = true;
            } else if line == "a=fmtp:97 surround-params=21101" {
                // Two channels on a single coupled stream, L/R mapping.
                stereo = true;
            }
            let Some((field, value)) = line.split_once(':') else {
                continue;
            };
            let slot = match field {
                "a=x-ss-general.featureFlags" => &mut features,
                "a=x-ss-general.encryptionSupported" => &mut supported,
                "a=x-ss-general.encryptionRequested" => &mut requested,
                _ => continue,
            };
            let flags = value
                .trim()
                .parse::<u32>()
                .map_err(|_| Error::Protocol("invalid SDP flags"))?;
            if slot.replace(flags).is_some() {
                return Err(Error::Protocol("duplicate SDP flags"));
            }
        }
        let supported = supported.ok_or(Error::Encryption("missing host encryption support"))?;
        let required = requested.ok_or(Error::Encryption("missing host encryption policy"))?;
        let encryption = supported & (CONTROL_V2 | VIDEO | AUDIO);
        if encryption & CONTROL_V2 == 0 || required & !encryption != 0 {
            return Err(Error::Encryption("incompatible host encryption policy"));
        }
        if codec == Codec::Hevc && !hevc {
            return Err(Error::Unsupported("HEVC"));
        }
        if !stereo {
            return Err(Error::Unsupported("stereo Opus"));
        }
        Ok(Self {
            features: features.unwrap_or(0),
            encryption,
        })
    }

    pub fn audio_encrypted(&self) -> bool {
        self.encryption & AUDIO != 0
    }

    pub fn video_encrypted(&self) -> bool {
        self.encryption & VIDEO != 0
    }

    pub fn announce(&self, config: &Config<'_>, video_port: u16, audio_port: u16) -> String {
        let family = if config.peer.is_ipv4() { "IP4" } else { "IP6" };
        let address = config.peer.ip();
        let encryption = self.encryption;
        let (format, codec) = match config.codec {
            Codec::H264 => (0, "H264"),
            Codec::Hevc => (1, "H265"),
        };
        let width = config.width;
        let height = config.height;
        let fps = config.fps;
        let bitrate = config.bitrate_kbps;

        // ML feature 2 selects the SETUP-issued media and control identifiers.
        // Encoder CSC mode 2 is limited-range Rec. 709; dynamic range 0 is SDR.
        format!(
            "v=0\r\n\
             o=scrctl 0 0 IN {family} {address}\r\n\
             s=scrctl\r\n\
             t=0 0\r\n\
             a=x-nv-general.useReliableUdp:13\r\n\
             a=x-ml-general.featureFlags:2\r\n\
             a=x-ss-general.encryptionEnabled:{encryption}\r\n\
             a=x-ml-video.configuredBitrateKbps:{bitrate}\r\n\
             m=video {video_port} RTP/AVP 96\r\n\
             a=rtpmap:96 {codec}/90000\r\n\
             a=x-nv-video[0].clientViewportWd:{width}\r\n\
             a=x-nv-video[0].clientViewportHt:{height}\r\n\
             a=x-nv-video[0].maxFPS:{fps}\r\n\
             a=x-nv-video[0].packetSize:{PACKET_SIZE}\r\n\
             a=x-nv-video[0].videoEncoderSlicesPerFrame:1\r\n\
             a=x-nv-video[0].maxNumReferenceFrames:1\r\n\
             a=x-nv-video[0].encoderCscMode:2\r\n\
             a=x-nv-video[0].dynamicRangeMode:0\r\n\
             a=x-nv-vqos[0].bitStreamFormat:{format}\r\n\
             a=x-nv-vqos[0].bw.maximumBitrateKbps:{bitrate}\r\n\
             a=x-nv-vqos[0].fec.minRequiredFecPackets:2\r\n\
             m=audio {audio_port} RTP/AVP 97\r\n\
             a=rtpmap:97 opus/48000/2\r\n\
             a=x-nv-audio.surround.numChannels:2\r\n\
             a=x-nv-audio.surround.channelMask:3\r\n\
             a=x-nv-audio.surround.AudioQuality:1\r\n\
             a=x-nv-aqos.packetDuration:5\r\n"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STEREO: &str = "a=fmtp:97 surround-params=21101\n";

    fn offer(supported: u32, requested: u32) -> String {
        format!(
            "a=x-ss-general.encryptionSupported:{supported}\n\
             a=x-ss-general.encryptionRequested:{requested}\n"
        )
    }

    #[test]
    fn requires_v2_and_all_requested_encryption_flags() {
        for (supported, requested) in [(6, 6), (5, 7), (15, 15), (0, 0)] {
            let sdp = offer(supported, requested) + STEREO;
            assert!(matches!(
                Capabilities::parse(&sdp, Codec::H264),
                Err(Error::Encryption(_))
            ));
        }
        assert!(matches!(
            Capabilities::parse(STEREO, Codec::H264),
            Err(Error::Encryption(_))
        ));
        let duplicate = offer(7, 7) + &offer(1, 1) + STEREO;
        assert!(matches!(
            Capabilities::parse(&duplicate, Codec::H264),
            Err(Error::Protocol(_))
        ));
    }

    #[test]
    fn never_selects_an_unadvertised_codec() {
        let audio_only = offer(7, 1) + STEREO;
        assert!(matches!(
            Capabilities::parse(&audio_only, Codec::Hevc),
            Err(Error::Unsupported("HEVC"))
        ));
        assert!(matches!(
            Capabilities::parse(&offer(7, 1), Codec::H264),
            Err(Error::Unsupported("stereo Opus"))
        ));
        let caps = Capabilities::parse(&audio_only, Codec::H264).unwrap();
        assert!(caps.video_encrypted() && caps.audio_encrypted());
    }
}
