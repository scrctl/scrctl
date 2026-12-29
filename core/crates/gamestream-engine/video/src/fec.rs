//! The only FFI in this crate. Each call owns its codec and all shard storage.

#![allow(unsafe_code)]

use std::ffi::{c_int, c_void};
use std::ptr;
use std::sync::Once;

unsafe extern "C" {
    fn scrctl_gs_reed_solomon_init();
    fn scrctl_gs_reed_solomon_new(data: c_int, parity: c_int) -> *mut c_void;
    fn scrctl_gs_reed_solomon_release(codec: *mut c_void);
    fn scrctl_gs_reed_solomon_decode(
        codec: *mut c_void,
        shards: *mut *mut u8,
        missing: *mut u8,
        total: c_int,
        size: c_int,
    ) -> c_int;
    #[cfg(test)]
    fn scrctl_gs_reed_solomon_encode(
        codec: *mut c_void,
        shards: *mut *mut u8,
        total: c_int,
        size: c_int,
    ) -> c_int;
}

const MAX_SHARDS: usize = 255;

pub(super) fn recover(data: usize, bytes: &mut [u8], missing: &mut [u8]) -> bool {
    if missing.iter().filter(|&&flag| flag == 0).count() < data {
        return false;
    }
    run(data, bytes, missing.len(), Operation::Decode(missing))
}

#[cfg(test)]
pub(super) fn encode(data: usize, bytes: &mut [u8], total: usize) -> bool {
    run(data, bytes, total, Operation::Encode)
}

enum Operation<'a> {
    Decode(&'a mut [u8]),
    #[cfg(test)]
    Encode,
}

fn run(data: usize, bytes: &mut [u8], total: usize, operation: Operation<'_>) -> bool {
    if data == 0 || data >= total || total > MAX_SHARDS || !bytes.len().is_multiple_of(total) {
        return false;
    }
    let size = bytes.len() / total;
    if size == 0 || size > c_int::MAX as usize {
        return false;
    }
    let mut shards = [ptr::null_mut(); MAX_SHARDS];
    for (dst, shard) in shards.iter_mut().zip(bytes.chunks_exact_mut(size)) {
        *dst = shard.as_mut_ptr();
    }

    static INIT: Once = Once::new();
    // SAFETY: initialize nanors' shared lookup tables exactly once before
    // any thread constructs or uses a codec.
    INIT.call_once(|| unsafe { scrctl_gs_reed_solomon_init() });
    // SAFETY: 0 < data < total <= 255. All total pointers refer to disjoint
    // mutable slices of size bytes, including every erased shard. Decode has
    // exactly total marks and at least data known shards. No pointer escapes
    // and the private codec is released before returning on either result.
    unsafe {
        let codec = scrctl_gs_reed_solomon_new(data as c_int, (total - data) as c_int);
        if codec.is_null() {
            return false;
        }
        let result = match operation {
            Operation::Decode(missing) => scrctl_gs_reed_solomon_decode(
                codec,
                shards.as_mut_ptr(),
                missing.as_mut_ptr(),
                total as c_int,
                size as c_int,
            ),
            #[cfg(test)]
            Operation::Encode => scrctl_gs_reed_solomon_encode(
                codec,
                shards.as_mut_ptr(),
                total as c_int,
                size as c_int,
            ),
        };
        scrctl_gs_reed_solomon_release(codec);
        result == 0
    }
}
