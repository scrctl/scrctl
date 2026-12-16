use crate::annex;
use std::{ffi::c_void, ptr::NonNull, sync::OnceLock};

unsafe extern "C" {
    fn scr_avc_new(
        width: u16,
        height: u16,
        sps: *const u8,
        ns: usize,
        pps: *const u8,
        np: usize,
    ) -> *mut c_void;
    fn scr_avc_frame(
        context: *mut c_void,
        data: *const u8,
        len: usize,
        output: *mut u8,
        capacity: usize,
    ) -> i32;
    fn scr_avc_free(context: *mut c_void);
}

struct Codec(NonNull<c_void>);
// The synchronous NDK interface is not thread-affine. Each stream has exclusive
// access and releases the output buffer before returning to the caller.
unsafe impl Send for Codec {}
impl Drop for Codec {
    fn drop(&mut self) {
        unsafe { scr_avc_free(self.0.as_ptr()) }
    }
}

#[derive(Default)]
pub struct Decoder {
    codec: Option<Codec>,
    sps: Vec<u8>,
    pps: Vec<u8>,
    dimensions: (u16, u16),
    pending: u8,
}

fn update(slot: &mut Vec<u8>, nal: Option<&[u8]>) -> bool {
    let Some(bytes) = nal else { return false };
    if slot.get(4..) == Some(bytes) {
        return false;
    }
    slot.clear();
    slot.extend([0, 0, 0, 1]);
    slot.extend_from_slice(bytes);
    true
}

impl Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn decode(&mut self, data: &[u8], width: u16, height: u16) -> Result<Option<Vec<u8>>, i32> {
        let mut out = Vec::new();
        Ok(self
            .decode_into(data, width, height, Some(&mut out))?
            .then_some(out))
    }

    /// Decode every reference picture. With no target, release the codec
    /// output immediately without mapping or converting it.
    pub fn decode_into(
        &mut self,
        data: &[u8],
        width: u16,
        height: u16,
        mut target: Option<&mut Vec<u8>>,
    ) -> Result<bool, i32> {
        let pixels = usize::from(width) * usize::from(height);
        if pixels == 0 || pixels > 16_777_216 {
            return Err(-11);
        }
        let unit = annex::parse(data).ok_or(-12)?;
        let changed = update(&mut self.sps, unit.sps) | update(&mut self.pps, unit.pps);
        if changed || self.dimensions != (width, height) {
            self.codec = None;
            self.dimensions = (width, height);
            self.pending = 0;
        }
        let Some(frame) = unit.slices else {
            return Ok(false);
        };
        if self.codec.is_none() {
            if self.sps.is_empty() || self.pps.is_empty() {
                return Err(-13);
            }
            // AMediaFormat copies both buffers during configuration.
            let ptr = unsafe {
                scr_avc_new(
                    width,
                    height,
                    self.sps.as_ptr(),
                    self.sps.len(),
                    self.pps.as_ptr(),
                    self.pps.len(),
                )
            };
            self.codec = Some(Codec(NonNull::new(ptr).ok_or(-14)?));
        }
        let codec = self.codec.as_ref().ok_or(-14)?;
        let len = pixels * 4;
        let output = if let Some(out) = target.as_deref_mut() {
            out.clear();
            out.try_reserve_exact(len).map_err(|_| -15)?;
            out.as_mut_ptr()
        } else {
            std::ptr::null_mut()
        };
        // The native function only returns 1 after writing every BGRA byte,
        // and retains neither the input nor the output pointer.
        let status =
            unsafe { scr_avc_frame(codec.0.as_ptr(), frame.as_ptr(), frame.len(), output, len) };
        match status {
            1 => {
                let out = target.ok_or(-15)?;
                unsafe { out.set_len(len) };
                self.pending = 0;
                Ok(true)
            }
            2 => {
                self.pending = 0;
                Ok(false)
            }
            0 if self.pending < 4 => {
                self.pending += 1;
                Ok(false)
            }
            _ => {
                self.codec = None;
                Err(if status == 0 { -16 } else { status })
            }
        }
    }
}

// An advertised decoder name alone does not guarantee readable YUV output.
// Only advertise AVC after a complete decode and a colour check. The probe
// uses a local x264 baseline red IDR, with no user or server media.
pub fn available() -> bool {
    static USABLE: OnceLock<bool> = OnceLock::new();
    *USABLE.get_or_init(|| {
        Decoder::new()
            .decode(include_bytes!("red-320x240.h264"), 320, 240)
            .is_ok_and(|pixels| {
                pixels.is_some_and(|p| p[2] > 215 && p[1] < 40 && p[0] < 40 && p[3] == 255)
            })
    })
}
