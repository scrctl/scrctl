use std::sync::{Arc, Mutex};

use xdb_engine::Session;

#[derive(Clone, Copy, uniffi::Enum)]
pub enum IosTransport {
    Auto,
    Usb,
    Wifi,
}

impl IosTransport {
    fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Usb => "usb",
            Self::Wifi => "wifi",
        }
    }
}

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum IosError {
    #[error("{detail}")]
    Client { detail: String },
    #[error("{code}: {detail}")]
    Server { code: String, detail: String },
    #[error("iOS session is closed")]
    Closed,
}

impl From<xdb_engine::Error> for IosError {
    fn from(error: xdb_engine::Error) -> Self {
        match error {
            xdb_engine::Error::Client(message) => Self::Client { detail: message },
            xdb_engine::Error::Server { code, message } => Self::Server {
                code,
                detail: message,
            },
        }
    }
}

#[derive(uniffi::Record)]
pub struct IosFrame {
    pub serial: u64,
    pub width: u32,
    pub height: u32,
    pub row_pitch: u32,
    pub display_width: Option<u32>,
    pub display_height: Option<u32>,
    pub orientation: Option<String>,
    pub pixels: Vec<u8>,
}

/// Returns the documented XDB devices JSON result, including all candidates and warnings.
#[uniffi::export]
pub fn ios_list_devices(
    port: u16,
    transport: IosTransport,
    timeout_ms: u32,
) -> Result<String, IosError> {
    Ok(xdb_engine::devices(port, transport.name(), timeout_ms.min(60_000))?.to_string())
}

#[derive(uniffi::Object)]
pub struct IosSession {
    traffic: xdb_engine::ServiceTraffic,
    session: Mutex<Option<Session>>,
}

impl IosSession {
    fn with_session<T>(
        &self,
        call: impl FnOnce(&mut Session) -> Result<T, xdb_engine::Error>,
    ) -> Result<T, IosError> {
        let mut guard = self.session.lock().map_err(|_| IosError::Closed)?;
        Ok(call(guard.as_mut().ok_or(IosError::Closed)?)?)
    }
}

#[uniffi::export]
impl IosSession {
    #[uniffi::constructor]
    pub fn open(
        port: u16,
        udid: String,
        transport: IosTransport,
        hardware_decode: bool,
    ) -> Result<Arc<Self>, IosError> {
        let session = Session::open(port, &udid, transport.name(), hardware_decode)?;
        Ok(Arc::new(Self {
            traffic: session.traffic(),
            session: Mutex::new(Some(session)),
        }))
    }

    pub fn service_received(&self) -> u64 {
        self.traffic.totals().0
    }
    pub fn service_sent(&self) -> u64 {
        self.traffic.totals().1
    }

    /// The timeout bounds time waiting for a new frame on the server.
    pub fn next_frame(&self, since: u64, timeout_ms: u16) -> Result<Option<IosFrame>, IosError> {
        let frame = self.with_session(|session| session.next_frame(since, timeout_ms.min(1000)))?;
        Ok(frame.map(|frame| {
            let dim = |key| {
                frame.display[key]
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
            };
            IosFrame {
                serial: frame.serial,
                width: frame.width,
                height: frame.height,
                row_pitch: frame.row_pitch,
                display_width: dim("width"),
                display_height: dim("height"),
                orientation: frame.display["orientation"].as_str().map(str::to_owned),
                pixels: frame.pixels,
            }
        }))
    }

    pub fn touch(&self, x: f64, y: f64, down: bool) -> Result<(), IosError> {
        self.with_session(|session| session.touch(x, y, down))
    }

    /// Forward a stable contact slot for the lifetime of each gesture.
    pub fn touch_contact(&self, contact: u8, x: f64, y: f64, down: bool) -> Result<(), IosError> {
        self.with_session(|session| session.touch_contact(contact, x, y, down))
    }

    pub fn keyboard(&self, usages: Vec<u16>) -> Result<(), IosError> {
        self.with_session(|session| session.keyboard(&usages))
    }

    pub fn shutdown(&self) -> Result<(), IosError> {
        let mut guard = self.session.lock().map_err(|_| IosError::Closed)?;
        if let Some(session) = guard.take() {
            session.close()?;
        }
        Ok(())
    }
}
