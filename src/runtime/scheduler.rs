//! Suspended call chains and task scheduling.

use super::state::*;
use std::collections::{BTreeMap, BTreeSet, HashMap};

fn memory_sample_due(
    last: &std::cell::Cell<Option<(u64, std::time::Instant)>>,
    epoch: u64,
    now: std::time::Instant,
) -> bool {
    if last.get().is_some_and(|(old_epoch, time)| {
        old_epoch == epoch && now.saturating_duration_since(time) < std::time::Duration::from_secs(15)
    }) {
        return false;
    }
    last.set(Some((epoch, now)));
    true
}


#[derive(Default)]
struct InitCalls {
    entered: u64,
    returned: u64,
    failed: u64,
    initialized_before: Option<bool>,
    flags_before: Option<f32>,
}

#[derive(Default)]
pub(crate) struct BootAudit {
    errors: BTreeMap<(String, String, Vec<usize>), (u64, u64, Vec<String>)>,
    subsystem_init: BTreeMap<u32, BTreeMap<String, InitCalls>>,
    fire: BTreeMap<u64, BTreeMap<String, u64>>,
    queue_outcomes: BTreeMap<u64, [u64; 2]>,
    queue_trace_ticks: BTreeSet<u64>,
    master_sleeps: Vec<(u64, u64, usize, f32, f32)>,
    initializers: Vec<(u64, String)>,
    initializer_outcomes: Vec<(u64, String, String)>,
    first_reagent_lookup: bool,
    round_errors: Option<BTreeMap<(u64, String, String, Vec<usize>), u64>>,
}

impl BootAudit {
    pub(crate) fn retained(&self) -> serde_json::Value {
        serde_json::json!({
            "error_rows": self.errors.len(), "fire_ticks": self.fire.len(),
            "sleep_rows": self.master_sleeps.len(),
            "round_error_rows": self.round_errors.as_ref().map_or(0, BTreeMap::len),
        })
    }
}

impl Vm<'_> {
    pub(crate) fn trace_queue_at(&self, ticks: &[u64]) {
        if let Some(audit) = &self.boot_audit {
            audit.borrow_mut().queue_trace_ticks.extend(ticks);
        }
    }

    pub(crate) fn begin_round_audit(&self) {
        if let Some(audit) = &self.boot_audit {
            audit.borrow_mut().round_errors = Some(BTreeMap::new());
        }
    }

    pub(crate) fn audit_initializer_outcome(&self, proc: usize, outcome: &str) {
        let Some(audit) = &self.boot_audit else { return };
        if self.proc_paths.get(proc).is_some_and(|path| path == "/datum/controller/master/proc/RunQueue") {
            let slot = usize::from(outcome == "failed");
            audit.borrow_mut().queue_outcomes.entry(self.now.get()).or_default()[slot] += 1;
        }
        if let Some(path) = self.proc_paths.get(proc)
            && path.starts_with("/datum/controller/global_vars/proc/InitGlobal")
        {
            audit.borrow_mut().initializer_outcomes.push((self.now.get(), path.clone(), outcome.to_owned()));
        }
    }

    pub(crate) fn report_frame_error(&self, proc: usize, frame: &Frame, error: &str) {
        let thrown = self.exec.pending_throw.take();
        if let Some(value) = thrown {
            super::refcount::candidate(value);
        }
        self.audit_initializer_outcome(proc, "failed");
        if !frame.detached_spawn {
            self.audit_subsystem_init(proc, frame.src, &frame.args, Some(false));
        }
        self.audit_error(proc, frame, error);
        if self.serve {
            let mut log = self.err_log.borrow_mut();
            if log.len() < 5000 {
                log.push(error.to_owned());
            }
        }
        let origin = self.take_error_origin(frame, error);
        let _ = proc;
        self.handle_runtime_error(frame, origin, thrown);
    }

    /// Deliver an uncaught error to a DM `/world/Error` handler when the world defines
    /// one, as dd.exe does. The handler gets the `/exception` datum (or the thrown value
    /// for `throw`) and a null `e_src`; its own failures are reported normally instead of
    /// recursing. Without a handler the report still goes to stderr.
    pub(crate) fn handle_runtime_error(
        &self,
        frame: &Frame,
        origin: super::errors::ErrorOrigin,
        thrown: Option<Val>,
    ) {
        if self.exec.in_error_handler.get() {
            self.print_runtime_error(&origin);
            return;
        }
        let Some(proc) = self.world_proc("Error") else {
            self.print_runtime_error(&origin);
            return;
        };
        let value = thrown.unwrap_or_else(|| self.new_exception(frame, &origin));
        self.exec.in_error_handler.set(true);
        let result = self.call_as(proc, vec![value, Val::null()], 0, WORLD, Val::null());
        self.exec.in_error_handler.set(false);
        // A handler that sleeps keeps running on its own (its frame is already a
        // queued task); the code that raised the error carries on at once instead
        // of being chained behind it (dd.exe, tests/probes_diff/worlderror t5).
        self.exec.suspended.set(false);
        if let Err(e) = result {
            // dd.exe prints the original report when the handler itself fails; the
            // handler's own error is then reported through the normal path.
            self.print_runtime_error(&origin);
            self.err_log.borrow_mut().push(e);
        }
    }

    pub(crate) fn audit_error(&self, proc: usize, frame: &Frame, error: &str) {
        let Some(audit) = &self.boot_audit else { return };
        let proc = self.proc_paths.get(proc).cloned().unwrap_or_default();
        let callers = self.exec.call_stack.borrow().clone();
        let mut audit = audit.borrow_mut();
        if let Some(round) = &mut audit.round_errors {
            *round.entry((self.now.get(), proc.clone(), error.to_owned(), callers.clone()))
                .or_default() += 1;
        }
        let entry = audit.errors.entry((proc, error.to_owned(), callers)).or_insert_with(|| {
            let describe = |v: &Val| {
                let class = if v.tag == 0x29 {
                    self.objects.borrow().get(v.data as usize)
                        .and_then(|slot| self.class_paths.get(slot.class_id as usize)).cloned()
                } else { None };
                format!("tag={:#04x} data={} value={:?} class={class:?}", v.tag, v.data, self.render_val(v))
            };
            (0, self.now.get(), frame.args.iter().take(8).map(describe).collect())
        });
        entry.0 += 1;
    }

    pub(crate) fn audit_subsystem_init(&self, proc: usize, src: Val, args: &[Val], returned: Option<bool>) {
        let Some(audit) = &self.boot_audit else { return };
        let Some(path) = self.proc_paths.get(proc) else { return };
        let target = if path == "/datum/controller/master/proc/init_subsystem" {
            args.first().copied().unwrap_or_else(Val::null)
        } else if path.starts_with("/datum/controller/subsystem/") && path.ends_with("/Initialize")
        {
            src
        } else {
            return;
        };
        if target.tag != 0x29 { return; }
        let mut audit = audit.borrow_mut();
        let counts = audit.subsystem_init.entry(target.data).or_default()
            .entry(path.clone()).or_default();
        match returned {
            None => {
                counts.entered += 1;
                if path.ends_with("/init_subsystem") && counts.entered == 1 {
                    let objects = self.objects.borrow();
                    if let Some(object) = objects.get(target.data as usize) {
                        let field = |name: &str| self.strings.iter().position(|s| s == name)
                            .and_then(|id| object.fields.get(&(id as u32))).copied();
                        counts.initialized_before = Some(field("initialized").is_some_and(|v| self.truthy(&v)));
                        counts.flags_before = field("flags").map(|v| v.as_f32());
                    }
                }
            }
            Some(true) => counts.returned += 1,
            Some(false) => counts.failed += 1,
        }
    }

    pub(crate) fn audit_call(&self, proc: &str, src: Val, args: &[Val]) {
        let Some(audit) = &self.boot_audit else { return };
        if proc.starts_with("/datum/controller/global_vars/proc/InitGlobal")
            || matches!(proc, "/proc/init_chemical_reagent_list" | "/proc/init_chemical_reaction_list" | "/proc/build_chemical_reactions_lists")
        {
            audit.borrow_mut().initializers.push((self.now.get(), proc.to_owned()));
        }
        if matches!(proc, "/datum/controller/master/proc/StartProcessing"
            | "/datum/controller/master/proc/Loop" | "/datum/controller/master/proc/CheckQueue"
            | "/datum/controller/master/proc/RunQueue" | "/datum/controller/subsystem/proc/ignite")
            || (proc.starts_with("/datum/controller/subsystem/") && proc.ends_with("/fire"))
        {
            *audit.borrow_mut().fire.entry(self.now.get()).or_default().entry(proc.to_owned()).or_default() += 1;
        }
        if proc == "/datum/controller/master/proc/CheckQueue"
            && audit.borrow().queue_trace_ticks.contains(&self.now.get())
        {
            let objects = self.objects.borrow();
            let lists = self.dmlists.borrow();
            let list = args.first().copied().unwrap_or_else(Val::null);
            let candidates = if list.tag == 0x28 {
                lists.get(list.data as usize).map_or(&[][..], Vec::as_slice)
            } else { &[] };
            let master_names = ["current_runlevel", "processing", "queue_head", "iteration"];
            let subsystem_names = ["state", "can_fire", "flags", "next_fire", "last_fire", "wait", "postponed_fires"];
            let field_ids: BTreeMap<_, _> = master_names.iter().chain(&subsystem_names).map(|&name| {
                (name, self.strings.iter().position(|s| s == name).map(|i| i as u32))
            }).collect();
            let fields = |obj: &ObjSlot, names: &[&str]| {
                names.iter().map(|&name| {
                    let value = field_ids[name].and_then(|id| obj.fields.get(&id)).copied();
                    (name.to_owned(), value.map(|v| (v.tag, v.data, v.as_f32())))
                }).collect::<BTreeMap<_, _>>()
            };
            let master = objects.get(src.data as usize)
                .filter(|_| src.tag == 0x29)
                .map(|obj| fields(obj, &master_names));
            let subsystems = candidates.iter().filter_map(|v| {
                let obj = objects.get(v.data as usize).filter(|_| v.tag == 0x29)?;
                Some(serde_json::json!({
                    "id":v.data, "path":self.class_paths.get(obj.class_id as usize),
                    "fields":fields(obj, &subsystem_names)
                }))
            }).collect::<Vec<_>>();
            let pending = self.pending.borrow().iter().map(|task| {
                (task.wake, task.frames.iter().filter_map(|f| self.proc_paths.get(f.proc)).collect::<Vec<_>>())
            }).collect::<Vec<_>>();
            println!("AUDIT-QUEUE {}", serde_json::json!({
                "tick":self.now.get(), "time":self.world.time.get(), "master_id":src.data,
                "master":master,"candidate_tag":list.tag,"candidate_id":list.data,
                "candidates":candidates.len(),"subsystems":subsystems,"pending":pending,
            }));
        }
    }

    pub(crate) fn audit_master_sleep(&self, pc: usize, duration: f32, wake: u64) {
        let Some(audit) = &self.boot_audit else { return };
        if self.proc_paths.get(self.exec.cur_proc.get()).is_some_and(|proc| proc == "/datum/controller/master/proc/Loop") {
            audit.borrow_mut().master_sleeps.push((self.now.get(), wake, pc, duration, self.world.tick_lag.get()));
        }
    }

    pub(crate) fn audit_reagent_lookup(&self, proc: usize, frame: &Frame) {
        let Some(audit) = &self.boot_audit else { return };
        if self.proc_paths.get(proc).is_none_or(|p| p != "/proc/find_reagent_object_from_type") {
            return;
        }
        let mut audit = audit.borrow_mut();
        if audit.first_reagent_lookup { return; }
        let key = frame.args.first().copied();
        let describe = |value: Val| serde_json::json!({
            "tag":value.tag,"data":value.data,"text":self.render_val(&value)
        });
        let global = |name: &str| {
            let globals = self.globals.borrow();
            self.var_names.iter().enumerate().filter_map(|(slot, &id)| {
                if self.strings.get(id as usize).is_none_or(|s| s != name) {
                    return None;
                }
                let value = globals.get(slot).copied().unwrap_or_else(Val::null);
                let positional = self.dmlists.borrow();
                let assoc = self.assoc.borrow();
                let items = if value.tag == 0x28 {
                    positional.get(value.data as usize).map_or(&[][..], Vec::as_slice)
                } else { &[] };
                let entries: Vec<(Val, Val)> = if value.tag == 0x28 {
                    assoc.get(value.data as usize).map(|a| a.iter().collect()).unwrap_or_default()
                } else { Vec::new() };
                let matches = |candidate| key.is_some_and(|needle| val_eq(&needle, &candidate));
                Some(serde_json::json!({
                    "slot":slot, "is_null":value.tag == 0, "value":describe(value),
                    "length":items.len()+entries.len(), "positional_count":items.len(), "assoc_count":entries.len(),
                    "equal_key":items.iter().copied().any(matches) ||
                        entries.iter().any(|&(key,_)| matches(key)),
                    "sample_keys":items.iter().copied().chain(entries.iter().map(|&(key,_)| key))
                        .take(6).map(describe).collect::<Vec<_>>()
                }))
            }).collect::<Vec<_>>()
        };
        let snapshot = serde_json::json!({
            "tick": self.now.get(), "lookup_key":key.map(describe),
            "registry":global("chemical_reagents_list"), "reactions":global("chemical_reactions_list"),
            "initializers":audit.initializers,
            "call_chain":self.exec.call_stack.borrow().iter().filter_map(|i| self.proc_paths.get(*i)).collect::<Vec<_>>()
        });
        eprintln!("AUDIT-REAGENT {snapshot}");
        audit.first_reagent_lookup = true;
    }

    pub(crate) fn print_boot_audit(&self) {
        let Some(audit) = &self.boot_audit else { return };
        let audit = audit.borrow();
        let mut errors: Vec<_> = audit.errors.iter().collect();
        errors.sort_by_key(|(key, (count, ..))| (std::cmp::Reverse(*count), *key));
        let distinct: BTreeSet<_> = errors.iter().map(|((proc, message, _), _)| (proc, message)).collect();
        println!("AUDIT total={} distinct={} chain_rows={}", errors.iter().map(|(_, row)| row.0).sum::<u64>(), distinct.len(), errors.len());
        for ((proc, message, callers), (count, tick, args)) in errors {
            let callers: Vec<_> = callers.iter().filter_map(|&id| self.proc_paths.get(id)).collect();
            println!("AUDIT-ERROR {}", serde_json::json!({
                "proc":proc,"message":message,"count":count,"first_tick":tick,"args":args,"callers":callers
            }));
        }
        if let Some(round) = &audit.round_errors {
            for ((tick, proc, message, callers), count) in round {
                let callers: Vec<_> = callers.iter().filter_map(|&id| self.proc_paths.get(id)).collect();
                println!("AUDIT-ROUND-ERROR {}", serde_json::json!({
                    "tick":tick,"proc":proc,"message":message,"count":count,"callers":callers
                }));
            }
        }
        for (tick, proc, outcome) in &audit.initializer_outcomes {
            println!("AUDIT-INIT {}", serde_json::json!({"tick":tick,"proc":proc,"outcome":outcome}));
        }
        let initialized = self.strings.iter().position(|s| s == "initialized").map(|id| id as u32);
        for (&id, calls) in &audit.subsystem_init {
            if let Some(object) = self.objects.borrow().get(id as usize) {
                let status = initialized.and_then(|field| object.fields.get(&field)).is_some_and(Val::truthy);
                let calls: Vec<_> = calls.iter().map(|(path, count)| serde_json::json!({
                    "proc":path, "entered":count.entered, "returned":count.returned, "failed":count.failed,
                    "initialized_before":count.initialized_before, "flags_before":count.flags_before,
                })).collect();
                println!("AUDIT-SUBSYSTEM {}", serde_json::json!({
                    "type":self.class_paths[object.class_id as usize], "id":id, "initialized":status, "calls":calls,
                }));
            }
        }
        let first = audit.fire.keys().next().copied().or(self.master_completed.get());
        if let Some(first) = first {
            for tick in first..=self.now.get() {
                let [returned, failed] = audit.queue_outcomes.get(&tick).copied().unwrap_or_default();
                println!("AUDIT-FIRE {}", serde_json::json!({
                    "tick":tick,"calls":audit.fire.get(&tick),"queue_returns":returned,"queue_failures":failed,
                }));
            }
        }
        for task in self.pending.borrow().iter() {
            let stack: Vec<_> = task.frames.iter().filter_map(|frame| self.proc_paths.get(frame.proc)).collect();
            println!("AUDIT-PENDING {}", serde_json::json!({"wake":task.wake,"stack":stack}));
        }
        for &(tick, wake, pc, duration, tick_lag) in &audit.master_sleeps {
            println!("AUDIT-MC-SLEEP {}", serde_json::json!({
                "tick":tick,"wake":wake,"pc":pc,"duration":duration,"tick_lag":tick_lag,
            }));
        }
    }
}

impl<'a> Vm<'a> {
    pub(crate) fn record_completion(&self, proc: usize) {
        if self.proc_paths.get(proc).is_some_and(|path| path == "/datum/controller/master/Initialize")
            && self.master_completed.get().is_none()
        {
            self.master_completed.set(Some(self.now.get()));
        }
    }

    pub(crate) fn advance_tick(&self) {
        self.now.set(self.now.get() + 1);
        self.world.time.set(self.world.time.get() + f64::from(self.world.tick_lag.get()));
        if let Some(p) = &self.world.region_profile { p.tick(self.now.get(), self.world.time.get()); }
        self.world.animation_clock_gap.set(0.0);
        let started = std::time::Instant::now();
        self.world.tick_started.set(started);
        self.world.set_tick_deadline(started + std::time::Duration::from_secs_f64(
            (f64::from(self.world.tick_lag.get()) / 10.0).max(0.001),
        ));
        super::byondapi::end_tick();
        self.boot_progress("tick", self.now.get() % 10 == 0 && self.master_completed.get().is_none(), None);
        self.maybe_dump_proc_profile();
    }

    /// `world/Tick()`: once a tick, after the woken sleepers and queued commands
    /// and before map sends, with `waitfor = 0` built in (DM reference). The
    /// caller runs it right after the post-advance `drain()`.
    pub(crate) fn world_tick(&self) {
        let _region_time = self.world.region_profile.as_ref().map(|p| p.envelope());
        let Some(proc) = self.world_proc("Tick") else { return };
        let suspended = self.exec.suspended.replace(false);
        if let Err(error) = self.call(proc, Vec::new(), 0, WORLD) {
            let frame = self.standalone_frame(WORLD, 0);
            self.report_frame_error(proc, &frame, &error);
        }
        self.exec.suspended.set(suspended);
    }

    pub(crate) fn suspend_frame(&self, words: &[u32], pc: usize, stack: &[Val], f: &Frame, action: ResumeAction) {
        let cont = Cont {
            words: words.to_vec(),
            pc,
            stack: stack.to_vec(),
            f: f.clone(),
            proc: self.exec.cur_proc.get(),
            action,
            hook: None,
            stat_cycle: None,
        };
        let mut p = self.pending.borrow_mut();
        if let Some(frames) = p.last_frames_mut() {
            frames.push(cont);
        }
    }

    /// Append already-suspended outer frames to the newest task (re-suspension while resuming).
    pub(crate) fn append_chain(&self, rest: Vec<Cont>) {
        if rest.is_empty() {
            return;
        }
        let mut p = self.pending.borrow_mut();
        if let Some(frames) = p.last_frames_mut() {
            frames.extend(rest);
        }
    }

    /// Resume a suspended call chain from the innermost frame outward. `frames[0]` is the
    /// deepest proc; each finishing frame's value is delivered to its caller's continuation.
    pub(crate) fn resume_chain(&self, frames: Vec<Cont>) {
        let mut frames = frames;
        let hook = frames.last().and_then(|c| c.hook);
        let mut value: Option<Val> = None;
        let mut k = 0;
        // Reinstate suspended callers once for this awake interval. Pop in stack
        // order as the scheduler returns through them (also on catch and yield).
        let mut region_parents = self.world.region_profile.as_ref().map(|p| {
            super::region_profile::ResumeScopes((1..frames.len()).rev()
                .map(|i| (i, p.enter(self, &frames[i].f, frames[i].proc))).collect())
        });
        while k < frames.len() {
            if let Some(parents) = &mut region_parents {
                while parents.0.last().is_some_and(|(i, _)| *i < k) { parents.0.pop(); }
            }
            // A sleeping proc whose src was deleted ends when it would resume
            // (DM reference, sleep; dd.exe, tests/probes_diff/lifecycle2 T2).
            let src = frames[k].f.src;
            if src.tag == 0x29
                && self.objects.borrow().get(src.data as usize).is_some_and(|slot| slot.class_id == DELETED_CLASS)
            {
                value = Some(Val::null());
                k += 1;
                continue;
            }
            let mut c = frames[k].clone();
            if let Some(v) = value.take() {
                match c.action {
                    ResumeAction::Push => c.stack.push(v),
                    ResumeAction::PushSetFlag => {
                        c.f.flag = self.truthy(&v);
                        c.stack.push(v);
                    }
                    ResumeAction::PushConst(kv) => c.stack.push(kv),
                    ResumeAction::None | ResumeAction::Discard => {}
                }
            }
            let prev_proc = self.exec.cur_proc.get();
            self.exec.cur_proc.set(c.proc);
            self.exec.call_stack.borrow_mut().push(c.proc);
            self.exec.trace.borrow_mut().push(super::errors::TraceFrame::of(c.proc, &c.f));
            self.exec.suspended.set(false);
            // A background frame gets a fresh slice and deadline each time it resumes.
            if c.f.loop_slice.background {
                c.f.loop_slice = c.f.loop_slice.resumed();
            }
            // Suspended outer frames' `try` blocks still cover this frame's callees.
            let outer_tries: usize = frames[k + 1..].iter().map(|o| o.f.tries.len()).sum();
            let saved_tries = self.exec.open_tries.replace(outer_tries);
            let parents = crate::profiler::resume_parents(frames[k + 1..].iter().rev().map(|frame| frame.proc));
            let out = {
                // Suspended callers leave `pending` while the chain resumes.
                // Root them only for this slice: the running frame is visible
                // through `f`/`stack`, and a caught error may replace an outer
                // frame once these guards have dropped.
                let _outer_frames: Vec<_> = frames[k + 1..]
                    .iter().rev()
                    .map(|outer| super::refcount::ActiveFrame::enter(&outer.f))
                    .collect();
                self.exec_slice(&c.words, &mut c.f, 0, &mut c.stack, c.pc, true)
            };
            drop(parents);
            self.exec.open_tries.set(saved_tries);
            self.exec.call_stack.borrow_mut().pop();
            self.exec.trace.borrow_mut().pop();
            self.exec.cur_proc.set(prev_proc);
            if self.debug.mi {
                if let Some(pp) = self.proc_paths.get(c.proc) {
                    if pp.ends_with("/datum/controller/master/Initialize") {
                        eprintln!(
                            "[miframe] pc={} now={} out={:?}",
                            c.pc,
                            self.now.get(),
                            match &out {
                                Ok(Outcome::Done(_)) => "done",
                                Ok(Outcome::Yielded) => "yielded",
                                Err(_) => "err",
                            }
                        );
                    }
                }
            }
            match out {
                Ok(Outcome::Done(v)) => {
                    if !c.f.detached_spawn {
                        self.report_boot_ship(c.proc, &c.f, Some(v));
                        self.audit_subsystem_init(c.proc, c.f.src, &c.f.args, Some(true));
                        self.audit_initializer_outcome(c.proc, "returned");
                        self.record_completion(c.proc);
                    }
                    value = Some(v);
                    k += 1;
                    // The first return after a Byondapi await also ends the caller,
                    // which hands on its own `.` (runtime/byondapi.rs).
                    if super::byondapi::take_extra_return() {
                        if k < frames.len() {
                            value = Some(frames[k].f.dot);
                            k += 1;
                        } else {
                            // dd.exe disturbs the spawning procs here (not measured).
                            self.diagnose(&c.f, "byondapi: the extra return after an await reached the top of a spawned chain; dd.exe's effect on the spawner is not reproduced".into());
                        }
                    }
                }
                // This frame's callee was that first return: it ends with its `.`.
                Err(e) if super::byondapi::is_extra_return(&e) => {
                    value = Some(c.f.dot);
                    k += 1;
                }
                Ok(Outcome::Yielded) => {
                    // Slept again: the sleep op pushed a fresh task containing the current
                    // frame; attach the still-suspended outer frames behind it.
                    for cont in &frames[..=k] {
                        super::refcount::release_cont_roots(cont);
                    }
                    let rest: Vec<Cont> = frames[k + 1..].to_vec();
                    let stat_cycle = frames.last().and_then(|outer| outer.stat_cycle);
                    self.append_chain(rest);
                    if let Some(id) = hook {
                        self.rehook_newest_task(id);
                    }
                    if let Some(client) = stat_cycle {
                        self.tag_stat_chain(client);
                    }
                    return;
                }
                Err(e) => {
                    // Unwind to the nearest suspended caller with an open `try`, if any.
                    if let Some(j) = (k + 1..frames.len()).find(|&j| !frames[j].f.tries.is_empty()) {
                        let mut catcher = frames[j].clone();
                        catcher.pc = self.enter_catch(&mut catcher.f, &mut catcher.stack, &e);
                        catcher.action = ResumeAction::None;
                        frames[j] = catcher;
                        k = j;
                        continue;
                    }
                    self.report_frame_error(c.proc, &c.f, &e);
                    value = Some(c.f.dot);
                    k += 1;
                }
            }
        }
        for cont in &frames {
            super::refcount::release_cont_roots(cont);
        }
        if let Some(id) = hook {
            self.deliver_hook(id, value.unwrap_or(Val::null()));
        }
        // The whole chain returned: a `Stat()` that slept ends its stat cycle now.
        if let Some(client) = frames.last().and_then(|outer| outer.stat_cycle) {
            self.stat_chain_done(client);
        }
    }

    pub(crate) fn drain(&self) {
        let _region_time = self.world.region_profile.as_ref().map(|p| p.envelope());
        let _stage = crate::profiler::stage("VM drain");
        self.finish_headless_shutdown();
        self.byondapi_pump();
        self.engine.jobs.pump(self);
        let now = self.now.get();
        for _ in 0..50_000 {
            let next = {
                self.pending.borrow_mut().pop_due(now)
            };
            let Some(task) = next else { break };
            self.resume_chain(task.frames);
        }
    }

    /// One line of live container sizes, for diagnosing memory growth.
    /// Gated behind `RUSTYOND_MEM_LOG` so it costs nothing in normal runs.
    pub(crate) fn log_memory(&self, label: &str) {
        if !self.debug.mem_log {
            return;
        }
        thread_local! {
            static LAST_SAMPLE: std::cell::Cell<Option<(u64, std::time::Instant)>> = const { std::cell::Cell::new(None) };
        }
        if !LAST_SAMPLE.with(|last| memory_sample_due(last, self.world.filter_epoch.get(), std::time::Instant::now())) {
            return;
        }
        self.memory_sample(label, None, None);
        self.dump_proc_profile();
    }

    pub(crate) fn memory_sample(&self, label: &str, request: Option<serde_json::Value>, server: Option<&crate::net::server::Server>) {
        let objects = self.objects.borrow().len();
        let fields: usize = self.objects.borrow().iter().map(|o| o.fields.len()).sum();
        let (lists, list_items, list_bytes, dead_lists) = {
            let lists = self.dmlists.borrow();
            let dead = self.world.dead_lists.borrow();
            let mut items = 0;
            let mut bytes = lists.capacity() * size_of::<Vec<Val>>();
            let mut killed = 0;
            for (id, list) in lists.iter().enumerate() {
                items += list.len();
                bytes += list.capacity() * size_of::<Val>();
                killed += usize::from(dead.get(id / 64).is_some_and(|word| word >> (id % 64) & 1 != 0));
            }
            (lists.len(), items, bytes, killed)
        };
        let assoc = self.assoc.borrow().len();
        let dyn_strings = self.dyn_strings.borrow().len();
        let (pending, pending_frames, pending_stack) = {
            let p = self.pending.borrow();
            (
                p.len(),
                p.iter().map(|t| t.frames.len()).sum::<usize>(),
                p.iter().flat_map(|t| t.frames.iter()).map(|c| c.stack.len()).sum::<usize>(),
            )
        };
        let errors = self.err_log.borrow().len();
        // Which classes dominate, so a runaway allocation names itself instead
        // of showing up only as a field count.
        let mut by_class: HashMap<usize, usize> = HashMap::new();
        for slot in self.objects.borrow().iter() {
            *by_class.entry(slot.class_id as usize).or_insert(0) += 1;
        }
        let dead_objects = by_class.remove(&(DELETED_CLASS as usize)).unwrap_or(0);
        let mut top: Vec<(usize, usize)> = by_class.into_iter().collect();
        top.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        let top_text: String = top
            .iter()
            .take(5)
            .map(|(class, count)| {
                format!(
                    "{}={count}",
                    self.class_paths.get(*class).map_or("?", String::as_str)
                )
            })
            .collect::<Vec<_>>()
            .join(" ");
        eprintln!(
            "[mem] {label} tick={} objects={objects} fields={fields} lists={lists} items={list_items} assoc={assoc} dynstrings={dyn_strings} pending={pending} frames={pending_frames} stackvals={pending_stack} errlog={errors} | {top_text}",
            self.now.get()
        );
        let (icon_slots, pixel_bytes, resource_bytes) = self.icon_store.retained_bytes();
        let cache = self.icon_store.decoded.borrow();
        let (cache_entries, cache_bytes, cache_limit, weak_entries) = cache.memory_stats();
        let (rss, private, _) = super::progress::process_memory();
        eprintln!("[mem-detail] {}", serde_json::json!({
            "request": request, "stores": crate::engine::memory::stores(self, server),
            "label": label, "tick": self.now.get(), "rss_bytes": rss, "private_bytes": private,
            "object_slots": objects, "live_objects": objects - dead_objects, "dead_objects": dead_objects,
            "object_table_bytes": self.objects.borrow().capacity() * size_of::<ObjSlot>(),
            "list_slots": lists, "dead_lists": dead_lists, "list_storage_bytes": list_bytes,
            "assoc_entries": self.assoc.borrow().iter().map(Assoc::len).sum::<usize>(),
            "assoc_header_bytes": self.assoc.borrow().capacity() * size_of::<Assoc>(),
            "dynamic_string_bytes": self.dyn_strings.borrow().iter().map(String::capacity).sum::<usize>(),
            "intern_key_bytes": self.intern.borrow().keys().map(String::capacity).sum::<usize>(),
            "icon_slots": icon_slots, "unique_pixel_bytes": pixel_bytes, "dynamic_resource_bytes": resource_bytes,
            "decoded_cache_entries": cache_entries, "decoded_cache_bytes": cache_bytes,
            "decoded_cache_limit": cache_limit, "decoded_base_weak_entries": weak_entries,
            "filter_cache_entries": super::filters::cache_sizes(),
            "refcounts": self.world.ref_counts.borrow().memory_stats(),
            "zero_count_reclamation_allowed": objects + lists < 200_000
                || std::env::var_os("RUSTYOND_REFCOUNT_COLLAPSE").is_some_and(|value| value != "0"),
        }));
    }

    /// Remove and return every queued client message (net loop side).
    pub(crate) fn take_outbound(&self) -> Vec<Outbound> {
        std::mem::take(&mut *self.outbound.borrow_mut())
    }

    /// Queue an appearance refresh after a DM `verbs` list mutation.
    pub(crate) fn mark_verbs_dirty(&self, object: u32) {
        let mut updates = self.verb_updates.borrow_mut();
        if !updates.contains(&object) {
            updates.push(object);
        }
    }

    /// Remove and return the objects whose verbs changed since the last call.
    pub(crate) fn take_verb_updates(&self) -> Vec<u32> {
        std::mem::take(&mut *self.verb_updates.borrow_mut())
    }

    /// Remove and return map/appearance changes recorded since the last drain.
    pub(crate) fn take_map_mutations(&self) -> Vec<MapMutation> {
        std::mem::take(&mut *self.world.mutations.borrow_mut())
    }

    /// Deliver a client's `winget` answer: pushes the reply string onto the parked
    /// frame's stack and resumes the whole suspended call chain.
    pub(crate) fn resolve_winget(&self, req: u32, value: &str) {
        let pos = self.pending.borrow().iter().position(|t| t.winget == Some(req));
        let Some(pos) = pos else { return };
        let task = self.pending.borrow_mut().remove(pos);
        let mut frames = task.frames;
        if let Some(inner) = frames.first_mut() {
            inner.stack.push(Val { tag: 0x06, data: self.alloc_string(value.to_string()) });
        }
        self.resume_chain(frames);
    }

    /// Deliver an `input()`/`alert()` answer: converts the wire value to a DM
    /// value, pushes it onto the parked frame's stack, and resumes the chain.
    pub(crate) fn resolve_prompt(&self, req: u32, answer: PromptValue) {
        let pos = self.pending.borrow().iter().position(|t| {
            t.prompt.as_ref().is_some_and(|p| p.id == req)
        });
        let Some(pos) = pos else { return };
        let task = self.pending.borrow_mut().remove(pos);
        let mut frames = task.frames;
        let choices = task.prompt.map(|p| p.choices).unwrap_or_default();
        for &value in &choices {
            super::refcount::candidate(value);
        }
        let val = match answer {
            PromptValue::Text(s) => Val { tag: 0x06, data: self.alloc_string(s) },
            PromptValue::Num(n) => Val::num(n),
            PromptValue::Null => Val::null(),
            PromptValue::ListIndex(i) => choices.get(i).copied().unwrap_or_else(Val::null),
        };
        if let Some(inner) = frames.first_mut() {
            inner.stack.push(val);
        }
        self.resume_chain(frames);
    }

}

#[cfg(test)]
mod memory_tests {
    use super::*;

    #[test]
    fn memory_samples_are_rate_limited_per_world() {
        let last = std::cell::Cell::new(None);
        let start = std::time::Instant::now();
        assert!(memory_sample_due(&last, 1, start));
        assert!(!memory_sample_due(&last, 1, start + std::time::Duration::from_secs(14)));
        assert!(memory_sample_due(&last, 1, start + std::time::Duration::from_secs(15)));
        assert!(memory_sample_due(&last, 2, start + std::time::Duration::from_secs(16)));
    }
}
