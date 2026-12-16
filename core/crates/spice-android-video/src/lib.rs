//! Android SPICE AVC access units. Each stream owns its MediaCodec instance.
#[cfg(target_os = "android")]
mod android;
#[cfg(any(test, target_os = "android"))]
mod annex;
#[cfg(target_os = "android")]
pub use android::{Decoder, available};
