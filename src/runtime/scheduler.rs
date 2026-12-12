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
            super::refcount::counted::candidate(&self.world.ref_counts, value);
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
                    self.heap().class_of(v.data)
                        .and_then(|class| self.class_paths.get(class as usize)).cloned()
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
                    if target.data < self.heap().arena_len() {
                        let field = |name: &str| self.strings.iter().position(|s| s == name)
                            .and_then(|id| self.heap().own(target.data, id as u32));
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
            let heap = self.heap();
            let list = args.first().copied().unwrap_or_else(Val::null);
            let candidates = if list.tag == 0x28 {
                self.lists().positional_items(list.data)
            } else { Vec::new() };
            let master_names = ["current_runlevel", "processing", "queue_head", "iteration"];
            let subsystem_names = ["state", "can_fire", "flags", "next_fire", "last_fire", "wait", "postponed_fires"];
            let field_ids: BTreeMap<_, _> = master_names.iter().chain(&subsystem_names).map(|&name| {
                (name, self.strings.iter().position(|s| s == name).map(|i| i as u32))
            }).collect();
            let fields = |object: u32, names: &[&str]| {
                names.iter().map(|&name| {
                    let value = field_ids[name].and_then(|field| heap.own(object, field));
                    (name.to_owned(), value.map(|v| (v.tag, v.data, v.as_f32())))
                }).collect::<BTreeMap<_, _>>()
            };
            let master = (src.tag == 0x29 && src.data < heap.arena_len())
                .then(|| fields(src.data, &master_names));
            let subsystems = candidates.iter().filter(|v| v.tag == 0x29 && v.data < heap.arena_len()).map(|v| {
                let path = heap.class_of(v.data).and_then(|class| self.class_paths.get(class as usize));
                serde_json::json!({
                    "id":v.data, "path":path,
                    "fields":fields(v.data, &subsystem_names)
                })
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
            let globals = self.world.globals.borrow();
            self.var_names.iter().enumerate().filter_map(|(slot, &id)| {
                if self.strings.get(id as usize).is_none_or(|s| s != name) {
                    return None;
                }
                let value = globals.get(slot).copied().unwrap_or_else(Val::null);
                let (items, entries) = if value.tag == 0x28 {
                    let lists = self.lists();
                    (lists.positional_items(value.data), lists.values_of(value.data))
                } else { (Vec::new(), Vec::new()) };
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
            if let Some(class) = self.heap().allocated_class(id) {
                let status = initialized.and_then(|field| self.heap().own(id, field)).is_some_and(|v| v.truthy());
                let calls: Vec<_> = calls.iter().map(|(path, count)| serde_json::json!({
                    "proc":path, "entered":count.entered, "returned":count.returned, "failed":count.failed,
                    "initialized_before":count.initialized_before, "flags_before":count.flags_before,
                })).collect();
                println!("AUDIT-SUBSYSTEM {}", serde_json::json!({
                    "type":self.class_paths[class as usize], "id":id, "initialized":status, "calls":calls,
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
            #[cfg(native_sampling)]
            super::native_samples::init(false);
            if std::env::var_os("RUSTYOND_BOOT_INIT_TOTAL").is_some() {
                if let Some(ms) = self.subsystem_init_total_ms() {
                    eprintln!("[boot] subsystem_init_total_ms={ms:.2}");
                } else {
                    eprintln!("[boot] subsystem_init_total_ms=unavailable");
                }
            }
        }
    }

    pub(crate) fn advance_tick(&self) {
        self.run_tick_window(&[], |_, _| {});
        self.advance_clock();
    }

    /// Served ticks publish their frozen work at the prepared network pass.
    pub(crate) fn advance_clock(&self) {
        self.now.set(self.now.get() + 1);
        crate::crash_record::set_tick(self.now.get());
        self.world.time.set(self.world.time.get() + f64::from(self.world.tick_lag.get()));
        #[cfg(native_sampling)]
        super::native_samples::tick(self.world.time.get());
        if let Some(p) = &self.world.region_profile { p.tick(self.now.get(), self.world.time.get()); }
        self.world.animation_clock_gap.set(0.0);
        let started = std::time::Instant::now();
        self.world.tick_started.set(started);
        self.world.tick_started_tick.set(Some(self.now.get()));
        self.world.set_tick_deadline(started + std::time::Duration::from_secs_f64(
            (f64::from(self.world.tick_lag.get()) / 10.0).max(0.001),
        ));
        super::byondapi::end_tick(self);
        self.boot_progress("tick", self.now.get() % 10 == 0 && self.master_completed.get().is_none(), None);
        self.maybe_dump_proc_profile();
        // A sleeper at the same deadline observes the completed walk step.
        if !self.lifecycle.walks.borrow().is_empty() {
            self.advance_walks();
        }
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

    pub(crate) fn suspend_frame(&self, words: &[u32], pc: usize, stack: &[Val], f: &Frame, action: ResumeAction, del_epoch: u64) {
        let mut cont = Cont {
            code: CodeRef::capture(self, f.proc_index, words),
            pc,
            stack: stack.to_vec(),
            f: f.parked(),
            proc: self.exec.cur_proc.get(),
            action,
            hook: None,
            stat_cycle: None,
        };
        if self.exec.hard_delete_epoch.get() != del_epoch {
            self.exec.with_hard_deletes_since(del_epoch, |vals, tiles| {
                super::spatial::scrub_cont_matching(&mut cont, |v| {
                    super::spatial::matches_delete_log(vals, tiles, v)
                });
            });
        }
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
        self.resume_chain_return(frames, None);
    }

    pub(super) fn resume_chain_return(&self, mut frames: Vec<Cont>, mut value: Option<Val>) {
        let _del_scope = self.exec.enter_hard_delete_scope();
        let mut del_epoch = self.exec.hard_delete_epoch.get();
        let hook = frames.last().and_then(|c| c.hook);
        let mut hook_error: Option<String> = None;
        let mut k = 0;
        // Reinstate suspended callers once for this awake interval. Pop in stack
        // order as the scheduler returns through them (also on catch and yield).
        let mut region_parents = self.world.region_profile.as_ref().map(|p| {
            super::region_profile::ResumeScopes((1..frames.len()).rev()
                .map(|i| {
                    let scope = p.enter(self, &frames[i].f, frames[i].proc);
                    #[cfg(feature = "level-check")]
                    if let Some(check) = &p.checker { check.resume_or_error("resumed_continuation"); }
                    (i, scope)
                }).collect())
        });
        while k < frames.len() {
            if let Some(parents) = &mut region_parents {
                while parents.0.last().is_some_and(|(i, _)| *i < k) { parents.0.pop(); }
            }
            // A sleeping proc whose src was deleted ends when it would resume
            // (DM reference, sleep; dd.exe, tests/probes_diff/lifecycle2 T2).
            let src = frames[k].f.src;
            if src.tag == 0x29
                && self.heap().allocated_class(src.data) == Some(DELETED_CLASS)
            {
                if let Some(v) = value.take() {
                    super::refcount::counted::candidate(&self.world.ref_counts, v);
                }
                super::refcount::release_cont_roots(&frames[k]);
                value = Some(Val::null());
                k += 1;
                continue;
            }
            let _site = self.exec.track_proc(frames[k].proc);
            let _profile = self.round_profile.as_ref().map(|p| p.enter(self, frames[k].proc, &[], true));
            let _slow = crate::slow_tick::enter(frames[k].proc);
            let mut c = frames[k].clone();
            if let Some(v) = value.take() {
                match c.action {
                    ResumeAction::Push => c.stack.push(v),
                    ResumeAction::PushSetFlag => {
                        c.f.flag = self.truthy(&v);
                        c.stack.push(v);
                    }
                    ResumeAction::PushConst(kv) => {
                        super::refcount::counted::candidate(&self.world.ref_counts, v);
                        c.stack.push(kv);
                    }
                    ResumeAction::None | ResumeAction::Discard => {
                        super::refcount::counted::candidate(&self.world.ref_counts, v);
                    }
                }
            }
            let host_roots = super::refcount::HostRoots::enter(&self.exec);
            for outer in &frames[k + 1..] { host_roots.continuation(outer); }
            let prev_proc = self.exec.cur_proc.get();
            self.exec.cur_proc.set(c.proc);
            self.exec.call_stack.borrow_mut().push(c.proc);
            self.exec.trace.borrow_mut().push(super::errors::TraceFrame::of(c.proc, &c.f));
            self.exec.suspended.set(false);
            // Stock refills every returning frame, including the caller of a
            // sleeping proc. A call that returned synchronously never comes here.
            c.f.loop_slice = c.f.loop_slice.resumed(self.world.ticker.loop_budget);
            // Suspended outer frames' `try` blocks still cover this frame's callees.
            let outer_tries: usize = frames[k + 1..].iter().map(|o| o.f.tries.len()).sum();
            let saved_tries = self.exec.open_tries.replace(outer_tries);
            let parents = crate::profiler::resume_parents(frames[k + 1..].iter().rev().map(|frame| frame.proc));
            let _current_frame = super::refcount::CurrentFrame::enter(&self.exec, &c.f);
            let entry_seq = self.world.ref_counts.borrow().candidate_seq();
            self.world
                .ref_counts
                .borrow_mut()
                .defer_resumed_stack(&c.f as *const Frame as usize, &c.stack);
            let out = {
                // Suspended callers leave `pending` while the chain resumes.
                // Root them only for this slice: the running frame is visible
                // through `f`/`stack`, and a caught error may replace an outer
                // frame once these guards have dropped.
                let _outer_frames: Vec<_> = frames[k + 1..]
                    .iter().rev()
                    .map(|outer| super::refcount::ActiveFrame::enter(&self.exec, &outer.f))
                    .collect();
                self.exec_slice(c.code.words(self), &mut c.f, 0, &mut c.stack, c.pc, true)
            };
            // This slice can acquire a new operand after its saved entry frame.
            super::refcount::counted::candidate(&self.world.ref_counts, c.f.aug_rhs);
            drop(parents);
            self.exec.open_tries.set(saved_tries);
            self.exec.call_stack.borrow_mut().pop();
            self.exec.trace.borrow_mut().pop();
            self.exec.cur_proc.set(prev_proc);
            if self.exec.hard_delete_epoch.get() != del_epoch {
                let now = self.exec.hard_delete_epoch.get();
                self.exec.with_hard_deletes_since(del_epoch, |vals, tiles| {
                    for outer in &mut frames[k + 1..] {
                        super::spatial::scrub_cont_matching(outer, |v| {
                            super::spatial::matches_delete_log(vals, tiles, v)
                        });
                    }
                });
                del_epoch = now;
            }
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
            let delivered_to_caller = |next_k: usize| -> bool {
                if next_k < frames.len() {
                    matches!(frames[next_k].action, ResumeAction::Push | ResumeAction::PushSetFlag)
                } else {
                    hook.is_some()
                }
            };
            match out {
                Ok(Outcome::Done(v)) => {
                    if !c.f.detached_spawn {
                        self.report_boot_ship(c.proc, &c.f, Some(v));
                        self.audit_subsystem_init(c.proc, c.f.src, &c.f.args, Some(true));
                        self.audit_initializer_outcome(c.proc, "returned");
                        self.record_completion(c.proc);
                    }
                    super::refcount::release_cont_roots(&frames[k]);
                    let extra_return = super::byondapi::take_extra_return();
                    let returned = if !extra_return && delivered_to_caller(k + 1) {
                        v
                    } else {
                        super::refcount::counted::candidate(&self.world.ref_counts, v);
                        Val::null()
                    };
                    self.release_call_frame(&c.f, Some(returned), entry_seq);
                    value = Some(v);
                    k += 1;
                    // The first return after a Byondapi await also ends the caller,
                    // which hands on its own `.` (runtime/byondapi.rs).
                    if extra_return {
                        if k < frames.len() {
                            super::refcount::release_cont_roots(&frames[k]);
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
                    let v = c.f.dot;
                    super::refcount::release_cont_roots(&frames[k]);
                    let returned = if delivered_to_caller(k + 1) {
                        v
                    } else {
                        super::refcount::counted::candidate(&self.world.ref_counts, v);
                        Val::null()
                    };
                    self.release_call_frame(&c.f, Some(returned), entry_seq);
                    value = Some(v);
                    k += 1;
                }
                Ok(Outcome::Yielded) => {
                    // Slept again: the sleep op pushed a fresh task containing the current
                    // frame; attach the still-suspended outer frames behind it.
                    self.release_call_frame(&c.f, None, entry_seq);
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
                        self.release_call_frame(&c.f, None, entry_seq);
                        for cont in &frames[k..j] {
                            super::refcount::release_cont_roots(cont);
                        }
                        let mut catcher = frames[j].clone();
                        catcher.pc = self.enter_catch(&mut catcher.f, &mut catcher.stack, &e);
                        catcher.action = ResumeAction::None;
                        frames[j] = catcher;
                        k = j;
                        continue;
                    }
                    host_roots.continuation(&c);
                    self.report_frame_error(c.proc, &c.f, &e);
                    if hook.is_some() && k + 1 == frames.len() {
                        hook_error = Some(e);
                    }
                    let v = c.f.dot;
                    super::refcount::release_cont_roots(&frames[k]);
                    let returned = if delivered_to_caller(k + 1) {
                        v
                    } else {
                        super::refcount::counted::candidate(&self.world.ref_counts, v);
                        Val::null()
                    };
                    self.release_call_frame(&c.f, Some(returned), entry_seq);
                    value = Some(v);
                    k += 1;
                }
            }
        }
        if let Some(id) = hook {
            self.deliver_hook(id, value.unwrap_or(Val::null()), hook_error);
        }
        // The whole chain returned: a `Stat()` that slept ends its stat cycle now.
        if let Some(client) = frames.last().and_then(|outer| outer.stat_cycle) {
            self.stat_chain_done(client);
        }
    }

    pub(crate) fn drain(&self) {
        let _region_time = self.world.region_profile.as_ref().map(|p| p.envelope());
        let _stage = crate::profiler::stage("VM drain");
        self.finish_exports();
        self.finish_headless_shutdown();
        self.byondapi_pump();
        self.engine.jobs.pump(self);
        let now = self.now.get();
        static TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let trace = *TRACE.get_or_init(|| std::env::var_os("RUSTYOND_TRACE_DISPATCH").is_some());
        for _ in 0..50_000 {
            let next = {
                self.pending.borrow_mut().pop_due(now)
            };
            let Some(task) = next else { break };
            // Numeric labels only. Identify the continuation that owned the wall
            // time without collecting a stack on every nested interpreter call.
            let slice = trace.then(|| {
                let mut callers = [usize::MAX; 8];
                for (slot, frame) in callers.iter_mut().zip(&task.frames) {
                    *slot = frame.proc;
                }
                (callers, std::time::Instant::now())
            });
            self.resume_chain(task.frames);
            if let Some((callers, started)) = slice {
                let us = started.elapsed().as_micros();
                if us >= 1000 {
                    let stack: Vec<_> = callers.iter().filter_map(|&p| self.proc_paths.get(p)).collect();
                    eprintln!("[dispatch] tick={now} us={us} stack={}", serde_json::json!(stack));
                }
            }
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

    pub(crate) fn memory_sample(&self, label: &str, request: Option<serde_json::Value>, server: Option<&crate::net::server::Server>) -> serde_json::Value {
        let heap = self.heap();
        let objects = heap.arena_len() as usize;
        let list_memory = self.lists().memory_sample();
        let lists = list_memory.slots;
        let list_items = list_memory.items;
        let assoc = list_memory.assoc_slots;
        let dyn_strings = self.world.dyn_strings.borrow().len();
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
        let mut fields = 0;
        let mut live_objects = 0usize;
        let mut virtual_turfs = 0usize;
        heap.visit_live_rows(|id, class| {
            fields += heap.own_len(id);
            *by_class.entry(class as usize).or_insert(0) += 1;
            live_objects += 1;
        });
        if let Some(tiles) = &self.world.tiles {
            for id in tiles.ids() {
                if let Some(class) = tiles.class_of(id) {
                    fields += heap.own_len(id);
                    *by_class.entry(class as usize).or_insert(0) += 1;
                    virtual_turfs += 1;
                }
            }
        }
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
            "[mem] {label} tick={} objects={objects} fields={fields} lists={lists} items={list_items} assoc={assoc} dynstrings={dyn_strings} appearances={} vectors={} pixlocs={} images={} pending={pending} frames={pending_frames} stackvals={pending_stack} errlog={errors} | {top_text}",
            self.now.get(), self.appearances.borrow().entries.len(), self.world.vectors.borrow().len(),
            self.world.pixlocs.borrow().len(), self.world.tiles.as_ref().map_or(0, |t| t.image_rows())
        );
        let (icon_slots, pixel_bytes, resource_bytes) = self.icon_store.retained_bytes();
        let cache = self.icon_store.decoded.borrow();
        let (cache_entries, cache_bytes, cache_limit, weak_entries) = cache.memory_stats();
        let (rss, private, _) = super::progress::process_memory();
        let stores = crate::engine::memory::stores(self, server, request.is_some());
        #[cfg(all(windows, feature = "heap-sites"))]
        let stores = {
            let mut stores = stores;
            if request.is_some() && let Some(sites) = crate::heap_sites::snapshot() {
                stores["heap_sites"] = sites;
            }
            stores
        };
        let detail = serde_json::json!({
            "request": request, "stores": stores,
            "label": label, "tick": self.now.get(), "rss_bytes": rss, "private_bytes": private,
            "object_slots": objects, "live_objects": live_objects, "dead_objects": objects - live_objects,
            "virtual_turfs": virtual_turfs,
            "object_table_bytes": heap.arena_bytes(),
            "list_slots": lists, "dead_lists": list_memory.dead, "list_storage_bytes": list_memory.bytes,
            "assoc_entries": list_memory.assoc_entries,
            "assoc_header_bytes": list_memory.assoc_header_bytes,
            "dynamic_string_bytes": self.world.dyn_strings.borrow().literal_bytes(),
            "intern_key_bytes": 0,
            "icon_slots": icon_slots, "unique_pixel_bytes": pixel_bytes, "dynamic_resource_bytes": resource_bytes,
            "pixel_activity": self.icon_store.pixel_activity(),
            "retired_icon_pixels": request.is_some().then(|| self.icon_store.icons.borrow().memory_stats()),
            "decoded_cache_entries": cache_entries, "decoded_cache_bytes": cache_bytes,
            "decoded_cache_limit": cache_limit, "decoded_base_weak_entries": weak_entries,
            "filter_cache_entries": self.world.filters.cache_sizes(),
            "refcounts": self.world.ref_counts.borrow().memory_stats(),
            "zero_count_reclamation_allowed": super::refcount::reclamation_allowed(objects + lists),
        });
        eprintln!("[mem-detail] {detail}");
        detail
    }

    /// Whether any client-bound message or draw write is waiting to be sent.
    pub(crate) fn has_outbound(&self) -> bool {
        !self.outbound.borrow().is_empty() || !self.world.client_draws.borrow().is_empty()
    }

    /// Remove and return every queued client message (net loop side).
    pub(crate) fn take_outbound(&self) -> Vec<Outbound> {
        self.queue_client_draws();
        std::mem::take(&mut *self.outbound.borrow_mut())
    }

    /// Remove and return queued client messages that stock DD emits immediately
    /// during DM execution (before HUD/map/view sync), leaving map-dependent
    /// actions (`Flick`, `StatPanel`, `Disconnect`) queued for the post-map pass.
    pub(crate) fn take_immediate_outbound(&self) -> Vec<Outbound> {
        self.queue_client_draws();
        let mut queue = self.outbound.borrow_mut();
        if queue.is_empty() {
            return Vec::new();
        }
        let mut immediate = Vec::with_capacity(queue.len());
        let mut deferred = Vec::new();
        for action in queue.drain(..) {
            if matches!(
                action,
                Outbound::Flick { .. }
                    | Outbound::StatPanel { .. }
                    | Outbound::ClientContents { .. }
                    | Outbound::Disconnect { .. }
            ) {
                deferred.push(action);
            } else {
                immediate.push(action);
            }
        }
        *queue = deferred;
        immediate
    }

    /// Queue an ordered `client.mouse_pointer_icon` appearance refresh at this
    /// point in DM execution, snapshotting the live verb list so later verb
    /// mutations in the same tick do not alter earlier `0x0038` bindings.
    pub(crate) fn queue_client_mouse_pointer(&self, client: u32, value: Val) {
        let verbs = crate::net::wire::live_verb_ids(self, Val::object(client));
        self.outbound.borrow_mut().push(Outbound::MousePointer { client, verbs, value });
    }

    /// Record a non-null initial `client.mouse_pointer_icon` class default.
    pub(crate) fn note_client_mouse_pointer(&self, client: u32) {
        let value = self.field_by_name(Val::object(client), "mouse_pointer_icon")
            .unwrap_or_else(Val::null);
        self.queue_client_mouse_pointer(client, value);
    }

    /// Turn pending `client.dir` and `client.color` writes into outbound frames.
    /// Stock answers a changed `dir` with `0x0070` and one byte, and a changed
    /// `color` with the client's own appearance (`0x0026`, `0x0038`) plus an
    /// end-of-tick empty `0x0007` when no move/map `0x0007` runs.
    pub(super) fn queue_client_draws(&self) {
        let draws = std::mem::take(&mut *self.world.client_draws.borrow_mut());
        if draws.is_empty() {
            return;
        }
        for (client, draw) in draws {
            if !self.heap().exists(client) {
                continue;
            }
            let action = match draw {
                ClientDraw::Dir => {
                    let dir = self.field_by_name(Val::object(client), "dir")
                        .filter(|v| v.tag == 0x2a)
                        .map_or(0.0, |v| v.as_f32());
                    let Some(body) = crate::net::messages::client_dir(dir) else { continue };
                    Outbound::Frame { clients: vec![client], typ: crate::net::messages::S2C_CLIENT_DIR, body }
                }
                ClientDraw::Color => {
                    let object = Val::object(client);
                    let verbs = crate::net::wire::live_verb_ids(self, object);
                    let cursor = self.field_by_name(object, "mouse_pointer_icon").unwrap_or_else(Val::null);
                    Outbound::ClientColor { client, verbs, cursor }
                }
            };
            self.outbound.borrow_mut().push(action);
        }
    }

    /// Queue an ordered client appearance refresh after a DM `verbs` list
    /// mutation, snapshotting the live verb list and cursor at the write point
    /// so multiple mutations in one tick emit per-mutation `0x0011`/`0x0026`/
    /// `0x0038` interleaved with UI frames, matching stock DD.
    pub(crate) fn mark_verbs_dirty(&self, object: u32) {
        let is_client = self.heap().class_of(object).is_some_and(|class| self.class_is_client(class));
        if !is_client {
            return;
        }
        self.queue_client_draws();
        let client = Val::object(object);
        let verbs = crate::net::wire::live_verb_ids(self, client);
        let cursor = self.field_by_name(client, "mouse_pointer_icon").unwrap_or_else(Val::null);
        self.outbound.borrow_mut().push(Outbound::ClientVerbs { client: object, verbs, cursor });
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
            super::refcount::counted::candidate(&self.world.ref_counts, value);
        }
        let val = match answer {
            PromptValue::Text(s) => Val { tag: 0x06, data: self.alloc_string(s) },
            PromptValue::Num(n) => Val::num(n),
            PromptValue::SoundList(list) => list,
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
