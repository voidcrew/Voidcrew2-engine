//! The removal half of the game's signal tables (`/datum/proc/UnregisterSignal` and
//! `/datum/proc/_clear_signal_refs`). A registration is two entries: the target's
//! `_listen_lookup[signal]` (one listener, or a list of them) and the listener's
//! `_signal_procs[target][signal]`. These calls make the same list edits in the same
//! order as the DM procs. Anything the DM procs would complain about, or that does not
//! have the usual shape, is left untouched and reported back so the DM proc runs.
use super::bridge::{BridgeCx, BridgeEntry, BridgeOut, BridgeResult};
use crate::runtime::{Val, Vm};
use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;

const LIST: u8 = 0x28;
const OBJECT: u8 = 0x29;
const TEXT: u8 = 0x06;

#[derive(Default)]
pub(crate) struct Signals {
    fields: OnceCell<(Vec<u32>, Vec<u32>)>,
    /// Classes whose listeners use the base `/datum` proc.
    base_proc: RefCell<HashMap<u32, bool>>,
}

impl Signals {
    fn fields(&self, vm: &Vm) -> &(Vec<u32>, Vec<u32>) {
        self.fields.get_or_init(|| (vm.string_ids("_listen_lookup"), vm.string_ids("_signal_procs")))
    }

    fn uses_base_proc(&self, vm: &Vm, listener: u32) -> bool {
        let Some(class) = vm.heap().class_of(listener) else { return false };
        *self.base_proc.borrow_mut().entry(class).or_insert_with(|| {
            vm.class_method_with_owner(class as usize, "UnregisterSignal")
                .is_none_or(|(owner, _)| vm.class_paths.get(owner).is_some_and(|path| path == "/datum"))
        })
    }
}

/// A var's live value and the field id that holds it.
fn read(vm: &Vm, id: u32, fields: &[u32]) -> Option<(u32, Val)> {
    fields.iter().find_map(|&f| Some((f, vm.heap().get(id, f)?))).filter(|(_, v)| v.tag != 0)
}

fn plain_list(vm: &Vm, v: Val) -> Option<u32> {
    let lists = vm.lists();
    (v.tag == LIST && lists.is_live(v.data) && !lists.is_alist(v.data)).then_some(v.data)
}

/// `listener.UnregisterSignal(target, signals)` up to, and not including, taking an
/// emptied row out of `_signal_procs`. `Some(true)` asks the caller to do that.
/// `None` means nothing here may be decided natively.
fn unregister(cx: &BridgeCx, lookup_fields: &[u32], listener: Val, procs: u32, target: Val, signals: &[Val]) -> Option<bool> {
    let vm = cx.vm;
    let lists = vm.lists();
    if target.tag != OBJECT || !vm.heap().exists(target.data) {
        return None;
    }
    let row = match lists.get(procs, target) {
        None => return Some(false),
        Some(v) if v.tag == 0 => return Some(false),
        Some(v) => plain_list(vm, v)?,
    };
    if signals.iter().any(|s| s.tag != TEXT) {
        return None;
    }
    let live = |signal: Val| lists.get(row, signal).is_some_and(|v| v.truthy());
    let lookup = match read(vm, target.data, lookup_fields) {
        None => None,
        Some((field, v)) => Some((field, plain_list(vm, v)?)),
    };
    if let Some((field, lookup)) = lookup {
        for &signal in signals.iter().filter(|&&s| live(s)) {
            match lists.get(lookup, signal) {
                Some(v) if v.tag == LIST => {
                    if lists.len(plain_list(vm, v)?) == 1 {
                        return None;
                    }
                }
                Some(v) if !matches!(v.tag, 0 | OBJECT) => return None,
                _ => {}
            }
        }
        for &signal in signals {
            if !live(signal) {
                continue;
            }
            let Some(current) = lists.get(lookup, signal) else { continue };
            if current.tag == LIST {
                if lists.len(current.data) == 2 {
                    let pair = lists.items(current.data);
                    if let Some(at) = pair.iter().rposition(|&v| v == listener) {
                        lists.set(lookup, signal, pair[1 - at]);
                    }
                } else {
                    vm.dm_sub_inplace(cx.frame, current, listener);
                }
            } else if current == listener {
                vm.dm_sub_inplace(cx.frame, Val { tag: LIST, data: lookup }, signal);
                if lists.len(lookup) == 0 {
                    vm.heap().set(target.data, field, Val::null());
                    break;
                }
            }
        }
    }
    for &signal in signals {
        vm.dm_sub_inplace(cx.frame, Val { tag: LIST, data: row }, signal);
    }
    Some(lists.len(row) == 0)
}

fn drop_rows(cx: &BridgeCx, procs: u32, targets: &[Val]) {
    match targets {
        [] => {}
        [one] => { cx.vm.dm_sub_inplace(cx.frame, Val { tag: LIST, data: procs }, *one); }
        many => cx.vm.lists().subtract_items(procs, many),
    }
}

/// `rd_signal_unregister(listener, target or list of targets, signal or list of signals)`:
/// how many targets, from the first, are done. The caller's DM proc does the next one.
fn unregister_call(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let vm = cx.vm;
    let listener = args[0];
    let done = |n: usize| Ok(BridgeOut::Value(Val::num(n as f32)));
    let state = &vm.engine.signals;
    if listener.tag != OBJECT || !vm.heap().exists(listener.data) || !state.uses_base_proc(vm, listener.data) {
        return done(0);
    }
    let (lookup_fields, procs_fields) = state.fields(vm);
    let targets = if args[1].tag == LIST { vm.lists().items(args[1].data) } else { vec![args[1]] };
    let signals = if args[2].tag == LIST { vm.lists().items(args[2].data) } else { vec![args[2]] };
    let procs = match read(vm, listener.data, procs_fields) {
        // DM reads `target._listen_lookup` first, so a null target is still its error.
        None => return done(targets.iter().take_while(|t| t.tag == OBJECT && vm.heap().exists(t.data)).count()),
        Some((_, v)) => match plain_list(vm, v) {
            Some(id) => id,
            None => return done(0),
        },
    };
    let mut emptied = Vec::new();
    let mut count = 0;
    for &target in &targets {
        match unregister(cx, lookup_fields, listener, procs, target, &signals) {
            Some(true) => emptied.push(target),
            Some(false) => {}
            None => break,
        }
        count += 1;
    }
    drop_rows(cx, procs, &emptied);
    done(count)
}

/// `rd_signal_clear(datum)`: drop every registration to and by this datum. 1 when finished,
/// 0 when the DM proc has to run (it picks up from whatever is left).
fn clear_call(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let finished = clear(cx, args[0]).is_some();
    Ok(BridgeOut::Value(Val::num(f32::from(u8::from(finished)))))
}

fn clear(cx: &BridgeCx, datum: Val) -> Option<()> {
    let vm = cx.vm;
    let lists = vm.lists();
    let state = &vm.engine.signals;
    if datum.tag != OBJECT || !vm.heap().exists(datum.data) || !state.uses_base_proc(vm, datum.data) {
        return None;
    }
    let (lookup_fields, procs_fields) = state.fields(vm);
    if let Some((field, v)) = read(vm, datum.data, lookup_fields) {
        let lookup = plain_list(vm, v)?;
        for signal in lists.items(lookup) {
            let listeners = match lists.get(lookup, signal) {
                Some(v) if v.tag == OBJECT => vec![v],
                Some(v) => lists.items(plain_list(vm, v)?),
                None => return None,
            };
            if listeners.is_empty() {
                return None;
            }
            for listener in listeners {
                if listener.tag != OBJECT || !vm.heap().exists(listener.data) || !state.uses_base_proc(vm, listener.data) {
                    return None;
                }
                let Some((_, procs)) = read(vm, listener.data, procs_fields) else { continue };
                let procs = plain_list(vm, procs)?;
                if unregister(cx, lookup_fields, listener, procs, datum, &[signal])? {
                    drop_rows(cx, procs, &[datum]);
                }
            }
        }
        vm.heap().set(datum.data, field, Val::null());
    }
    let Some((_, v)) = read(vm, datum.data, procs_fields) else { return Some(()) };
    let procs = plain_list(vm, v)?;
    let mut emptied = Vec::new();
    let mut finished = Some(());
    for target in lists.items(procs) {
        let signals = match lists.get(procs, target) {
            Some(v) if v.tag == LIST && lists.is_live(v.data) => lists.items(v.data),
            _ => Vec::new(),
        };
        match unregister(cx, lookup_fields, datum, procs, target, &signals) {
            Some(true) => emptied.push(target),
            Some(false) => {}
            None => {
                finished = None;
                break;
            }
        }
    }
    drop_rows(cx, procs, &emptied);
    finished
}

pub(crate) fn entries() -> &'static [BridgeEntry] {
    const CALLS: &[BridgeEntry] = &[
        BridgeEntry { name: "rd_signal_unregister", system: "signals", min_args: 3, max_args: 3, call: unregister_call },
        BridgeEntry { name: "rd_signal_clear", system: "signals", min_args: 1, max_args: 1, call: clear_call },
    ];
    CALLS
}

#[cfg(test)]
pub(crate) fn call_for_test(cx: &BridgeCx, name: &str, args: &[Val]) -> Val {
    let entry = entries().iter().find(|e| e.name == name).unwrap();
    match (entry.call)(cx, args).unwrap() {
        BridgeOut::Value(v) => v,
        BridgeOut::Wait(_) => unreachable!(),
    }
}

