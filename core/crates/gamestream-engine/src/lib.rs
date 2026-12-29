//! Native, per-client Sunshine sessions. Closing the transport leaves the
//! selected application running. The engine never issues a host /cancel.
mod input;
mod queue;
mod stream;

use gamestream_control::ControlError;
use gamestream_video::VideoFrame;
use host::{Credentials, HostAddress, HostClient, HostError, LaunchConfig, ServerInfo};
use queue::Shared;
use std::{sync::Arc, time::Duration};

pub use gamestream_control::GamepadState;
pub use gamestream_host as host;
pub use input::Input;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Host(#[from] HostError),
    #[error("invalid Sunshine stream configuration")]
    Configuration,
    #[error("Sunshine's running application changed. Refresh the application list.")]
    Busy,
    #[error("the selected Sunshine application is not available")]
    MissingApplication,
    #[error("Sunshine and this client have no common SDR video codec")]
    Codec,
    #[error(transparent)]
    Rtsp(#[from] gamestream_rtsp::Error),
    #[error(transparent)]
    Control(#[from] ControlError),
    #[error("Sunshine closed the stream ({0:#010x})")]
    Terminated(u32),
    #[error("no decodable video from Sunshine")]
    VideoTimeout,
    #[error("could not initialize the Sunshine media receiver")]
    Media,
    #[error("Sunshine transport failed: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub app_id: u32,
    pub resume: bool,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub prefer_hevc: bool,
    pub audio: bool,
    pub view_only: bool,
}

const AVC: u32 = 1;
const HEVC: u32 = 0x100;

/// Only 8-bit 4:2:0 is advertised to the frontend.
pub fn supports_hevc(mask: u32) -> bool {
    mask & HEVC != 0
}

impl Config {
    fn validate(&self) -> Result<(), Error> {
        if !(1..=i32::MAX as u32).contains(&self.app_id)
            || ![self.width, self.height]
                .iter()
                .all(|d| (2..=16384).contains(d) && d.is_multiple_of(2))
            || !(1..=1000).contains(&self.fps)
            || !(1..=1_000_000).contains(&self.bitrate_kbps)
        {
            return Err(Error::Configuration);
        }
        Ok(())
    }

    fn select(&self, info: &ServerInfo) -> Result<bool, Error> {
        if !info.paired {
            return Err(HostError::Unauthorized.into());
        }
        if info.current_game != if self.resume { self.app_id } else { 0 } {
            return Err(Error::Busy);
        }
        if self.prefer_hevc && supports_hevc(info.codec_support) {
            return Ok(true);
        }
        if info.codec_support & AVC != 0 {
            return Ok(false);
        }
        Err(Error::Codec)
    }

    fn launch(self) -> LaunchConfig {
        LaunchConfig {
            app_id: self.app_id,
            width: self.width,
            height: self.height,
            fps: self.fps,
            // Leave audio on the host when the caller disabled local playback.
            host_audio: !self.audio,
            encrypted_rtsp: true,
        }
    }
}

pub enum Event {
    Ready { width: u32, height: u32, hevc: bool },
    Video(VideoFrame),
    Audio(Vec<u8>),
    InputPaused(bool),
    Closed(String),
}

/// The sole session owner. The background worker owns only its queues and
/// terminates on disconnect or when this handle is dropped.
pub struct Session(Arc<Shared>);

impl Session {
    pub fn open(
        address: HostAddress,
        credentials: Credentials,
        config: Config,
    ) -> Result<Self, Error> {
        config.validate()?;
        let shared = Arc::new(Shared::new(config.view_only));
        let worker = shared.clone();
        std::thread::Builder::new()
            .name("scrctl-sunshine".into())
            .spawn(move || {
                struct Finish(Arc<Shared>);
                impl Drop for Finish {
                    fn drop(&mut self) {
                        self.0.close("Sunshine worker stopped".into());
                    }
                }
                let _guard = Finish(worker.clone());
                let result = run(&worker, address, credentials, config);
                worker.close(result.err().map(|e| e.to_string()).unwrap_or_default());
            })?;
        Ok(Self(shared))
    }

    pub fn next_event(&self, wait: Duration) -> Option<Event> {
        self.0.recv(wait)
    }
    pub fn set_view_only(&self, enabled: bool) {
        self.0.set_view_only(enabled);
    }
    pub fn input(&self, input: Input) {
        self.0.input(input);
    }
    pub fn request_idr(&self) {
        self.0.request_refresh();
    }
    pub fn disconnect(&self) {
        self.0.close(String::new());
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.disconnect();
    }
}

fn run(
    shared: &Shared,
    address: HostAddress,
    credentials: Credentials,
    config: Config,
) -> Result<(), Error> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let client = HostClient::new(address);
    let authorize = async {
        let info = client.server_info(&credentials).await?;
        let use_hevc = config.select(&info)?;
        let opts = config.launch();
        let response = if config.resume {
            client.resume(&credentials, &opts).await?
        } else {
            // Reread the application list: an old saved ID may no longer exist.
            if !client
                .applist(&credentials)
                .await?
                .iter()
                .any(|app| app.id == config.app_id)
            {
                return Err(Error::MissingApplication);
            }
            client.launch(&credentials, &opts).await?
        };
        Ok((response, use_hevc))
    };
    let Some((launch, hevc)) = rt.block_on(async {
        tokio::select! {
            biased;
            _ = shared.cancelled() => Ok::<_,Error>(None),
            result = authorize => result.map(Some),
        }
    })?
    else {
        return Ok(());
    };
    drop(credentials);
    if shared.stopped() {
        return Ok(());
    }
    let ports = gamestream_rtsp::negotiate(&gamestream_rtsp::Config {
        peer: launch.peer,
        encrypted: launch.encrypted,
        key: &launch.ri_key,
        width: config.width,
        height: config.height,
        fps: config.fps,
        bitrate_kbps: config.bitrate_kbps,
        codec: if hevc {
            gamestream_rtsp::Codec::Hevc
        } else {
            gamestream_rtsp::Codec::H264
        },
        timeout: Duration::from_secs(10),
    })?;
    if shared.stopped() {
        return Ok(());
    }
    rt.block_on(stream::serve(shared, config, launch, ports, hevc))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn desktop() -> Config {
        Config {
            app_id: 37,
            resume: false,
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 20000,
            prefer_hevc: true,
            audio: true,
            view_only: false,
        }
    }
    fn host(running: u32, mask: u32) -> ServerInfo {
        ServerInfo {
            hostname: "pc".into(),
            unique_id: "lab".into(),
            app_version: "7".into(),
            https_port: 47984,
            paired: true,
            current_game: running,
            codec_support: mask,
        }
    }

    #[test]
    fn application_change_never_becomes_implicit_takeover() {
        let start = desktop();
        let resume = Config {
            resume: true,
            ..start
        };
        assert!(matches!(start.select(&host(37, 1)), Err(Error::Busy)));
        assert!(matches!(resume.select(&host(99, 1)), Err(Error::Busy)));
        assert!(matches!(resume.select(&host(0, 1)), Err(Error::Busy)));
        assert!(resume.select(&host(37, 1)).is_ok());
    }
    #[test]
    fn h264_only_server_never_gets_hevc_and_unsupported_streams_fail_closed() {
        assert!(!desktop().select(&host(0, 1)).unwrap());
        assert!(desktop().select(&host(0, 257)).unwrap());
        assert!(
            !Config {
                prefer_hevc: false,
                ..desktop()
            }
            .select(&host(0, 257))
            .unwrap()
        );
        assert!(matches!(
            desktop().select(&host(0, 65536)),
            Err(Error::Codec)
        ));
        assert!(
            Config {
                width: 641,
                ..desktop()
            }
            .validate()
            .is_err()
        );
        assert!(
            Config {
                bitrate_kbps: 0,
                ..desktop()
            }
            .validate()
            .is_err()
        );
    }
}
