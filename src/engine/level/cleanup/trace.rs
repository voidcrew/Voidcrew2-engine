//! `RUSTYOND_INDEX_TRACE=1`: what the cleanup index works on, one JSON line on
//! stderr per long wait and one per minute of game time. `=2` also times every
//! kind of work, which by itself can double what the index costs.
use super::*;

/// What was read: an owner by class, or one of its lists by field as well.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Kind {
    Named(&'static str),
    Owner(u32, Option<u32>), // class, field
}
impl Kind {
    pub(super) fn of(vm: &Vm, owner: Option<u32>, field: Option<u32>) -> Self {
        match owner {
            None => Self::Named("starlight"),
            Some(id) if is_tile(id) && field.is_none() => Self::Named("tile"),
            Some(id) if is_tile(id) => Self::Named("tile list"),
            Some(id) => vm.heap().class_of(id).map_or(Self::Named("gone"), |class| Self::Owner(class, field)),
        }
    }

    fn name(self, vm: &Vm) -> String {
        match self {
            Self::Named(name) => name.to_string(),
            Self::Owner(class, field) => {
                let mut name = vm.class_paths.get(class as usize).cloned().unwrap_or_default();
                if let Some(field) = field {
                    name.push(' ');
                    name.push_str(&vm.string_of(field));
                }
                name
            }
        }
    }
}

#[derive(Default)]
struct Span {
    calls: u64,
    us: u64,
    max_us: u64,
    /// The longest single piece of work, in nanoseconds.
    longest: Option<(u64, Kind)>,
    /// Per kind: reads, nanoseconds, work units.
    kinds: HashMap<Kind, [u64; 3]>,
}
impl Span {
    fn call(&mut self, us: u64) {
        self.calls += 1;
        self.us += us;
        self.max_us = self.max_us.max(us);
    }
    fn longest(&self, vm: &Vm) -> serde_json::Value {
        match self.longest.filter(|&(ns, _)| ns > 0) {
            Some((ns, kind)) => serde_json::json!({"kind": kind.name(vm), "ms": ns as f64 / 1e6}),
            None => serde_json::Value::Null,
        }
    }
    fn top(&self, vm: &Vm) -> Vec<serde_json::Value> {
        let mut rows: Vec<_> = self.kinds.iter().map(|(&k, v)| (v[1], v[2], v[0], k)).collect();
        rows.sort_unstable_by_key(|&(ns, units, reads, _)| std::cmp::Reverse((ns, units, reads)));
        rows.into_iter()
            .take(8)
            .map(|(ns, units, reads, kind)| {
                serde_json::json!({"kind": kind.name(vm), "reads": reads, "ms": ns as f64 / 1e6, "units": units})
            })
            .collect()
    }
}

pub(super) struct Trace {
    on: bool,
    timed: bool,
    /// Every call since the index last had nothing left to do.
    wait: Span,
    wait_from: f64,
    wait_wall: Instant,
    waits: u64,
    minute: Span,
    minute_from: f64,
    ready: u64,
}
impl Default for Trace {
    fn default() -> Self {
        let mode = std::env::var("RUSTYOND_INDEX_TRACE").unwrap_or_default();
        Self {
            on: matches!(mode.as_str(), "1" | "2"),
            timed: mode == "2",
            wait: Span::default(),
            wait_from: 0.,
            wait_wall: Instant::now(),
            waits: 0,
            minute: Span::default(),
            minute_from: 0.,
            ready: 0,
        }
    }
}
impl Trace {
    pub(super) fn off() -> Self {
        Self { on: false, timed: false, ..Self::default() }
    }

    #[inline]
    pub(super) fn on(&self) -> bool {
        self.on
    }

    pub(super) fn clock(&self) -> Option<Instant> {
        self.timed.then(Instant::now)
    }

    pub(super) fn work(&mut self, kind: Kind, reads: u64, since: Option<Instant>, units: u64) {
        let ns = since.map_or(0, |t| t.elapsed().as_nanos() as u64);
        for span in [&mut self.wait, &mut self.minute] {
            let row = span.kinds.entry(kind).or_default();
            row[0] += reads;
            row[1] += ns;
            row[2] += units;
            if span.longest.is_none_or(|(most, _)| ns > most) {
                span.longest = Some((ns, kind));
            }
        }
    }

    /// `left` is (objects not swept yet, queued re-reads, watched lists).
    pub(super) fn call(&mut self, vm: &Vm, start: Instant, ready: bool, left: (usize, usize, usize)) {
        if !self.on {
            return;
        }
        let now = vm.world.time.get();
        let us = start.elapsed().as_micros() as u64;
        if self.wait.calls == 0 {
            self.wait_from = now;
            self.wait_wall = start;
        }
        self.wait.call(us);
        self.minute.call(us);
        self.ready += u64::from(ready);
        let long = self.wait.calls >= 40 || now - self.wait_from >= 10.;
        if (ready && long) || (!ready && self.wait.calls % 500 == 0) {
            eprintln!(
                "INDEX-TRACE {}",
                serde_json::json!({
                    "event": if ready { "wait" } else { "waiting" }, "wait": self.waits,
                    "from": self.wait_from, "to": now, "wall_ms": self.wait_wall.elapsed().as_millis() as u64,
                    "calls": self.wait.calls, "ms": self.wait.us as f64 / 1000., "max_us": self.wait.max_us,
                    "objects_left": left.0, "queued": left.1, "lists": left.2,
                    "kinds": self.wait.kinds.len(), "longest": self.wait.longest(vm), "top": self.wait.top(vm),
                })
            );
        }
        if ready {
            self.wait = Span::default();
            self.waits += 1;
        }
        if now - self.minute_from >= 600. {
            eprintln!(
                "INDEX-TRACE {}",
                serde_json::json!({
                    "event": "minute", "from": self.minute_from, "to": now, "calls": self.minute.calls,
                    "ready": self.ready, "ms": self.minute.us as f64 / 1000., "max_us": self.minute.max_us,
                    "objects_left": left.0, "queued": left.1, "lists": left.2, "top": self.minute.top(vm),
                })
            );
            self.minute = Span::default();
            self.minute_from = now;
            self.ready = 0;
        }
    }
}
