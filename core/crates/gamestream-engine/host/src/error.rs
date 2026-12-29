use thiserror::Error;

/// No endpoint URL, user-controlled text, transport error string, or
/// certificate contents may be included here. A URL can contain a stream key.
#[derive(Debug, Error, Clone, Copy, Eq, PartialEq)]
#[non_exhaustive]
pub enum HostError {
    #[error("invalid Sunshine host address or port")]
    InvalidAddress,
    #[error("the pairing PIN must be four decimal digits")]
    InvalidPin,
    #[error("the saved Sunshine credentials are invalid")]
    InvalidCredentials,
    #[error("invalid Sunshine application or display mode")]
    InvalidLaunch,
    #[error("the Sunshine request timed out")]
    Timeout,
    #[error("could not connect to the Sunshine service")]
    Connection,
    #[error("Sunshine TLS authentication failed")]
    Tls,
    #[error("the Sunshine certificate or host identity does not match the pairing")]
    HostIdentity,
    #[error("Sunshine rejected the PIN pairing request")]
    PairingRejected,
    #[error("could not verify the Sunshine pairing proof; check the PIN and host")]
    InvalidHostProof,
    #[error("the Sunshine host does not recognize this client")]
    Unauthorized,
    #[error("encrypted RTSP is required for this connection")]
    EncryptionRequired,
    #[error("the Sunshine response exceeded its size limit")]
    TooLarge,
    #[error("invalid Sunshine response")]
    InvalidResponse,
    #[error("the Sunshine HTTP service returned status {0}")]
    HttpStatus(u16),
    #[error("the Sunshine request failed with status {0}")]
    Status(i32),
    #[error("could not generate or use GameStream key material")]
    Crypto,
}

impl HostError {
    /// Stable machine-readable error identifiers, safe for logs.
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidAddress => "invalid_address",
            Self::InvalidPin => "invalid_pin",
            Self::InvalidCredentials => "invalid_credentials",
            Self::InvalidLaunch => "invalid_launch",
            Self::Timeout => "timeout",
            Self::Connection => "connection",
            Self::Tls => "tls",
            Self::HostIdentity => "host_identity",
            Self::PairingRejected => "pairing_rejected",
            Self::InvalidHostProof => "invalid_host_proof",
            Self::Unauthorized => "unauthorized",
            Self::EncryptionRequired => "encryption_required",
            Self::TooLarge => "response_too_large",
            Self::InvalidResponse => "invalid_response",
            Self::HttpStatus(_) => "http_status",
            Self::Status(_) => "host_status",
            Self::Crypto => "crypto",
        }
    }
}
