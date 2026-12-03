//! Runtime error reports with source locations, and the grouped error-site summary.
//!
//! Worlds compiled with `#define DEBUG` (/tg/station is) carry `DbgFile`/`DbgLine`
//! before each statement. Each frame remembers the last pair it executed, and the VM
//! keeps a trace stack of the active calls (proc, src, usr, args, current line).
//!
//! The report is built once, where the error starts, while the whole stack is still
//! there. Its body matches dd.exe 516's format (checked with a probe), so a reduced
//! repro can be diffed against the oracle:
//!
//! ```text
//! runtime error: Cannot read null.vars
//! proc name: inner (/obj/thing/proc/inner)
//!   source file: t.dme,10
//!   usr: null
//!   src: the thingy (/obj/thing)
//!   src.loc: the turf (1,1,1) (/turf)
//!   call stack:
//! the thingy (/obj/thing): inner("hello", 3)
//! top()
//! world: New()
//! ```
//!
//! The same body becomes `/exception.desc` when the error is caught, and the error
//! site fills `file` and `line`, as in dd.exe.
//!
//! An uncaught error prints the full report the first time its site (message, file,
//! line) is seen; repeats print the two-line short form. With `--error-sites`, every
//! site's count, first tick, sample report and call chain *with per-frame lines*
//! (ours, not dd.exe's) is printed as `ERROR-SITE {json}`, most frequent first, when
//! the run ends or a boot guard stops it.

use super::state::*;
use std::collections::HashMap;

/// One active call, parallel to `ExecCtx::call_stack`.
#[derive(Clone)]
pub(crate) struct TraceFrame {
    pub(crate) proc: usize,
    pub(crate) src: Val,
    pub(crate) args: std::rc::Rc<Vec<Val>>,
    pub(crate) file: u32,
    pub(crate) line: u32,
}

impl TraceFrame {
    pub(crate) fn of(proc: usize, f: &Frame) -> Self {
        Self {
            proc,
            src: f.src,
            args: f.args.clone(),
            file: f.dbg_file,
            line: f.dbg_line,
        }
    }
}

#[cfg(test)]
#[test]
fn trace_arguments_follow_call_entry_and_resume_boundaries() {
    crate::runtime::with_test_vm(|vm| {
        let mut f = vm.standalone_frame(Val::null(), 0);
        f.args = frame_args(vec![Val::num(12.0)]);
        let entry = TraceFrame::of(0, &f);
        assert!(std::rc::Rc::ptr_eq(&entry.args, &f.args));
        set_var(&mut f, Var::Arg(0), Val::num(13.0));
        let mut resumed = f.parked();
        let wake = TraceFrame::of(0, &resumed);
        let list = resumed.argument_list();
        resumed.lists().set_argument(list.data, 0, Val::num(14.0));
        set_var(&mut resumed, Var::Arg(0), Val::num(15.0));
        assert_eq!(entry.args[0], Val::num(12.0));
        assert_eq!(wake.args[0], Val::num(13.0));
        assert_eq!(resumed.argument(0), Val::num(15.0));
    });
}

/// Where an in-flight error started.
pub(crate) struct ErrorOrigin {
    pub(crate) message: String,
    pub(crate) proc: String,
    pub(crate) file: Option<String>,
    pub(crate) line: u32,
    /// dd.exe's report body (everything after the `runtime error:` line).
    pub(crate) desc: String,
    /// Innermost first: `proc (file:line)`.
    pub(crate) chain: Vec<String>,
}

#[derive(Default)]
pub(crate) struct ErrorSite {
    pub(crate) count: u64,
    pub(crate) first_tick: u64,
    pub(crate) proc: String,
    pub(crate) desc: String,
    pub(crate) chain: Vec<String>,
}

pub(crate) type ErrorSites = HashMap<(String, String, u32), ErrorSite>;

pub(crate) const NO_FILE: u32 = u32::MAX;

impl<'a> Vm<'a> {
    pub(crate) fn note_dbg_file(&self, f: &mut Frame, id: u32) {
        f.dbg_file = id;
        if let Some(p) = &f.world.region_profile { p.line(f); }
        if let Some(reference) = f.proc_ref.borrow().as_ref() { reference.file.set(id); }
        if let Some(top) = self.exec.trace.borrow_mut().last_mut() {
            top.file = id;
        }
    }

    pub(crate) fn note_dbg_line(&self, f: &mut Frame, line: u32) {
        f.dbg_line = line;
        if let Some(p) = &f.world.region_profile { p.line(f); }
        if let Some(reference) = f.proc_ref.borrow().as_ref() { reference.line.set(line); }
        if let Some(top) = self.exec.trace.borrow_mut().last_mut() {
            top.line = line;
        }
    }

    /// Record where `error` started, unless an error already in flight has an origin
    /// (errors surface innermost frame first, so the first capture is the real site).
    pub(crate) fn capture_error_origin(&self, f: &Frame, error: &str) {
        if self.exec.error_origin.borrow().is_some() {
            return;
        }
        let origin = self.build_origin(f, error);
        *self.exec.error_origin.borrow_mut() = Some(origin);
    }

    pub(crate) fn take_error_origin(&self, f: &Frame, error: &str) -> ErrorOrigin {
        self.exec.error_origin.borrow_mut().take().unwrap_or_else(|| self.build_origin(f, error))
    }

    fn build_origin(&self, f: &Frame, error: &str) -> ErrorOrigin {
        let message = error.strip_prefix("CRASH: ").unwrap_or(error).to_owned();
        let proc = self.exec.cur_proc.get();
        let path = self.proc_paths.get(proc).cloned().unwrap_or_else(|| "<unknown>".into());
        let name = path.rsplit('/').next().unwrap_or("").to_owned();
        let file = (f.dbg_file != NO_FILE).then(|| self.string_of(f.dbg_file));
        let mut desc = format!("proc name: {name} ({path})\n");
        if let Some(file) = &file {
            desc.push_str(&format!("  source file: {file},{}\n", f.dbg_line));
        }
        desc.push_str(&format!("  usr: {}\n", self.describe_val(f, f.usr)));
        desc.push_str(&format!("  src: {}\n", self.describe_val(f, f.src)));
        if f.src.tag == 0x29 && matches!(object_tag(f, f.src.data), 0x08 | 0x09 | 0x0A) {
            let loc = object_loc(f, f.src.data).map_or_else(Val::null, Val::object);
            desc.push_str(&format!("  src.loc: {}\n", self.describe_val(f, loc)));
        }
        desc.push_str("  call stack:");
        let trace = self.exec.trace.borrow();
        let mut chain = Vec::new();
        for t in trace.iter().rev() {
            let tpath = self.proc_paths.get(t.proc).map_or("<unknown>", String::as_str);
            let tname = tpath.rsplit('/').next().unwrap_or("");
            let args: Vec<String> = t.args.iter().map(|a| self.describe_arg(f, *a)).collect();
            let call = format!("{tname}({})", args.join(", "));
            desc.push('\n');
            if t.src.tag == 0 {
                desc.push_str(&call);
            } else {
                desc.push_str(&format!("{}: {call}", self.describe_val(f, t.src)));
            }
            let at = if t.file == NO_FILE { String::new() } else { format!(" ({}:{})", self.string_of(t.file), t.line) };
            chain.push(format!("{tpath}{at}"));
        }
        ErrorOrigin { message, proc: path, file, line: f.dbg_line, desc, chain }
    }

    /// dd.exe's `src:` / call-stack rendering: `the thingy (/obj/thing)`,
    /// `the turf (1,1,1) (/turf)`, `world`, `null`.
    fn describe_val(&self, f: &Frame, v: Val) -> String {
        if v == WORLD {
            return "world".into();
        }
        if v.tag == 0 {
            return "null".into();
        }
        if v.tag == 0x29 {
            let path = f.heap().class_of(v.data).and_then(|class| self.class_paths.get(class as usize))
                .cloned().unwrap_or_default();
            // The text a plain "[v]" embed produces (code 1): "the thingy".
            let mut text = self.render_interpolation(v, 1, 0);
            if object_tag(f, v.data) == 0x0A
                && let Some((x, y, z)) = atom_coords(f, v.data)
            {
                text.push_str(&format!(" ({x},{y},{z})"));
            }
            return format!("{text} ({path})");
        }
        self.render_val(&v)
    }

    /// A place where dd.exe does something rustyond does not implement, so execution
    /// continues with a stand-in value. It is reported and counted like a runtime error
    /// (message prefixed `[rustyond]`) but doesn't unwind, so control flow matches dd.exe
    /// as far as the stand-in allows.
    pub(crate) fn diagnose(&self, f: &Frame, message: String) {
        let origin = self.build_origin(f, &format!("[rustyond] {message}"));
        self.print_runtime_error(&origin);
    }

    /// dd.exe's report when a proc runs out of loop budget and is switched to
    /// background: two lines of advice, then the usual proc description.
    pub(crate) fn print_loop_warning(&self, f: &Frame) {
        let origin = self.build_origin(f, "");
        eprintln!(
            "Infinite loop suspected--switching proc to background.\n\
             If it is not an infinite loop, either do 'set background=1' or set world.loop_checks=0.\n{}",
            origin.desc
        );
    }

    pub(crate) fn describe_arg(&self, f: &Frame, v: Val) -> String {
        if v.tag == 0x06 {
            return format!("\"{}\"", self.render_val(&v));
        }
        self.describe_val(f, v)
    }

    /// Count an uncaught error's site and report whether this is its first occurrence.
    pub(crate) fn record_error_site(&self, origin: &ErrorOrigin) -> bool {
        let key = (origin.message.clone(), origin.file.clone().unwrap_or_else(|| origin.proc.clone()), origin.line);
        let mut sites = self.error_sites.borrow_mut();
        let first = !sites.contains_key(&key);
        let site = sites.entry(key).or_insert_with(|| ErrorSite {
            first_tick: self.now.get(),
            proc: origin.proc.clone(),
            desc: origin.desc.clone(),
            chain: origin.chain.clone(),
            ..Default::default()
        });
        site.count += 1;
        first
    }

    /// Print an uncaught error and count its site.
    pub(crate) fn print_runtime_error(&self, origin: &ErrorOrigin) {
        let first = self.record_error_site(origin);
        if first {
            eprintln!("runtime error: {}\n{}", origin.message, origin.desc);
        } else {
            eprintln!("runtime error: {}\nproc name: {}", origin.message, origin.proc);
        }
    }

    /// `ERROR-SITE {json}` lines, most frequent first (`--error-sites`).
    pub(crate) fn print_error_sites(&self) {
        if !self.error_sites_enabled {
            return;
        }
        let sites = self.error_sites.borrow();
        let mut rows: Vec<_> = sites.iter().collect();
        rows.sort_by(|a, b| b.1.count.cmp(&a.1.count).then_with(|| a.0.cmp(b.0)));
        let total: u64 = rows.iter().map(|(_, s)| s.count).sum();
        println!("ERROR-SITES total={total} distinct={}", rows.len());
        for ((message, file, line), site) in rows {
            println!("ERROR-SITE {}", serde_json::json!({
                "count": site.count, "message": message, "file": file, "line": line,
                "proc": site.proc, "first_tick": site.first_tick,
                "chain": site.chain, "report": site.desc,
            }));
        }
    }
}
