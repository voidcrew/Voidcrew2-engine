//! Inclusive VM work within a named synchronous proc, followed by its map flush.
//! Set RUSTYOND_VM_SCOPE to its final DM proc name and RUSTYOND_VM_CHILDREN to
//! comma-separated proc names. Nested overrides of a measured proc count once.
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::time::Instant;

use super::WORK;

thread_local! {
    static CONFIG: (String, Vec<String>) = (
        std::env::var("RUSTYOND_VM_SCOPE").unwrap_or_default(),
        std::env::var("RUSTYOND_VM_CHILDREN").unwrap_or_default().split(',')
            .filter(|s| !s.is_empty()).map(String::from).collect(),
    );
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
    static MAP_TICK: Cell<Option<u64>> = const { Cell::new(None) };
    static ROWS: RefCell<BTreeMap<String, Row>> = RefCell::default();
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
    name: &'a str,
    start: Instant,
    counts: (u64, u64),
    finish: Option<(u64, bool)>,
}

fn counts() -> (u64, u64) {
    WORK.with(|w| (w.opcodes.get(), w.proc_calls.get()))
}

pub(crate) fn native(name: &str) -> Option<Span<'_>> {
    if !ACTIVE.get() { return None; }
    let opened = ROWS.with_borrow_mut(|rows| {
        if let Some(row) = rows.get_mut(name) {
            !std::mem::replace(&mut row.active, true)
        } else {
            rows.insert(name.to_owned(), Row { active: true, ..Row::default() });
            true
        }
    });
    opened.then(|| Span { name, start: Instant::now(), counts: counts(), finish: None })
}

fn root(name: &str, tick: u64, map: bool) -> Option<Span<'_>> {
    ACTIVE.set(true);
    let mut span = native(name)?;
    span.finish = Some((tick, map));
    Some(span)
}

pub(crate) fn proc(path: &str, tick: u64) -> Option<Span<'_>> {
    if !WORK.with(|w| w.enabled.get()) { return None; }
    CONFIG.with(|(name, children)| {
        if name.is_empty() { return None; }
        if !ACTIVE.get() {
            return (path.ends_with(name) && path.rsplit('/').next() == Some(name.as_str()))
                .then(|| root("proc total", tick, false)).flatten();
        }
        let leaf = path.rsplit('/').next()?;
        if children.iter().any(|s| s == leaf) {
            // Treat a subtype's parent call as part of that same operation.
            if leaf == "onShuttleMove" {
                let label = if path.starts_with("/turf/") { "turf onShuttleMove" }
                    else if path.starts_with("/area/") { "area onShuttleMove" }
                    else { "movable onShuttleMove" };
                native(label)
            } else { native(leaf) }
        } else { None }
    })
}

pub(crate) fn publication(tick: u64) -> Option<Span<'static>> {
    if MAP_TICK.take() == Some(tick) && !ACTIVE.get() { root("map flush", tick, true) } else { None }
}

impl Drop for Span<'_> {
    fn drop(&mut self) {
        let elapsed = self.start.elapsed().as_nanos() as u64;
        let (ops, calls) = counts();
        ROWS.with_borrow_mut(|rows| {
            let row = rows.get_mut(self.name).unwrap();
            row.active = false;
            row.calls += 1;
            row.ns += elapsed;
            row.ops += ops - self.counts.0;
            row.procs += calls - self.counts.1;
            if let Some((tick, map)) = self.finish {
                ACTIVE.set(false);
                if !map { MAP_TICK.set(Some(tick)); }
                for (name, row) in rows.iter() {
                    eprintln!("[vm-scope] tick={tick} name={name:?} calls={} ns={} opcodes={} procs={}",
                        row.calls, row.ns, row.ops, row.procs);
                }
                rows.clear();
            }
        });
    }
}
