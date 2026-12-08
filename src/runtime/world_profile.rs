use super::state::*;
use serde_json::json;
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    time::Instant,
};

#[derive(Default)]
pub(crate) struct WorldProfile {
    pub(crate) running: Cell<bool>,
    maps_running: Cell<bool>,
    maps: Cell<[(u64, f64); 4]>,
    rows: RefCell<BTreeMap<usize, Counts>>,
    active: RefCell<Vec<Timer>>,
    exec_depth: Cell<usize>,
    active_depth: Cell<usize>,
}

#[derive(Default)]
struct Counts {
    calls: u64,
    own: f64,
    total: f64,
    real: f64,
    over: f64,
}

struct Timer {
    proc: usize,
    segment: Option<f64>,
    own: Option<f64>,
    wall: Option<Instant>,
}

fn cpu_now() -> f64 {
    unsafe extern "C" {
        fn clock() -> std::ffi::c_long;
    }
    // SAFETY: C clock takes no pointers and returns a process clock value.
    let ticks = unsafe { clock() };
    ticks.max(0) as f64 / if cfg!(windows) { 1000.0 } else { 1_000_000.0 }
}

impl WorldProfile {
    #[inline]
    pub(crate) fn overdue(&self, started: Instant, tick_lag: f32) -> bool {
        self.running.get() && started.elapsed().as_secs_f64() * 10.0 >= f64::from(tick_lag)
    }

    #[inline]
    pub(crate) fn copy_active_wall(&self, dst: &Frame) {
        if self.active_depth.get() == 0 {
            return;
        }
        if let Some(timer) = self.active.borrow().last() {
            dst.profile_wall.set(timer.wall);
        }
    }

    pub(crate) fn record_sendmaps(&self, seconds: [f64; 4]) {
        if self.maps_running.get() {
            let mut rows = self.maps.get();
            for (row, elapsed) in rows.iter_mut().zip(seconds) {
                row.0 += 1;
                row.1 += elapsed;
            }
            self.maps.set(rows);
        }
    }

    fn own(&self, timer: &Timer, cpu: f64, overdue: bool) {
        if let Some(start) = timer.own {
            let elapsed = (cpu - start).max(0.0);
            let mut rows = self.rows.borrow_mut();
            let row = rows.entry(timer.proc).or_default();
            row.own += elapsed;
            if overdue {
                row.over += elapsed;
            }
        }
    }

    #[inline]
    pub(crate) fn enter(&self, f: &Frame, tick_started: Instant, tick_lag: f32) {
        self.exec_depth.set(self.exec_depth.get() + 1);
        let running = self.running.get();
        if !running && self.active_depth.get() == 0 {
            f.profile_fresh.set(false);
            return;
        }
        self.enter_active(f, running, tick_started, tick_lag);
    }

    #[cold]
    fn enter_active(&self, f: &Frame, running: bool, tick_started: Instant, tick_lag: f32) {
        let overdue = running && self.overdue(tick_started, tick_lag);
        let cpu = running.then(cpu_now);
        let mut active = self.active.borrow_mut();
        if let (Some(parent), Some(now)) = (active.last_mut(), cpu) {
            self.own(parent, now, overdue);
            parent.own = None;
        }
        let wall = if running {
            Some(f.profile_wall.get().unwrap_or_else(Instant::now))
        } else {
            f.profile_wall.get()
        };
        if running && f.profile_fresh.get() {
            self.rows
                .borrow_mut()
                .entry(f.proc_index)
                .or_default()
                .calls += 1;
        }
        f.profile_fresh.set(false);
        active.push(Timer {
            proc: f.proc_index,
            segment: cpu,
            own: cpu,
            wall,
        });
        self.active_depth.set(active.len());
    }

    #[inline]
    pub(crate) fn leave(&self, f: &Frame, yielded: bool, tick_started: Instant, tick_lag: f32) {
        self.exec_depth.set(self.exec_depth.get() - 1);
        if self.active_depth.get() == 0 {
            return;
        }
        self.leave_active(f, yielded, tick_started, tick_lag);
    }

    #[cold]
    fn leave_active(&self, f: &Frame, yielded: bool, tick_started: Instant, tick_lag: f32) {
        let mut active = self.active.borrow_mut();
        let timer = active.pop().expect("profile frame stack");
        self.active_depth.set(active.len());
        f.profile_wall.set(timer.wall);
        if self.running.get() {
            let overdue = self.overdue(tick_started, tick_lag);
            let cpu = cpu_now();
            self.own(&timer, cpu, overdue);
            let mut rows = self.rows.borrow_mut();
            let row = rows.entry(timer.proc).or_default();
            if let Some(start) = timer.segment {
                row.total += (cpu - start).max(0.0);
            }
            if !yielded {
                if let Some(start) = timer.wall {
                    row.real += start.elapsed().as_secs_f64();
                }
            }
            if let Some(parent) = active.last_mut() {
                parent.own = Some(cpu);
            }
        }
    }

    fn control(&self, flags: u32, call_stack: &[usize], cur_proc: usize) -> bool {
        let now_running = flags & 1 == 0;
        let was_running = self.running.replace(now_running);
        if !was_running && now_running {
            let cpu = cpu_now();
            let wall = Instant::now();
            let mut active = self.active.borrow_mut();
            let depth = self.exec_depth.get();
            if active.is_empty() && depth > 0 {
                let tail = if call_stack.len() > depth {
                    &call_stack[call_stack.len() - depth..]
                } else {
                    call_stack
                };
                for &proc in tail {
                    active.push(Timer { proc, segment: None, own: None, wall: None });
                }
                while active.len() < depth {
                    active.push(Timer { proc: cur_proc, segment: None, own: None, wall: None });
                }
                self.active_depth.set(active.len());
            }
            for timer in active.iter_mut() {
                timer.segment = Some(cpu);
                timer.wall = Some(wall);
                timer.own = None;
            }
            if let Some(current) = active.last_mut() {
                current.own = Some(cpu);
            }
        }
        if flags & 2 != 0 {
            self.rows.borrow_mut().clear();
        }
        was_running != now_running
    }
}

impl Vm<'_> {
    pub(crate) fn world_profile(&self, f: &Frame, args: &[Val]) -> Val {
        let flags = args
            .first()
            .map_or(0, |v| v.as_f32().clamp(0.0, 255.0) as u32);
        let text = |i| {
            args.get(i)
                .filter(|v: &&Val| v.tag == 6)
                .map(|v| self.string_of(v.data))
        };
        let kind = if args.len() >= 3 { text(1) } else { None };
        if kind
            .as_ref()
            .is_some_and(|s| !s.eq_ignore_ascii_case("sendmaps"))
        {
            return Val::null();
        }
        let maps = kind.is_some();
        let format = text(if args.len() >= 3 { 2 } else { 1 });
        let profile = &self.world.dm_profile;
        let old_map_rows = profile.maps.get().iter().filter(|row| row.0 != 0).count();
        if maps {
            profile.maps_running.set(flags & 1 == 0);
            if flags & 2 != 0 {
                profile.maps.set([(0, 0.0); 4]);
            }
        } else {
            let cs = self.exec.call_stack.borrow();
            if profile.control(flags, &cs, f.proc_index) {
                self.outbound.borrow_mut().push(Outbound::ProfileRunning {
                    running: profile.running.get(),
                });
            }
        }
        if !maps && flags & 2 != 0 {
            return Val::null();
        }
        let headers: &[&str] = if maps {
            &["name", "value", "calls"]
        } else {
            &["name", "self", "total", "real", "over", "calls"]
        };
        let mut rows = Vec::new();
        if maps {
            for (name, (calls, elapsed)) in [
                "SendMaps",
                "SendMaps: Initial housekeeping",
                "SendMaps: Client loop",
                "SendMaps: Cleanup",
            ]
            .into_iter()
            .zip(profile.maps.get())
            {
                if calls != 0 {
                    rows.push(json!({"name":name,"value":elapsed/if flags & 4 != 0 { calls as f64 } else { 1.0 },"calls":calls,"unit":"s"}));
                }
            }
        }
        if !maps {
            for (&index, entry) in profile.rows.borrow().iter() {
                if entry.calls == 0 {
                    continue;
                }
                let Some(name) = self.proc_paths.get(index) else {
                    continue;
                };
                let divisor = if flags & 4 != 0 {
                    entry.calls as f64
                } else {
                    1.0
                };
                rows.push(json!({"name":name,"self":entry.own/divisor,"total":entry.total/divisor,"real":entry.real/divisor,"over":entry.over/divisor,"calls":entry.calls}));
            }
        }
        if format.as_deref() == Some("json") {
            return Val {
                tag: 6,
                data: self.alloc_string(serde_json::Value::Array(rows).to_string()),
            };
        }
        let mut flat: Vec<_> = headers
            .iter()
            .map(|name| Val {
                tag: 6,
                data: self.alloc_string((*name).to_owned()),
            })
            .collect();
        for row in rows {
            flat.extend(headers.iter().map(|&name| self.json_to_val(f, &row[name])));
        }
        if maps && flags & 2 != 0 {
            flat.resize(3 + 3 * old_map_rows, Val::null());
        }
        Val {
            tag: 0x28,
            data: f.push_list(flat),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::with_test_vm;

    #[test]
    fn inactive_fast_path_skips_active_stack_and_mid_stack_start_seeds_and_unwinds() {
        with_test_vm(|vm| {
            let p = &vm.world.dm_profile;
            let now = Instant::now();
            let outer = vm.standalone_frame(WORLD, 0);
            let inner = vm.standalone_frame(WORLD, 1);

            // While stopped, enter/leave must never allocate or push into `active`.
            p.enter(&outer, now, 1.0);
            assert_eq!(p.exec_depth.get(), 1);
            assert_eq!(p.active_depth.get(), 0);
            assert!(p.active.borrow().is_empty());
            p.leave(&outer, false, now, 1.0);
            assert_eq!(p.exec_depth.get(), 0);

            // Starting mid-call seeds `active` from call_stack and unwinds back to fast path.
            p.enter(&outer, now, 1.0);
            p.control(0, &[10], 10);
            assert_eq!(p.active_depth.get(), 1);
            p.enter(&inner, now, 1.0);
            assert_eq!(p.active_depth.get(), 2);
            p.control(1, &[10, 11], 11); // PROFILE_STOP
            assert!(!p.running.get());
            p.leave(&inner, false, now, 1.0);
            p.leave(&outer, false, now, 1.0);
            assert_eq!(p.exec_depth.get(), 0);
            assert_eq!(p.active_depth.get(), 0);
            assert!(p.active.borrow().is_empty());
        });
    }

    #[test]
    fn profile_running_outbound_and_sendmaps_json_parity() {
        with_test_vm(|vm| {
            let f = vm.standalone_frame(WORLD, 0);
            let s = |text: &str| Val { tag: 6, data: vm.alloc_string(text.to_owned()) };

            // Invalid selector returns null and emits no Outbound::ProfileRunning.
            assert_eq!(vm.world_profile(&f, &[Val::num(0.0), s("bogus"), s("json")]), Val::null());
            assert!(vm.outbound.borrow().is_empty());

            // Starting proc profiling emits ProfileRunning(true) once; refreshing does not repeat it.
            vm.world_profile(&f, &[Val::num(0.0)]);
            vm.world_profile(&f, &[Val::num(0.0), Val::null(), s("json")]);
            assert_eq!(vm.outbound.borrow().len(), 1);
            assert!(matches!(vm.outbound.borrow()[0], Outbound::ProfileRunning { running: true }));

            // SendMaps has its own running flag and does not emit ProfileRunning.
            vm.world_profile(&f, &[Val::num(0.0), s("sendmaps"), Val::null()]);
            assert!(vm.world.dm_profile.maps_running.get());
            assert_eq!(vm.outbound.borrow().len(), 1);

            vm.world.dm_profile.record_sendmaps([0.010, 0.002, 0.005, 0.003]);
            let sm = vm.world_profile(&f, &[Val::num(0.0), s("sendmaps"), s("json")]);
            assert_eq!(sm.tag, 6);
            let rows: serde_json::Value = serde_json::from_str(&vm.string_of(sm.data)).unwrap();
            let arr = rows.as_array().unwrap();
            assert_eq!(arr.len(), 4);
            assert_eq!(arr[0]["name"], "SendMaps");
            assert_eq!(arr[1]["name"], "SendMaps: Initial housekeeping");
            assert_eq!(arr[2]["name"], "SendMaps: Client loop");
            assert_eq!(arr[3]["name"], "SendMaps: Cleanup");
            assert_eq!(arr[0]["calls"], 1);
            assert_eq!(arr[0]["unit"], "s");

            // Stopping sendmaps does not affect proc profiling or emit ProfileRunning.
            vm.world_profile(&f, &[Val::num(1.0), s("sendmaps"), Val::null()]);
            assert!(!vm.world.dm_profile.maps_running.get());
            assert!(vm.world.dm_profile.running.get());
            assert_eq!(vm.outbound.borrow().len(), 1);

            // Stopping proc profiling emits ProfileRunning(false) once.
            vm.world_profile(&f, &[Val::num(1.0)]);
            vm.world_profile(&f, &[Val::num(1.0)]);
            assert!(!vm.world.dm_profile.running.get());
            assert_eq!(vm.outbound.borrow().len(), 2);
            assert!(matches!(vm.outbound.borrow()[1], Outbound::ProfileRunning { running: false }));
        });
    }
}
