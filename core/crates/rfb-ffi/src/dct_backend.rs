//! Native platform boundary for per-session hardware DCT decoding.
#![allow(unsafe_code)]
use rfb_codec::dct_backend::{DctBackend, DctJob};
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
    callbacks: *const DctCallbacks,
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
            callbacks: *callbacks,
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

#[repr(C)]
#[derive(Clone, Copy)]
pub struct DctCallbacks {
    pub begin: unsafe extern "C" fn(*mut c_void, u32, u32) -> *mut u8,
    pub submit: unsafe extern "C" fn(*mut c_void, *const DctJob, u32) -> u8,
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
    callbacks: DctCallbacks,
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
        unsafe { (self.callbacks.submit)(self.ctx.as_ptr(), jobs.as_ptr(), jobs.len() as u32) != 0 }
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
