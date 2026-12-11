//! Wall time spent doing work on the VM thread. Durations are cumulative over
//! one process. File output is optional; the same counters feed rd_stats.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub(crate) enum Stage {
    Tick,
    Drain,
    MapFlush,
    Send,
    Commit,
}

const STAGES: [(Stage, &str, [&str; 4]); 5] = [
    (
        Stage::Tick,
        "tick",
        ["tick_count", "tick_p50_ms", "tick_p99_ms", "tick_max_ms"],
    ),
    (
        Stage::Drain,
        "drain",
        [
            "drain_count",
            "drain_p50_ms",
            "drain_p99_ms",
            "drain_max_ms",
        ],
    ),
    (
        Stage::MapFlush,
        "map_flush",
        [
            "map_flush_count",
            "map_flush_p50_ms",
            "map_flush_p99_ms",
            "map_flush_max_ms",
        ],
    ),
    (
        Stage::Send,
        "send",
        ["send_count", "send_p50_ms", "send_p99_ms", "send_max_ms"],
    ),
    (
        Stage::Commit,
        "commit",
        [
            "commit_count",
            "commit_p50_ms",
            "commit_p99_ms",
            "commit_max_ms",
        ],
    ),
];

// Inclusive upper bounds: zero, 1 us, eight subdivisions per doubling,
// and one last open-ended bucket. Only snapshots allocate.
const LIMITS_NS: [u64; 257] = {
    let mut limits = [0; 257];
    let mut i = 0;
    while i < 256 {
        limits[i + 1] = (125 * (8 + i as u64 % 8)) << (i / 8);
        i += 1;
    }
    limits
};

#[derive(Clone, Copy)]
struct Histogram {
    buckets: [u64; LIMITS_NS.len() + 1],
    count: u64,
    over_50_ms: u64,
    max: Duration,
}

impl Histogram {
    const EMPTY: Self = Self {
        buckets: [0; LIMITS_NS.len() + 1],
        count: 0,
        over_50_ms: 0,
        max: Duration::ZERO,
    };

    fn add(&mut self, d: Duration) {
        let ns = d.as_nanos();
        let index = LIMITS_NS.partition_point(|&limit| u128::from(limit) < ns);
        self.buckets[index] += 1;
        self.count += 1;
        self.over_50_ms += u64::from(d > Duration::from_millis(50));
        self.max = self.max.max(d);
    }

    // Upper bound of the nearest-rank bucket, capped by the exact maximum.
    fn percentile(&self, percent: u64) -> Duration {
        if self.count == 0 {
            return Duration::ZERO;
        }
        let rank = (u128::from(self.count) * u128::from(percent)).div_ceil(100) as u64;
        let mut seen = 0;
        for (&limit, &count) in LIMITS_NS.iter().zip(&self.buckets) {
            seen += count;
            if seen >= rank {
                return Duration::from_nanos(limit).min(self.max);
            }
        }
        self.max
    }

    fn summary(&self) -> [f64; 4] {
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        [
            self.count as f64,
            ms(self.percentile(50)),
            ms(self.percentile(99)),
            ms(self.max),
        ]
    }
}

static HISTOGRAMS: Mutex<[Histogram; STAGES.len()]> = Mutex::new([Histogram::EMPTY; STAGES.len()]);

pub(crate) fn record(stage: Stage, d: Duration) {
    if crate::engine::handover::is_builder() {
        return;
    }
    // Called from Timer::drop: a poisoned lock must not turn an unwind into an abort.
    HISTOGRAMS.lock().unwrap_or_else(|e| e.into_inner())[stage as usize].add(d);
}

pub(crate) fn snapshot() -> Vec<(&'static str, f64)> {
    let histograms = *HISTOGRAMS.lock().unwrap();
    STAGES
        .iter()
        .flat_map(|&(stage, _, keys)| keys.into_iter().zip(histograms[stage as usize].summary()))
        .collect()
}

/// Probe-only phase boundary. The caller runs in a dedicated headless world.
pub(super) fn take_tick_summary() -> ([f64; 4], u64) {
    let mut stages = HISTOGRAMS.lock().unwrap();
    let ticks = std::mem::replace(&mut stages[Stage::Tick as usize], Histogram::EMPTY);
    (ticks.summary(), ticks.over_50_ms)
}

pub(crate) struct Timer(Stage, Instant);

impl Timer {
    pub(crate) fn start(stage: Stage) -> Self {
        Self(stage, Instant::now())
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        record(self.0, self.1.elapsed());
    }
}

fn write_histograms(path: &Path) -> io::Result<()> {
    let histograms = *HISTOGRAMS.lock().unwrap();
    let mut stages = serde_json::Map::new();
    for (stage, name, _) in STAGES {
        let h = &histograms[stage as usize];
        let [_, p50, p99, max] = h.summary();
        stages.insert(
            name.into(),
            serde_json::json!({
                "count": h.count, "p50_ms": p50, "p99_ms": p99, "max_ms": max,
                "buckets": h.buckets.as_slice()
            }),
        );
    }
    let data = serde_json::json!({
        "upper_bounds_ns": LIMITS_NS.as_slice(), "stages": stages
    });
    // Readers see one whole snapshot even while the server is publishing.
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".{}.tmp", std::process::id()));
    let temporary = PathBuf::from(temporary);
    let mut file = std::fs::File::create_new(&temporary)?;
    let result = writeln!(file, "{data}");
    drop(file);
    let result = result.and_then(|()| std::fs::rename(&temporary, path));
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result
}

pub(crate) struct Reporter {
    stop: mpsc::Sender<()>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Reporter {
    pub(crate) fn from_env() -> Option<Self> {
        let path = std::env::var_os("RUSTYOND_TICK_HIST").filter(|p| !p.is_empty())?;
        // Loading a native library can change the process working directory.
        let path = std::path::absolute(path)
            .inspect_err(|e| eprintln!("[tick-hist] {e}"))
            .ok()?;
        let (stop, rx) = mpsc::channel();
        // File I/O and even a slow filesystem stay outside the timed VM work.
        let worker = thread::Builder::new()
            .name("tick-hist".into())
            .spawn(move || {
                crate::crash_record::thread_role("tick-hist");
                loop {
                    let result = rx.recv_timeout(Duration::from_secs(60));
                    if let Err(e) = write_histograms(&path) {
                        eprintln!("[tick-hist] {}: {e}", path.display());
                    }
                    if !matches!(result, Err(mpsc::RecvTimeoutError::Timeout)) {
                        break;
                    }
                }
            })
            .inspect_err(|e| eprintln!("[tick-hist] {e}"))
            .ok()?;
        Some(Self {
            stop,
            worker: Some(worker),
        })
    }
}

impl Drop for Reporter {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_include_the_upper_edge_and_percentiles_use_nearest_rank() {
        let mut h = Histogram::EMPTY;
        assert_eq!(h.summary(), [0.0; 4]);
        for ns in [0, 1, 1000, 1001, 1125, 1126, 2000, 2001] {
            h.add(Duration::from_nanos(ns));
        }
        assert_eq!(&h.buckets[..4], &[1, 2, 2, 1]);
        assert_eq!((h.buckets[9], h.buckets[10]), (1, 1));
        assert_eq!(h.percentile(50), Duration::from_nanos(1125));
        assert_eq!(h.percentile(99), Duration::from_nanos(2001));

        h.add(Duration::from_millis(50));
        h.add(Duration::from_nanos(50_000_001));
        assert_eq!(h.over_50_ms, 1);

        let mut tail = Histogram::EMPTY;
        for _ in 0..99 {
            tail.add(Duration::from_millis(1));
        }
        tail.add(Duration::MAX);
        assert_eq!(tail.buckets[LIMITS_NS.len()], 1);
        assert_eq!(tail.percentile(99), Duration::from_micros(1024));
        assert_eq!(tail.percentile(100), Duration::MAX);
    }
}
