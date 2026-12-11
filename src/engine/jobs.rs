//! Native jobs. Worker-owned data is Send. Slots, DM waiters and publication
//! are owned by the VM thread. Only the scheduler pump makes a result visible.
use super::bridge::{self, BridgeCx, BridgeEntry, BridgeOut, BridgeResult};
use crate::runtime::{Val, Vm};
use std::any::Any;
use std::cell::{Cell, RefCell};

pub(crate) mod frozen;
mod link_send;
pub(crate) use link_send::LinkWorkers;
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::Write;
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub(crate) struct JobHandle(pub u32);
#[repr(u8)]
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum JobStatus {
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}

pub(crate) trait GenCx: Sync {
    /// Optional stage measurements for offline generation tools.
    fn record_stage(&self, _stage: &'static str, _elapsed: Duration) {}
    fn cancelled(&self) -> bool;
    fn set_progress(&self, percent: u8);
    fn seed(&self) -> u64;
    fn par_for(&self, len: usize, chunk: usize, body: &(dyn Fn(usize, Range<usize>) + Sync));
}
pub(crate) struct NoCx(pub u64);
pub(crate) type JobOutput = Box<dyn Any + Send>;
pub(crate) type JobFn = Box<dyn FnOnce(&dyn GenCx) -> Result<JobOutput, String> + Send + 'static>;
pub(crate) struct JobSpec {
    pub system: &'static str,
    pub seed: u64,
    pub deadline_tick: Option<u64>,
    pub latency_ticks: Option<u32>,
    pub bytes_hint: usize,
    pub run: JobFn,
}

impl GenCx for NoCx {
    fn cancelled(&self) -> bool {
        false
    }
    fn set_progress(&self, _: u8) {}
    fn seed(&self) -> u64 {
        self.0
    }
    fn par_for(&self, len: usize, chunk: usize, body: &(dyn Fn(usize, Range<usize>) + Sync)) {
        for i in 0..len.div_ceil(chunk) {
            let start = i * chunk;
            body(i, start..start.saturating_add(chunk).min(len));
        }
    }
}

const BYTE_LIMIT: usize = 512 << 20;
#[derive(Clone, Copy)]
struct Limits {
    running: usize,
    queued: usize,
    hold: u64,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            running: 4,
            queued: 16,
            hold: 6000,
        }
    }
}

fn job_result(run: impl FnOnce() -> Result<JobOutput, String>) -> Result<JobOutput, String> {
    catch_unwind(AssertUnwindSafe(run)).unwrap_or_else(|p| {
        let msg = p
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| p.downcast_ref::<&str>().copied())
            .unwrap_or("unknown panic");
        Err(format!("job panicked: {msg}"))
    })
}

struct Finished {
    value: Result<JobOutput, String>,
    duration: Duration,
}
#[derive(Default)]
struct Signal {
    cancel: AtomicBool,
    started: AtomicBool,
    progress: AtomicU8,
    result: Mutex<Option<Finished>>,
    finished: Condvar,
}
struct Work {
    seq: u64,
    spec: JobSpec,
    signal: Arc<Signal>,
}

/// A short-lived borrowed chunk loop can be helped by the same workers that run
/// jobs. Every caller participates in its own loop, even if all workers nest.
struct Chunks<'a> {
    next: AtomicUsize,
    count: usize,
    len: usize,
    size: usize,
    body: &'a (dyn Fn(usize, Range<usize>) + Sync),
    panic: Mutex<Option<Box<dyn Any + Send>>>,
}
impl Chunks<'_> {
    fn run_chunk(&self, i: usize) {
        let start = i * self.size;
        if let Err(panic) = catch_unwind(AssertUnwindSafe(|| {
            (self.body)(i, start..start.saturating_add(self.size).min(self.len))
        })) {
            self.next.store(self.count, Ordering::Relaxed);
            self.panic.lock().unwrap().get_or_insert(panic);
        }
    }
    fn help(&self) {
        while let Ok(i) = self
            .next
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |i| {
                (i < self.count).then(|| i + 1)
            })
        {
            self.run_chunk(i);
        }
    }
}

/// Only the address crosses the queue. The submitting scope revokes it under
/// the write lock (waiting for all active readers) before its stack may unwind.
struct Loan(RwLock<Option<usize>>);
impl Loan {
    fn help(&self) {
        let guard = self.0.read().unwrap();
        if let Some(address) = *guard {
            // SAFETY: LoanGuard keeps this Sync Chunks alive until every reader
            // has left. Helpers arriving after revocation see None.
            unsafe { (&*(address as *const Chunks<'_>)).help() }
        }
    }
}
struct LoanGuard<'a> {
    loan: Arc<Loan>,
    pool: &'a Pool,
    lane: Lane,
    _chunks: &'a Chunks<'a>,
}
impl Drop for LoanGuard<'_> {
    fn drop(&mut self) {
        // Revoke before any fallible queue operation, including during unwind.
        *self.loan.0.write().unwrap_or_else(|e| e.into_inner()) = None;
        // A Drop must not panic: a poisoned lock still guards a consistent queue
        // (every writer leaves it whole), so take it rather than abort the process.
        self.pool
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .helpers(self.lane)
            .retain(|x| !Arc::ptr_eq(x, &self.loan));
    }
}
#[derive(Default)]
struct Queue {
    jobs: Vec<Work>,
    helpers: VecDeque<Arc<Loan>>,
    window_helpers: VecDeque<Arc<Loan>>,
    drops: VecDeque<Box<dyn Any + Send>>,
    window_open: bool,
    running: HashMap<&'static str, usize>,
    limits: HashMap<&'static str, Limits>,
    stop: bool,
    purge_epoch: u64,
    purged_workers: usize,
    purge_started: Option<Instant>,
    purge_slots_before: usize,
    purge_slots_after: usize,
    purge_private_before: Option<u64>,
}
struct Pool {
    count: usize,
    queue: Mutex<Queue>,
    ready: Condvar,
    next_pump: AtomicU64,
}
impl Pool {
    fn schedule(&self, tick: u64) {
        self.next_pump.fetch_min(tick, Ordering::Release);
    }

    fn worker(&self) {
        let mut q = self.queue.lock().unwrap();
        let mut purged_epoch = 0;
        loop {
            if q.stop {
                break;
            }
            if let Some(helper) = q.window_helpers.pop_front() {
                drop(q);
                helper.help();
            } else if q.window_open {
                q = self.ready.wait(q).unwrap();
                continue;
            } else if let Some(helper) = q.helpers.pop_front() {
                drop(q);
                helper.help();
            } else if let Some(index) = q
                .jobs
                .iter()
                .enumerate()
                .filter(|(_, w)| {
                    q.running.get(w.spec.system).copied().unwrap_or(0)
                        < q.limits
                            .get(w.spec.system)
                            .copied()
                            .unwrap_or_default()
                            .running
                            .max(1) // drain admitted work if the system disables new submissions
                })
                .min_by_key(|(_, w)| (w.spec.deadline_tick.unwrap_or(u64::MAX), w.seq))
                .map(|(i, _)| i)
            {
                let work = q.jobs.swap_remove(index);
                let system = work.spec.system;
                *q.running.entry(system).or_default() += 1;
                work.signal.started.store(true, Ordering::Release);
                drop(q);
                self.run(work, true);
            } else if let Some(garbage) = q.drops.pop_front() {
                drop(q);
                drop(garbage);
            } else if purged_epoch != q.purge_epoch {
                // Only collect at an idle boundary, never while a worker owns
                // a live frozen window, work item, or result producer.
                purged_epoch = q.purge_epoch;
                let diagnostic = q.purge_started.is_some();
                drop(q);
                let slots_before = diagnostic.then(bridge::allocator::page_slot_capacity);
                bridge::allocator::collect_thread();
                let slots_after = diagnostic.then(bridge::allocator::page_slot_capacity);
                q = self.queue.lock().unwrap();
                if q.purge_epoch == purged_epoch {
                    q.purged_workers += 1;
                    if let (Some(before), Some(after)) = (slots_before, slots_after) {
                        q.purge_slots_before += before;
                        q.purge_slots_after += after;
                    }
                    if q.purged_workers == self.count && let Some(start) = q.purge_started.take() {
                        let private_before = q.purge_private_before;
                        let slots_before = q.purge_slots_before;
                        let slots_after = q.purge_slots_after;
                        drop(q);
                        eprintln!("[allocator-workers] {}", serde_json::json!({
                            "epoch": purged_epoch, "workers": self.count,
                            "elapsed_ms": start.elapsed().as_secs_f64() * 1000.,
                            "private_before": private_before, "private_after": crate::runtime::progress::process_memory().1,
                            "slot_capacity_before": slots_before, "slot_capacity_after": slots_after,
                        }));
                        q = self.queue.lock().unwrap();
                    }
                }
                continue;
            } else {
                q = self.ready.wait(q).unwrap();
                continue;
            }
            q = self.queue.lock().unwrap();
        }
    }

    fn run(&self, work: Work, threaded: bool) {
        let signal = work.signal;
        let cx = WorkerCx {
            lane: Lane::Background,
            pool: self,
            signal: &signal,
            seed: work.spec.seed,
        };
        let start = Instant::now();
        let result = job_result(|| (work.spec.run)(&cx));
        if threaded {
            let mut q = self.queue.lock().unwrap();
            *q.running.get_mut(work.spec.system).unwrap() -= 1;
            self.ready.notify_all();
        }
        self.finish(
            &signal,
            Finished {
                value: result,
                duration: start.elapsed(),
            },
        );
    }

    fn finish(&self, signal: &Signal, result: Finished) {
        *signal.result.lock().unwrap() = Some(result);
        self.schedule(0);
        signal.finished.notify_all();
    }
    fn cancel(&self, seq: u64, signal: &Signal) {
        signal.cancel.store(true, Ordering::Release);
        let mut q = self.queue.lock().unwrap();
        if let Some(i) = q.jobs.iter().position(|w| w.seq == seq) {
            let unused = q.jobs.swap_remove(i);
            drop(q);
            drop(unused);
            self.finish(
                signal,
                Finished {
                    value: Err("cancelled".into()),
                    duration: Duration::ZERO,
                },
            );
        }
    }
}

struct WorkerCx<'a> {
    lane: Lane,
    pool: &'a Pool,
    signal: &'a Signal,
    seed: u64,
}
impl GenCx for WorkerCx<'_> {
    fn cancelled(&self) -> bool {
        self.signal.cancel.load(Ordering::Acquire)
    }
    fn set_progress(&self, p: u8) {
        self.signal
            .progress
            .fetch_max(p.min(100), Ordering::Relaxed);
    }
    fn seed(&self) -> u64 {
        self.seed
    }
    fn par_for(&self, len: usize, chunk: usize, body: &(dyn Fn(usize, Range<usize>) + Sync)) {
        self.pool.par_for(self.lane, len, chunk, body);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lane {
    Background,
    Window,
}

impl Queue {
    fn helpers(&mut self, lane: Lane) -> &mut VecDeque<Arc<Loan>> {
        match lane {
            Lane::Window => &mut self.window_helpers,
            Lane::Background => &mut self.helpers,
        }
    }
}

impl Pool {
    fn par_for(
        &self,
        lane: Lane,
        len: usize,
        chunk: usize,
        body: &(dyn Fn(usize, Range<usize>) + Sync),
    ) {
        // An open window has the VM thread in addition to the pool workers.
        let participants = self.count + usize::from(lane == Lane::Window);
        let count = len.div_ceil(chunk);
        if participants <= 1 || count <= 1 {
            return NoCx(0).par_for(len, chunk, body);
        }
        let chunks = Chunks {
            // Reserve the first window chunk for the caller, including the VM.
            next: AtomicUsize::new(usize::from(lane == Lane::Window)),
            count,
            len,
            size: chunk,
            body,
            panic: Mutex::default(),
        };
        let guard = LoanGuard {
            loan: Arc::new(Loan(RwLock::new(Some(&chunks as *const _ as usize)))),
            pool: self,
            lane,
            _chunks: &chunks,
        };
        {
            let mut q = self.queue.lock().unwrap();
            q.helpers(lane)
                .extend((1..participants.min(count)).map(|_| guard.loan.clone()));
            self.ready.notify_all();
        }
        if lane == Lane::Window {
            chunks.run_chunk(0);
        }
        chunks.help();
        drop(guard);
        if let Some(panic) = chunks.panic.into_inner().unwrap() {
            resume_unwind(panic);
        }
    }
}

struct Job {
    handle: JobHandle,
    seq: u64,
    system: &'static str,
    tick: u64,
    due: Option<u64>,
    hold: u64,
    expires: Option<u64>,
    bytes: usize,
    signal: Arc<Signal>,
    status: JobStatus,
    lane: Lane,
    freed: bool,
    waiters: usize,
    error: Option<String>,
    output: Option<Rc<JobOutput>>,
    trace: Trace,
}
#[derive(Clone, Copy)]
struct Trace {
    input: u64,
    output: Option<u64>,
    output_hash: fn(&dyn Any) -> Option<u64>,
}
impl Job {
    fn pending(&self) -> bool {
        self.status == JobStatus::Queued
    }
    fn visible_status(&self) -> JobStatus {
        if self.pending() && (self.due.is_some() || self.signal.started.load(Ordering::Acquire)) {
            JobStatus::Running
        } else {
            self.status
        }
    }
    fn event(&self, now: u64, kind: &'static str) -> Event {
        Event {
            tick: now,
            handle: self.handle,
            system: self.system,
            kind,
            status: self.status,
            age: now.saturating_sub(self.tick),
            trace: self.trace,
        }
    }
}
struct Event {
    tick: u64,
    handle: JobHandle,
    system: &'static str,
    kind: &'static str,
    status: JobStatus,
    age: u64,
    trace: Trace,
}

#[derive(Default)]
struct Table {
    // Ordered by submission, independent of physical completion or slot reuse.
    jobs: std::collections::BTreeMap<u64, Job>,
    slots: Vec<(u8, Option<u64>)>,
    vacant: Vec<u16>,
    seq: u64,
    reserved: usize,
    worker_time: Duration,
}
impl Table {
    fn allocate(&mut self) -> Option<(JobHandle, u64)> {
        let slot = match self.vacant.pop() {
            Some(i) => i,
            None => {
                let i = u16::try_from(self.slots.len()).ok()?;
                self.slots.push((1, None));
                i
            }
        };
        self.seq = self.seq.checked_add(1).expect("job sequence exhausted");
        let (generation, seq) = &mut self.slots[slot as usize];
        *seq = Some(self.seq);
        Some((
            JobHandle((u32::from(*generation) << 16) | u32::from(slot)),
            self.seq,
        ))
    }
    fn seq(&self, h: JobHandle) -> Result<u64, String> {
        self.slots
            .get((h.0 as u16) as usize)
            .filter(|(generation, _)| u32::from(*generation) == h.0 >> 16)
            .and_then(|(_, seq)| *seq)
            .filter(|seq| !self.jobs[seq].freed)
            .ok_or_else(|| format!("stale job handle {}", h.0))
    }
    fn get(&self, h: JobHandle) -> Result<&Job, String> {
        Ok(&self.jobs[&self.seq(h)?])
    }
    fn get_mut(&mut self, h: JobHandle) -> Result<&mut Job, String> {
        let seq = self.seq(h)?;
        Ok(self.jobs.get_mut(&seq).unwrap())
    }
    fn remove(&mut self, seq: u64) {
        let job = self.jobs.remove(&seq).unwrap();
        self.reserved -= job.bytes;
        let i = job.handle.0 as u16;
        let (generation, owner) = &mut self.slots[i as usize];
        *owner = None;
        // Retire rather than allowing an old DM handle to alias a new job.
        if let Some(next) = generation.checked_add(1) {
            *generation = next;
            self.vacant.push(i);
        }
    }
}

/// Stable FNV-1a on canonical bytes; never hash an address or an Any type id.
pub(super) fn digest(bytes: impl IntoIterator<Item = u8>) -> u64 {
    bytes.into_iter().fold(0xcbf29ce484222325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
    })
}
fn standard_hash(output: &dyn Any) -> Option<u64> {
    if let Some(seed) = output.downcast_ref::<u64>() {
        Some(digest(seed.to_le_bytes()))
    } else if let Some(bytes) = output.downcast_ref::<Vec<u8>>() {
        Some(digest(bytes.iter().copied()))
    } else {
        output.downcast_ref::<String>().map(|s| digest(s.bytes()))
    }
}

pub(crate) struct JobSystem {
    pool: Arc<Pool>,
    threads: Vec<JoinHandle<()>>,
    table: RefCell<Table>,
    frozen: RefCell<Vec<frozen::FrozenWork>>,
    frozen_pending: Cell<bool>,
    held_levels: RefCell<HashMap<JobHandle, usize>>,
    latency: Option<u32>,
    log: RefCell<Option<File>>,
}
impl JobSystem {
    pub(crate) fn defer_drop<T: Send + 'static>(&self, value: T) {
        if self.pool.count == 0 {
            drop(value);
            return;
        }
        let boxed: Box<dyn Any + Send> = Box::new(value);
        let mut queue = self.pool.queue.lock().unwrap();
        if queue.drops.len() >= 256 {
            drop(queue);
            drop(boxed);
            return;
        }
        queue.drops.push_back(boxed);
        self.pool.ready.notify_one();
    }

    pub(crate) fn request_allocator_collection(&self, diagnostic: bool) {
        if self.threads.is_empty() { return; }
        let mut queue = self.pool.queue.lock().unwrap();
        queue.purge_epoch = queue.purge_epoch.wrapping_add(1);
        queue.purged_workers = 0;
        queue.purge_slots_before = 0;
        queue.purge_slots_after = 0;
        queue.purge_private_before = diagnostic.then(crate::runtime::progress::process_memory).and_then(|m| m.1);
        queue.purge_started = diagnostic.then(Instant::now);
        self.pool.ready.notify_all();
    }

    pub(crate) fn new(workers: usize) -> Self {
        let latency = std::env::var("RUSTYOND_JOB_LATENCY").ok().map(|v| {
            v.parse()
                .expect("RUSTYOND_JOB_LATENCY requires a nonnegative tick count")
        });
        let log = std::env::var_os("RUSTYOND_JOB_LOG")
            .map(|path| File::create(path).expect("open RUSTYOND_JOB_LOG"));
        let mut jobs = Self {
            pool: Arc::new(Pool {
                count: workers,
                queue: Mutex::default(),
                ready: Condvar::new(),
                next_pump: AtomicU64::new(u64::MAX),
            }),
            threads: Vec::new(),
            table: RefCell::default(),
            frozen: RefCell::default(),
            frozen_pending: Cell::new(false),
            held_levels: RefCell::default(),
            latency,
            log: RefCell::new(log),
        };
        for i in 0..workers {
            let pool = jobs.pool.clone();
            jobs.threads.push(
                thread::Builder::new()
                    .name(format!("rustyond-job-{i}"))
                    .spawn(move || {
                        crate::crash_record::thread_role("job-worker");
                        pool.worker()
                    })
                    .expect("spawn job worker"),
            );
        }
        jobs
    }
    pub(crate) fn set_limits(
        &self,
        system: &'static str,
        running: usize,
        queued: usize,
        hold_ticks: u64,
    ) {
        self.pool.queue.lock().unwrap().limits.insert(
            system,
            Limits {
                running,
                queued,
                hold: hold_ticks,
            },
        );
        self.pool.ready.notify_all();
    }
    pub(crate) fn submit(&self, now_tick: u64, spec: JobSpec) -> Option<JobHandle> {
        let input = digest(spec.system.bytes().chain(spec.seed.to_le_bytes()));
        self.submit_traced(now_tick, spec, input, standard_hash)
    }
    /// A system with opaque captured inputs or a custom result supplies its domain hashes here.
    pub(crate) fn submit_traced(
        &self,
        now: u64,
        spec: JobSpec,
        input: u64,
        output_hash: fn(&dyn Any) -> Option<u64>,
    ) -> Option<JobHandle> {
        let (handle, seq, signal) = self.reserve(
            now,
            spec.system,
            spec.bytes_hint,
            spec.latency_ticks,
            Lane::Background,
            Trace {
                input,
                output: None,
                output_hash,
            },
        )?;
        let work = Work { seq, spec, signal };
        if self.pool.count == 0 {
            work.signal.started.store(true, Ordering::Release);
            self.pool.run(work, false);
        } else {
            self.pool.queue.lock().unwrap().jobs.push(work);
            self.pool.ready.notify_one();
        }
        Some(handle)
    }

    fn reserve(
        &self,
        now: u64,
        system: &'static str,
        bytes: usize,
        latency: Option<u32>,
        lane: Lane,
        trace: Trace,
    ) -> Option<(JobHandle, u64, Arc<Signal>)> {
        let mut t = self.table.borrow_mut();
        let limits = self
            .pool
            .queue
            .lock()
            .unwrap()
            .limits
            .get(system)
            .copied()
            .unwrap_or_default();
        let outstanding = t
            .jobs
            .values()
            .filter(|j| j.pending() && j.system == system)
            .count();
        if limits.running == 0
            || outstanding >= limits.running.saturating_add(limits.queued)
            || bytes > BYTE_LIMIT - t.reserved
        {
            return None;
        }
        let (handle, seq) = t.allocate()?;
        let signal = Arc::new(Signal::default());
        let due = latency
            .or(self.latency)
            .map(|l| now.saturating_add(u64::from(l)));
        let job = Job {
            handle,
            seq,
            system,
            tick: now,
            due,
            hold: limits.hold,
            bytes,
            expires: None,
            signal: signal.clone(),
            status: JobStatus::Queued,
            lane,
            freed: false,
            waiters: 0,
            error: None,
            output: None,
            trace,
        };
        self.log(job.event(now, "submit"));
        t.reserved += job.bytes;
        t.jobs.insert(seq, job);
        if let Some(tick) = due {
            self.pool.schedule(tick);
        }
        Some((handle, seq, signal))
    }

    pub(crate) fn status(&self, h: JobHandle) -> Result<JobStatus, String> {
        Ok(self.table.borrow().get(h)?.visible_status())
    }
    pub(crate) fn progress(&self, h: JobHandle) -> Result<u8, String> {
        let t = self.table.borrow();
        let j = t.get(h)?;
        Ok(match j.status {
            JobStatus::Done => 100,
            _ if j.due.is_some() => 0, // Worker timing must not leak into a replay.
            _ => j.signal.progress.load(Ordering::Relaxed),
        })
    }
    pub(crate) fn error(&self, h: JobHandle) -> Result<Option<String>, String> {
        Ok(self.table.borrow().get(h)?.error.clone())
    }
    pub(crate) fn cancel(&self, h: JobHandle) -> Result<bool, String> {
        let t = self.table.borrow();
        let j = t.get(h)?;
        if !j.pending() || j.signal.cancel.load(Ordering::Acquire) {
            return Ok(false);
        }
        self.cancel_work(j);
        Ok(true)
    }
    pub(crate) fn hold_level(&self, h: JobHandle) {
        self.table.borrow_mut().get_mut(h).expect("admitted level job").expires = None;
        *self.held_levels.borrow_mut().entry(h).or_default() += 1;
    }
    pub(crate) fn unhold_level(&self, h: JobHandle, now: u64) {
        let released = {
            let mut held = self.held_levels.borrow_mut();
            match held.get_mut(&h) {
                Some(count) if *count > 1 => {
                    *count -= 1;
                    false
                }
                Some(_) => {
                    held.remove(&h);
                    true
                }
                None => false,
            }
        };
        if released {
            let mut table = self.table.borrow_mut();
            if let Ok(job) = table.get_mut(h) {
                let end = now.saturating_add(job.hold.max(1));
                job.expires = Some(end);
                self.pool.schedule(end);
            }
        }
    }
    pub(crate) fn free(&self, h: JobHandle) -> Result<(), String> {
        if self.held_levels.borrow().contains_key(&h) {
            return Err("job owns an active level band operation".into());
        }

        let mut t = self.table.borrow_mut();
        let j = t.get_mut(h)?;
        if j.pending() {
            j.freed = true;
            self.cancel_work(j);
        } else {
            let seq = j.seq;
            t.remove(seq);
        }
        Ok(())
    }
    pub(crate) fn with_output<T: 'static, R>(
        &self,
        h: JobHandle,
        f: impl FnOnce(&T) -> R,
    ) -> Result<R, String> {
        let output = self
            .table
            .borrow()
            .get(h)?
            .output
            .clone()
            .ok_or("job has no available output")?;
        Ok(f(output
            .downcast_ref()
            .ok_or("job output type mismatch")?))
    }
    pub(crate) fn take_output<T: 'static>(&self, h: JobHandle) -> Result<Box<T>, String> {
        let mut t = self.table.borrow_mut();
        let j = t.get_mut(h)?;
        let output = j.output.as_ref().ok_or("job has no available output")?;
        if !output.is::<T>() {
            return Err("job output type mismatch".into());
        }
        if Rc::strong_count(output) != 1 {
            return Err("job output is borrowed".into());
        }
        let value = Rc::try_unwrap(j.output.take().unwrap())
            .ok()
            .unwrap()
            .downcast()
            .ok()
            .unwrap();
        t.reserved -= std::mem::take(&mut j.bytes);
        Ok(value)
    }
    pub(super) fn mark_wait(&self, h: JobHandle) {
        self.table
            .borrow_mut()
            .get_mut(h)
            .expect("wait on validated job")
            .waiters += 1;
    }
    pub(crate) fn record_commit(&self, now: u64, h: JobHandle) -> Result<(), String> {
        self.log(self.table.borrow().get(h)?.event(now, "commit"));
        Ok(())
    }
    fn log(&self, e: Event) {
        let mut log = self.log.borrow_mut();
        if let Some(file) = log.as_mut() {
            let hash = e
                .trace
                .output
                .map(|h| format!("{h:016x}"))
                .unwrap_or_else(|| "-".into());
            if let Err(err) = writeln!(
                file,
                "{}\t{}\t{}\t{}\t{:016x}\t{}\t{}\t{}",
                e.tick, e.handle.0, e.system, e.kind, e.trace.input, hash, e.status as u8, e.age
            ) {
                eprintln!("rustdream: disabling job log after write error: {err}");
                *log = None;
            }
        }
    }

    fn collect(&self, now: u64) -> Vec<Event> {
        self.pool.next_pump.swap(u64::MAX, Ordering::AcqRel);
        let mut t = self.table.borrow_mut();
        let mut wakes = Vec::new();
        let mut remove = Vec::new();
        let mut released = 0;
        let mut elapsed = Duration::ZERO;
        for j in t.jobs.values_mut() {
            if j.pending() {
                if j.due.is_some_and(|due| now < due) {
                    self.pool.schedule(j.due.unwrap());
                    continue;
                }
                let mut result = j.signal.result.lock().unwrap();
                // A drain can precede the boundary that runs a frozen job.
                if j.due.is_some() && j.lane == Lane::Background {
                    result = j
                        .signal
                        .finished
                        .wait_while(result, |r| r.is_none())
                        .unwrap();
                }
                let Some(done) = result.take() else { continue };
                drop(result);
                elapsed += done.duration;
                if j.signal.cancel.load(Ordering::Acquire) {
                    self.defer_drop(done.value);
                    j.status = JobStatus::Cancelled;
                    j.error = Some("cancelled".into());
                } else {
                    match done.value {
                        Ok(out) => {
                            if self.log.borrow().is_some() {
                                j.trace.output = (j.trace.output_hash)(out.as_ref());
                            }
                            j.output = Some(Rc::new(out));
                            j.status = JobStatus::Done;
                        }
                        Err(err) => {
                            j.status = JobStatus::Failed;
                            j.error = Some(err);
                        }
                    }
                }
                if j.output.is_none() {
                    released += std::mem::take(&mut j.bytes);
                }
                self.log(j.event(now, "complete"));
                for _ in 0..j.waiters {
                    wakes.push(j.event(now, "wake"));
                }
                // A completed result remains available to all resumed waiters this tick.
                j.expires = Some(now.saturating_add(j.hold.max(1)));
            }
            if j.freed || j.expires.is_some_and(|end| now >= end) {
                if !j.freed && j.output.is_some() {
                    eprintln!(
                        "rustdream: expired unconsumed {} job {}",
                        j.system, j.handle.0
                    );
                    self.log(j.event(now, "expire"));
                }
                remove.push(j.seq);
            } else if let Some(end) = j.expires {
                self.pool.schedule(end);
            }
        }
        t.reserved -= released;
        t.worker_time += elapsed;
        for seq in remove {
            t.remove(seq);
        }
        wakes
    }
    pub(crate) fn pump(&self, vm: &Vm) {
        // The scheduler has returned from native callbacks and has not taken
        // any runnable continuation out of the world's root inventory yet.
        vm.collect_tick();
        let now = vm.now.get();
        if self.pool.next_pump.load(Ordering::Acquire) > now {
            return;
        }
        let _timer = crate::serve_samples::WireStage::JobCollection.time();
        for event in self.collect(now) {
            let (h, status) = (event.handle, event.status);
            self.log(event);
            super::park::resume(vm, h, Val::num(status as u8 as f32));
        }
    }
    pub(crate) fn stats(&self) -> Vec<(&'static str, f64)> {
        let t = self.table.borrow();
        let q = self.pool.queue.lock().unwrap();
        let held: usize = t
            .jobs
            .values()
            .filter(|j| j.output.is_some())
            .map(|j| j.bytes)
            .sum();
        vec![
            ("workers", self.pool.count as f64),
            ("queued", (q.jobs.len() + self.frozen.borrow().len()) as f64),
            ("running", q.running.values().sum::<usize>() as f64),
            ("bytes_held", held as f64),
            ("bytes_reserved", t.reserved as f64),
            ("byte_limit", BYTE_LIMIT as f64),
            ("worker_ms", t.worker_time.as_secs_f64() * 1000.0),
        ]
    }
}
impl Drop for JobSystem {
    fn drop(&mut self) {
        for j in self.table.get_mut().jobs.values() {
            j.signal.cancel.store(true, Ordering::Release);
        }
        let pending_drops = {
            let mut q = self.pool.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.stop = true;
            q.jobs.clear();
            let drops = std::mem::take(&mut q.drops);
            self.pool.ready.notify_all();
            drops
        };
        drop(pending_drops);
        for worker in self.threads.drain(..) {
            let _ = worker.join();
        }
    }
}

pub(super) fn handle(cx: &BridgeCx, args: &[Val]) -> Result<JobHandle, String> {
    let id = bridge::arg_int(cx, args, 0)?;
    if !(1..1 << 24).contains(&id) {
        return Err(format!("invalid job handle {id}"));
    }
    Ok(JobHandle(id as u32))
}
fn job_call(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let h = handle(cx, args)?;
    let jobs = &cx.vm.engine.jobs;
    let value = match cx.func {
        "rd_job_poll" | "rd_job_wait" => {
            let status = jobs.status(h)?;
            if cx.func == "rd_job_wait" && matches!(status, JobStatus::Queued | JobStatus::Running)
            {
                return Ok(BridgeOut::Wait(h));
            }
            Val::num(status as u8 as f32)
        }
        "rd_job_progress" => Val::num(jobs.progress(h)? as f32),
        "rd_job_error" => jobs
            .error(h)?
            .map_or_else(Val::null, |s| bridge::make_text(cx, &s)),
        "rd_job_cancel" => Val::num(u8::from(jobs.cancel(h)?) as f32),
        "rd_job_free" => {
            jobs.free(h)?;
            Val::null()
        }
        _ => unreachable!(),
    };
    Ok(BridgeOut::Value(value))
}
#[cfg(feature = "vm-counters")]
fn vm_counters(cx: &BridgeCx, _: &[Val]) -> BridgeResult {
    // Returning JSON text keeps cumulative u64 values exact across DM's f32 ABI.
    let value = crate::vm_counters::snapshot()
        .map_or_else(Val::null, |json| bridge::make_text(cx, &json));
    Ok(BridgeOut::Value(value))
}
fn stats(cx: &BridgeCx, _: &[Val]) -> BridgeResult {
    let pairs: Vec<_> = cx
        .vm
        .engine
        .jobs
        .stats()
        .into_iter()
        .chain(super::metrics::snapshot())
        .map(|(k, v)| (k, bridge::make_num(v)))
        .collect();
    Ok(BridgeOut::Value(bridge::make_assoc(cx, &pairs)))
}
fn test_job(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let ms = bridge::arg_int(cx, args, 0)?;
    let fail = bridge::arg_int(cx, args, 1)? != 0;
    if !(0..=60_000).contains(&ms) {
        return Err("milliseconds must be in 0..60000".into());
    }
    let seed = digest(ms.to_le_bytes().into_iter().chain([u8::from(fail)]));
    let spec = JobSpec {
        system: "job",
        seed,
        bytes_hint: 8,
        deadline_tick: None,
        latency_ticks: None,
        run: Box::new(move |cx| {
            // The fixture also exercises cooperative cancellation during long sleeps.
            let mut left = ms;
            while left > 0 && !cx.cancelled() {
                let step = left.min(5);
                thread::sleep(Duration::from_millis(step as u64));
                left -= step;
                cx.set_progress(((ms - left) * 100 / ms) as u8);
            }
            if fail {
                Err("test job failed".into())
            } else {
                Ok(Box::new(cx.seed()))
            }
        }),
    };
    let h = cx.vm.engine.jobs.submit(cx.vm.now.get(), spec);
    Ok(BridgeOut::Value(Val::num(h.map_or(0, |h| h.0) as f32)))
}
const fn entry(name: &'static str, args: u8, call: bridge::BridgeFn) -> BridgeEntry {
    BridgeEntry {
        name,
        system: "job",
        min_args: args,
        max_args: args,
        call,
    }
}
pub(crate) fn bridge_entries() -> &'static [BridgeEntry] {
    static ENTRIES: &[BridgeEntry] = &[
        entry("rd_job_poll", 1, job_call),
        entry("rd_job_wait", 1, job_call),
        entry("rd_job_progress", 1, job_call),
        entry("rd_job_error", 1, job_call),
        entry("rd_job_cancel", 1, job_call),
        entry("rd_job_free", 1, job_call),
        entry("rd_stats", 0, stats),
        #[cfg(feature = "vm-counters")]
        entry("rd_vm_counters", 0, vm_counters),
        entry("rd_test_job", 2, test_job),
    ];
    if std::env::var("RUSTYOND_BRIDGE_TEST").as_deref() == Ok("1") {
        ENTRIES
    } else {
        &ENTRIES[..ENTRIES.len() - 1]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn spec(f: impl FnOnce(&dyn GenCx) -> Result<JobOutput, String> + Send + 'static) -> JobSpec {
        JobSpec {
            system: "test",
            seed: 37,
            deadline_tick: None,
            latency_ticks: Some(2),
            bytes_hint: 8,
            run: Box::new(f),
        }
    }
    fn simple() -> JobSpec {
        spec(|cx| Ok(Box::new(cx.seed())))
    }

    #[test]
    fn wake_order_is_submission_order_even_when_second_finishes_first() {
        let jobs = JobSystem::new(2);
        let (tx, rx) = mpsc::channel();
        let a = jobs
            .submit(
                5,
                spec(move |_| {
                    rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    Ok(Box::new(1u64))
                }),
            )
            .unwrap();
        let b = jobs.submit(5, simple()).unwrap();
        let signal = jobs.table.borrow().get(b).unwrap().signal.clone();
        let (result, _) = signal
            .finished
            .wait_timeout_while(signal.result.lock().unwrap(), Duration::from_secs(5), |r| {
                r.is_none()
            })
            .unwrap();
        assert!(result.is_some());
        drop(result);
        jobs.mark_wait(b);
        jobs.mark_wait(a);
        assert!(jobs.collect(6).is_empty());
        tx.send(()).unwrap();
        let wakes = jobs.collect(7);
        assert_eq!(
            wakes
                .iter()
                .map(|e| (e.handle, e.status, e.tick))
                .collect::<Vec<_>>(),
            [(a, JobStatus::Done, 7), (b, JobStatus::Done, 7)]
        );
    }

    #[test]
    fn cancellation_discards_finished_output_before_publication() {
        struct CountDrop(Arc<AtomicUsize>);
        impl Drop for CountDrop {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let jobs = JobSystem::new(0);
        let freed = Arc::new(AtomicUsize::new(0));
        let marker = CountDrop(freed.clone());
        let h = jobs.submit(0, spec(move |_| Ok(Box::new(marker)))).unwrap();
        assert!(jobs.cancel(h).unwrap());
        assert!(!jobs.cancel(h).unwrap());
        jobs.collect(2);
        assert_eq!(jobs.status(h), Ok(JobStatus::Cancelled));
        assert!(jobs.take_output::<CountDrop>(h).is_err());
        assert_eq!(freed.load(Ordering::Relaxed), 1);
        assert_eq!(jobs.table.borrow().reserved, 0);
    }

    #[test]
    fn panics_and_chunk_panics_leave_workers_available() {
        let jobs = JobSystem::new(2);
        for body in [
            spec(|_| panic!("whole job")),
            spec(|cx| {
                cx.par_for(61, 2, &|i, _| {
                    if i == 3 {
                        panic!("chunk job")
                    }
                });
                Ok(Box::new(()))
            }),
        ] {
            let h = jobs.submit(0, body).unwrap();
            jobs.collect(2);
            assert_eq!(jobs.status(h), Ok(JobStatus::Failed));
            assert!(jobs.error(h).unwrap().unwrap().contains("job panicked"));
        }
        let h = jobs.submit(3, simple()).unwrap();
        jobs.collect(5);
        assert_eq!(*jobs.take_output::<u64>(h).unwrap(), 37);
    }

    #[test]
    fn limits_and_expiry_bound_slots_and_bytes() {
        let jobs = JobSystem::new(0);
        jobs.set_limits("test", 1, 1, 3);
        let first = jobs.submit(0, simple()).unwrap();
        let second = jobs.submit(0, simple()).unwrap();
        assert!(jobs.submit(0, simple()).is_none());
        jobs.collect(2);
        assert!(
            jobs.submit(
                2,
                JobSpec {
                    bytes_hint: BYTE_LIMIT,
                    ..simple()
                }
            )
            .is_none()
        );
        assert!(jobs.take_output::<u32>(first).is_err());
        assert_eq!(
            jobs.with_output(first, |s: &u64| {
                assert!(jobs.take_output::<u64>(first).is_err());
                *s
            }),
            Ok(37)
        );
        assert_eq!(*jobs.take_output::<u64>(first).unwrap(), 37);
        assert!(jobs.take_output::<u64>(first).is_err());
        jobs.free(first).unwrap();
        let next = jobs.submit(2, simple()).unwrap();
        assert_ne!(next, first);
        assert!(jobs.cancel(first).is_err());
        jobs.collect(5);
        assert!(jobs.status(second).is_err());
        assert_eq!(jobs.status(next), Ok(JobStatus::Done));
        assert_eq!(jobs.table.borrow().reserved, 8);
    }

    #[test]
    fn free_pending_wakes_waiters_and_slot_generation_never_wraps() {
        let jobs = JobSystem::new(0);
        let mut seen = std::collections::HashSet::new();
        for tick in 0..260 {
            let h = jobs.submit(tick, simple()).unwrap();
            assert!((1..1 << 24).contains(&h.0) && seen.insert(h));
            jobs.mark_wait(h);
            jobs.free(h).unwrap();
            assert!(jobs.status(h).is_err());
            let events = jobs.collect(tick + 2);
            assert_eq!(events.len(), 1);
            assert_eq!(
                (events[0].handle, events[0].status),
                (h, JobStatus::Cancelled)
            );
        }
    }

    #[test]
    fn fixed_chunks_use_the_pool_and_preserve_output_at_every_worker_count() {
        let mut reference = None;
        for workers in [0, 1, 2, 8] {
            let jobs = JobSystem::new(workers);
            let h = jobs
                .submit(
                    0,
                    spec(move |cx| {
                        let slots: Vec<_> = (0..401).map(|_| AtomicUsize::new(0)).collect();
                        let rendezvous = (Mutex::new(0usize), Condvar::new());
                        let part = |i: usize, r: Range<usize>| {
                            assert_eq!(r.start, i * 7);
                            assert_eq!(r.end, ((i + 1) * 7).min(401));
                            // The first N chunks must actually overlap on N pool
                            // threads. Give a broken serial scheduler a finite exit.
                            if i < workers {
                                let (count, changed) = &rendezvous;
                                let mut n = count.lock().unwrap();
                                *n += 1;
                                changed.notify_all();
                                let (n, _) = changed
                                    .wait_timeout_while(n, Duration::from_secs(5), |n| *n < workers)
                                    .unwrap();
                                let arrived = *n;
                                drop(n);
                                assert_eq!(arrived, workers);
                            }
                            if workers != 0 {
                                assert!(
                                    thread::current()
                                        .name()
                                        .unwrap()
                                        .starts_with("rustyond-job-")
                                );
                            }
                            for x in r {
                                assert_eq!(
                                    slots[x]
                                        .swap(1 + x + i * cx.seed() as usize, Ordering::Relaxed),
                                    0
                                );
                            }
                        };
                        cx.par_for(401, 7, &part);
                        cx.par_for(0, 7, &|_, _| panic!("empty range"));
                        Ok(Box::new(
                            slots
                                .into_iter()
                                .map(|v| v.into_inner())
                                .collect::<Vec<_>>(),
                        ))
                    }),
                )
                .unwrap();
            jobs.collect(2);
            let out = *jobs.take_output::<Vec<usize>>(h).unwrap();
            assert!(out.iter().all(|&v| v != 0));
            assert_eq!(reference.get_or_insert_with(|| out.clone()), &out);
        }
    }

    #[test]
    fn queued_jobs_start_by_deadline_then_sequence_and_cancel_without_running() {
        let jobs = JobSystem::new(3);
        jobs.set_limits("test", 1, 4, 10);
        let (started, ready) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        jobs.submit(
            0,
            spec(move |_| {
                started.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
                Ok(Box::new(()))
            }),
        )
        .unwrap();
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut handles = Vec::new();
        for (i, deadline) in [None, Some(5), Some(5), Some(0)].into_iter().enumerate() {
            let order = order.clone();
            let job = JobSpec {
                deadline_tick: deadline,
                ..spec(move |_| {
                    order.lock().unwrap().push(i);
                    Ok(Box::new(()))
                })
            };
            handles.push(jobs.submit(0, job).unwrap());
        }
        assert!(jobs.submit(0, simple()).is_none());
        assert!(jobs.cancel(handles[3]).unwrap());
        release.send(()).unwrap();
        jobs.collect(2);
        assert_eq!(*order.lock().unwrap(), [1, 2, 0]);
        assert_eq!(jobs.status(handles[3]), Ok(JobStatus::Cancelled));
    }

    #[test]
    fn deferred_drops_execute_off_thread_and_inline_without_workers() {
        struct DropProbe {
            done: Arc<(Mutex<Option<String>>, Condvar)>,
        }
        impl Drop for DropProbe {
            fn drop(&mut self) {
                let name = thread::current().name().unwrap_or("").to_string();
                let (lock, cv) = &*self.done;
                *lock.lock().unwrap() = Some(name);
                cv.notify_all();
            }
        }
        // Without workers: drops inline immediately.
        let inline = JobSystem::new(0);
        let done0 = Arc::new((Mutex::new(None), Condvar::new()));
        inline.defer_drop(DropProbe { done: done0.clone() });
        assert!(done0.0.lock().unwrap().is_some());

        // With workers: drops on a rustyond-job-* worker thread.
        let threaded = JobSystem::new(2);
        let done1 = Arc::new((Mutex::new(None), Condvar::new()));
        threaded.defer_drop(DropProbe { done: done1.clone() });
        let (guard, _) = done1
            .1
            .wait_timeout_while(done1.0.lock().unwrap(), Duration::from_secs(5), |v| {
                v.is_none()
            })
            .unwrap();
        assert!(
            guard
                .as_deref()
                .is_some_and(|name| name.starts_with("rustyond-job-")),
            "expected drop on job worker, got {:?}",
            *guard
        );
    }
}
