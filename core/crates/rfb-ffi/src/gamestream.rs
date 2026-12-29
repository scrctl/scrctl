//! Sunshine uses a separate media path, not a framebuffer. PIN and catalog
//! calls block a background caller, sessions own their own transport worker.
use std::{future::Future, sync::Arc, time::Duration};

use gamestream_engine::{
    self as gs, Input,
    host::{self, Credentials, HostAddress, HostClient, HostError},
};
use tokio::sync::watch;
use zeroize::Zeroizing;

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum GsError {
    #[error("{reason}")]
    Failed { code: String, reason: String },
}

impl GsError {
    fn failed(code: &str, reason: impl ToString) -> Self {
        Self::Failed {
            code: code.into(),
            reason: reason.to_string(),
        }
    }
}

impl From<HostError> for GsError {
    fn from(error: HostError) -> Self {
        Self::failed(error.code(), error)
    }
}

#[derive(uniffi::Record)]
pub struct GsApp {
    pub id: u32,
    pub title: String,
}

#[derive(uniffi::Record)]
pub struct GsCatalog {
    pub name: String,
    pub host_id: String,
    pub fingerprint: String,
    pub current_game: u32,
    pub hevc: bool,
    pub apps: Vec<GsApp>,
}

#[derive(uniffi::Object)]
pub struct GsHost {
    client: HostClient,
    cancel: watch::Sender<bool>,
}

impl GsHost {
    fn run<T>(&self, operation: impl Future<Output = Result<T, HostError>>) -> Result<T, GsError> {
        let mut cancel = self.cancel.subscribe();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| GsError::failed("runtime", "Cannot start Sunshine client"))?;
        let result = runtime.block_on(async {
            tokio::select! {
                biased;
                _ = cancel.wait_for(|value| *value) => Err(GsError::failed("cancelled", "Sunshine operation cancelled")),
                result = operation => result.map_err(GsError::from),
            }
        });
        // Blocking DNS on some platforms can outlive a cancelled request.
        runtime.shutdown_background();
        result
    }
}

#[uniffi::export]
impl GsHost {
    #[uniffi::constructor]
    pub fn new(address: String) -> Result<Arc<Self>, GsError> {
        Ok(Arc::new(Self {
            client: HostClient::new(HostAddress::parse(&address)?),
            cancel: watch::channel(false).0,
        }))
    }

    pub fn new_pin(&self) -> Result<String, GsError> {
        Ok(host::generate_pin()?)
    }

    /// Store the opaque result in the platform's secure credential store.
    pub fn pair(&self, pin: String) -> Result<Vec<u8>, GsError> {
        let pin = Zeroizing::new(pin);
        Ok(self.run(self.client.pair(&pin))?.export())
    }

    pub fn catalog(&self, identity: Vec<u8>) -> Result<GsCatalog, GsError> {
        let credentials = Credentials::import(&Zeroizing::new(identity))?;
        self.run(async {
            let info = self.client.server_info(&credentials).await?;
            let apps = self.client.applist(&credentials).await?;
            Ok(GsCatalog {
                name: info.hostname,
                host_id: info.unique_id,
                fingerprint: credentials.fingerprint(),
                current_game: info.current_game,
                hevc: gs::supports_hevc(info.codec_support),
                apps: apps
                    .into_iter()
                    .map(|app| GsApp {
                        id: app.id,
                        title: app.title,
                    })
                    .collect(),
            })
        })
    }

    /// Terminal for this handle, including a request that has not yet started.
    pub fn cancel(&self) {
        self.cancel.send_replace(true);
    }
}

#[derive(uniffi::Record)]
pub struct GsConfig {
    pub address: String,
    pub identity: Vec<u8>,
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

/// A full snapshot in XInput coordinates. Positive Y is up. Slot indices
/// are 0..=3; a disconnected snapshot ignores every field except the index.
#[derive(Default, uniffi::Record)]
pub struct GsGamepad {
    pub index: u8,
    pub connected: bool,
    pub buttons: u32,
    pub left_trigger: u8,
    pub right_trigger: u8,
    pub left_x: i16,
    pub left_y: i16,
    pub right_x: i16,
    pub right_y: i16,
}

#[derive(uniffi::Enum)]
pub enum GsEvent {
    Ready {
        width: u32,
        height: u32,
        hevc: bool,
    },
    Video {
        data: Vec<u8>,
        pts_us: u64,
        keyframe: bool,
    },
    Audio {
        pcm: Vec<u8>,
    },
    InputPaused {
        paused: bool,
    },
    Closed {
        reason: String,
    },
    Idle,
}

#[derive(uniffi::Object)]
pub struct GsSession(gs::Session);

#[uniffi::export]
impl GsSession {
    #[uniffi::constructor]
    pub fn open(config: GsConfig) -> Result<Arc<Self>, GsError> {
        let identity = Zeroizing::new(config.identity);
        let session = gs::Session::open(
            HostAddress::parse(&config.address)?,
            Credentials::import(&identity)?,
            gs::Config {
                app_id: config.app_id,
                resume: config.resume,
                width: config.width,
                height: config.height,
                fps: config.fps,
                bitrate_kbps: config.bitrate_kbps,
                prefer_hevc: config.prefer_hevc,
                audio: config.audio,
                view_only: config.view_only,
            },
        )
        .map_err(|error| match error {
            gs::Error::Host(host) => host.into(),
            gs::Error::Configuration => GsError::failed("invalid_launch", error),
            _ => GsError::failed("runtime", error),
        })?;
        Ok(Arc::new(Self(session)))
    }

    pub fn next_event(&self, wait_ms: u32) -> GsEvent {
        match self.0.next_event(Duration::from_millis(wait_ms.into())) {
            Some(gs::Event::Ready {
                width,
                height,
                hevc,
            }) => GsEvent::Ready {
                width,
                height,
                hevc,
            },
            Some(gs::Event::Video(frame)) => GsEvent::Video {
                data: frame.data,
                pts_us: frame.pts_us,
                keyframe: frame.keyframe,
            },
            Some(gs::Event::Audio(pcm)) => GsEvent::Audio { pcm },
            Some(gs::Event::InputPaused(paused)) => GsEvent::InputPaused { paused },
            Some(gs::Event::Closed(reason)) => GsEvent::Closed { reason },
            None => GsEvent::Idle,
        }
    }
    pub fn request_idr(&self) {
        self.0.request_idr();
    }
    pub fn set_view_only(&self, enabled: bool) {
        self.0.set_view_only(enabled);
    }
    pub fn release_input(&self) {
        self.0.input(Input::Release);
    }
    pub fn mouse_absolute(&self, x: u16, y: u16, width: u16, height: u16) {
        self.0.input(Input::Absolute {
            x,
            y,
            width,
            height,
        });
    }
    pub fn mouse_relative(&self, dx: i16, dy: i16) {
        self.0.input(Input::Relative { dx, dy });
    }
    pub fn mouse_button(&self, button: u8, pressed: bool) {
        self.0.input(Input::Button { button, pressed });
    }
    pub fn scroll(&self, vertical: i16, horizontal: i16) {
        self.0.input(Input::Scroll {
            vertical,
            horizontal,
        });
    }
    pub fn key(&self, vk: u16, pressed: bool, modifiers: u8) {
        self.0.input(Input::Key {
            vk,
            pressed,
            modifiers,
        });
    }
    pub fn text(&self, text: String) {
        self.0.input(Input::Text(text));
    }
    pub fn gamepad(&self, state: GsGamepad) {
        self.0.input(Input::Gamepad {
            index: state.index,
            state: state.connected.then_some(gs::GamepadState {
                buttons: state.buttons,
                left_trigger: state.left_trigger,
                right_trigger: state.right_trigger,
                left_x: state.left_x,
                left_y: state.left_y,
                right_x: state.right_x,
                right_y: state.right_y,
            }),
        });
    }
    pub fn disconnect(&self) {
        self.0.disconnect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_identity_never_enters_the_host_exchange() {
        let host = GsHost::new("127.0.0.1".into()).unwrap();
        assert!(
            matches!(host.catalog(vec![0; 16]), Err(GsError::Failed{code,..}) if code == "invalid_credentials")
        );
    }

    #[test]
    fn cancellation_precedes_start_and_never_logs_the_pin() {
        let host = GsHost::new("127.0.0.1".into()).unwrap();
        let pin = host.new_pin().unwrap();
        assert_eq!(pin.len(), 4);
        assert!(pin.bytes().all(|b| b.is_ascii_digit()));
        host.cancel();
        assert!(
            matches!(host.pair(pin.clone()), Err(GsError::Failed{code,reason}) if code == "cancelled" && !reason.contains(&pin))
        );
    }
}
