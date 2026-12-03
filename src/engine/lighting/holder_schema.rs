//! Only the audited lifecycle may be elided. Resolve DMB-local symbol numbers
//! before comparing the compiled procedures, so unrelated game edits can move
//! their table entries. An unfamiliar compiler or lifecycle takes the DM path.
use crate::bytecode::*;
use crate::opcodes::{OpKind, opcode};
use crate::runtime::Vm;

pub(super) fn reviewed(vm: &Vm, class: u32) -> bool {
    if vm.class_paths[class as usize] != "/datum/lighting_object"
        || vm.has_initializer(class) != Ok(false)
        || vm.class_method(class as usize, "Del").is_some()
        || [
            "lighting_object",
            "affected_turf",
            "current_underlay",
            "underlays",
            "luminosity",
        ]
        .iter()
        .any(|name| vm.string_ids(name).len() != 1)
    {
        return false;
    }
    let Some(mask) = vm
        .class_paths
        .iter()
        .position(|p| p == "/mutable_appearance")
    else {
        return false;
    };
    if vm.has_initializer(mask as u32) != Ok(false)
        || vm.class_method(mask, "Del").is_some()
        || vm.find_new_proc(mask as u32).is_some_and(|i| {
            vm.proc_class[i] != mask as u32
                || vm.parent_proc(i, "New").is_some()
                || digest(vm, i) != Some(0xf0361669)
        })
    {
        return false;
    }
    let Some(new) = vm.find_new_proc(class) else {
        // The minimal bridge fixture can use the builtin, no-op lifecycle.
        return vm.class_method(class as usize, "Destroy").is_none();
    };
    if vm.parent_proc(new, "New").is_some() {
        return false;
    }
    // A customized parent destructor may register callbacks or retain the
    // datum. Preserve that lifecycle even when the leaf override is unchanged.
    let Some(parent) = vm
        .class_method(class as usize, "Destroy")
        .and_then(|i| vm.parent_proc(i, "Destroy"))
    else {
        return false;
    };
    if vm.proc_paths[parent] != "/datum/proc/Destroy"
        || vm.previous_proc[parent].is_some()
        || digest(vm, parent) != Some(0xa8149970)
        || vm.class_method(mask, "Destroy") != Some(parent)
    {
        return false;
    }
    [
        ("New", 0x832b0b3b),
        ("Destroy", 0xb4f47743),
        ("rd_build", 0xc59f00ba),
        ("rd_apply", 0xed02aec9),
    ]
    .into_iter()
    .all(|(name, expected)| {
        let id = if name == "New" {
            Some(new)
        } else {
            vm.class_method(class as usize, name)
        };
        id.is_some_and(|i| {
            vm.proc_class[i] == class
                && vm.previous_proc[i].is_none()
                && digest(vm, i) == Some(expected)
        })
    })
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
