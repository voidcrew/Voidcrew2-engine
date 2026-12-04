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
/// The first digest of each row is the play build. Later ones are other build
/// variants of the same source, each reviewed on its own (see `VARIANTS`).
pub(crate) const DIGESTS: [(&str, &[u32]); 6] = [
    ("/mutable_appearance/New", &[0xf0361669]),
    ("/datum/proc/Destroy", &[0xa8149970, UNIT_TEST_DATUM_DESTROY]),
    ("/datum/lighting_object/New", &[0x832b0b3b]),
    ("/datum/lighting_object/Destroy", &[0xb4f47743]),
    ("/datum/lighting_object/rd_build", &[0xc59f00ba]),
    ("/datum/lighting_object/rd_apply", &[0xed02aec9]),
];

/// `/datum/proc/Destroy` in a unit-test build (`-DCIBUILDING` defines
/// REFERENCE_TRACKING_DEBUG), which adds one statement: `found_refs = null`.
/// The native lifecycle still matches it. Holders it elides are datums that
/// were never created, so nothing ever searched references to them and their
/// own `found_refs` is null already; clearing it again changes nothing. Holders
/// that do become real datums are destroyed by DM with the real body.
const UNIT_TEST_DATUM_DESTROY: u32 = 0xdd4c9f8f;

/// Build variants accepted besides the play build, by digest, for the boot report.
pub(crate) const VARIANTS: [(u32, &str); 1] =
    [(UNIT_TEST_DATUM_DESTROY, "unit-test build (REFERENCE_TRACKING_DEBUG) /datum/proc/Destroy")];

fn expected(name: &str) -> &'static [u32] {
    DIGESTS.iter().find(|(n, _)| *n == name).map(|(_, d)| *d).unwrap_or_default()
}

/// Whether `digest` is a reviewed body of `name`.
pub(crate) fn accepts(name: &str, digest: u32) -> Result<(), String> {
    let reviewed = expected(name);
    if reviewed.contains(&digest) {
        return Ok(());
    }
    let list: Vec<_> = reviewed.iter().map(|d| format!("{d:08x}")).collect();
    Err(format!("{name} compiled body changed (crc {digest:08x}, reviewed {})", list.join(" or ")))
}

fn body(vm: &Vm, proc: usize, name: &str) -> Result<(), String> {
    match digest(vm, proc) {
        Some(d) => accepts(name, d),
        None => Err(format!("{name} has unreadable bytecode")),
    }
}

/// The build variants the loaded game's holder bodies match, if any differ from
/// the play build. Empty for the play build or when the check fails.
pub(crate) fn variants(vm: &Vm, class: u32) -> Vec<&'static str> {
    if check(vm, class).is_err() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (name, _) in DIGESTS {
        let Some(p) = vm.proc_paths.iter().position(|p| p == name) else { continue };
        if let Some(d) = digest(vm, p)
            && let Some((_, label)) = VARIANTS.iter().find(|(v, _)| *v == d)
        {
            out.push(*label);
        }
    }
    out
}

/// Why the holder lifecycle of `class` is not the reviewed one, if it is not.
pub(crate) fn check(vm: &Vm, class: u32) -> Result<(), String> {
    // Every changed body is named, so one build-variant difference does not hide another.
    let mut changed = Vec::new();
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
    for name in super::names::HOLDER_SCHEMA_STRINGS {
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
        changed.extend(body(vm, i, "/mutable_appearance/New").err());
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
    changed.extend(body(vm, parent, "/datum/proc/Destroy").err());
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
        changed.extend(body(vm, i, &full).err());
    }
    if changed.is_empty() { Ok(()) } else { Err(changed.join("; ")) }
}

#[cfg(test)]
mod variant_tests {
    use super::*;

    #[test]
    fn the_play_body_and_the_reviewed_unit_test_destroy_are_accepted_and_nothing_else() {
        // Play build digests stay the only accepted body of every other proc.
        for (name, digests) in DIGESTS {
            assert!(accepts(name, digests[0]).is_ok(), "{name}");
        }
        assert!(accepts("/datum/proc/Destroy", 0xa8149970).is_ok());
        assert!(accepts("/datum/proc/Destroy", 0xdd4c9f8f).is_ok());
        let err = accepts("/datum/proc/Destroy", 0x1234_5678).unwrap_err();
        assert!(err.contains("crc 12345678, reviewed a8149970 or dd4c9f8f"), "{err}");
        // The unit-test digest of Destroy is not a reviewed body of any other proc.
        for (name, _) in DIGESTS.iter().filter(|(n, _)| *n != "/datum/proc/Destroy") {
            assert!(accepts(name, UNIT_TEST_DATUM_DESTROY).is_err(), "{name}");
        }
        assert_eq!(VARIANTS.len(), DIGESTS.iter().map(|(_, d)| d.len() - 1).sum::<usize>());
    }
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
