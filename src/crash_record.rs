//! Process exit and fatal-error evidence for a running world. Signal/SEH code
//! only reads published immutable strings and atomic integers. The file is
//! opened before the VM or a native DLL can fail.
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

static FILE: OnceLock<Option<File>> = OnceLock::new();
static PROC_NAMES: OnceLock<Vec<String>> = OnceLock::new();
static PROC: AtomicU32 = AtomicU32::new(u32::MAX);
static TICK: AtomicU64 = AtomicU64::new(u64::MAX);

pub(crate) fn install(job_log: Option<&Path>) {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        let path = job_log.unwrap_or_else(|| Path::new("rustyond.log")).with_extension("exit.log");
        let file = FILE.get_or_init(|| match OpenOptions::new().create(true).append(true).open(&path) {
            Ok(file) => Some(file),
            Err(err) => {
                let _ = writeln!(std::io::stderr(), "[rustyond-exit] open {} failed: {err}", path.display());
                None
            }
        });
        platform::install(file.as_ref());
        thread_role("main");
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            // Unwinding can be caught. Do not claim the world died or include
            // player-supplied panic text in the persistent receipt.
            platform::event("panic", 0, "Rust panic before unwind", true);
            previous(info);
        }));
        platform::event("start", 0, "world process", false);
    });
}

#[inline]
pub(crate) fn set_proc(proc_id: u32) {
    PROC.store(proc_id, Ordering::Relaxed);
}

/// The proc the VM thread last entered, readable from any thread.
pub(crate) fn current_proc() -> u32 { PROC.load(std::sync::atomic::Ordering::Relaxed) }

pub(crate) fn set_proc_names(names: Vec<String>) {
    let _ = PROC_NAMES.set(names);
}

#[inline]
pub(crate) fn set_tick(tick: u64) {
    TICK.store(tick, Ordering::Relaxed);
}

pub(crate) fn thread_role(role: &'static str) {
    platform::thread_role(role);
}

pub(crate) fn record_exit(code: i32, reason: &str) {
    if FILE.get().is_some() {
        platform::event("exit", code, reason, false);
    } else {
        let _ = writeln!(std::io::stderr(), "[rustyond-exit] code={code} reason={reason}");
    }
}

fn proc_name(id: u32) -> &'static str {
    if id == u32::MAX {
        return "<idle>";
    }
    PROC_NAMES.get().and_then(|names| names.get(id as usize)).map(String::as_str).unwrap_or("<unknown>")
}

#[cfg(all(windows, target_env = "msvc"))]
mod platform {
    use super::*;
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    unsafe extern "C" {
        fn rd_crash_install(file: *mut c_void);
        fn rd_crash_thread(role: *const u8, len: usize);
        fn rd_crash_event(kind: *const u8, kind_len: usize, code: i32,
                          reason: *const u8, reason_len: usize, stack: i32);
    }

    pub(super) fn install(file: Option<&File>) {
        // FILE owns this handle for the remainder of the process.
        unsafe { rd_crash_install(file.map_or(std::ptr::null_mut(), AsRawHandle::as_raw_handle)) }
    }

    pub(super) fn thread_role(role: &'static str) {
        // Native thread-local storage may retain only process-lifetime text.
        unsafe { rd_crash_thread(role.as_ptr(), role.len()) }
    }

    pub(super) fn event(kind: &str, code: i32, reason: &str, stack: bool) {
        // The native call consumes both slices synchronously.
        unsafe {
            rd_crash_event(kind.as_ptr(), kind.len(), code, reason.as_ptr(), reason.len(), stack as i32)
        }
    }

    /// Called even from an exhausted stack or during a panic. The caller
    /// supplies three valid pointers on its stack. The published name outlives it.
    #[unsafe(no_mangle)]
    unsafe extern "C" fn rd_crash_vm(tick: *mut u64, proc_id: *mut u32, len: *mut usize) -> *const u8 {
        let id = PROC.load(Ordering::Relaxed);
        let name = proc_name(id);
        unsafe {
            tick.write(TICK.load(Ordering::Relaxed));
            proc_id.write(id);
            len.write(name.len());
        }
        name.as_ptr()
    }
}

#[cfg(not(all(windows, target_env = "msvc")))]
mod platform {
    use super::*;
    thread_local! {
        static ROLE: std::cell::Cell<&'static str> = const { std::cell::Cell::new("unregistered/native") };
    }

    pub(super) fn install(_: Option<&File>) {}

    pub(super) fn thread_role(role: &'static str) {
        ROLE.set(role);
    }

    pub(super) fn event(kind: &str, code: i32, reason: &str, stack: bool) {
        let text = format!("[rustyond-exit] event={kind} code={code} pid={} role={} tick={} proc={} reason={reason}\n",
            std::process::id(), ROLE.get(), TICK.load(Ordering::Relaxed), proc_name(PROC.load(Ordering::Relaxed)));
        let stack = stack.then(|| std::backtrace::Backtrace::force_capture().to_string()).unwrap_or_default();
        if let Some(Some(mut file)) = FILE.get().map(|file| file.as_ref()) {
            let _ = write!(file, "{text}{stack}");
        }
        let _ = write!(std::io::stderr(), "{text}{stack}");
    }
}

#[cfg(all(test, windows, target_env = "msvc"))]
mod tests;
