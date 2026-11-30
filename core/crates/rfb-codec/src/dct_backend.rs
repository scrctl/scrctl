//! Optional per-session native batch decoder. The software framebuffer remains
//! authoritative for other encodings, refinements, snapshots and fallback.

#[repr(C)]
pub struct DctJob {
    pub tile: u32,
    pub coeff: [i16; 66],
}

pub trait DctBackend: Send {
    fn begin(&mut self, width: u16, height: u16) -> bool;
    fn submit(&mut self, jobs: &[DctJob]) -> bool;
    fn finish(&mut self) -> Option<&mut [u8]>;
    fn end(&mut self, valid: bool);
    fn publish(&mut self, sequence: u64);
}

impl<'a> Batch<'a> {
    pub fn start(backend: &'a mut dyn DctBackend, width: u16, height: u16) -> Option<Self> {
        backend.begin(width, height).then(|| Self {
            backend,
            jobs: Vec::new(),
            copies: Vec::new(),
            submitted: 0,
            failed: false,
            finished: false,
            valid: false,
        })
    }
}
pub(crate) struct Batch<'a> {
    backend: &'a mut dyn DctBackend,
    pub jobs: Vec<DctJob>,
    pub copies: Vec<(u32, u32)>,
    submitted: usize,
    failed: bool,
    finished: bool,
    pub valid: bool,
}
impl Batch<'_> {
    pub fn push(&mut self, job: DctJob) {
        self.jobs.push(job);
        if self.jobs.len() - self.submitted == 8192 {
            self.submit();
        }
    }
    fn submit(&mut self) {
        let pending = &self.jobs[self.submitted..];
        if !pending.is_empty() && !self.failed {
            self.failed = !self.backend.submit(pending);
        }
        self.submitted = self.jobs.len();
    }
    pub fn finish(&mut self) -> Option<(&[DctJob], &mut [u8])> {
        self.submit();
        let frame = self.backend.finish();
        self.finished = true;
        if !self.failed && !self.jobs.is_empty() {
            frame.map(|fb| (self.jobs.as_slice(), fb))
        } else {
            None
        }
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
