//! Propose waiting AI controllers from the processing list while the VM is frozen.
//! Hints survive a resumed fire. Live validation in ai_ready is the only way
//! to skip a call: a previous controller may have moved or woken the next one.
use super::ai_ready::{pawn_level, schema, waiting_on_snapshot};
use super::bridge::{BridgeCx, BridgeOut, BridgeResult};
use crate::runtime::{Val, Vm};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::sync::OnceLock;
use std::thread;

#[derive(Default)]
pub(crate) struct Plans {
    state: RefCell<State>,
}

#[derive(Default)]
struct State {
    hints: HashMap<u32, i32>,
    batches: u64,
    level_batches: u64,
    controllers: u64,
    waiting: u64,
    worker_batches: u64,
}

pub(super) fn predicted(vm: &Vm, controller: u32) -> Option<i32> {
    vm.engine
        .ai_plan
        .state
        .borrow()
        .hints
        .get(&controller)
        .copied()
}

pub(super) fn stats(vm: &Vm) -> [(&'static str, u64); 5] {
    let state = vm.engine.ai_plan.state.borrow();
    [
        ("batches", state.batches),
        ("level_batches", state.level_batches),
        ("planned_controllers", state.controllers),
        ("predicted_waiting", state.waiting),
        ("worker_level_batches", state.worker_batches),
    ]
}

pub(super) fn prepare(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let vm = cx.vm;
    let state = &vm.engine.ai_plan.state;
    state.borrow_mut().hints.clear();
    let list = args[0];
    let Some(schema) = schema(vm) else {
        return Ok(BridgeOut::Value(Val::num(0.)));
    };
    if list.tag != 0x28 || vm.world.vars_proxies.borrow().contains_key(&list.data) {
        return Ok(BridgeOut::Value(Val::num(0.)));
    }
    let now = vm.world.time.get() as f32;
    let caller = thread::current().id();
    let result = vm
        .engine
        .jobs
        .with_frozen_world(vm.world.shared(), |read, workers| {
            let mut levels = BTreeMap::<i32, Vec<u32>>::new();
            for entry in read.lists().positions(list.data).unwrap_or_default() {
                if entry.tag == 0x29
                    && let Some(z) = pawn_level(read, schema, entry.data)
                {
                    levels.entry(z).or_default().push(entry.data);
                }
            }
            let levels: Vec<_> = levels.into_iter().collect();
            let results: Vec<OnceLock<_>> = (0..levels.len()).map(|_| OnceLock::new()).collect();
            workers.par_for(levels.len(), 1, |index, _, _| {
                let (z, controllers) = &levels[index];
                let waiting: Vec<_> = controllers
                    .iter()
                    .copied()
                    .filter(|&id| waiting_on_snapshot(read, schema, id, now))
                    .collect();
                let ran_on_worker = thread::current().id() != caller;
                let _ = results[index].set((*z, controllers.len(), waiting, ran_on_worker));
            });
            results
                .into_iter()
                .map(|slot| slot.into_inner().expect("joined level scan"))
                .collect::<Vec<_>>()
        });
    let mut state = state.borrow_mut();
    state.batches += 1;
    state.level_batches += result.len() as u64;
    for (z, count, waiting, ran_on_worker) in result {
        state.controllers += count as u64;
        state.waiting += waiting.len() as u64;
        state.worker_batches += u64::from(ran_on_worker);
        state.hints.extend(waiting.into_iter().map(|id| (id, z)));
    }
    Ok(BridgeOut::Value(Val::num(state.hints.len() as f32)))
}
