//! `RUSTYOND_INDEX_TRACE=1`: where the cleanup index spends its slices, one JSON
//! line on stderr per long wait and one per minute of game time.
use super::*;

#[derive(Default)]
struct Span {
    calls: u64,
    us: u64,
    max_us: u64,
    /// Per kind of owner: re-reads, microseconds, work units.
    kinds: HashMap<String, [u64; 3]>,
}
impl Span {
    fn call(&mut self, us: u64) {
        self.calls += 1;
        self.us += us;
        self.max_us = self.max_us.max(us);
    }
    fn top(&self) -> Vec<serde_json::Value> {
        let mut rows: Vec<_> = self.kinds.iter().map(|(k, v)| (v[1], v[0], v[2], k)).collect();
        rows.sort_unstable_by(|a, b| b.cmp(a));
        rows.into_iter()
            .take(8)
            .map(|(us, reads, units, kind)| {
                serde_json::json!({"kind": kind, "reads": reads, "ms": us as f64 / 1000., "units": units})
            })
            .collect()
    }
}

pub(super) struct Trace {
    on: bool,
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
        Self {
            on: std::env::var("RUSTYOND_INDEX_TRACE").as_deref() == Ok("1"),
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
        Self { on: false, ..Self::default() }
    }

    #[inline]
    pub(super) fn on(&self) -> bool {
        self.on
    }

    pub(super) fn work(&mut self, kind: &str, reads: u64, since: Option<Instant>, units: u64) {
        let us = since.map_or(0, |t| t.elapsed().as_nanos() as u64 / 1000);
        for span in [&mut self.wait, &mut self.minute] {
            let row = match span.kinds.get_mut(kind) {
                Some(row) => row,
                None => span.kinds.entry(kind.to_string()).or_default(),
            };
            row[0] += reads;
            row[1] += us;
            row[2] += units;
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
                    "kinds": self.wait.kinds.len(), "top": self.wait.top(),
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
                    "objects_left": left.0, "queued": left.1, "lists": left.2, "top": self.minute.top(),
                })
            );
            self.minute = Span::default();
            self.minute_from = now;
            self.ready = 0;
        }
    }
}
