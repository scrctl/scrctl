//! Optional per-session native batch decoder. The software framebuffer remains
//! authoritative for other encodings, refinements, snapshots and fallback.

#[repr(C)]
pub struct DctJob {
    pub tile: u32,
    pub coeff: [i16; 66],
}

/// Compact upload. AC values already have signed-byte precision. Preserve
/// the full predictor separately; it can grow past i8 across a row.
#[repr(C)]
pub struct PackedDctJob {
    pub tile: u32,
    pub ac: [i8; 64],
    pub dc: i16,
    pub reserved: i16,
    pub chroma: [i16; 2],
}
const _: () = assert!(std::mem::size_of::<PackedDctJob>() == 76);

pub trait DctBackend: Send {
    fn begin(&mut self, width: u16, height: u16) -> bool;
    fn submit(&mut self, jobs: &[DctJob]) -> bool;
    fn supports_packed(&self) -> bool {
        false
    }
    fn submit_packed(&mut self, _jobs: &[PackedDctJob], _quant_y: &[u8; 64]) -> bool {
        false
    }
    fn finish(&mut self) -> Option<&mut [u8]>;
    fn end(&mut self, valid: bool);
    fn publish(&mut self, sequence: u64);
}

impl<'a> Batch<'a> {
    pub fn start(
        backend: &'a mut dyn DctBackend,
        width: u16,
        height: u16,
        quant_y: &[u16; 64],
        quant_c: u16,
    ) -> Option<Self> {
        if !backend.begin(width, height) {
            return None;
        }
        let pending = if backend.supports_packed() {
            Pending::Packed(Vec::new(), quant_y.map(|q| q as u8))
        } else {
            Pending::Legacy(Vec::new(), *quant_y)
        };
        Some(Self {
            backend,
            pending,
            quant_c: quant_c as i16,
            copies: Vec::new(),
            recovery: Vec::new(),
            failed: false,
            finished: false,
            valid: false,
        })
    }
}
enum Pending {
    Legacy(Vec<DctJob>, [u16; 64]),
    Packed(Vec<PackedDctJob>, [u8; 64]),
}
pub(crate) struct Batch<'a> {
    backend: &'a mut dyn DctBackend,
    pending: Pending,
    quant_c: i16,
    pub copies: Vec<(u32, u32)>,
    // Only DC predictors are wider than the per-tile refinement base.
    // Retain these for CPU recovery instead of holding every submitted job.
    pub recovery: Vec<(u32, [i16; 3])>,
    failed: bool,
    finished: bool,
    pub valid: bool,
}
impl Batch<'_> {
    pub fn push(&mut self, tile: u32, planes: &[i16; 192]) {
        self.recovery
            .push((tile, [planes[0], planes[64], planes[128]]));
        if self.failed {
            return;
        }
        let chroma = [
            planes[64].wrapping_mul(self.quant_c),
            planes[128].wrapping_mul(self.quant_c),
        ];
        let len = match &mut self.pending {
            Pending::Packed(jobs, _) => {
                jobs.push(PackedDctJob {
                    tile,
                    ac: std::array::from_fn(|i| planes[i] as i8),
                    dc: planes[0],
                    reserved: 0,
                    chroma,
                });
                jobs.len()
            }
            Pending::Legacy(jobs, q) => {
                let mut coeff = [0; 66];
                for (i, c) in coeff[..64].iter_mut().enumerate() {
                    *c = planes[i].wrapping_mul(q[i] as i16);
                }
                coeff[64..].copy_from_slice(&chroma);
                jobs.push(DctJob { tile, coeff });
                jobs.len()
            }
        };
        if len == 8192 {
            self.submit();
        }
    }
    fn submit(&mut self) {
        // The native callback copies each slice before returning. Reuse the
        // allocation even if the previous GPU command is still in flight.
        match &mut self.pending {
            Pending::Legacy(jobs, _) if !jobs.is_empty() => {
                self.failed = !self.backend.submit(jobs);
                jobs.clear();
            }
            Pending::Packed(jobs, q) if !jobs.is_empty() => {
                self.failed = !self.backend.submit_packed(jobs, q);
                jobs.clear();
            }
            _ => {}
        }
    }
    pub fn finish(&mut self) -> Option<&mut [u8]> {
        self.submit();
        let frame = self.backend.finish();
        self.finished = true;
        if self.failed { None } else { frame }
    }
}
impl Drop for Batch<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.backend.finish();
        }
        self.backend.end(self.valid);
    }
}
