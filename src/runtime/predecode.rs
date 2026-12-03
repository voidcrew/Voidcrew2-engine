//! Hot DMB procedures retain a fixed-width operand record at each original word PC.
//! Branches, parked continuations, profiling and diagnostics keep using word offsets.
use super::state::{Frame, Val, Var, Vm, decode_value_val};
use crate::bytecode::*;
use std::cell::{Cell, OnceCell};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Slot {
    Src,
    Local(u32),
    Arg(u32),
    Global(u32),
    Field(u32),
    Cache,
    Dot,
    Usr,
}

impl Slot {
    pub(super) fn decode(words: &[u32], pc: &mut usize) -> Option<Self> {
        let token = *words.get(*pc)?;
        *pc += 1;
        Some(match token {
            AM_SRC => Self::Src,
            AM_CACHE => Self::Cache,
            AM_DOT => Self::Dot,
            AM_USR => Self::Usr,
            AM_LOCAL | AM_ARG | AM_GLOBAL => {
                let id = *words.get(*pc)?;
                *pc += 1;
                match token { AM_LOCAL => Self::Local(id), AM_ARG => Self::Arg(id), _ => Self::Global(id) }
            }
            field if !is_access_modifier(field) => Self::Field(field & !0x1000_0000),
            _ => return None,
        })
    }

    pub(super) fn read(self, vm: &Vm<'_>, f: &Frame) -> Result<Val, String> {
        let value = match self {
            Self::Src => f.src, Self::Usr => f.usr, Self::Dot => f.dot, Self::Cache => f.cache.get(),
            Self::Local(i) => f.locals.get(i as usize).copied().unwrap_or_else(Val::null),
            Self::Arg(i) => f.argument(i as usize),
            Self::Global(_) | Self::Field(_) => return vm.read_var(f, &self.var()),
        };
        Ok(vm.live_operand(f, value))
    }

    pub(super) fn var(self) -> Var {
        match self {
            Self::Src => Var::Src, Self::Cache => Var::Cache, Self::Dot => Var::Dot, Self::Usr => Var::Usr,
            Self::Local(n) => Var::Local(n as usize), Self::Arg(n) => Var::Arg(n as usize),
            Self::Global(n) => Var::Global(n as usize), Self::Field(id) => Var::Field(id),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Operands {
    Raw,
    Variable(Slot),
    Member(Slot, u32),
    Constant(Val),
    GlobalCall { argc: u32, proc: u32 },
}

#[derive(Clone, Copy)]
pub(super) struct Instruction {
    pub opcode: u32,
    pub next: u32,
    pub operands: Operands,
}

impl Instruction {
    fn at(words: &[u32], start: usize) -> Self {
        let mut pc = start + 1;
        let operands = match words[start] {
            0x33 if words.get(pc) == Some(&AM_SET_CACHE) => {
                pc += 1;
                match (Slot::decode(words, &mut pc), Slot::decode(words, &mut pc)) {
                    (Some(base), Some(Slot::Field(field))) => Operands::Member(base, field),
                    _ => Operands::Raw,
                }
            }
            0x33..=0x35 => Slot::decode(words, &mut pc).map_or(Operands::Raw, Operands::Variable),
            0x50 if pc < words.len() => {
                let int = words[pc] as i32;
                pc += 1;
                Operands::Constant(Val::num(int as f32))
            }
            0x60 => {
                let value = decode_value_val(words, &mut pc);
                if pc > words.len() || matches!(value.tag, 0x08 | 0x29 | 0x3e) { Operands::Raw }
                else { Operands::Constant(value) }
            }
            0x30 if pc + 1 < words.len() => {
                let argc = words[pc];
                let proc = words[pc + 1];
                pc += 2;
                Operands::GlobalCall { argc, proc }
            }
            _ => Operands::Raw,
        };
        Self { opcode: words[start], next: pc as u32, operands }
    }
}

#[derive(Default)]
struct Procedure {
    entries: Cell<u8>,
    code: OnceCell<Box<[Instruction]>>,
}

pub(crate) struct Predecode {
    enabled: bool,
    procedures: OnceCell<Vec<Procedure>>,
    bytes: Cell<usize>,
}

impl Default for Predecode {
    fn default() -> Self {
        Self { enabled: std::env::var("RUSTYOND_PREDECODE").as_deref() == Ok("1"),
            procedures: OnceCell::new(), bytes: Cell::new(0) }
    }
}

impl Drop for Predecode {
    fn drop(&mut self) {
        if let Some(slots) = self.procedures.get() {
            let procs = slots.iter().filter(|s| s.code.get().is_some()).count();
            eprintln!("[predecode] hot_procs={procs} instruction_bytes={}", self.bytes.get());
        }
    }
}

impl Predecode {
    pub(super) fn enabled(&self) -> bool { self.enabled }

    #[cfg(test)]
    pub(super) fn enable(&mut self) { self.enabled = true; }

    pub(super) fn instructions(&self, vm: &Vm<'_>, index: usize, words: &[u32]) -> Option<&[Instruction]> {
        if !self.enabled { return None; }
        // Overrides and owned continuation programs can share a proc id with different code.
        let list = vm.procs.get(index)?.code;
        if !std::ptr::eq(vm.lists.get(list)?.as_slice(), words) { return None; }
        let slots = self.procedures.get_or_init(|| (0..vm.procs.len()).map(|_| Procedure::default()).collect());
        let slot = &slots[index];
        if let Some(code) = slot.code.get() { return Some(code); }
        const HOT: u8 = 16;
        const CAP: usize = 64 << 20;
        let hits = slot.entries.get().saturating_add(1);
        slot.entries.set(hits);
        let bytes = words.len().saturating_mul(size_of::<Instruction>());
        if hits < HOT || bytes > CAP - self.bytes.get() { return None; }
        self.bytes.set(self.bytes.get() + bytes);
        Some(slot.code.get_or_init(|| (0..words.len()).map(|pc| Instruction::at(words, pc)).collect()))
    }
}
