//! A recognized read-only slice inside Voidcrew's singleton signal dispatch. The VM still
//! executes both handler-table reads, the dynamic call and the bitwise return itself.
use super::state::{Frame, ProcInfo, Val, Var, Vm, set_var};
use crate::bytecode::{AM_ARG, AM_LOCAL, AM_SET_CACHE, AM_SRC};
use std::cell::Cell;

pub(crate) struct SignalDispatch {
    proc: usize,
    code: usize,
    admitted: Cell<u64>,
}

impl SignalDispatch {
    pub(crate) fn from_env(paths: &[String], procs: &[ProcInfo], lists: &[Vec<u32>], strings: &[String]) -> Option<Self> {
        if std::env::var("RUSTYOND_SIGNAL_FAST").as_deref() != Ok("1") {
            return None;
        }
        Self::recognize(paths, procs, lists, strings)
    }

    pub(super) fn recognize(paths: &[String], procs: &[ProcInfo], lists: &[Vec<u32>], strings: &[String]) -> Option<Self> {
        let proc = paths.iter().position(|p| p == "/datum/proc/_SendSignal")?;
        let code = procs.get(proc)?.code;
        if lists.get(procs[proc].locals)?.len() < 2 { return None; }
        let words = lists.get(code)?.as_slice();
        // Match the entire singleton arm through its return, including the other arm's
        // original branch destination. Debug line numbers and string IDs vary by build.
        let [
            0x84, _, 0x85, _,
            0x33, AM_SET_CACHE, AM_SRC, lookup, 0x33, AM_ARG, 0, 0x7b,
            0x34, AM_LOCAL, 0, 0x85, _, 0x33, AM_LOCAL, 0, 0x6d, 0x0e, 0x0d, 0x11, 0x3a,
            0x85, _, 0x33, AM_LOCAL, 0, 0x34, AM_LOCAL, 1, 0x85, _,
            0x50, 0, 0x33, AM_LOCAL, 1,
            0x33, AM_SET_CACHE, AM_LOCAL, 1, handlers, 0x33, AM_SRC, 0x7b,
            0x33, AM_ARG, 0, 0x7b, 0x33, AM_ARG, 1, 0xcc, 0x7f, 0x12, 0x85, _, ..
        ] = words else { return None };
        let field = |id: u32| strings.get((id & !0x1000_0000) as usize).map(String::as_str);
        if field(*lookup) != Some("_listen_lookup") || field(*handlers) != Some("_signal_procs") {
            return None;
        }
        Some(Self { proc, code, admitted: Cell::new(0) })
    }

    pub(super) fn matches(&self, vm: &Vm<'_>, frame: &Frame, words: &[u32]) -> bool {
        frame.proc_index == self.proc && std::ptr::eq(vm.lists[self.code].as_slice(), words)
    }

    pub(super) fn singleton(&self, vm: &Vm<'_>, frame: &mut Frame, words: &[u32], target: Val, stack: &mut Vec<Val>) -> bool {
        // Only a live, ordinary object. In particular a filter proxy normalizes on
        // local assignment, and must execute the actual DM assignments.
        if target.tag != 0x29 || !frame.heap().exists(target.data) || vm.is_filter(target) {
            return false;
        }
        set_var(frame, Var::Local(0), target);
        vm.note_dbg_line(frame, words[0x10]);
        vm.check_gc_read(frame, target);
        // The Length opcode on an object is zero. Not, Test and Jz fall through.
        frame.flag = true;
        vm.note_dbg_line(frame, words[0x1a]);
        vm.check_gc_read(frame, target);
        set_var(frame, Var::Local(1), target);
        vm.note_dbg_line(frame, words[0x22]);
        vm.check_gc_read(frame, target);
        stack.extend([Val::num(0.0), target]);
        self.admitted.set(self.admitted.get() + 1);
        true
    }

    pub(super) fn count(&self) -> u64 { self.admitted.get() }
}

pub(crate) struct SignalRegistration {
    proc: usize,
    code: usize,
    admitted: Cell<u64>,
}

impl SignalRegistration {
    pub(crate) fn from_env(paths: &[String], procs: &[ProcInfo], lists: &[Vec<u32>], strings: &[String]) -> Option<Self> {
        if std::env::var("RUSTYOND_SIGNAL_FAST").as_deref() != Ok("1") { return None; }
        Self::recognize(paths, procs, lists, strings)
    }

    pub(super) fn recognize(paths: &[String], procs: &[ProcInfo], lists: &[Vec<u32>], strings: &[String]) -> Option<Self> {
        let proc = paths.iter().position(|p| p == "/datum/proc/RegisterSignal")?;
        let code = procs.get(proc)?.code;
        let words = lists.get(code)?.as_slice();
        let [
            0x84, _, 0x85, _, 0x33, AM_ARG, 3, 0x9e, 0x0d, 0x11, 0x12,
            0x85, _, 0x50, 0, 0x34, AM_ARG, 3, 0x85, _,
            0x33, AM_SRC, 0x9e, 0xb2, 0x2a, 0x33, AM_SET_CACHE, AM_SRC, first, 0xb2, 0x2a,
            0x33, AM_ARG, 0, 0x9e, 0xb2, 0x2a, 0x33, AM_SET_CACHE, AM_ARG, 0, second,
            0x0d, 0x11, 0x30, 0x85, _, 0, 0x85, _, 0x33, AM_ARG, 1, 0x147, 0x0d, 0x11, 0xa4, ..
        ] = words else { return None };
        if first != second || strings.get((first & !0x1000_0000) as usize)?.as_str() != "gc_destroyed"
            || words.get(0xa4) != Some(&0x85) { return None; }
        Some(Self { proc, code, admitted: Cell::new(0) })
    }

    pub(super) fn enter(&self, vm: &Vm<'_>, f: &mut Frame, words: &[u32], fields: &super::field_sites::FieldSites,
        last_assignment: &mut Option<usize>) -> Result<Option<usize>, String> {
        if f.proc_index != self.proc || !std::ptr::eq(vm.lists[self.code].as_slice(), words) { return Ok(None); }
        let target = f.argument(0);
        let default = f.argument(3);
        if f.src.tag != 0x29 || target.tag != 0x29 || f.argument(1).tag != 0x06
            || !matches!(default.tag, 0 | 0x2a) || !f.heap().exists(f.src.data) || !f.heap().exists(target.data) {
            return Ok(None);
        }
        let (Some(src_deleted), Some(target_deleted)) = (fields.at(words, 0x19), fields.at(words, 0x25)) else {
            return Ok(None);
        };
        vm.note_dbg_file(f, words[1]);
        vm.note_dbg_line(f, words[3]);
        f.flag = default.tag == 0;
        if f.flag {
            vm.note_dbg_line(f, words[0x0c]);
            set_var(f, Var::Arg(3), Val::num(0.0));
            *last_assignment = Some(0x10);
        }
        vm.note_dbg_line(f, words[0x13]);
        vm.check_gc_read(f, f.src);
        let mut deleting = vm.truthy(&src_deleted.read(vm, f)?);
        if !deleting {
            vm.check_gc_read(f, target);
            deleting = vm.truthy(&target_deleted.read(vm, f)?);
        }
        // The scalar signal fails IsList. A deleting endpoint takes the original
        // early return, and a live pair resumes before the first table read.
        f.flag = deleting;
        self.admitted.set(self.admitted.get() + 1);
        Ok(Some(if deleting { 0x2d } else { 0xa4 }))
    }

    pub(super) fn count(&self) -> u64 { self.admitted.get() }
}
