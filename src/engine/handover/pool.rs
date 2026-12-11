//! Process-global in-memory ruin pool shared between the builder world and live world.
//!
//! Each built ruin capture is stored as compact serialized JSON bytes (`Arc<[u8]>`) and popped
//! at most ONCE (single-use: never cloned or re-stamped, preserving full RNG variation across
//! copies). Storing serialized bytes rather than a `serde_json::Value` tree cuts pool RAM by ~35x.
//! The live world pushes high-priority demand when a planet's ruin plan is ready and sets
//! background prewarm targets for active overmap themes; the builder world parks on a
//! `Condvar` using near-zero CPU when the pool is full and wakes immediately on demand,
//! consumption, or shutdown.
use crate::engine::bridge::{self as api, BridgeCx, BridgeOut, BridgeResult};
use crate::engine::jobs::{JobHandle, JobSpec};
use crate::runtime::Val;
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

const DEFAULT_MAX_BYTES: usize = 256 * 1024 * 1024;

pub(crate) struct PoolEntry {
    pub(crate) key: String,
    pub(crate) doc_json: Arc<[u8]>,
    pub(crate) noop_offsets: Vec<(i32, i32)>,
    pub(crate) bytes: usize,
    pub(crate) build_ms: f64,
    pub(crate) capture_ms: f64,
}

/// Off-thread parsed capture returned by `rd_ho_pool_take_async`. Keeps the compact
/// `PoolEntry` so an unused, cancelled, or expired prefetch automatically returns its capture
/// to the pool instead of losing a single-use build.
pub(crate) struct ParsedPoolEntry {
    entry: Option<Arc<PoolEntry>>,
    doc: Arc<Value>,
}

impl ParsedPoolEntry {
    pub(crate) fn new(entry: Arc<PoolEntry>, doc: Arc<Value>) -> Self {
        Self { entry: Some(entry), doc }
    }

    /// Consume the parsed capture for installation or explicit return; disables auto-return on drop.
    pub(crate) fn take_parts(mut self) -> (Arc<PoolEntry>, Arc<Value>) {
        let entry = self.entry.take().expect("ParsedPoolEntry already consumed");
        let doc = Arc::clone(&self.doc);
        (entry, doc)
    }
}

impl Drop for ParsedPoolEntry {
    fn drop(&mut self) {
        if let Some(entry) = self.entry.take() {
            return_entry(entry);
        }
    }
}

/// RAII guard for a `PoolEntry` owned by a queued async-parse closure: if the job is cancelled
/// while still queued (dropping the closure without invoking `run`), the capture returns to POOL.
struct ReturnEntryOnDrop(Option<Arc<PoolEntry>>);

impl Drop for ReturnEntryOnDrop {
    fn drop(&mut self) {
        if let Some(entry) = self.0.take() {
            return_entry(entry);
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct DemandItem {
    pub(crate) key: String,
    pub(crate) type_path: String,
    pub(crate) theme: String,
    pub(crate) band: i32,
}

#[derive(Clone, Debug)]
pub(crate) struct BgTarget {
    pub(crate) key: String,
    pub(crate) type_path: String,
    pub(crate) theme: String,
    pub(crate) band: i32,
    pub(crate) target: usize,
}

pub(crate) enum NextWork {
    Stop,
    Idle,
    Build { item: DemandItem, is_demand: bool },
}

pub(crate) struct PoolStats {
    pub(crate) builder_ready: bool,
    pub(crate) builder_boot_ms: f64,
    pub(crate) total_entries: usize,
    pub(crate) total_bytes: usize,
    pub(crate) peak_bytes: usize,
    pub(crate) max_bytes: usize,
    pub(crate) demand_len: usize,
    pub(crate) in_flight_total: usize,
    pub(crate) hits: u64,
    pub(crate) misses: u64,
    pub(crate) refusals: u64,
    pub(crate) built: u64,
    pub(crate) evictions: u64,
    pub(crate) demand_pushed: u64,
    pub(crate) total_build_ms: f64,
    pub(crate) total_capture_ms: f64,
    pub(crate) per_key: Vec<(String, usize)>,
}

struct RuinPool {
    entries: HashMap<String, VecDeque<Arc<PoolEntry>>>,
    fifo_keys: VecDeque<String>,
    demand: VecDeque<DemandItem>,
    bg_plan: Vec<BgTarget>,
    bg_cursor: usize,
    in_flight: HashMap<String, usize>,
    total_bytes: usize,
    peak_bytes: usize,
    max_bytes: usize,
    builder_started_at: Option<Instant>,
    builder_ready: bool,
    builder_boot_ms: f64,
    stop_requested: bool,
    hits: u64,
    misses: u64,
    refusals: u64,
    built: u64,
    evictions: u64,
    demand_pushed: u64,
    total_build_ms: f64,
    total_capture_ms: f64,
}

impl Default for RuinPool {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            fifo_keys: VecDeque::new(),
            demand: VecDeque::new(),
            bg_plan: Vec::new(),
            bg_cursor: 0,
            in_flight: HashMap::new(),
            total_bytes: 0,
            peak_bytes: 0,
            max_bytes: DEFAULT_MAX_BYTES,
            builder_started_at: None,
            builder_ready: false,
            builder_boot_ms: 0.0,
            stop_requested: false,
            hits: 0,
            misses: 0,
            refusals: 0,
            built: 0,
            evictions: 0,
            demand_pushed: 0,
            total_build_ms: 0.0,
            total_capture_ms: 0.0,
        }
    }
}

impl RuinPool {
    fn clear_entries(&mut self) {
        self.entries.clear();
        self.fifo_keys.clear();
        self.total_bytes = 0;
    }

    fn count_for(&self, key: &str) -> usize {
        self.entries.get(key).map_or(0, VecDeque::len)
    }

    fn in_flight_for(&self, key: &str) -> usize {
        self.in_flight.get(key).copied().unwrap_or(0)
    }

    fn demand_count_for(&self, key: &str) -> usize {
        self.demand.iter().filter(|d| d.key == key).count()
    }

    fn dec_inflight(&mut self, key: &str) {
        if let Some(slot) = self.in_flight.get_mut(key) {
            if *slot > 1 {
                *slot -= 1;
            } else {
                self.in_flight.remove(key);
            }
        }
    }

    fn evict_one_for(&mut self, incoming_key: &str) -> bool {
        // Prefer evicting an oldest entry whose key is NOT currently in the demand queue
        // and not the incoming key itself. Fall back to oldest entry of any other key.
        let demanded: HashSet<&str> = self.demand.iter().map(|d| d.key.as_str()).collect();
        let mut chosen_idx = None;
        for (i, k) in self.fifo_keys.iter().enumerate() {
            if k != incoming_key && !demanded.contains(k.as_str()) && self.count_for(k) > 0 {
                chosen_idx = Some(i);
                break;
            }
        }
        if chosen_idx.is_none() {
            for (i, k) in self.fifo_keys.iter().enumerate() {
                if k != incoming_key && self.count_for(k) > 0 {
                    chosen_idx = Some(i);
                    break;
                }
            }
        }
        let Some(idx) = chosen_idx else { return false };
        let Some(key) = self.fifo_keys.remove(idx) else { return false };
        if let Some(q) = self.entries.get_mut(&key)
            && let Some(old) = q.pop_front()
        {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
            self.evictions += 1;
            if q.is_empty() {
                self.entries.remove(&key);
            }
            return true;
        }
        false
    }

    fn pick_next(&mut self) -> Option<(DemandItem, bool)> {
        if let Some(item) = self.demand.pop_front() {
            *self.in_flight.entry(item.key.clone()).or_default() += 1;
            return Some((item, true));
        }
        if self.bg_plan.is_empty() || self.total_bytes >= self.max_bytes {
            return None;
        }
        let n = self.bg_plan.len();
        for step in 0..n {
            let idx = (self.bg_cursor + step) % n;
            let bg = &self.bg_plan[idx];
            let have = self.count_for(&bg.key) + self.in_flight_for(&bg.key);
            if have < bg.target {
                let item = DemandItem {
                    key: bg.key.clone(),
                    type_path: bg.type_path.clone(),
                    theme: bg.theme.clone(),
                    band: bg.band,
                };
                self.bg_cursor = (idx + 1) % n;
                *self.in_flight.entry(item.key.clone()).or_default() += 1;
                return Some((item, false));
            }
        }
        None
    }
}

static POOL: LazyLock<(Mutex<RuinPool>, Condvar)> =
    LazyLock::new(|| (Mutex::new(RuinPool::default()), Condvar::new()));

/// Reset transient stop/boot state when a new builder world is spawned.
pub(crate) fn note_builder_spawned() {
    let (lock, cvar) = &*POOL;
    let mut pool = lock.lock().unwrap_or_else(|e| e.into_inner());
    pool.stop_requested = false;
    pool.builder_ready = false;
    pool.builder_boot_ms = 0.0;
    pool.builder_started_at = Some(Instant::now());
    pool.in_flight.clear();
    cvar.notify_all();
}

/// Signal the builder world to stop cleanly and release all cached captures.
pub(crate) fn request_stop() {
    let (lock, cvar) = &*POOL;
    let mut pool = lock.lock().unwrap_or_else(|e| e.into_inner());
    pool.stop_requested = true;
    pool.demand.clear();
    pool.bg_plan.clear();
    pool.in_flight.clear();
    pool.clear_entries();
    cvar.notify_all();
}

#[cfg(test)]
pub(crate) fn reset_for_test() {
    let (lock, cvar) = &*POOL;
    let mut pool = lock.lock().unwrap_or_else(|e| e.into_inner());
    *pool = RuinPool::default();
    cvar.notify_all();
}

pub(crate) fn configure(max_bytes: Option<usize>) {
    let (lock, cvar) = &*POOL;
    let mut pool = lock.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(mb) = max_bytes {
        pool.max_bytes = mb.max(8 * 1024 * 1024);
        while pool.total_bytes > pool.max_bytes && pool.evict_one_for("") {}
    }
    cvar.notify_all();
}

pub(crate) fn set_targets(targets: Vec<BgTarget>) {
    let (lock, cvar) = &*POOL;
    let mut pool = lock.lock().unwrap_or_else(|e| e.into_inner());
    pool.bg_plan = targets;
    pool.bg_cursor = 0;
    cvar.notify_all();
}

pub(crate) fn request_demand(reqs: Vec<(String, String, String, i32, usize)>) -> usize {
    let (lock, cvar) = &*POOL;
    let mut pool = lock.lock().unwrap_or_else(|e| e.into_inner());
    if pool.stop_requested {
        return 0;
    }
    let mut pushed = 0usize;
    for (key, type_path, theme, band, needed) in reqs {
        let already = pool.count_for(&key) + pool.in_flight_for(&key) + pool.demand_count_for(&key);
        let deficit = needed.saturating_sub(already);
        for _ in 0..deficit {
            pool.demand.push_back(DemandItem {
                key: key.clone(),
                type_path: type_path.clone(),
                theme: theme.clone(),
                band,
            });
            pushed += 1;
        }
    }
    pool.demand_pushed += pushed as u64;
    if pushed > 0 {
        cvar.notify_all();
    }
    pushed
}

pub(crate) fn next_work(wait_ms: u64) -> NextWork {
    let (lock, cvar) = &*POOL;
    let mut pool = lock.lock().unwrap_or_else(|e| e.into_inner());
    if !pool.builder_ready {
        pool.builder_ready = true;
        if let Some(started) = pool.builder_started_at {
            pool.builder_boot_ms = started.elapsed().as_secs_f64() * 1000.0;
        }
    }
    if pool.stop_requested {
        return NextWork::Stop;
    }
    if let Some((item, is_demand)) = pool.pick_next() {
        return NextWork::Build { item, is_demand };
    }
    if wait_ms == 0 {
        return NextWork::Idle;
    }
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    loop {
        let now = Instant::now();
        if now >= deadline {
            return NextWork::Idle;
        }
        let (guard, timeout) = cvar
            .wait_timeout(pool, deadline.saturating_duration_since(now))
            .unwrap_or_else(|e| e.into_inner());
        pool = guard;
        if pool.stop_requested {
            return NextWork::Stop;
        }
        if let Some((item, is_demand)) = pool.pick_next() {
            return NextWork::Build { item, is_demand };
        }
        if timeout.timed_out() {
            return NextWork::Idle;
        }
    }
}

pub(crate) fn cancel_inflight(key: &str) {
    let (lock, cvar) = &*POOL;
    let mut pool = lock.lock().unwrap_or_else(|e| e.into_inner());
    pool.dec_inflight(key);
    cvar.notify_all();
}

pub(crate) fn push_entry(entry: PoolEntry) -> bool {
    let (lock, cvar) = &*POOL;
    let mut pool = lock.lock().unwrap_or_else(|e| e.into_inner());
    pool.dec_inflight(&entry.key);
    if pool.stop_requested {
        return false;
    }
    while pool.total_bytes.saturating_add(entry.bytes) > pool.max_bytes {
        if !pool.evict_one_for(&entry.key) {
            break;
        }
    }
    // If even an empty pool exceeds max_bytes, still allow a single demanded capture to pass through
    // only if it fits within 2x max_bytes; otherwise drop cleanly.
    if pool.total_bytes.saturating_add(entry.bytes) > pool.max_bytes.saturating_mul(2) {
        return false;
    }
    pool.total_bytes += entry.bytes;
    if pool.total_bytes > pool.peak_bytes {
        pool.peak_bytes = pool.total_bytes;
    }
    pool.built += 1;
    pool.total_build_ms += entry.build_ms;
    pool.total_capture_ms += entry.capture_ms;
    let key = entry.key.clone();
    pool.fifo_keys.push_back(key.clone());
    pool.entries.entry(key).or_default().push_back(Arc::new(entry));
    cvar.notify_all();
    true
}

pub(crate) fn return_entry(entry: Arc<PoolEntry>) {
    let (lock, cvar) = &*POOL;
    let mut pool = lock.lock().unwrap_or_else(|e| e.into_inner());
    if pool.stop_requested {
        return;
    }
    if pool.total_bytes.saturating_add(entry.bytes) > pool.max_bytes.saturating_mul(2) {
        return;
    }
    pool.total_bytes += entry.bytes;
    if pool.total_bytes > pool.peak_bytes {
        pool.peak_bytes = pool.total_bytes;
    }
    let key = entry.key.clone();
    pool.fifo_keys.push_front(key.clone());
    pool.entries.entry(key).or_default().push_front(entry);
    cvar.notify_all();
}

pub(crate) fn take_entry(key: &str) -> Option<Arc<PoolEntry>> {
    let (lock, cvar) = &*POOL;
    let mut pool = lock.lock().unwrap_or_else(|e| e.into_inner());
    let entry = if let Some(q) = pool.entries.get_mut(key) {
        let popped = q.pop_front();
        if q.is_empty() {
            pool.entries.remove(key);
        }
        popped
    } else {
        None
    };
    match entry {
        Some(e) => {
            pool.total_bytes = pool.total_bytes.saturating_sub(e.bytes);
            if let Some(pos) = pool.fifo_keys.iter().position(|k| k == key) {
                pool.fifo_keys.remove(pos);
            }
            cvar.notify_all();
            Some(e)
        }
        None => {
            pool.misses += 1;
            None
        }
    }
}

pub(crate) fn record_hit() {
    let (lock, _) = &*POOL;
    let mut pool = lock.lock().unwrap_or_else(|e| e.into_inner());
    pool.hits += 1;
}

pub(crate) fn record_refusal() {
    let (lock, _) = &*POOL;
    let mut pool = lock.lock().unwrap_or_else(|e| e.into_inner());
    pool.refusals += 1;
}

pub(crate) fn count_for(key: &str) -> usize {
    let (lock, _) = &*POOL;
    let pool = lock.lock().unwrap_or_else(|e| e.into_inner());
    pool.count_for(key)
}

pub(crate) fn stats() -> PoolStats {
    let (lock, _) = &*POOL;
    let pool = lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut per_key: Vec<(String, usize)> = pool
        .entries
        .iter()
        .map(|(k, q)| (k.clone(), q.len()))
        .collect();
    per_key.sort_by(|a, b| a.0.cmp(&b.0));
    let total_entries = per_key.iter().map(|(_, n)| *n).sum();
    let in_flight_total = pool.in_flight.values().sum();
    PoolStats {
        builder_ready: pool.builder_ready,
        builder_boot_ms: pool.builder_boot_ms,
        total_entries,
        total_bytes: pool.total_bytes,
        peak_bytes: pool.peak_bytes,
        max_bytes: pool.max_bytes,
        demand_len: pool.demand.len(),
        in_flight_total,
        hits: pool.hits,
        misses: pool.misses,
        refusals: pool.refusals,
        built: pool.built,
        evictions: pool.evictions,
        demand_pushed: pool.demand_pushed,
        total_build_ms: pool.total_build_ms,
        total_capture_ms: pool.total_capture_ms,
        per_key,
    }
}

// --- Bridge entry points ---

pub(super) fn bridge_configure(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let fields = api::spec_fields(cx, args[0], &["max_bytes"])?;
    let max_bytes = fields
        .iter()
        .find(|(k, _)| k == "max_bytes")
        .filter(|(_, v)| v.tag == 0x2a)
        .map(|(_, v)| (v.as_f32().max(0.0)) as usize);
    configure(max_bytes);
    Ok(BridgeOut::Value(api::make_num(1.0)))
}

fn parse_target_row(cx: &BridgeCx, row: Val) -> Result<(String, String, String, i32, usize), String> {
    let items = api::list_items(cx, row)?;
    if items.len() < 5 {
        return Err("pool row needs list(key, type_path, theme, band, count)".into());
    }
    let text_at = |i: usize| -> Result<String, String> {
        let v = items[i];
        if v.tag == 0x06 {
            Ok(cx.vm.string_of(v.data))
        } else {
            Ok(cx.vm.render_val(&v))
        }
    };
    let key = text_at(0)?;
    let type_path = text_at(1)?;
    let theme = text_at(2)?;
    let band = if items[3].tag == 0x2a { items[3].as_f32() as i32 } else { 2 };
    let count = if items[4].tag == 0x2a { items[4].as_f32().max(0.0) as usize } else { 0 };
    Ok((key, type_path, theme, band, count))
}

pub(super) fn bridge_set_targets(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let rows = api::list_items(cx, args[0])?;
    let mut targets = Vec::with_capacity(rows.len());
    for row in rows {
        let (key, type_path, theme, band, target) = parse_target_row(cx, row)?;
        if target > 0 {
            targets.push(BgTarget { key, type_path, theme, band, target });
        }
    }
    let n = targets.len();
    set_targets(targets);
    Ok(BridgeOut::Value(api::make_num(n as f64)))
}

pub(super) fn bridge_request(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let rows = api::list_items(cx, args[0])?;
    let mut reqs = Vec::with_capacity(rows.len());
    for row in rows {
        let parsed = parse_target_row(cx, row)?;
        if parsed.4 > 0 {
            reqs.push(parsed);
        }
    }
    let pushed = request_demand(reqs);
    Ok(BridgeOut::Value(api::make_num(pushed as f64)))
}

pub(super) fn bridge_next(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let wait_ms = args
        .first()
        .filter(|v| v.tag == 0x2a)
        .map_or(250u64, |v| (v.as_f32().clamp(0.0, 5000.0)) as u64);
    match next_work(wait_ms) {
        NextWork::Stop => Ok(BridgeOut::Value(api::make_assoc(cx, &[("stop", api::make_num(1.0))]))),
        NextWork::Idle => Ok(BridgeOut::Value(Val::null())),
        NextWork::Build { item, is_demand } => Ok(BridgeOut::Value(api::make_assoc(
            cx,
            &[
                ("stop", api::make_num(0.0)),
                ("key", api::make_text(cx, &item.key)),
                ("type", api::make_text(cx, &item.type_path)),
                ("theme", api::make_text(cx, &item.theme)),
                ("band", api::make_num(item.band as f64)),
                ("demand", api::make_num(if is_demand { 1.0 } else { 0.0 })),
            ],
        ))),
    }
}

pub(super) fn bridge_cancel_inflight(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    if args[0].tag != 0x06 {
        return Err("pool key must be text".into());
    }
    let key = cx.vm.string_of(args[0].data);
    cancel_inflight(&key);
    Ok(BridgeOut::Value(api::make_num(1.0)))
}

pub(super) fn bridge_has(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    if args[0].tag != 0x06 {
        return Err("pool key must be text".into());
    }
    let key = cx.vm.string_of(args[0].data);
    Ok(BridgeOut::Value(api::make_num(count_for(&key) as f64)))
}

pub(super) fn bridge_stats(cx: &BridgeCx, _args: &[Val]) -> BridgeResult {
    let st = stats();
    let per_key_list = cx.frame.lists().create(Vec::new(), false);
    for (k, n) in st.per_key {
        cx.frame.lists().set(per_key_list, api::make_text(cx, &k), api::make_num(n as f64));
    }
    Ok(BridgeOut::Value(api::make_assoc(
        cx,
        &[
            ("builder_ready", api::make_num(if st.builder_ready { 1.0 } else { 0.0 })),
            ("builder_boot_ms", api::make_num(st.builder_boot_ms)),
            ("total_entries", api::make_num(st.total_entries as f64)),
            ("total_bytes", api::make_num(st.total_bytes as f64)),
            ("peak_bytes", api::make_num(st.peak_bytes as f64)),
            ("max_bytes", api::make_num(st.max_bytes as f64)),
            ("demand_len", api::make_num(st.demand_len as f64)),
            ("in_flight", api::make_num(st.in_flight_total as f64)),
            ("hits", api::make_num(st.hits as f64)),
            ("misses", api::make_num(st.misses as f64)),
            ("refusals", api::make_num(st.refusals as f64)),
            ("built", api::make_num(st.built as f64)),
            ("evictions", api::make_num(st.evictions as f64)),
            ("demand_pushed", api::make_num(st.demand_pushed as f64)),
            ("total_build_ms", api::make_num(st.total_build_ms)),
            ("total_capture_ms", api::make_num(st.total_capture_ms)),
            ("per_key", Val { tag: 0x28, data: per_key_list }),
        ],
    )))
}

pub(super) fn bridge_take_async(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    if args[0].tag != 0x06 {
        return Err("pool key must be text".into());
    }
    let key = cx.vm.string_of(args[0].data);
    let Some(entry) = take_entry(&key) else {
        return Ok(BridgeOut::Value(Val::null()));
    };
    let bytes_hint = entry.bytes;
    let mut entry_guard = ReturnEntryOnDrop(Some(Arc::clone(&entry)));
    let spec = JobSpec {
        system: "handover",
        seed: 0,
        deadline_tick: None,
        latency_ticks: None,
        bytes_hint,
        run: Box::new(move |gen_cx| {
            let Some(entry_for_job) = entry_guard.0.take() else {
                return Err("cancelled".into());
            };
            if gen_cx.cancelled() {
                return_entry(entry_for_job);
                return Err("cancelled".into());
            }
            let parsed: Value = match serde_json::from_slice(&entry_for_job.doc_json) {
                Ok(v) => v,
                Err(e) => {
                    return_entry(entry_for_job);
                    return Err(e.to_string());
                }
            };
            if gen_cx.cancelled() {
                return_entry(entry_for_job);
                return Err("cancelled".into());
            }
            Ok(Box::new(ParsedPoolEntry::new(entry_for_job, Arc::new(parsed))))
        }),
    };
    match cx.vm.engine.jobs.submit(cx.vm.now.get(), spec) {
        Some(h) => Ok(BridgeOut::Value(api::make_num(f64::from(h.0)))),
        None => Ok(BridgeOut::Value(api::make_num(0.0))),
    }
}

pub(super) fn bridge_return_parsed(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let raw = if args[0].tag == 0x2a { args[0].as_f32() as i32 } else { 0 };
    if raw <= 0 {
        return Ok(BridgeOut::Value(api::make_num(0.0)));
    }
    let h = JobHandle(raw as u32);
    let returned = match cx.vm.engine.jobs.take_output::<ParsedPoolEntry>(h) {
        Ok(parsed) => {
            let (entry, doc) = parsed.take_parts();
            return_entry(entry);
            cx.vm.engine.jobs.defer_drop(doc);
            1.0
        }
        Err(_) => {
            let _ = cx.vm.engine.jobs.cancel(h);
            0.0
        }
    };
    let _ = cx.vm.engine.jobs.free(h);
    Ok(BridgeOut::Value(api::make_num(returned)))
}

pub(super) fn bridge_stop(_cx: &BridgeCx, _args: &[Val]) -> BridgeResult {
    request_stop();
    Ok(BridgeOut::Value(api::make_num(1.0)))
}
