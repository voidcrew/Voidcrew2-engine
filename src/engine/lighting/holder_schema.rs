//! Only the audited lifecycle may be elided. Resolve DMB-local symbol numbers
//! before comparing the compiled procedures, so unrelated game edits can move
//! their table entries. An unfamiliar compiler or lifecycle takes the DM path.
use crate::bytecode::*;
use crate::opcodes::{OpKind, opcode};
use crate::runtime::Vm;

pub(super) fn reviewed(vm: &Vm, class: u32) -> bool {
    check(vm, class).is_ok()
}

/// The compiled bodies the native holder lifecycle was reviewed against. Any
/// change to one of them sends holders back to DM (see `engine::report`).
pub(crate) const DIGESTS: [(&str, u32); 6] = [
    ("/mutable_appearance/New", 0xf0361669),
    ("/datum/proc/Destroy", 0xa8149970),
    ("/datum/lighting_object/New", 0x832b0b3b),
    ("/datum/lighting_object/Destroy", 0xb4f47743),
    ("/datum/lighting_object/rd_build", 0xc59f00ba),
    ("/datum/lighting_object/rd_apply", 0xed02aec9),
];

fn expected(name: &str) -> u32 {
    DIGESTS.iter().find(|(n, _)| *n == name).map(|(_, d)| *d).unwrap_or_default()
}

fn body(vm: &Vm, proc: usize, name: &str) -> Result<(), String> {
    match digest(vm, proc) {
        Some(d) if d == expected(name) => Ok(()),
        Some(d) => Err(format!("{name} compiled body changed (crc {d:08x}, reviewed {:08x})", expected(name))),
        None => Err(format!("{name} has unreadable bytecode")),
    }
}

/// Why the holder lifecycle of `class` is not the reviewed one, if it is not.
pub(crate) fn check(vm: &Vm, class: u32) -> Result<(), String> {
    let path = &vm.class_paths[class as usize];
    if path != "/datum/lighting_object" {
        return Err(format!("holder class is {path}, reviewed /datum/lighting_object"));
    }
    if vm.has_initializer(class) != Ok(false) {
        return Err("/datum/lighting_object has an instance initializer".into());
    }
    if vm.class_method(class as usize, "Del").is_some() {
        return Err("/datum/lighting_object defines Del".into());
    }
    for name in ["lighting_object", "affected_turf", "current_underlay", "underlays", "luminosity"] {
        if vm.string_ids(name).len() != 1 {
            return Err(format!("var name {name} is not one unique string"));
        }
    }
    let Some(mask) = vm
        .class_paths
        .iter()
        .position(|p| p == "/mutable_appearance")
    else {
        return Err("missing type /mutable_appearance".into());
    };
    if vm.has_initializer(mask as u32) != Ok(false) {
        return Err("/mutable_appearance has an instance initializer".into());
    }
    if vm.class_method(mask, "Del").is_some() {
        return Err("/mutable_appearance defines Del".into());
    }
    if let Some(i) = vm.find_new_proc(mask as u32) {
        if vm.proc_class[i] != mask as u32 || vm.parent_proc(i, "New").is_some() {
            return Err("/mutable_appearance/New is inherited or calls a parent New".into());
        }
        body(vm, i, "/mutable_appearance/New")?;
    }
    let Some(new) = vm.find_new_proc(class) else {
        // The minimal bridge fixture can use the builtin, no-op lifecycle.
        return match vm.class_method(class as usize, "Destroy") {
            None => Ok(()),
            Some(_) => Err("/datum/lighting_object defines Destroy but no New".into()),
        };
    };
    if vm.parent_proc(new, "New").is_some() {
        return Err("/datum/lighting_object/New has a parent New".into());
    }
    // A customized parent destructor may register callbacks or retain the
    // datum. Preserve that lifecycle even when the leaf override is unchanged.
    let Some(parent) = vm
        .class_method(class as usize, "Destroy")
        .and_then(|i| vm.parent_proc(i, "Destroy"))
    else {
        return Err("/datum/lighting_object/Destroy has no parent Destroy".into());
    };
    if vm.proc_paths[parent] != "/datum/proc/Destroy" {
        return Err(format!("parent Destroy is {}", vm.proc_paths[parent]));
    }
    if vm.previous_proc[parent].is_some() {
        return Err("/datum/proc/Destroy is overridden in place".into());
    }
    body(vm, parent, "/datum/proc/Destroy")?;
    if vm.class_method(mask, "Destroy") != Some(parent) {
        return Err("/mutable_appearance overrides Destroy".into());
    }
    for name in ["New", "Destroy", "rd_build", "rd_apply"] {
        let full = format!("/datum/lighting_object/{name}");
        let id = if name == "New" {
            Some(new)
        } else {
            vm.class_method(class as usize, name)
        };
        let Some(i) = id else {
            return Err(format!("missing proc {full}"));
        };
        if vm.proc_class[i] != class || vm.previous_proc[i].is_some() {
            return Err(format!("{full} is inherited or overridden in place"));
        }
        body(vm, i, &full)?;
    }
    Ok(())
}

struct Code<'a> {
    words: std::slice::Iter<'a, u32>,
    hash: crc32fast::Hasher,
}

impl Code<'_> {
    fn next(&mut self) -> Option<u32> {
        self.words.next().copied()
    }
    fn word(&mut self, word: u32) {
        self.hash.update(&word.to_le_bytes());
    }
    fn name(&mut self, bytes: &[u8]) {
        self.word(bytes.len() as u32);
        self.hash.update(bytes);
    }
    fn var(&mut self, vm: &Vm) -> Option<()> {
        let v = self.next()?;
        if !is_access_modifier(v) {
            self.word(0);
            self.name(vm.string_raw.get((v & !0x1000_0000) as usize)?);
            return Some(());
        }
        self.word(v);
        match v {
            AM_ARG | AM_LOCAL => {
                let n = self.next()?;
                self.word(n);
            }
            AM_GLOBAL => {
                let idx = self.next()? as usize;
                self.name(vm.string_raw.get(*vm.var_names.get(idx)? as usize)?);
            }
            AM_STATIC_PROC | AM_STATIC_VERB => {
                let idx = self.next()? as usize;
                self.name(vm.proc_paths.get(idx)?.as_bytes());
            }
            AM_DYNAMIC_PROC | AM_DYNAMIC_VERB => {
                let idx = self.next()? as usize;
                self.name(vm.string_raw.get(idx)?);
            }
            AM_SET_CACHE => {
                self.var(vm)?;
                self.var(vm)?;
            }
            AM_INITIAL | AM_IS_SAVED | AM_PTR_REF | AM_PTR_DEREF => self.var(vm)?,
            _ => {}
        }
        Some(())
    }
}

fn digest(vm: &Vm, proc: usize) -> Option<u32> {
    let mut c = Code {
        words: vm.lists.get(vm.procs.get(proc)?.code)?.iter(),
        hash: crc32fast::Hasher::new(),
    };
    while let Some(op) = c.next() {
        // Debug locations move when the source file gains unrelated lines.
        if matches!(op, 0x84 | 0x85) {
            c.next()?;
            continue;
        }
        c.word(op);
        for operand in opcode(op)?.1 {
            if *operand == OpKind::Variable {
                c.var(vm)?;
                continue;
            }
            let v = c.next()?;
            match operand {
                OpKind::DmString => c.name(vm.string_raw.get((v & !0x1000_0000) as usize)?),
                OpKind::Proc => c.name(vm.proc_paths.get(v as usize)?.as_bytes()),
                OpKind::Value => {
                    let tag = v & 255;
                    let data = ((v & 0xff00) << 8) | c.next()?;
                    c.word(tag);
                    match tag {
                        0x06 => c.name(vm.string_raw.get(data as usize)?),
                        0x08..=0x0b | 0x20 | 0x3e | 0x3f => {
                            c.name(vm.class_paths.get(data as usize)?.as_bytes())
                        }
                        0x26 => c.name(vm.proc_paths.get(data as usize)?.as_bytes()),
                        0x2a => {
                            c.word(data);
                            let low = c.next()?;
                            c.word(low);
                        }
                        _ => c.word(data),
                    }
                }
                _ => c.word(v),
            }
        }
    }
    Some(c.hash.finalize())
}
