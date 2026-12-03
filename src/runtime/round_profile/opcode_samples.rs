//! Wall-clock samples from a native worker. Only the VM thread publishes sites.
//! One atomic word keeps an instruction and its owning proc together on nested calls.
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const IDLE: u64 = u64::MAX;
const FRAME: u32 = u32::MAX;
type Histogram = BTreeMap<u64, u64>;

pub(in crate::runtime) struct Sampler {
    site: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    worker: RefCell<Option<JoinHandle<Histogram>>>,
}

impl Default for Sampler {
    fn default() -> Self {
        Self {
            site: Arc::new(AtomicU64::new(IDLE)),
            stop: Default::default(),
            worker: Default::default(),
        }
    }
}

pub(in crate::runtime) struct SiteScope<'a> {
    sampler: &'a Sampler,
    previous: u64,
}

impl Drop for SiteScope<'_> {
    fn drop(&mut self) {
        self.sampler.site.store(self.previous, Ordering::Relaxed);
    }
}

impl Sampler {
    pub(in crate::runtime) fn frame(&self, proc: usize) -> SiteScope<'_> {
        let previous = self.site.load(Ordering::Relaxed);
        self.opcode(proc, FRAME);
        SiteScope { sampler: self, previous }
    }

    pub(in crate::runtime) fn opcode(&self, proc: usize, opcode: u32) {
        self.site.store((proc as u64) << 32 | u64::from(opcode), Ordering::Relaxed);
    }

    pub(super) fn start(&self) {
        debug_assert!(self.worker.borrow().is_none());
        self.stop.store(false, Ordering::Relaxed);
        let (site, stop) = (self.site.clone(), self.stop.clone());
        *self.worker.borrow_mut() = Some(thread::spawn(move || {
            crate::crash_record::thread_role("opcode-sampler");
            let mut samples = Histogram::new();
            while !stop.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_micros(750));
                if stop.load(Ordering::Relaxed) { break; }
                let key = site.load(Ordering::Relaxed);
                if key != IDLE { *samples.entry(key).or_default() += 1; }
            }
            samples
        }));
    }

    // proc, opcode (null for frame work outside dispatch), observations.
    pub(super) fn finish(&self) -> Vec<(u32, Option<u32>, u64)> {
        self.stop.store(true, Ordering::Relaxed);
        let Some(worker) = self.worker.borrow_mut().take() else { return Vec::new() };
        worker.join().expect("opcode sampler failed").into_iter().map(|(key, count)| {
            let op = key as u32;
            ((key >> 32) as u32, (op != FRAME).then_some(op), count)
        }).collect()
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        self.finish();
    }
}
