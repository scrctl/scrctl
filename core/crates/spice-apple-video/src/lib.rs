//! Synchronous, bounded H.264 access-unit decoding on Apple platforms.

#[cfg(target_vendor = "apple")]
mod apple {
    use std::{
        error::Error,
        ffi::{c_int, c_void},
        fmt,
        ptr::NonNull,
    };

    const MAX_INPUT: usize = 16 * 1024 * 1024;
    const MAX_OUTPUT: usize = 64 * 1024 * 1024;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct DecodeError(pub i32);
    impl fmt::Display for DecodeError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "VideoToolbox H.264 decode failed ({})", self.0)
        }
    }
    impl Error for DecodeError {}

    unsafe extern "C" {
        fn sav_new() -> *mut c_void;
        fn sav_free(decoder: *mut c_void);
        fn sav_decode(
            decoder: *mut c_void,
            data: *const u8,
            len: usize,
            width: u16,
            height: u16,
            output: *mut u8,
            capacity: usize,
            output_len: *mut usize,
        ) -> c_int;
        fn sav_is_hardware(decoder: *const c_void) -> c_int;
    }

    pub struct Decoder(NonNull<c_void>);
    // The decoder is exclusively accessed through &mut self, and decode waits for
    // all asynchronous callbacks before returning. VideoToolbox sessions can be
    // called from any thread, but are never called concurrently here.
    unsafe impl Send for Decoder {}
    impl Decoder {
        pub fn new() -> Self {
            Self(
                NonNull::new(unsafe { sav_new() })
                    .expect("could not allocate VideoToolbox decoder"),
            )
        }
        pub fn decode(
            &mut self,
            annex_b: &[u8],
            width: u16,
            height: u16,
        ) -> Result<Option<Vec<u8>>, DecodeError> {
            let expected = usize::from(width)
                .checked_mul(usize::from(height))
                .and_then(|x| x.checked_mul(4))
                .ok_or(DecodeError(-1))?;
            if annex_b.is_empty()
                || annex_b.len() > MAX_INPUT
                || expected == 0
                || expected > MAX_OUTPUT
            {
                return Err(DecodeError(-1));
            }
            // Reserve without initializing: C writes every byte before reporting a frame.
            // The allocation stays live until the synchronous FFI call and all callbacks finish.
            let mut out = Vec::<u8>::new();
            out.try_reserve_exact(expected)
                .map_err(|_| DecodeError(-3))?;
            let mut len = 0;
            let status = unsafe {
                sav_decode(
                    self.0.as_ptr(),
                    annex_b.as_ptr(),
                    annex_b.len(),
                    width,
                    height,
                    out.as_mut_ptr(),
                    expected,
                    &mut len,
                )
            };
            if status != 0 {
                return Err(DecodeError(status));
            }
            if len == 0 {
                return Ok(None);
            }
            if len != expected {
                return Err(DecodeError(-2));
            }
            // SAFETY: the native callback initialized exactly `expected` bytes and
            // completed before sav_decode returned, with at least that capacity.
            unsafe { out.set_len(expected) };
            Ok(Some(out))
        }
        /// Returns None before a session is created or when the property is unavailable.
        pub fn is_hardware_accelerated(&self) -> Option<bool> {
            match unsafe { sav_is_hardware(self.0.as_ptr()) } {
                0 => Some(false),
                1 => Some(true),
                _ => None,
            }
        }
    }
    impl Default for Decoder {
        fn default() -> Self {
            Self::new()
        }
    }
    impl Drop for Decoder {
        fn drop(&mut self) {
            unsafe { sav_free(self.0.as_ptr()) }
        }
    }
}
#[cfg(target_vendor = "apple")]
pub use apple::{DecodeError, Decoder};
