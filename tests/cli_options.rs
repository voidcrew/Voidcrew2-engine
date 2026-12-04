//! Start-up options with a missing or bad value end with a clear line and exit
//! code 2 before the DMB is read, never a panic.
use std::process::Command;

fn run(args: &[&str]) -> (Option<i32>, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_byond-dmb"))
        .args(args)
        .env_remove("RUSTYOND_JOBS")
        .output()
        .expect("run the engine");
    (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned())
}

#[test]
fn a_missing_or_bad_option_value_is_an_error_not_a_panic() {
    for (args, message) in [
        (&["missing.dmb", "--jobs"][..], "--jobs requires a value"),
        (&["missing.dmb", "--jobs", "many"][..], "job worker count must be a nonnegative integer"),
        (&["missing.dmb", "--lists"][..], "--lists requires a value"),
        (&["missing.dmb", "--procs", "zz"][..], "--procs requires a hex offset"),
        (&["missing.dmb", "--exec-seq"][..], "--exec-seq requires a value"),
        (&["missing.dmb", "--until-mc", "0"][..], "--until-mc requires a positive tick limit"),
        (&["missing.dmb", "--until-mc", "5"][..], "--until-mc requires --boot"),
        (&["missing.dmb", "--boot", "--audit-queue", "1,x"][..], "--audit-queue requires a comma-separated tick list"),
        (&["missing.dmb", "--disasm"][..], "--disasm requires a value"),
    ] {
        let (code, stderr) = run(args);
        assert_eq!(code, Some(2), "{args:?}: {stderr}");
        assert!(stderr.contains(message), "{args:?}: {stderr}");
        assert!(!stderr.contains("panicked"), "{args:?}: {stderr}");
    }
}
