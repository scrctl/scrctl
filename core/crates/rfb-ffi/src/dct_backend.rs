//! Native platform boundary for per-session hardware DCT decoding.
#![allow(unsafe_code)]
use rfb_codec::dct_backend::{DctBackend, DctJob, PackedDctJob};
use std::{
    collections::HashMap as TokenMap,
    ffi::c_void,
    ptr::NonNull,
    sync::{
        LazyLock, Mutex as TokenMutex,
        atomic::{AtomicU64 as TokenCounter, Ordering as TokenOrdering},
    },
};
static DCT_TOKENS: LazyLock<TokenMutex<TokenMap<u64, NativeBackend>>> =
    LazyLock::new(Default::default);
static NEXT_DCT_TOKEN: TokenCounter = TokenCounter::new(1);

/// # Safety
/// The platform owner must supply a valid callback table and context adhering
/// to scrctl_dct_backend.h. Ownership transfers on successful registration.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn scrctl_dct_register(
    ctx: *mut c_void,
    callbacks: *const DctCallbacks<LegacySubmit>,
) -> u64 {
    unsafe { register(ctx, callbacks, Submit::Legacy) }
}

/// # Safety
/// Same ownership rules as scrctl_dct_register. The packed callback takes
/// 76-byte records and a borrowed 64-byte luma quantisation table.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn scrctl_dct_register_packed(
    ctx: *mut c_void,
    callbacks: *const DctCallbacks<PackedSubmit>,
) -> u64 {
    unsafe { register(ctx, callbacks, Submit::Packed) }
}
unsafe fn register<T: Copy>(
    ctx: *mut c_void,
    callbacks: *const DctCallbacks<T>,
    wrap: fn(T) -> Submit,
) -> u64 {
    let (Some(ctx), Some(callbacks)) = (NonNull::new(ctx), unsafe { callbacks.as_ref() }) else {
        return 0;
    };
    let mut entries = DCT_TOKENS.lock().unwrap_or_else(|e| e.into_inner());
    let token = loop {
        let n = NEXT_DCT_TOKEN.fetch_add(1, TokenOrdering::Relaxed);
        if n != 0 && !entries.contains_key(&n) {
            break n;
        }
    };
    entries.insert(
        token,
        NativeBackend {
            ctx,
            callbacks: DctCallbacks {
                begin: callbacks.begin,
                submit: wrap(callbacks.submit),
                finish: callbacks.finish,
                end: callbacks.end,
                publish: callbacks.publish,
                destroy: callbacks.destroy,
            },
            mapped: None,
            len: 0,
        },
    );
    token
}

#[unsafe(no_mangle)]
pub extern "C" fn scrctl_dct_discard(token: u64) {
    let unused = DCT_TOKENS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&token);
    drop(unused);
}

type LegacySubmit = unsafe extern "C" fn(*mut c_void, *const DctJob, u32) -> u8;
type PackedSubmit = unsafe extern "C" fn(*mut c_void, *const PackedDctJob, u32, *const u8) -> u8;
#[derive(Clone, Copy)]
enum Submit {
    Legacy(LegacySubmit),
    Packed(PackedSubmit),
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct DctCallbacks<T> {
    pub begin: unsafe extern "C" fn(*mut c_void, u32, u32) -> *mut u8,
    pub submit: T,
    pub finish: unsafe extern "C" fn(*mut c_void) -> u8,
    pub end: unsafe extern "C" fn(*mut c_void, u8),
    pub publish: unsafe extern "C" fn(*mut c_void, u64),
    pub destroy: unsafe extern "C" fn(*mut c_void),
}
pub(super) fn take(token: u64) -> Option<Box<dyn DctBackend>> {
    DCT_TOKENS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&token)
        .map(|v| Box::new(v) as Box<dyn DctBackend>)
}
struct NativeBackend {
    ctx: NonNull<c_void>,
    callbacks: DctCallbacks<Submit>,
    mapped: Option<NonNull<u8>>,
    len: usize,
}
// The decoder owns this context and serializes its calls. Native implementations
// support migration between worker threads; UI access is synchronized separately.
unsafe impl Send for NativeBackend {}
impl DctBackend for NativeBackend {
    fn begin(&mut self, w: u16, h: u16) -> bool {
        let Some(n) = usize::from(w)
            .checked_mul(usize::from(h))
            .and_then(|n| n.checked_mul(4))
            .filter(|&n| n <= isize::MAX as usize)
        else {
            return false;
        };
        self.len = n;
        self.mapped =
            NonNull::new(unsafe { (self.callbacks.begin)(self.ctx.as_ptr(), w.into(), h.into()) });
        self.mapped.is_some()
    }
    fn submit(&mut self, jobs: &[DctJob]) -> bool {
        let Submit::Legacy(send) = self.callbacks.submit else {
            return false;
        };
        unsafe { send(self.ctx.as_ptr(), jobs.as_ptr(), jobs.len() as u32) != 0 }
    }
    fn supports_packed(&self) -> bool {
        matches!(self.callbacks.submit, Submit::Packed(_))
    }
    fn submit_packed(&mut self, jobs: &[PackedDctJob], q: &[u8; 64]) -> bool {
        let Submit::Packed(send) = self.callbacks.submit else {
            return false;
        };
        unsafe {
            send(
                self.ctx.as_ptr(),
                jobs.as_ptr(),
                jobs.len() as u32,
                q.as_ptr(),
            ) != 0
        }
    }
    fn finish(&mut self) -> Option<&mut [u8]> {
        if unsafe { (self.callbacks.finish)(self.ctx.as_ptr()) } == 0 {
            return None;
        }
        // All submitted writes are complete. Native grants exclusive access up to end.
        self.mapped
            .map(|p| unsafe { std::slice::from_raw_parts_mut(p.as_ptr(), self.len) })
    }
    fn end(&mut self, valid: bool) {
        self.mapped = None;
        unsafe { (self.callbacks.end)(self.ctx.as_ptr(), valid.into()) }
    }
    fn publish(&mut self, seq: u64) {
        unsafe { (self.callbacks.publish)(self.ctx.as_ptr(), seq) }
    }
}
impl Drop for NativeBackend {
    fn drop(&mut self) {
        unsafe { (self.callbacks.destroy)(self.ctx.as_ptr()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered_backends_receive_only_their_own_job_format() {
        unsafe extern "C" fn begin(ctx: *mut c_void, _: u32, _: u32) -> *mut u8 {
            ctx.cast()
        }
        unsafe extern "C" fn legacy(_: *mut c_void, jobs: *const DctJob, count: u32) -> u8 {
            u8::from(count == 1 && unsafe { (*jobs).coeff[0] } == -17)
        }
        unsafe extern "C" fn packed(
            _: *mut c_void,
            jobs: *const PackedDctJob,
            count: u32,
            q: *const u8,
        ) -> u8 {
            u8::from(
                count == 1
                    && unsafe { (*jobs).dc == -300 && (*jobs).ac[63] == -8 && *q.add(63) == 249 },
            )
        }
        unsafe extern "C" fn finish(_: *mut c_void) -> u8 {
            1
        }
        unsafe extern "C" fn end(_: *mut c_void, _: u8) {}
        unsafe extern "C" fn publish(_: *mut c_void, _: u64) {}
        unsafe extern "C" fn destroy(_: *mut c_void) {}
        let mut pixel = [0u8; 4];
        let ctx = pixel.as_mut_ptr().cast();
        let v1 = DctCallbacks {
            begin,
            submit: legacy as LegacySubmit,
            finish,
            end,
            publish,
            destroy,
        };
        let v2 = DctCallbacks {
            begin,
            submit: packed as PackedSubmit,
            finish,
            end,
            publish,
            destroy,
        };
        for (token, uses_packed) in [
            (unsafe { scrctl_dct_register(ctx, &v1) }, false),
            (unsafe { scrctl_dct_register_packed(ctx, &v2) }, true),
        ] {
            let mut backend = take(token).unwrap();
            assert_eq!(backend.supports_packed(), uses_packed);
            assert!(backend.begin(1, 1));
            assert_eq!(
                backend.submit(&[DctJob {
                    tile: 0,
                    coeff: [-17; 66]
                }]),
                !uses_packed
            );
            assert_eq!(
                backend.submit_packed(
                    &[PackedDctJob {
                        tile: 0,
                        ac: [-8; 64],
                        dc: -300,
                        reserved: 0,
                        chroma: [0; 2]
                    }],
                    &[249; 64]
                ),
                uses_packed
            );
            assert_eq!(backend.finish().unwrap().len(), 4);
            backend.end(true);
        }
    }
}
