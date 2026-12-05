//! Field operands in compiled code retain one monomorphic cache per original word PC.
//! Parked frames and alternate programs continue to use their own operand stream.
use super::predecode::Slot;
use super::state::{Frame, Val, Var, Vm, atom_coords_for_kind, class_default_value, atom_contents, set_object_field, decode_var};
use crate::bytecode::{AM_SET_CACHE, is_access_modifier};
use crate::engine::vars::{FieldSlot, Member};
use std::cell::{Cell, OnceCell};

#[derive(Default)]
pub(super) struct Procedures(OnceCell<Vec<OnceCell<Box<FieldSites>>>>);

/// Sparse PC index. A page costs one bitmap and one base offset.
pub(super) struct FieldSites {
    pages: Vec<(u64, usize)>,
    sites: Vec<OnceCell<Option<FieldSite>>>,
}

pub(super) struct FieldSite {
    pub(super) next: usize,
    receiver: Receiver,
    field: u32,
    plan: Cell<Option<(u64, Access)>>,
    position: Cell<usize>,
}

enum Receiver {
    Implicit,
    Slot(Slot),
    Chain(Box<[Var]>),
}

#[derive(Clone, Copy)]
enum Access {
    Ordinary { default: Option<Val>, member: Option<Member>, writable: bool },
    Coordinate { axis: u8, tag: u8 },
    Contents(u8),
    Location(u8),
    Type,
    Generic,
}

impl Procedures {
    pub(super) fn get(&self, vm: &Vm<'_>, index: usize, words: &[u32]) -> Option<&FieldSites> {
        if vm.world.region_profile.is_some() { return None; }
        let original = vm.lists.get(vm.procs.get(index)?.code)?;
        if !std::ptr::eq(original.as_slice(), words) { return None; }
        let rows = self.0.get_or_init(|| (0..vm.procs.len()).map(|_| OnceCell::new()).collect());
        let sites = rows[index].get_or_init(|| Box::new(FieldSites::new(words)));
        (!sites.sites.is_empty()).then_some(sites)
    }
}

impl FieldSites {
    fn new(words: &[u32]) -> Self {
        let mut sites = Vec::new();
        let mut pages = Vec::with_capacity(words.len().div_ceil(64));
        for (page, chunk) in words.chunks(64).enumerate() {
            let start = sites.len();
            let mut bits = 0;
            for (bit, &op) in chunk.iter().enumerate() {
                if matches!(op, 0x33..=0x35)
                    && words.get(page * 64 + bit + 1).is_some_and(|&v| v == AM_SET_CACHE || !is_access_modifier(v))
                {
                    bits |= 1u64 << bit;
                    sites.push(OnceCell::new());
                }
            }
            pages.push((bits, start));
        }
        if sites.is_empty() { pages = Vec::new(); }
        Self { pages, sites }
    }

    #[inline]
    pub(super) fn at(&self, words: &[u32], pc: usize) -> Option<&FieldSite> {
        let (bits, start) = self.pages[pc / 64];
        let bit = 1u64 << (pc % 64);
        if bits & bit == 0 { return None; }
        let entry = &self.sites[start + (bits & (bit - 1)).count_ones() as usize];
        // Only interpret operands reached as instructions. A constant in the code
        // stream may have the same bits as GetVar and never be executed.
        entry.get_or_init(|| FieldSite::decode(words, pc + 1)).as_ref()
    }
}

impl FieldSite {
    fn decode(words: &[u32], mut pc: usize) -> Option<Self> {
        let receiver = if *words.get(pc)? != AM_SET_CACHE {
            Receiver::Implicit
        } else {
            let mut next = pc + 1;
            if let Some(slot) = Slot::decode(words, &mut next)
                && words.get(next).is_some_and(|&v| !is_access_modifier(v))
            {
                pc = next;
                Receiver::Slot(slot)
            } else {
                let mut chain = Vec::new();
                while words.get(pc) == Some(&AM_SET_CACHE) {
                    pc += 1;
                    chain.push(decode_var(words, &mut pc));
                }
                Receiver::Chain(chain.into_boxed_slice())
            }
        };
        let field = *words.get(pc)?;
        if is_access_modifier(field) { return None; }
        Some(Self { next: pc + 1, receiver, field: field & !0x1000_0000,
            plan: Cell::new(None), position: Cell::new(0) })
    }

    fn receiver(&self, vm: &Vm<'_>, f: &Frame) -> Result<Val, String> {
        let receiver = match &self.receiver {
            Receiver::Implicit => return Ok(f.cache.get()),
            Receiver::Chain(path) => {
                for var in path { f.set_cache(vm.read_var(f, var)?); }
                return Ok(f.cache.get());
            }
            Receiver::Slot(base) => base.read(vm, f)?,
        };
        f.set_cache(receiver);
        Ok(receiver)
    }

    fn access(&self, vm: &Vm<'_>, receiver: Val) -> Option<(u32, Access)> {
        if receiver.tag != 0x29 { return None; }
        let class = vm.heap().class_of(receiver.data)?;
        self.class_access(vm, receiver, class).map(|access| (class, access))
    }

    fn class_access(&self, vm: &Vm<'_>, receiver: Val, class: u32) -> Option<Access> {
        let key = u64::from(vm.world.bindings.generation()) << 32 | u64::from(class);
        let access = match self.plan.get() {
            Some((last, access)) if last == key => access,
            _ => {
                let access = self.resolve(vm, class);
                self.plan.set(Some((key, access)));
                self.position.set(0);
                access
            }
        };
        // A native datum can share its class with ordinary /datum instances.
        if vm.world.class_tags.get(class as usize) == Some(&0x20)
            && (vm.is_filter_class(receiver.data, class) || vm.is_savefile(receiver))
        { return None; }
        Some(access)
    }

    fn resolve(&self, vm: &Vm<'_>, class: u32) -> Access {
        let tag = vm.world.class_tags.get(class as usize).copied().unwrap_or(0);
        let atom = matches!(tag, 0x08..=0x0b);
        if (!atom && tag != 0x20) || vm.class_is_client(class) || vm.is_image_family(class) {
            return Access::Generic;
        }
        let id = self.field;
        if atom {
            for (axis, key) in [vm.world.x_id, vm.world.y_id, vm.world.z_id].into_iter().enumerate() {
                if id == key { return Access::Coordinate { axis: axis as u8, tag }; }
            }
            if id == vm.world.contents_id { return Access::Contents(tag); }
            if id == vm.world.loc_id_spatial { return Access::Location(tag); }
            if id == vm.type_field { return Access::Type; }
        }
        if vm.strings.get(id as usize).is_some_and(|s| s == crate::engine::lighting::names::HOLDER) || !vm.is_plain_field(class, id) {
            return Access::Generic;
        }
        Access::Ordinary {
            default: class_default_value(&vm.world.class_defaults, &vm.world.class_tags, class, id),
            member: vm.world.bindings.member(class, id),
            writable: id != vm.client_field && vm.strings.get(id as usize)
                .is_some_and(|s| !super::builtin_vars::is_rule_var(s)),
        }
    }

    pub(super) fn read_fast(&self, vm: &Vm<'_>, f: &Frame) -> Result<Option<Val>, String> {
        if matches!(self.receiver, Receiver::Chain(_)) {
            return Ok(None);
        }
        let receiver = match &self.receiver {
            Receiver::Implicit => f.cache.get(),
            Receiver::Slot(base) => base.read(vm, f)?,
            Receiver::Chain(_) => unreachable!(),
        };
        let resolved = if receiver.tag == 0x29 && !crate::engine::tiles::is_tile(receiver.data) {
            f.heap().read_object_site(receiver.data, self.field, |class| {
                let access = self.class_access(vm, receiver, class)?;
                let site = match access {
                    Access::Ordinary { member, default, .. } => Some(FieldSlot { member, default, position: &self.position }),
                    _ => None,
                };
                Some((access, site))
            })
        } else {
            self.access(vm, receiver).map(|(_, access)| {
                let own = if let Access::Ordinary { default, member, .. } = access {
                    f.heap().site_value(receiver.data, self.field, member, &self.position)
                        .or(member.and_then(|m| m.default)).or(default)
                } else { None };
                (access, own)
            })
        };
        let Some((access, ordinary)) = resolved else { return Ok(None); };
        let out = match access {
            Access::Ordinary { .. } => ordinary.unwrap_or_else(Val::null),
            Access::Coordinate { axis, tag } => {
                let (x, y, z) = atom_coords_for_kind(f, receiver.data, tag).unwrap_or_default();
                Val::num([x, y, z][axis as usize] as f32)
            }
            Access::Contents(tag) => atom_contents(f, receiver.data, tag),
            Access::Location(_) | Access::Type => match f.heap().get(receiver.data, self.field) {
                Some(value) if value.tag != 0 => value,
                _ => return Ok(None),
            },
            Access::Generic => return Ok(None),
        };
        if matches!(self.receiver, Receiver::Slot(_)) {
            f.set_cache(receiver);
        }
        vm_count!(field_reads);
        vm.check_gc_read(f, receiver);
        Ok(Some(vm.live_operand(f, out)))
    }

    pub(super) fn write_fast(&self, vm: &Vm<'_>, f: &mut Frame, value: Val) -> Result<bool, String> {
        if matches!(self.receiver, Receiver::Chain(_)) {
            return Ok(false);
        }
        let receiver = match &self.receiver {
            Receiver::Implicit => f.cache.get(),
            Receiver::Slot(base) => base.read(vm, f)?,
            Receiver::Chain(_) => unreachable!(),
        };
        let Some((class, access)) = self.access(vm, receiver) else { return Ok(false); };
        match access {
            Access::Ordinary { default, member, writable: true } => {
                if matches!(self.receiver, Receiver::Slot(_)) {
                    f.set_cache(receiver);
                }
                let slot = FieldSlot { default, member, position: &self.position };
                set_object_field(f, receiver.data, class, self.field, value, Some(slot));
                Ok(true)
            }
            Access::Location(0x08 | 0x09) => {
                if matches!(self.receiver, Receiver::Slot(_)) {
                    f.set_cache(receiver);
                }
                super::state::set_loc(f, receiver.data, value);
                Ok(true)
            }
            Access::Contents(0x08..=0x0a) => {
                if matches!(self.receiver, Receiver::Slot(_)) {
                    f.set_cache(receiver);
                }
                vm.replace_contents(f, receiver.data, value)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    pub(super) fn read(&self, vm: &Vm<'_>, f: &Frame) -> Result<Val, String> {
        let receiver = self.receiver(vm, f)?;
        let var = Var::Field(self.field);
        // For an arena object the same physical row supplies both the class
        // and its own field. Release the borrow before a generic DM accessor.
        let resolved = if receiver.tag == 0x29 && !crate::engine::tiles::is_tile(receiver.data) {
            f.heap().read_object_site(receiver.data, self.field, |class| {
                let access = self.class_access(vm, receiver, class)?;
                let site = match access {
                    Access::Ordinary { member, default, .. } => Some(FieldSlot { member, default, position: &self.position }),
                    _ => None,
                };
                Some((access, site))
            })
        } else {
            self.access(vm, receiver).map(|(_, access)| {
                let own = if let Access::Ordinary { default, member, .. } = access {
                    f.heap().site_value(receiver.data, self.field, member, &self.position)
                        .or(member.and_then(|m| m.default)).or(default)
                } else { None };
                (access, own)
            })
        };
        let Some((access, ordinary)) = resolved else { return vm.read_var(f, &var); };
        let out = match access {
            Access::Ordinary { .. } => ordinary.unwrap_or_else(Val::null),
            Access::Coordinate { axis, tag } => {
                let (x, y, z) = atom_coords_for_kind(f, receiver.data, tag).unwrap_or_default();
                Val::num([x, y, z][axis as usize] as f32)
            }
            Access::Contents(tag) => atom_contents(f, receiver.data, tag),
            Access::Location(_) | Access::Type => match f.heap().get(receiver.data, self.field) {
                Some(value) if value.tag != 0 => value,
                _ => return vm.read_var(f, &var),
            },
            Access::Generic => return vm.read_var(f, &var),
        };
        vm_count!(field_reads);
        vm.check_gc_read(f, receiver);
        Ok(vm.live_operand(f, out))
    }

    pub(super) fn write(&self, vm: &Vm<'_>, f: &mut Frame, value: Val, depth: usize) -> Result<(), String> {
        let receiver = self.receiver(vm, f)?;
        let var = Var::Field(self.field);
        if !matches!(self.receiver, Receiver::Implicit) && matches!(receiver.tag, 0x00 | 0x06 | 0x2a) {
            return Err(format!("Cannot modify {}.{}.", vm.describe_arg(f, receiver), vm.string_of(self.field)));
        }
        let Some((class, access)) = self.access(vm, receiver) else { return vm.assign(f, var, value, depth) };
        match access {
            Access::Ordinary { default, member, writable: true } => {
                let slot = FieldSlot { default, member, position: &self.position };
                set_object_field(f, receiver.data, class, self.field, value, Some(slot));
            }
            Access::Location(0x08 | 0x09) => super::state::set_loc(f, receiver.data, value),
            Access::Contents(0x08..=0x0a) => return vm.replace_contents(f, receiver.data, value),
            // Movable coordinate writes relocate via builtin_write; read-only
            // atom variables and native receivers retain their error rules.
            _ => return vm.assign(f, var, value, depth),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bytecode::{AM_SET_CACHE, AM_SRC};
    use crate::runtime::with_test_vm;

    #[test]
    fn one_site_observes_different_instance_layouts_defaults_and_changes_after_warmup() {
        with_test_vm(|vm| {
            let id = vm.alloc_name("alpha");
            let empty = Val::object(vm.heap().alloc(4, &[]));
            let dense = Val::object(vm.heap().alloc(4, &[]));
            let mut frame = vm.standalone_frame(empty, 0);
            let mut words = vec![0; 63];
            words.extend([0x33, AM_SET_CACHE, AM_SRC, id, 0x35, AM_SET_CACHE, AM_SRC, id]);
            let sites = FieldSites::new(&words);
            let read = sites.at(&words, 63).unwrap();
            let write = sites.at(&words, 67).unwrap();
            assert!(sites.at(&words, 64).is_none());
            for field in 0..12 {
                if field != id { vm.heap().set(dense.data, field, Val::num(1.0)); }
            }
            vm.heap().set(dense.data, id, Val::null());
            assert_eq!(read.read(vm, &frame), Ok(Val::num(255.0)));
            frame.src = dense;
            assert_eq!(read.read(vm, &frame), Ok(Val::null()));
            write.write(vm, &mut frame, Val::num(37.7), 0).unwrap();
            assert_eq!(read.read(vm, &frame), Ok(Val::num(37.0)));
            for field in 0..12 {
                if field != id { vm.heap().unset(dense.data, field); }
            }
            assert_eq!(read.read(vm, &frame), Ok(Val::num(37.0)));
            frame.src = empty;
            assert_eq!(read.read(vm, &frame), Ok(Val::num(255.0)));
            vm.heap().unset(dense.data, id);
            frame.src = dense;
            assert_eq!(read.read(vm, &frame), Ok(Val::num(255.0)));
            frame.src = Val::object(vm.heap().alloc(0, &[]));
            assert!(read.read(vm, &frame).unwrap_err().contains("undefined variable"));
            frame.src = Val::null();
            assert_eq!(write.write(vm, &mut frame, Val::null(), 0), Err("Cannot modify null.alpha.".into()));
        });
    }

    #[test]
    fn cached_location_and_contents_writes_use_the_live_contents_index() {
        with_test_vm(|vm| {
            let owner = Val::object(vm.heap().alloc(4, &[]));
            let child = Val::object(vm.heap().alloc(4, &[]));
            let mut frame = vm.standalone_frame(child, 0);
            let loc = FieldSite::decode(&[AM_SET_CACHE, AM_SRC, vm.world.loc_id_spatial], 0).unwrap();
            let contents = FieldSite::decode(&[AM_SET_CACHE, AM_SRC, vm.world.contents_id], 0).unwrap();
            loc.write(vm, &mut frame, owner, 0).unwrap();
            assert_eq!(loc.read(vm, &frame), Ok(owner));
            frame.src = owner;
            let view = contents.read(vm, &frame).unwrap();
            assert_eq!(frame.list_items(view.data), [child]);
            contents.write(vm, &mut frame, Val::null(), 0).unwrap();
            assert!(vm.heap().loc_of(child.data).is_none());
            assert_eq!(contents.write(vm, &mut frame, Val::num(1.0), 0), Err("cannot append to list".into()));
        });
    }

    #[test]
    fn jumping_past_a_line_marker_preserves_the_last_executed_line() {
        with_test_vm(|vm| {
            let mut frame = vm.standalone_frame(Val::num(42.0), 0);
            for (condition, line) in [(0, 10), (1, 99)] {
                let words = [0x85, 10, 0x50, condition, 0x0d, 0x11, 9, 0x85, 99, 0x33, AM_SRC, 0x12];
                let result = vm.exec(&words, &mut frame, 0, &mut Vec::new(), 0);
                assert!(matches!(result, Ok(super::super::state::Outcome::Done(v)) if v == frame.src));
                assert_eq!(frame.dbg_line, line);
            }
        });
    }
}
