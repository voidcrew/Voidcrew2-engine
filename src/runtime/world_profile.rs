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
    pub(crate) fn overdue(&self, started: Instant, tick_lag: f32) -> bool {
        self.running.get() && started.elapsed().as_secs_f64() * 10.0 >= f64::from(tick_lag)
    }

    pub(crate) fn copy_active_wall(&self, dst: &Frame) {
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

    pub(crate) fn enter(&self, f: &Frame, overdue: bool) {
        let running = self.running.get();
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
    }

    pub(crate) fn leave(&self, f: &Frame, yielded: bool, overdue: bool) {
        let mut active = self.active.borrow_mut();
        let timer = active.pop().expect("profile frame stack");
        f.profile_wall.set(timer.wall);
        if self.running.get() {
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

    fn control(&self, flags: u32) {
        let was_running = self.running.replace(flags & 1 == 0);
        if !was_running && self.running.get() {
            let cpu = cpu_now();
            let wall = Instant::now();
            let mut active = self.active.borrow_mut();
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
            profile.control(flags);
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
