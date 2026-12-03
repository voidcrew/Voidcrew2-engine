use super::state::*;
use crate::opcodes::{opcode, OpKind};
use std::ops::Range;
use std::rc::Rc;

#[derive(Clone)]
struct Segment {
    field: u32,
    proc: usize,
    words: Range<usize>,
}

pub(crate) struct Initializer {
    proc: usize,
    segments: Vec<Segment>,
    code: Vec<u32>,
}

impl Vm<'_> {
    fn initializer(&self, class: u32, depth: usize) -> Result<Option<Rc<Initializer>>, String> {
        let programs = self.class_init_programs.get_or_init(|| {
            (0..self.class_paths.len()).map(|_| std::cell::OnceCell::new()).collect()
        });
        let Some(slot) = programs.get(class as usize) else { return Ok(None); };
        if let Some(program) = slot.get() {
            return Ok(program.clone());
        }
        if depth >= 128 { return Err("initializer inheritance cycle".into()); }
        let parent = self.world.class_parents.get(class as usize).copied().unwrap_or(0xffff);
        let inherited = if parent != 0xffff { self.initializer(parent, depth + 1)? } else { None };
        let own = self.class_inits.get(class as usize).copied()
            .filter(|&p| p != 0xffff && (p as usize) < self.procs.len());
        let removed = self.class_init_overrides.get(class as usize).map(Vec::as_slice).unwrap_or(&[]);
        let changes_parent = inherited.as_ref().is_some_and(|p| p.segments.iter().any(|s| removed.contains(&s.field)));
        let program = if own.is_none() && !changes_parent {
            inherited
        } else {
            let mut segments = inherited.as_ref().map_or_else(Vec::new, |p| p.segments.clone());
            segments.retain(|s| !removed.contains(&s.field));
            if let Some(proc) = own {
                let code = self.lists.get(self.procs[proc as usize].code).ok_or("bad initializer code")?;
                for segment in collect_segments(code, proc as usize)? {
                    if let Some(old) = segments.iter_mut().find(|s| s.field == segment.field) {
                        *old = segment;
                    } else {
                        segments.push(segment);
                    }
                }
            }
            if segments.is_empty() { None } else {
                let proc = own.map(|p| p as usize).or_else(|| inherited.as_ref().map(|p| p.proc)).unwrap();
                let mut code = Vec::new();
                for segment in &segments {
                    let source = &self.lists[self.procs[segment.proc].code];
                    code.extend_from_slice(&source[segment.words.clone()]);
                }
                // Native composition copies the segments verbatim into one frame.
                // In particular it neither relocates jumps nor resets the stack.
                code.push(0);
                Some(Rc::new(Initializer { proc, segments, code }))
            }
        };
        let _ = slot.set(program.clone());
        Ok(program)
    }

    pub(crate) fn has_initializer(&self, class: u32) -> Result<bool, String> {
        Ok(self.initializer(class, 0)?.is_some())
    }

    pub(crate) fn run_initializers(
        &self,
        class: u32,
        object: Val,
        depth: usize,
        caller: Option<&Frame>,
    ) -> Result<(), String> {
        if let Some(program) = self.initializer(class, 0)? {
            // Initializers run as their own frames. Register the allocating
            // frame as a caller so a proc-exit GC safe point still sees its
            // locals as roots.
            let _active = caller.map(|f| super::refcount::ActiveFrame::enter(&self.exec, f));
            self.call_as_program(program.proc, CallArgs::from_slice(&[]), depth + 1, object, Val::null(), None, Some(&program.code))?;
        }
        Ok(())
    }
}

fn collect_segments(code: &[u32], proc: usize) -> Result<Vec<Segment>, String> {
    let mut segments = Vec::new();
    let (mut pc, mut start) = (0, 0);
    while pc < code.len() {
        let op = code[pc];
        pc += 1;
        if matches!(op, 0 | 0x12) { break; }
        let (_, operands) = opcode(op).ok_or_else(|| format!("unknown initializer opcode {op:#x}"))?;
        let mut target = None;
        for operand in operands {
            match operand {
                OpKind::Variable => {
                    let var = decode_var(code, &mut pc);
                    if matches!(op, 0x34 | 0x35) {
                        let mut var = &var;
                        let mut source = false;
                        while let Var::SetCache(base, field) = var {
                            if !matches!(**base, Var::Src) { break; }
                            source = true;
                            var = field;
                        }
                        if source && let Var::Field(id) = var { target = Some(*id); }
                    }
                }
                OpKind::Value => { decode_value_val(code, &mut pc); }
                _ => pc += 1,
            }
            if pc > code.len() { return Err("truncated initializer".into()); }
        }
        if let Some(field) = target {
            segments.push(Segment { field, proc, words: start..pc });
            start = pc;
        }
    }
    Ok(segments)
}
