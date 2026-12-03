use super::*;
use std::ffi::c_void;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

// The trigger exists only in the unit-test executable. RaiseException supplies
// a safe customer-defined code and a real OS exception context.
const SOFTWARE_FAULT: u32 = 0xe0524401;
const CHILD: &str = "RUSTYOND_UNIT_CRASH_CHILD";

unsafe extern "system" {
    fn RaiseException(code: u32, flags: u32, count: u32, args: *const usize);
    fn SetErrorMode(mode: u32) -> u32;
    fn AddVectoredExceptionHandler(first: u32, handler: unsafe extern "system" fn(*const ExceptionPointers) -> i32) -> *mut c_void;
    fn RemoveVectoredExceptionHandler(handle: *mut c_void) -> u32;
}

#[repr(C)]
struct ExceptionPointers {
    record: *const u32, // EXCEPTION_RECORD starts with ExceptionCode
    context: *const c_void,
}

unsafe extern "system" fn handle_software_fault(info: *const ExceptionPointers) -> i32 {
    if unsafe { *(*info).record } == SOFTWARE_FAULT { -1 } else { 0 }
}

#[inline(never)]
fn exhaust_stack(depth: usize) -> u8 {
    let mut page = [0u8; 2048];
    std::hint::black_box(&mut page);
    if std::hint::black_box(depth) < 1_000_000 {
        page[0] = exhaust_stack(depth + 1);
    }
    std::hint::black_box(&mut page)[0]
}

#[test]
fn fault_child() {
    let Ok(case) = std::env::var(CHILD) else { return };
    let job_log = PathBuf::from(std::env::var_os("RUSTYOND_UNIT_CRASH_JOB").unwrap());
    // Suppress OS error dialogs even if an assertion about the handler fails.
    unsafe { SetErrorMode(0x0001 | 0x0002) };
    install(Some(&job_log));
    set_proc_names(vec!["/world/proc/test_fault".into()]);
    set_proc(0);
    set_tick(1234);
    thread_role("vm");
    match case.as_str() {
        "unhandled" => unsafe { RaiseException(SOFTWARE_FAULT, 0, 0, std::ptr::null()) },
        "abort" => {
            unsafe extern "C" { fn abort() -> !; }
            std::thread::spawn(|| unsafe { abort() }).join().unwrap();
        }
        "stack" => {
            std::thread::Builder::new().stack_size(512 * 1024).spawn(|| {
                thread_role("planet-worker");
                exhaust_stack(0)
            }).unwrap().join().unwrap();
        }
        "handled" => unsafe {
            let handler = AddVectoredExceptionHandler(0, handle_software_fault);
            assert!(!handler.is_null());
            RaiseException(SOFTWARE_FAULT, 0, 0, std::ptr::null());
            RemoveVectoredExceptionHandler(handler);
            record_exit(0, "handled test exception");
            std::process::exit(0);
        },
        "panic" => {
            // Network hooks are installed after the recorder in a world.
            crate::net::install_link_panic_hook();
            let result = std::thread::spawn(|| {
                thread_role("test-worker");
                panic!("test worker unwind");
            }).join();
            assert!(result.is_err());
            record_exit(1, "worker join failed");
            std::process::exit(1);
        }
        _ => panic!("unknown crash test case"),
    }
    panic!("fatal case returned");
}

#[test]
fn fatal_and_orderly_children_write_both_sinks() {
    let exe = std::env::current_exe().unwrap();
    for (case, expected_code, marker, role) in [
        ("unhandled", Some(SOFTWARE_FAULT), "event=unhandled-exception", "vm"),
        ("abort", Some(0x40000015), "event=SIGABRT", "unregistered/native"),
        ("stack", None, "event=stack-overflow-first-chance", "planet-worker"),
        ("handled", Some(0), "reason=handled test exception", "vm"),
        ("panic", Some(1), "event=panic", "test-worker"),
    ] {
        let job = std::env::temp_dir().join(format!("rustyond-{}-{case}.jobs", std::process::id()));
        let receipt = job.with_extension("exit.log");
        let _ = std::fs::remove_file(&receipt);
        let child = Command::new(&exe)
            .args(["--exact", "crash_record::tests::fault_child", "--nocapture"])
            .env(CHILD, case)
            .env("RUSTYOND_UNIT_CRASH_JOB", &job)
            .stdin(Stdio::null())
            .creation_flags(0x08000000) // CREATE_NO_WINDOW
            .output().unwrap();
        let stderr = String::from_utf8_lossy(&child.stderr);
        let disk = std::fs::read_to_string(&receipt).unwrap_or_default();
        let _ = std::fs::remove_file(receipt);
        if let Some(code) = expected_code {
            assert_eq!(child.status.code().map(|c| c as u32), Some(code), "{case}: {stderr}");
        } else {
            assert!(!child.status.success(), "{case}: {stderr}");
        }
        let line = disk.lines().find(|line| line.contains(marker))
            .unwrap_or_else(|| panic!("{case}: missing {marker}: {disk} {stderr}"));
        assert!(line.contains(&format!("role={role} ")) && line.contains("tick=1234")
            && line.contains("proc=/world/proc/test_fault"), "{case}: {line}");
        for row in disk.lines() {
            assert!(stderr.contains(row), "{case}: missing stderr row {row}");
        }
        if matches!(case, "unhandled" | "abort" | "stack") {
            assert!(line.contains("address=0x") && line.contains("module=") && line.contains(" rva=0x"), "{line}");
            assert!(disk.contains("native_frame=1 "), "{case}: {disk}");
        }
        if case == "handled" {
            assert!(!disk.contains("event=unhandled-exception") && !disk.contains("native_frame="), "{disk}");
        }
        if case == "panic" {
            assert!(disk.contains("reason=worker join failed") && disk.contains("native_frame=1 "), "{disk}");
        }
    }
}
