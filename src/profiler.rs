use crate::runtime::exec_ctx::ExecCtx;
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PERIOD: Duration = Duration::from_millis(5);
const LIMIT: Duration = Duration::from_secs(900);
const MAX_STACKS: usize = 8192;
const MAX_DEPTH: usize = 64;
const MAX_EVENTS: usize = 2048;
const SLOW: Duration = Duration::from_millis(100);

pub(crate) fn native_sample_proc(paths: &[String]) -> Option<usize> {
    let path = std::env::var("RUSTYOND_NATIVE_SAMPLE_PROC").ok()?;
    let index = paths.iter().position(|candidate| candidate == &path);
    if index.is_none() {
        eprintln!("[native-sample] unknown proc {path}");
    }
    index
}

thread_local! {
    static CAPTURE_ACTIVE: Cell<bool> = const { Cell::new(false) };
    static TRACE: Cell<bool> = const { Cell::new(false) };
    static RETURNS: Cell<u8> = const { Cell::new(0) };
    static CAPTURE: RefCell<Option<Capture>> = const { RefCell::new(None) };
}

#[derive(Default)]
struct Timing {
    count: u64,
    total_us: u64,
    max_us: u64,
}

struct Capture {
    start: Instant,
    next_sample: Instant,
    last_dm_end: Instant,
    stacks: HashMap<Vec<usize>, u64>,
    missed: u64,
    dropped: u64,
    truncated: u64,
    errors: u64,
    dropped_commands: u64,
    timings: BTreeMap<&'static str, Timing>,
    events: VecDeque<Value>,
    evicted: u64,
    tick: u64,
    trace_id: u64,
}

pub(crate) fn active() -> bool {
    CAPTURE_ACTIVE.with(Cell::get)
}

fn with_capture<R>(f: impl FnOnce(&mut Capture) -> R) -> Option<R> {
    CAPTURE.with(|slot| slot.borrow_mut().as_mut().map(f))
}

fn micros(d: Duration) -> u64 {
    d.as_micros().min(u64::MAX as u128) as u64
}

impl Capture {
    fn event(&mut self, mut event: Value) {
        if self.events.len() == MAX_EVENTS {
            self.events.pop_front();
            self.evicted += 1;
        }
        event["at_us"] = json!(micros(self.start.elapsed()));
        event["tick"] = json!(self.tick);
        self.events.push_back(event);
    }
}

pub(crate) fn set_tick(tick: u64) {
    with_capture(|capture| capture.tick = tick);
}

pub(crate) fn command_dropped() {
    with_capture(|capture| capture.dropped_commands += 1);
}

pub(crate) fn error() {
    with_capture(|capture| capture.errors += 1);
}

pub(crate) fn record(stage: &'static str, duration: Duration) {
    with_capture(|capture| {
        let us = micros(duration);
        let timing = capture.timings.entry(stage).or_default();
        timing.count += 1;
        timing.total_us += us;
        timing.max_us = timing.max_us.max(us);
        if duration >= SLOW {
            capture.event(json!({"kind": stage, "duration_us": us}));
        }
    });
}

pub(crate) struct Stage {
    name: &'static str,
    start: Instant,
}

pub(crate) fn stage(name: &'static str) -> Option<Stage> {
    active().then(|| Stage {
        name,
        start: Instant::now(),
    })
}

impl Drop for Stage {
    fn drop(&mut self) {
        record(self.name, self.start.elapsed());
    }
}

// Exclude idle time between DM roots. A delayed checkpoint records one sample
// and accounts for the elapsed intervals for which no stack was observed.
pub(crate) fn dm_root() {
    let now = Instant::now();
    with_capture(|capture| capture.next_sample += now - capture.last_dm_end);
}

pub(crate) fn dm_root_end() {
    with_capture(|capture| capture.last_dm_end = Instant::now());
}

fn sample(stack: &RefCell<Vec<usize>>, suspended_parents: &[usize]) {
    let now = Instant::now();
    with_capture(|capture| {
        if now < capture.next_sample {
            return;
        }
        capture.missed += micros(now - capture.next_sample) / micros(PERIOD);
        capture.next_sample = now + PERIOD;
        let stack = stack.borrow();
        let depth = stack.len() + suspended_parents.len();
        let path: Vec<_> = suspended_parents
            .iter()
            .chain(stack.iter())
            .skip(depth.saturating_sub(MAX_DEPTH))
            .copied()
            .collect();
        if path.is_empty() {
            capture.dropped += 1;
        } else if let Some(count) = capture.stacks.get_mut(&path) {
            *count += 1;
            capture.truncated += u64::from(depth > MAX_DEPTH);
        } else if capture.stacks.len() < MAX_STACKS {
            capture.stacks.insert(path, 1);
            capture.truncated += u64::from(depth > MAX_DEPTH);
        } else {
            capture.dropped += 1;
        }
    });
}

pub(crate) fn checkpoint(stack: &RefCell<Vec<usize>>) {
    sample(stack, &ExecCtx::current().parents.borrow());
}

pub(crate) fn checkpoint_return(stack: &RefCell<Vec<usize>>, root: bool) {
    let due = RETURNS.with(|counter| {
        let next = counter.get().wrapping_add(1);
        counter.set(next);
        next % 31 == 0
    });
    if root || due {
        checkpoint(stack);
    }
}

pub(crate) struct Parents {
    exec: std::rc::Rc<ExecCtx>,
    before: usize,
}

pub(crate) fn resume_parents(parents: impl Iterator<Item = usize>) -> Option<Parents> {
    active().then(|| {
        let exec = ExecCtx::current();
        let before = exec.parents.borrow().len();
        exec.parents.borrow_mut().extend(parents);
        Parents { exec, before }
    })
}

impl Drop for Parents {
    fn drop(&mut self) {
        self.exec.parents.borrow_mut().truncate(self.before);
    }
}

pub(crate) fn trace_enabled() -> bool {
    TRACE.with(Cell::get)
}

pub(crate) fn trace_start(path: &str, resume: bool, world_time: f64, src: Value) -> (u64, Instant) {
    let id = with_capture(|capture| {
        capture.trace_id += 1;
        let id = capture.trace_id;
        capture.event(json!({"kind": if resume {"resume"} else {"enter"},
            "slice": id, "proc": path, "world_time": world_time, "src": src}));
        id
    })
    .unwrap_or_default();
    (id, Instant::now())
}

pub(crate) fn trace_end(
    slice: (u64, Instant),
    kind: &str,
    path: &str,
    world_time: f64,
    src: Value,
) {
    with_capture(|capture| {
        capture.event(json!({"kind": kind, "slice": slice.0,
        "duration_us": micros(slice.1.elapsed()), "proc": path, "world_time": world_time, "src": src}))
    });
}

pub(crate) struct Control {
    flag: PathBuf,
    next_check: Instant,
    latched: bool,
    trace: bool,
    paths: Arc<[String]>,
    report: Option<JoinHandle<()>>,
}

impl Control {
    pub(crate) fn from_env(paths: &[String]) -> Option<Self> {
        let flag = PathBuf::from(std::env::var_os("RUSTYOND_CAPTURE_FLAG")?);
        eprintln!("[capture] watching {}", flag.display());
        Some(Self {
            flag,
            next_check: Instant::now(),
            latched: false,
            trace: std::env::var_os("RUSTYOND_CAPTURE_GAME_TRACE").is_some(),
            paths: Arc::from(paths),
            report: None,
        })
    }

    pub(crate) fn poll(&mut self, tick: u64) {
        let now = Instant::now();
        if now < self.next_check {
            return;
        }
        self.next_check = now + Duration::from_millis(250);
        if self
            .report
            .as_ref()
            .is_some_and(|report| report.is_finished())
        {
            self.wait_for_report();
        }
        match self.flag.try_exists() {
            Ok(false) => {
                self.latched = false;
                self.finish();
            }
            Ok(true) if !self.latched && self.report.is_none() => {
                self.latched = true;
                CAPTURE.with(|slot| {
                    *slot.borrow_mut() = Some(Capture {
                        start: now,
                        next_sample: now + PERIOD,
                        last_dm_end: now,
                        stacks: HashMap::new(),
                        missed: 0,
                        dropped: 0,
                        truncated: 0,
                        errors: 0,
                        dropped_commands: 0,
                        timings: BTreeMap::new(),
                        events: VecDeque::new(),
                        evicted: 0,
                        tick,
                        trace_id: 0,
                    })
                });
                RETURNS.with(|counter| counter.set(0));
                TRACE.with(|trace| trace.set(self.trace));
                CAPTURE_ACTIVE.with(|active| active.set(true));
                eprintln!("[capture] started at tick {tick}");
            }
            Ok(true) => {
                if with_capture(|capture| now - capture.start >= LIMIT) == Some(true) {
                    self.finish();
                }
            }
            Err(error) => eprintln!("[capture] cannot check {}: {error}", self.flag.display()),
        }
    }

    fn finish(&mut self) {
        CAPTURE_ACTIVE.with(|active| active.set(false));
        TRACE.with(|trace| trace.set(false));
        let Some(capture) = CAPTURE.with(|slot| slot.borrow_mut().take()) else {
            return;
        };
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let output = self.flag.with_extension(format!("{stamp}.html"));
        let paths = Arc::clone(&self.paths);
        let elapsed = capture.start.elapsed();
        match thread::Builder::new().name("rustyond-report".into()).spawn(
            move || {
                crate::crash_record::thread_role("profile-report");
                match write_report(&output, capture, &paths, elapsed) {
                    Ok(()) => eprintln!("[capture] saved {}", output.display()),
                    Err(error) => eprintln!("[capture] could not save {}: {error}", output.display()),
                }
            },
        ) {
            Ok(worker) => self.report = Some(worker),
            Err(error) => eprintln!("[capture] could not start report worker: {error}"),
        }
    }

    fn wait_for_report(&mut self) {
        if let Some(report) = self.report.take()
            && report.join().is_err()
        {
            eprintln!("[capture] report worker panicked");
        }
    }

    pub(crate) fn shutdown(mut self) {
        self.finish();
        self.wait_for_report();
    }
}

fn write_report(
    output: &PathBuf,
    capture: Capture,
    paths: &[String],
    elapsed: Duration,
) -> io::Result<()> {
    let timings: Vec<_> = capture.timings.iter().map(|(stage, timing)| json!({
        "stage": stage, "count": timing.count, "total_us": timing.total_us, "max_us": timing.max_us,
    })).collect();
    let mut stacks: Vec<_> = capture.stacks.into_iter().collect();
    stacks.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let stacks: Vec<_> = stacks
        .into_iter()
        .map(|(stack, count)| {
            let names: Vec<_> = stack
                .into_iter()
                .map(|id| paths.get(id).map_or("?", String::as_str))
                .collect();
            json!([names, count])
        })
        .collect();
    let data = json!({
        "elapsed_us": micros(elapsed), "period_us": micros(PERIOD),
        "missed": capture.missed, "dropped": capture.dropped, "truncated": capture.truncated,
        "frame_errors": capture.errors, "dropped_commands": capture.dropped_commands,
        "evicted_events": capture.evicted, "timings": timings, "stacks": stacks, "events": capture.events,
    });
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)?;
    file.write_all(include_bytes!("profiler.html"))?;
    // DM paths and trace data are untrusted HTML input.
    write!(
        file,
        "<script type=\"application/json\" id=\"capture\">{}</script>\n",
        data.to_string().replace('<', "\\u003c")
    )?;
    file.flush()
}
