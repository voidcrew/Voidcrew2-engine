//! The DM-facing profiler uses the same frame and child timers as the debug profiler.
use super::state::*;
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    time::Duration,
};

#[derive(Default)]
pub(crate) struct WorldProfile {
    pub(crate) running: Cell<bool>,
    pub(crate) generation: Cell<u64>,
    procs: RefCell<BTreeMap<usize, Counts>>,
    maps_running: Cell<bool>,
    maps: Cell<(u64, Duration)>,
}

#[derive(Default)]
struct Counts {
    calls: u64,
    total: f64,
    own: f64,
}

impl WorldProfile {
    pub(crate) fn record(
        &self,
        generation: u64,
        idx: usize,
        resumed: bool,
        us: f64,
        child_us: f64,
    ) {
        if !self.running.get() || generation != self.generation.get() {
            return;
        }
        let mut rows = self.procs.borrow_mut();
        let row = rows.entry(idx).or_default();
        row.calls += u64::from(!resumed);
        row.total += us * 1e-6;
        row.own += (us - child_us).max(0.0) * 1e-6;
    }

    pub(crate) fn record_sendmaps(&self, elapsed: Duration) {
        if self.maps_running.get() {
            let (calls, time) = self.maps.get();
            self.maps.set((calls + 1, time + elapsed));
        }
    }
}

impl Vm<'_> {
    pub(crate) fn world_profile(&self, f: &Frame, args: &[Val]) -> Val {
        let flags = args.first().map_or(0, |v| v.as_f32() as u32);
        let text_arg = |i| {
            args.get(i)
                .filter(|v: &&Val| v.tag == 6)
                .map(|v| self.string_of(v.data))
        };
        let kind = text_arg(1);
        let maps = kind.as_deref() == Some("sendmaps");
        let json_format = text_arg(2).as_deref() == Some("json") || kind.as_deref() == Some("json");
        let profile = &self.world.dm_profile;
        let running = if maps {
            &profile.maps_running
        } else {
            &profile.running
        };
        let now_running = flags & 1 == 0;
        let changed = running.replace(now_running) != now_running;
        if !maps && changed {
            self.outbound.borrow_mut().push(Outbound::ProfileRunning { running: now_running });
        }
        if !maps && (changed || flags & 2 != 0) {
            profile
                .generation
                .set(profile.generation.get().wrapping_add(1));
        }
        if flags & 2 != 0 {
            if maps {
                profile.maps.set((0, Duration::ZERO));
            } else {
                profile.procs.borrow_mut().clear();
            }
            return Val::null();
        }
        let headers: &[&str] = if maps {
            &["name", "value", "calls"]
        } else {
            &["name", "self", "total", "real", "over", "calls"]
        };
        let mut rows = Vec::new();
        let average = |value, calls: u64| {
            if flags & 4 != 0 {
                value / calls.max(1) as f64
            } else {
                value
            }
        };
        if maps {
            let (calls, time) = profile.maps.get();
            if calls != 0 {
                rows.push(json!({"name":"SendMaps", "value":average(time.as_secs_f64(), calls), "calls":calls, "unit":"s"}));
            }
        } else {
            for (&idx, entry) in profile.procs.borrow().iter() {
                let Some(name) = self.proc_paths.get(idx) else {
                    continue;
                };
                let own = average(entry.own, entry.calls);
                let total = average(entry.total, entry.calls);
                rows.push(json!({"name":name, "self":own, "total":total, "real":total, "over":0, "calls":entry.calls}));
            }
        }
        if json_format {
            return Val {
                tag: 6,
                data: self.alloc_string(Value::Array(rows).to_string()),
            };
        }
        let mut flat: Vec<Val> = headers
            .iter()
            .map(|h| Val {
                tag: 6,
                data: self.alloc_string((*h).to_owned()),
            })
            .collect();
        for row in rows {
            flat.extend(headers.iter().map(|&h| self.json_to_val(f, &row[h])));
        }
        Val {
            tag: 0x28,
            data: f.push_list(flat),
        }
    }
}
