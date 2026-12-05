use super::state::*;
use std::cell::Cell;
use std::rc::{Rc, Weak};

pub(crate) const PROC_REF: u8 = 0x74;

pub(crate) struct ProcRef {
    id: u32,
    proc: usize,
    caller: Weak<ProcRef>,
    args: Val,
    pub(crate) src: Cell<Val>,
    pub(crate) usr: Cell<Val>,
    pub(crate) file: Cell<u32>,
    pub(crate) line: Cell<u32>,
}

impl Vm<'_> {
    fn reference_frame(&self, f: &Frame, caller: Option<&Rc<ProcRef>>) -> Rc<ProcRef> {
        if let Some(reference) = f.proc_ref.borrow().as_ref() {
            return reference.clone();
        }
        let args = f.argument_list();
        let mut references = self.proc_refs.borrow_mut();
        let reference = Rc::new(ProcRef {
            id: references.len() as u32,
            proc: f.proc_index,
            caller: caller.map_or_else(Weak::new, Rc::downgrade),
            args,
            src: Cell::new(f.src),
            usr: Cell::new(f.usr),
            file: Cell::new(f.dbg_file),
            line: Cell::new(f.dbg_line),
        });
        references.push(Rc::downgrade(&reference));
        *f.proc_ref.borrow_mut() = Some(reference.clone());
        reference
    }

    pub(crate) fn active_proc_ref(&self, f: &Frame, caller_only: bool) -> Val {
        let reference = super::refcount::with_call_frames(|frames| {
            let mut parent = None;
            let mut last = std::ptr::null();
            for frame in frames.iter().copied().chain(std::iter::once(f)) {
                if std::ptr::eq(frame, last) { continue; }
                last = frame;
                if frame.proc_index == usize::MAX { continue; }
                parent = Some(self.reference_frame(frame, parent.as_ref()));
            }
            parent
        });
        let reference = if caller_only { reference.and_then(|r| r.caller.upgrade()) } else { reference };
        reference.map_or_else(Val::null, |r| Val { tag: PROC_REF, data: r.id })
    }

    pub(crate) fn proc_ref_var(&self, value: Val, field: u32) -> Result<Val, String> {
        let reference = self.proc_refs.borrow().get(value.data as usize)
            .and_then(Weak::upgrade).ok_or("bad proc")?;
        let info = self.procs.get(reference.proc).ok_or("bad proc")?;
        let text = |id: u32| if id == 0xFFFF || id == u32::MAX {
            Val::null()
        } else {
            Val { tag: 0x06, data: id }
        };
        Ok(match self.string_of(field).as_str() {
            "type" => self.world.callee_type(),
            "name" => text(info.name),
            "desc" => text(info.desc),
            "category" => text(info.verb_cat),
            "invisibility" => Val::num(f32::from(info.ext_byte as i8)),
            "file" if reference.file.get() != super::errors::NO_FILE => text(reference.file.get()),
            "file" => Val::null(),
            "line" => Val::num(reference.line.get() as f32),
            "args" => reference.args,
            "src" => reference.src.get(),
            "usr" => reference.usr.get(),
            "proc" => Val { tag: 0x26, data: reference.proc as u32 },
            "caller" => reference.caller.upgrade().map_or_else(Val::null, |r| Val { tag: PROC_REF, data: r.id }),
            _ => return Err(format!("undefined variable proc/var/{}", self.string_of(field))),
        })
    }
}
