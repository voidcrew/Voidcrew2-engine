//! Inclusive VM work within a named synchronous proc, followed by its map flush.
//! Set RUSTYOND_VM_SCOPE to its final DM proc name and RUSTYOND_VM_CHILDREN to
//! comma-separated proc names. Nested overrides of a measured proc count once.
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::time::Instant;

use super::WORK;
use crate::runtime::exec_ctx::ExecCtx;
use std::rc::Rc;

thread_local! {
    static CONFIG: (String, Vec<String>) = (
        std::env::var("RUSTYOND_VM_SCOPE").unwrap_or_default(),
        std::env::var("RUSTYOND_VM_CHILDREN").unwrap_or_default().split(',')
            .filter(|s| !s.is_empty()).map(String::from).collect(),
    );
}

#[derive(Default)]
pub(crate) struct Scopes {
    active: Cell<bool>,
    map_tick: Cell<Option<u64>>,
    rows: RefCell<BTreeMap<String, Row>>,
}

#[derive(Default)]
struct Row {
    active: bool,
    ns: u64,
    calls: u64,
    ops: u64,
    procs: u64,
}

pub(crate) struct Span<'a> {
    ctx: Rc<ExecCtx>,
    name: &'a str,
    start: Instant,
    counts: (u64, u64),
    finish: Option<(u64, bool)>,
}

fn counts() -> (u64, u64) {
    WORK.with(|w| (w.opcodes.get(), w.proc_calls.get()))
}

pub(crate) fn native(name: &str) -> Option<Span<'_>> {
    if !WORK.with(|w| w.enabled.get()) {
        return None;
    }
    let ctx = ExecCtx::try_current()?;
    open(&ctx, name)
}

fn open<'a>(ctx: &Rc<ExecCtx>, name: &'a str) -> Option<Span<'a>> {
    if !ctx.scopes.active.get() {
        return None;
    }
    let opened = {
        let mut rows = ctx.scopes.rows.borrow_mut();
        if let Some(row) = rows.get_mut(name) {
            !std::mem::replace(&mut row.active, true)
        } else {
            rows.insert(
                name.to_owned(),
                Row {
                    active: true,
                    ..Row::default()
                },
            );
            true
        }
    };
    opened.then(|| Span {
        ctx: Rc::clone(ctx),
        name,
        start: Instant::now(),
        counts: counts(),
        finish: None,
    })
}

fn root<'a>(ctx: &Rc<ExecCtx>, name: &'a str, tick: u64, map: bool) -> Option<Span<'a>> {
    ctx.scopes.active.set(true);
    let mut span = open(ctx, name)?;
    span.finish = Some((tick, map));
    Some(span)
}

pub(crate) fn proc<'a>(ctx: &Rc<ExecCtx>, path: &'a str, tick: u64) -> Option<Span<'a>> {
    if !WORK.with(|w| w.enabled.get()) {
        return None;
    }
    CONFIG.with(|(name, children)| {
        if name.is_empty() {
            return None;
        }
        if !ctx.scopes.active.get() {
            return (path.ends_with(name) && path.rsplit('/').next() == Some(name.as_str()))
                .then(|| root(ctx, "proc total", tick, false))
                .flatten();
        }
        let leaf = path.rsplit('/').next()?;
        if children.iter().any(|s| s == leaf) {
            // Treat a subtype's parent call as part of that same operation.
            if leaf == "onShuttleMove" {
                let label = if path.starts_with("/turf/") {
                    "turf onShuttleMove"
                } else if path.starts_with("/area/") {
                    "area onShuttleMove"
                } else {
                    "movable onShuttleMove"
                };
                open(ctx, label)
            } else {
                open(ctx, leaf)
            }
        } else {
            None
        }
    })
}

pub(crate) fn publication(ctx: &Rc<ExecCtx>, tick: u64) -> Option<Span<'static>> {
    if ctx.scopes.map_tick.take() == Some(tick) && !ctx.scopes.active.get() {
        root(ctx, "map flush", tick, true)
    } else {
        None
    }
}

impl Drop for Span<'_> {
    fn drop(&mut self) {
        let elapsed = self.start.elapsed().as_nanos() as u64;
        let (ops, calls) = counts();
        {
            let scopes = &self.ctx.scopes;
            let mut rows = scopes.rows.borrow_mut();
            let row = rows.get_mut(self.name).unwrap();
            row.active = false;
            row.calls += 1;
            row.ns += elapsed;
            row.ops += ops - self.counts.0;
            row.procs += calls - self.counts.1;
            if let Some((tick, map)) = self.finish {
                scopes.active.set(false);
                if !map {
                    scopes.map_tick.set(Some(tick));
                }
                for (name, row) in rows.iter() {
                    eprintln!(
                        "[vm-scope] tick={tick} name={name:?} calls={} ns={} opcodes={} procs={}",
                        row.calls, row.ns, row.ops, row.procs
                    );
                }
                rows.clear();
            }
        }
    }
}
