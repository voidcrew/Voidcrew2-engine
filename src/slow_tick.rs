//! Optional record of long serve ticks (`RUSTYOND_SLOW_TICK_MS=<ms>`, default off).
//!
//! For each loop period between two tick starts that took at least the threshold,
//! one `[slow-tick]` stderr line names where the time went: the serve stages
//! (sleeper drain, commands, `world/Tick`, map sends, value scan, census, poll and
//! job collection) and the DM procs with the most inclusive wall time in that period.
//! Proc time is charged to the outermost active call of each proc only, so a
//! recursive proc is not counted twice; nested procs still overlap their callers.
//! Timing every call slows the VM a little: use the record for rankings only.
use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use serde_json::json;

thread_local! {
    static ON: Cell<bool> = const { Cell::new(false) };
    static PROCS: RefCell<ProcTimes> = RefCell::new(ProcTimes::default());
}

#[derive(Default)]
struct ProcTimes {
    depth: Vec<u32>,
    total: Vec<Duration>,
    slices: Vec<u32>,
    touched: Vec<usize>,
}

/// Inclusive time of one proc slice (a call, or the resumption of a sleeping frame).
pub(crate) struct ProcGuard {
    proc: usize,
    start: Option<Instant>,
}

#[inline]
pub(crate) fn enter(proc: usize) -> Option<ProcGuard> {
    if !ON.get() {
        return None;
    }
    PROCS.with_borrow_mut(|p| {
        if proc >= p.depth.len() {
            let n = proc + 1;
            p.depth.resize(n, 0);
            p.total.resize(n, Duration::ZERO);
            p.slices.resize(n, 0);
        }
        p.depth[proc] += 1;
        Some(ProcGuard { proc, start: (p.depth[proc] == 1).then(Instant::now) })
    })
}

impl Drop for ProcGuard {
    fn drop(&mut self) {
        let elapsed = self.start.map(|s| s.elapsed());
        PROCS.with_borrow_mut(|p| {
            let proc = self.proc;
            p.depth[proc] = p.depth[proc].saturating_sub(1);
            if let Some(elapsed) = elapsed {
                if p.slices[proc] == 0 && p.total[proc].is_zero() {
                    p.touched.push(proc);
                }
                p.total[proc] += elapsed;
                p.slices[proc] += 1;
            }
        });
    }
}

/// Wall time of one named span outside the DM procs.
pub(crate) struct Span(&'static str, Instant);

pub(crate) fn span(name: &'static str) -> Option<Span> {
    ON.get().then(|| Span(name, Instant::now()))
}

thread_local! {
    static SPANS: RefCell<Vec<(&'static str, Duration)>> = const { RefCell::new(Vec::new()) };
}

impl Drop for Span {
    fn drop(&mut self) {
        let elapsed = self.1.elapsed();
        SPANS.with_borrow_mut(|spans| {
            if let Some(entry) = spans.iter_mut().find(|(name, _)| *name == self.0) {
                entry.1 += elapsed;
            } else {
                spans.push((self.0, elapsed));
            }
        });
    }
}

pub(crate) struct Recorder {
    threshold: Duration,
    stages: [Duration; crate::serve_samples::WIRE_STAGE_COUNT],
    rows: u64,
}

impl Recorder {
    pub(crate) fn from_env() -> Option<Self> {
        let ms: u64 = std::env::var("RUSTYOND_SLOW_TICK_MS").ok()?.parse().ok().filter(|&ms| ms > 0)?;
        ON.set(true);
        crate::serve_samples::enable_stage_timers();
        eprintln!("[slow-tick] enabled threshold_ms={ms}");
        Some(Self {
            threshold: Duration::from_millis(ms),
            stages: crate::serve_samples::wire_stage_totals(),
            rows: 0,
        })
    }

    /// Close the loop period that ends at this tick start. `active` is the tick
    /// work of the period's tick, measured by the serve loop.
    pub(crate) fn period(&mut self, tick: u64, world_time: f64, interval: Duration, active: Duration, proc_paths: &[String]) {
        let stages = crate::serve_samples::wire_stage_totals();
        let mut procs: Vec<(usize, Duration, u32)> = PROCS.with_borrow_mut(|p| {
            let touched = std::mem::take(&mut p.touched);
            touched.into_iter().map(|proc| {
                let row = (proc, p.total[proc], p.slices[proc]);
                p.total[proc] = Duration::ZERO;
                p.slices[proc] = 0;
                row
            }).collect()
        });
        let spans = SPANS.with_borrow_mut(std::mem::take);
        let previous = std::mem::replace(&mut self.stages, stages);
        if interval < self.threshold {
            return;
        }
        self.rows += 1;
        let ms = |d: Duration| (d.as_secs_f64() * 10_000.0).round() / 10.0;
        let names = crate::serve_samples::WIRE_STAGE_NAMES;
        let stage_ms: serde_json::Map<_, _> = names.iter().zip(stages.iter().zip(previous.iter()))
            .filter_map(|(name, (now, before))| {
                let d = now.saturating_sub(*before);
                (d >= Duration::from_micros(500)).then(|| ((*name).to_owned(), json!(ms(d))))
            }).collect();
        let span_ms: serde_json::Map<_, _> = spans.into_iter()
            .map(|(name, d)| (name.to_owned(), json!(ms(d)))).collect();
        procs.sort_unstable_by(|a, b| b.1.cmp(&a.1));
        let top: Vec<_> = procs.iter().take(40).map(|(proc, d, slices)| {
            json!([proc_paths.get(*proc).map_or("?", String::as_str), ms(*d), slices])
        }).collect();
        let row = json!({
            "tick": tick, "world_time": world_time, "interval_ms": ms(interval), "active_ms": ms(active),
            "stages_ms": stage_ms, "spans_ms": span_ms, "procs": top, "row": self.rows,
        });
        eprintln!("[slow-tick] {row}");
    }
}
