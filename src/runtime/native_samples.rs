//! Optional wall-clock samples of this VM worker, including time spent waiting.
use std::{ffi::OsStr, os::windows::ffi::OsStrExt, sync::atomic::{AtomicBool, Ordering}};

unsafe extern "C" {
    fn rd_samples_start(path: *const u16) -> bool;
    fn rd_samples_stop();
    fn rd_samples_time(time: f64);
    fn rd_samples_init(active: bool);
}

static ACTIVE: AtomicBool = AtomicBool::new(false);

pub(crate) struct Session;

impl Session {
    pub(crate) fn from_env() -> Option<Self> {
        let path = std::env::var_os("RUSTYOND_NATIVE_SAMPLES")?;
        let path: Vec<_> = OsStr::new(&path).encode_wide().chain(Some(0)).collect();
        // The sampler retains only its own file and a handle to the calling worker.
        assert!(unsafe { rd_samples_start(path.as_ptr()) }, "could not start RUSTYOND_NATIVE_SAMPLES");
        ACTIVE.store(true, Ordering::Relaxed);
        Some(Self)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        ACTIVE.store(false, Ordering::Relaxed);
        unsafe { rd_samples_stop() }
    }
}

pub(crate) fn tick(time: f64) {
    if ACTIVE.load(Ordering::Relaxed) {
        unsafe { rd_samples_time(time) }
    }
}

pub(crate) fn init(active: bool) {
    if ACTIVE.load(Ordering::Relaxed) {
        unsafe { rd_samples_init(active) }
    }
}
