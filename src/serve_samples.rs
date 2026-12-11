//! Optional 30-second windows for connected-world benchmarks.
use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::json;

use crate::commands::CommandQueue;
use crate::net::server::Server;
use crate::runtime::Vm;

thread_local! {
    static ENABLED: Cell<bool> = const { Cell::new(false) };
    static IN_SEND: Cell<bool> = const { Cell::new(false) };
    static SEND: Cell<Duration> = const { Cell::new(Duration::ZERO) };
    static SEND_CPU_NS: Cell<u64> = const { Cell::new(0) };
    static SOCKET: Cell<Duration> = const { Cell::new(Duration::ZERO) };
    static WIRE_STAGES: Cell<[Duration; WireStage::COUNT]> =
        const { Cell::new([Duration::ZERO; WireStage::COUNT]) };
    static PRESSURE_ENABLED: Cell<bool> = const { Cell::new(false) };
    // Stage timers for the slow-tick record, and their never-reset totals.
    static STAGES_ON: Cell<bool> = const { Cell::new(false) };
    static WIRE_TOTALS: Cell<[Duration; WireStage::COUNT]> =
        const { Cell::new([Duration::ZERO; WireStage::COUNT]) };
}

pub(crate) const WIRE_STAGE_COUNT: usize = WireStage::COUNT;
pub(crate) const WIRE_STAGE_NAMES: [&str; WireStage::COUNT] = ["stale_image_looks", "unheld_images", "retired_animations",
    "hud", "views", "mutations", "visibility", "images", "animations",
    "map_prepare", "map_workers", "verbs", "outbound",
    "dm_command_dispatch", "dm_topic_dispatch", "dm_client_stat", "dm_client_login",
    "vm_drain", "world_tick", "job_collection", "command_drain", "tick_collector",
    "native_see_through_pending"];

pub(crate) fn enable_stage_timers() { STAGES_ON.set(true); }

pub(crate) fn wire_stage_totals() -> [Duration; WireStage::COUNT] { WIRE_TOTALS.get() }

pub(crate) fn sampling() -> bool { ENABLED.get() }

// Kernel + user time of the calling thread. Wall time while waiting for
// workers or a socket does not accrue here.
#[cfg(windows)]
fn thread_cpu_ns() -> Option<u64> {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThread() -> *mut c_void;
        fn GetThreadTimes(thread: *mut c_void, created: *mut u64, exited: *mut u64,
                          kernel: *mut u64, user: *mut u64) -> i32;
    }
    let (mut created, mut exited, mut kernel, mut user) = (0, 0, 0, 0);
    // SAFETY: a FILETIME is two adjacent 32-bit words (little endian on
    // Windows). Each output points to an aligned eight-byte destination.
    let ok = unsafe { GetThreadTimes(GetCurrentThread(), &mut created, &mut exited, &mut kernel, &mut user) };
    (ok != 0).then(|| (kernel + user) * 100)
}

#[cfg(unix)]
fn thread_cpu_ns() -> Option<u64> {
    let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: time is valid writable storage for the duration of the call.
    let ok = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) };
    (ok == 0).then(|| time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64)
}

#[cfg(not(any(unix, windows)))]
fn thread_cpu_ns() -> Option<u64> { None }

static WORKER_CPU_NS: AtomicU64 = AtomicU64::new(0);
static WORKER_TASKS: AtomicU64 = AtomicU64::new(0);
static CPU_CLOCK_ERRORS: AtomicU64 = AtomicU64::new(0);

fn elapsed_cpu_ns(start: Option<u64>) -> u64 {
    match start.zip(thread_cpu_ns()) {
        Some((before, after)) => after.saturating_sub(before),
        None => { CPU_CLOCK_ERRORS.fetch_add(1, Ordering::Relaxed); 0 }
    }
}

pub(crate) struct WorkerCpu(Option<u64>);

impl WorkerCpu {
    pub(crate) fn start(enabled: bool) -> Option<Self> {
        enabled.then(|| Self(thread_cpu_ns()))
    }
}

impl Drop for WorkerCpu {
    fn drop(&mut self) {
        WORKER_CPU_NS.fetch_add(elapsed_cpu_ns(self.0), Ordering::Relaxed);
        WORKER_TASKS.fetch_add(1, Ordering::Relaxed);
    }
}

/// Inclusive wall times on the game thread. A map-worker interval includes
/// the join, and the three cache timers can be nested inside HUD/outbound.
#[derive(Clone, Copy)]
pub(crate) enum WireStage {
    StaleImageLooks, UnheldImages, RetiredAnimations, Hud, Views, Mutations,
    Visibility, Images, Animations, Prepare, Workers, Verbs, Outbound,
    CommandDispatch, TopicDispatch, ClientStat, ClientLogin, VmDrain, WorldTick, JobCollection,
    CommandDrain, TickCollector, NativeSeeThroughPending,
}

impl WireStage {
    const COUNT: usize = Self::NativeSeeThroughPending as usize + 1;

    pub(crate) fn time(self) -> Option<WireStageTimer> {
        (ENABLED.get() || STAGES_ON.get()).then(|| WireStageTimer(self, Instant::now()))
    }

    fn take() -> serde_json::Value {
        let names = WIRE_STAGE_NAMES;
        let times = WIRE_STAGES.replace([Duration::ZERO; Self::COUNT]);
        names.into_iter().zip(times).map(|(name, time)| {
            (name.to_owned(), json!(time.as_micros() as u64))
        }).collect::<serde_json::Map<_, _>>().into()
    }
}

pub(crate) struct WireStageTimer(WireStage, Instant);

impl Drop for WireStageTimer {
    fn drop(&mut self) {
        let elapsed = self.1.elapsed();
        let mut times = WIRE_STAGES.get();
        times[self.0 as usize] += elapsed;
        WIRE_STAGES.set(times);
        let mut totals = WIRE_TOTALS.get();
        totals[self.0 as usize] += elapsed;
        WIRE_TOTALS.set(totals);
    }
}

/// Record the stage active *during* a short RSS spike, including a pass that
/// the external supervisor stops before the next completed tick.
#[derive(Clone, Copy)]
#[repr(u8)]
pub(crate) enum Phase { Vm = 1, Hud, Mutations, Views, Images, Animations, MapWorkers }
static ACTIVE_PHASE: AtomicU8 = AtomicU8::new(0);

pub(crate) struct PhaseGuard(u8);
impl Phase {
    pub(crate) fn enter(self) -> Option<PhaseGuard> {
        PRESSURE_ENABLED.get().then(|| PhaseGuard(ACTIVE_PHASE.swap(self as u8, Ordering::Relaxed)))
    }
}
impl Drop for PhaseGuard {
    fn drop(&mut self) { ACTIVE_PHASE.store(self.0, Ordering::Relaxed); }
}

struct PressureTrace(Arc<AtomicBool>);
impl PressureTrace {
    fn from_env() -> Option<Self> {
        if std::env::var_os("RUSTYOND_SERVE_PRESSURE").is_none() { return None; }
        let running = Arc::new(AtomicBool::new(true));
        let monitor = Arc::clone(&running);
        std::thread::Builder::new().name("serve-rss".into()).spawn(move || {
            crate::crash_record::thread_role("serve-rss");
            const MIB: u64 = 1024 * 1024;
            let mut last_bytes = 0u64;
            while monitor.load(Ordering::Relaxed) {
                let phase = ACTIVE_PHASE.load(Ordering::Relaxed);
                if let (Some(rss), private, _) = crate::runtime::progress::process_memory() {
                    if rss < 3072 * MIB {
                        last_bytes = 0;
                    } else if rss.abs_diff(last_bytes) >= 128 * MIB {
                        let stage = ["other","vm","hud","map_mutations","views","images","animations","map_workers"][usize::from(phase)];
                        let row = json!({"unix_ms":SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis(),
                                         "phase":stage,"rss_bytes":rss,"private_bytes":private});
                        eprintln!("[serve-pressure] {row}");
                        last_bytes = rss;
                    }
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }).ok()?;
        PRESSURE_ENABLED.set(true);
        Some(Self(running))
    }
}
impl Drop for PressureTrace {
    fn drop(&mut self) {
        PRESSURE_ENABLED.set(false);
        self.0.store(false, Ordering::Relaxed);
    }
}

/// Charge the outermost stage on the VM thread. Map workers count through
/// their join. Poll sleeps and input dispatch are outside these stages.
pub(crate) struct SendTimer {
    start: Instant,
    cpu: Option<u64>,
    socket: bool,
}

impl SendTimer {
    pub(crate) fn start(socket: bool) -> Option<Self> {
        (ENABLED.get() && !IN_SEND.replace(true)).then(|| Self {
            start: Instant::now(),
            cpu: thread_cpu_ns(),
            socket,
        })
    }
}

impl Drop for SendTimer {
    fn drop(&mut self) {
        let duration = self.start.elapsed();
        SEND_CPU_NS.set(SEND_CPU_NS.get() + elapsed_cpu_ns(self.cpu));
        SEND.set(SEND.get() + duration);
        if self.socket {
            SOCKET.set(SOCKET.get() + duration);
        }
        IN_SEND.set(false);
    }
}

pub(crate) struct Window {
    _pressure: Option<PressureTrace>,
    start: Instant,
    intervals: Vec<u64>,
    work: Vec<u64>,
    sends: Vec<u64>,
    socket_us: u64,
}

fn distribution(values: &mut [u64]) -> serde_json::Value {
    values.sort_unstable();
    let rank = |percent: usize| values[(values.len() * percent).div_ceil(100) - 1];
    json!({"p50": rank(50), "p95": rank(95), "p99": rank(99),
        "max": values.last(), "total": values.iter().sum::<u64>()})
}

impl Window {
    pub(crate) fn from_env() -> Option<Self> {
        if std::env::var_os("RUSTYOND_SERVE_SAMPLES").is_none() {
            return None;
        }
        ENABLED.set(true);
        Some(Self {
            _pressure: PressureTrace::from_env(),
            start: Instant::now(),
            intervals: Vec::new(),
            work: Vec::new(),
            sends: Vec::new(),
            socket_us: 0,
        })
    }

    pub(crate) fn tick(
        &mut self,
        interval: Duration,
        work: Duration,
        vm: &Vm<'_>,
        server: &Server,
        commands: &CommandQueue,
    ) {
        self.intervals.push(interval.as_micros() as u64);
        self.work.push(work.as_micros() as u64);
        self.sends
            .push(SEND.replace(Duration::ZERO).as_micros() as u64);
        self.socket_us += SOCKET.replace(Duration::ZERO).as_micros() as u64;
        let elapsed = self.start.elapsed();
        if elapsed < Duration::from_secs(30) {
            return;
        }
        self.start = Instant::now();
        // The tile store represents its grid separately from arena turfs.
        let mut objects = [0_u64; 5];
        let heap = vm.heap();
        let slots = heap.arena_len();
        for id in 0..slots {
            let index = match heap.kind_of(id) {
                0 => continue,
                0x08 => 0,
                0x09 => 1,
                0x0a => 2,
                0x0b => 3,
                _ => 4,
            };
            objects[index] += 1;
        }
        let virtual_cells = vm.world.tiles.as_ref().map_or(0, |tiles| {
            let (w, h, d) = tiles.dims();
            u64::from(w) * u64::from(h) * u64::from(d)
        });
        let (connections, queued_bytes) = server.send_queue_size();
        let sites = vm.error_sites.borrow();
        let runtime_total: u64 = sites.values().map(|s| s.count).sum();
        let mut runtime_sites: Vec<_> = sites
            .iter()
            .map(|((msg, file, line), site)| (file, *line, &site.proc, msg, site.count))
            .collect();
        runtime_sites.sort_unstable();
        let lists = vm.lists();
        let dead_lists = lists.dead.borrow().len();
        let (icons, pixels, resources) = vm.icon_store.retained_bytes();
        let (decoded_entries, decoded_bytes, decoded_limit, _) = vm.icon_store.decoded.borrow().memory_stats();
        let fields = heap.memory_sample(vm.class_paths.len());
        let storage = json!({
            "arena_bytes": heap.arena_bytes(), "arena_index_bytes": heap.arena_index_bytes(),
            "arena_history_bytes": heap.arena_history_bytes(),
            "live_field_bytes": fields.live_field_bytes, "dead_field_bytes": fields.dead_field_bytes,
            "list_header_bytes": lists.items.borrow().header_bytes(),
            "assoc_header_bytes": lists.assoc.borrow().header_bytes(),
            "refcounts": vm.world.ref_counts.borrow().memory_stats(),
            "scene": server.scene_memory(vm),
            "strings": vm.world.dyn_strings.borrow().memory(),
            "text_refs": vm.world.lent_ids.memory_stats(),
            "string_producers": vm.world.dyn_strings.borrow().producers(vm.proc_paths),
        });
        let n = self.intervals.len();
        let row = json!({
            "unix_ms": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis(),
            "window_s": elapsed.as_secs_f64(), "tick": vm.now.get(), "ticks": n,
            "interval_us": distribution(&mut self.intervals), "loop_work_us": distribution(&mut self.work),
            "send_us": distribution(&mut self.sends), "socket_write_us": self.socket_us,
            "game_send_cpu_us": SEND_CPU_NS.replace(0) / 1000,
            "worker_cpu_us": WORKER_CPU_NS.swap(0, Ordering::Relaxed) / 1000,
            "worker_send_tasks": WORKER_TASKS.swap(0, Ordering::Relaxed),
            "send_cpu_clock_errors": CPU_CLOCK_ERRORS.swap(0, Ordering::Relaxed),
            "connections": connections, "queued_bytes": queued_bytes, "commands": commands.len(),
            "pending_tasks": vm.pending.borrow().len(), "runtime_total": runtime_total, "runtime_sites": runtime_sites,
            "storage": storage, "wire_stage_us": WireStage::take(),
            "jobs": vm.engine.jobs.stats().into_iter().collect::<std::collections::BTreeMap<_, _>>(),
            "pixel_activity": vm.icon_store.pixel_activity(),
            "objects": {"mobs": objects[0], "objs": objects[1], "arena_turfs": objects[2], "areas": objects[3],
                "other_datums": objects[4], "arena_slots": slots, "virtual_cells": virtual_cells,
                "list_slots": lists.slot_count(), "dead_lists": dead_lists, "dynamic_strings": vm.world.dyn_strings.borrow().len(),
                "icons": icons, "decoded_pixel_bytes": pixels, "dynamic_resource_bytes": resources,
                "decoded_cache_entries": decoded_entries, "decoded_cache_bytes": decoded_bytes,
                "decoded_cache_limit": decoded_limit},
            "intervals_sorted_us": self.intervals, "work_sorted_us": self.work, "sends_sorted_us": self.sends,
        });
        eprintln!("[serve-sample] {row}");
        self.intervals.clear();
        self.work.clear();
        self.sends.clear();
        self.socket_us = 0;
    }
}
