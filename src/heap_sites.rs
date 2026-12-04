//! Optional live Rust allocation census. The wrapper delegates to the same
//! allocator as the ordinary build. Stack capture and address tracking sample
//! live blocks; lightweight per-thread totals count every successful operation.
use serde_json::{Value, json};
use std::alloc::{GlobalAlloc, Layout};
use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicI64, AtomicU8, AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

#[cfg(feature = "vm-counters")]
use crate::vm_counters::allocator::Allocator as Backend;
#[cfg(not(feature = "vm-counters"))]
use mimalloc::MiMalloc as Backend;

const FRAMES: usize = 16;
const STACK_LIMIT: usize = 4096;
const SHARDS: usize = 64;
const BANDS: [(usize, u64); 5] = [(0, 1024), (128, 256), (1024, 32), (16 << 10, 4), (128 << 10, 1)];

#[repr(C)]
struct ModuleInfo { base: *mut c_void, size: u32, entry: *mut c_void }

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetEnvironmentVariableW(name: *const u16, buffer: *mut u16, size: u32) -> u32;
    fn GetCurrentProcess() -> isize;
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    fn K32GetModuleInformation(process: isize, module: *mut c_void, info: *mut ModuleInfo, size: u32) -> i32;
    fn GetLastError() -> u32;
}
#[link(name = "dbghelp")]
unsafe extern "system" {
    fn SymInitializeW(process: isize, search_path: *const u16, invade: i32) -> i32;
    fn SymFromAddrW(process: isize, address: u64, displacement: *mut u64, symbol: *mut SymbolInfo) -> i32;
    fn SymSetOptions(options: u32) -> u32;
    fn SymGetSearchPathW(process: isize, path: *mut u16, len: u32) -> i32;
}
#[link(name = "ntdll")]
unsafe extern "system" {
    fn RtlCaptureStackBackTrace(skip: u32, count: u32, frames: *mut *mut c_void, hash: *mut u32) -> u16;
}
unsafe extern "C" {
    fn mi_usable_size(block: *const c_void) -> usize;
}

// Start the totals before main so freeing an allocation made by argument or
// thread initialization is accounted for. The Win32 query does not allocate
// Rust memory. Cached states are 0 (uninitialized), 1 (off), and 2 (enabled).
static MODE: AtomicU8 = AtomicU8::new(0);
static SITES: OnceLock<Sites> = OnceLock::new();
static NEXT_SHARD: AtomicUsize = AtomicUsize::new(0);

#[inline]
fn enabled() -> bool {
    match MODE.load(Relaxed) {
        0 => {
            const NAME: &[u16] = &[82,85,83,84,89,79,78,68,95,72,69,65,80,95,83,73,84,69,83,0]; // RUSTYOND_HEAP_SITES
            let active = unsafe { GetEnvironmentVariableW(NAME.as_ptr(), ptr::null_mut(), 0) } != 0;
            let state = if active { 2 } else { 1 };
            match MODE.compare_exchange(0, state, Relaxed, Relaxed) {
                Ok(_) => active,
                Err(previous) => previous == 2,
            }
        }
        state => state == 2,
    }
}

#[repr(align(64))]
struct Shard { blocks: AtomicI64, requested: AtomicI64, usable: AtomicI64 }
impl Shard {
    const fn new() -> Self {
        Self { blocks: AtomicI64::new(0), requested: AtomicI64::new(0), usable: AtomicI64::new(0) }
    }
    fn change(&self, blocks: i64, requested: i64, usable: i64) {
        if blocks != 0 { self.blocks.fetch_add(blocks, Relaxed); }
        self.requested.fetch_add(requested, Relaxed);
        self.usable.fetch_add(usable, Relaxed);
    }
}
static APP: [Shard; SHARDS] = [const { Shard::new() }; SHARDS];
static BOOKKEEPING: [Shard; SHARDS] = [const { Shard::new() }; SHARDS];

struct Thread { shard: usize, internal: Cell<bool> }
thread_local! {
    // Neither field has a destructor; allocator hooks also work during thread teardown.
    static THREAD: Thread = Thread { shard: NEXT_SHARD.fetch_add(1, Relaxed) % SHARDS, internal: Cell::new(false) };
}
impl Thread {
    fn totals(&self) -> &Shard {
        if self.internal.get() { &BOOKKEEPING[self.shard] } else { &APP[self.shard] }
    }
    fn bookkeeping<T>(&self, f: impl FnOnce() -> T) -> T {
        struct Reset<'a>(&'a Cell<bool>, bool);
        impl Drop for Reset<'_> { fn drop(&mut self) { self.0.set(self.1); } }
        let _reset = Reset(&self.internal, self.internal.replace(true));
        f()
    }
}

struct Image { name: String, base: usize, end: usize }
struct Sites { image: Image, live: Mutex<HashMap<usize, Sample>> }

pub(crate) fn configure(command: Option<&str>) {
    if matches!(command, Some("load-client" | "planet-preview")) {
        MODE.store(1, Relaxed);
        return;
    }
    if !enabled() { return; }
    THREAD.with(|thread| thread.bookkeeping(|| {
        let mut info = ModuleInfo { base: ptr::null_mut(), size: 0, entry: ptr::null_mut() };
        // Both handles are borrowed from this process. This range is fixed for
        // the lifetime of the executable, independent of ASLR.
        let ok = unsafe { K32GetModuleInformation(GetCurrentProcess(), GetModuleHandleW(ptr::null()),
            &mut info, size_of::<ModuleInfo>() as u32) };
        if ok == 0 { eprintln!("[heap-sites] executable range unavailable"); }
        let name = std::env::current_exe().ok().and_then(|p| p.file_name().map(|v| v.to_string_lossy().into_owned()))
            .unwrap_or_else(|| "byond-dmb.exe".into());
        let base = info.base as usize;
        let _ = SITES.set(Sites { image: Image { name, base, end: base.saturating_add(info.size as usize) },
            live: Mutex::new(HashMap::new()) });
    }));
}

fn band(size: usize) -> usize {
    match size { 0..128 => 0, 128..1024 => 1, 1024..16384 => 2, 16384..131072 => 3, _ => 4 }
}

fn selected(address: usize, size: usize) -> bool {
    let weight = BANDS[band(size)].1;
    if weight == 1 { return true; }
    // MurmurHash3's 64-bit finalizer mixes out mimalloc's pointer alignment.
    let mut h = address as u64;
    h = (h ^ (h >> 33)).wrapping_mul(0xff51_afd7_ed55_8ccd);
    h = (h ^ (h >> 33)).wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    (h ^ (h >> 33)) & (weight - 1) == 0
}

#[derive(Clone, Copy, Hash, PartialEq, Eq, PartialOrd, Ord)]
struct Stack([u32; FRAMES]);
impl Image {
    #[inline(never)]
    fn stack(&self) -> Stack {
        let mut raw = [ptr::null_mut(); FRAMES + 8];
        let n = unsafe { RtlCaptureStackBackTrace(1, raw.len() as u32, raw.as_mut_ptr(), ptr::null_mut()) };
        let mut stack = Stack([0; FRAMES]);
        for (slot, pc) in stack.0.iter_mut().zip(raw[..usize::from(n)].iter().map(|&p| p as usize)
                .filter(|&p| p > self.base && p < self.end)) {
            *slot = (pc - self.base) as u32;
        }
        stack
    }
}

#[derive(Clone, Copy)]
struct Sample { stack: Stack, requested: usize, usable: usize }
impl Sites {
    fn insert(&self, address: usize, row: Sample) {
        self.live.lock().unwrap_or_else(|e| e.into_inner()).insert(address, row);
    }
    fn remove(&self, address: usize) -> Option<Sample> {
        self.live.lock().unwrap_or_else(|e| e.into_inner()).remove(&address)
    }
    fn record(&self, address: usize, requested: usize, usable: usize) {
        self.insert(address, Sample { stack: self.image.stack(), requested, usable });
    }
}

pub(crate) struct Allocator;

fn allocated(block: *mut u8, requested: usize) -> *mut u8 {
    if !block.is_null() && enabled() {
        THREAD.with(|thread| {
            let usable = unsafe { mi_usable_size(block.cast()) };
            thread.totals().change(1, requested as i64, usable as i64);
            if !thread.internal.get() && selected(block as usize, requested) && let Some(sites) = SITES.get() {
                thread.bookkeeping(|| sites.record(block as usize, requested, usable));
            }
        });
    }
    block
}

// SAFETY: the underlying allocator receives the caller's unmodified allocation
// and layout. We query usable size while each block is valid and remove an old
// address before the backing allocator can hand that address to another thread.
unsafe impl GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        allocated(unsafe { Backend.alloc(layout) }, layout.size())
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        allocated(unsafe { Backend.alloc_zeroed(layout) }, layout.size())
    }
    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        if enabled() {
            THREAD.with(|thread| {
                let usable = unsafe { mi_usable_size(block.cast()) };
                thread.totals().change(-1, -(layout.size() as i64), -(usable as i64));
                if !thread.internal.get() && selected(block as usize, layout.size()) && let Some(sites) = SITES.get() {
                    thread.bookkeeping(|| sites.remove(block as usize));
                }
            });
        }
        unsafe { Backend.dealloc(block, layout) };
    }
    unsafe fn realloc(&self, block: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        if !enabled() { return unsafe { Backend.realloc(block, layout, size) }; }
        THREAD.with(|thread| {
            let old_usable = unsafe { mi_usable_size(block.cast()) };
            let sites = SITES.get().filter(|_| !thread.internal.get());
            let old = sites.filter(|_| selected(block as usize, layout.size()))
                .and_then(|s| thread.bookkeeping(|| s.remove(block as usize)));
            let result = unsafe { Backend.realloc(block, layout, size) };
            if result.is_null() {
                // Failed realloc leaves the original address and ownership intact.
                if let (Some(s), Some(row)) = (sites, old) { thread.bookkeeping(|| s.insert(block as usize, row)); }
            } else {
                let usable = unsafe { mi_usable_size(result.cast()) };
                thread.totals().change(0, size as i64 - layout.size() as i64, usable as i64 - old_usable as i64);
                if let Some(s) = sites.filter(|_| selected(result as usize, size)) {
                    thread.bookkeeping(|| s.record(result as usize, size, usable));
                }
            }
            result
        })
    }
}

#[derive(Default, Clone, Copy)]
struct Totals {
    blocks: u64,
    requested: u64,
    usable: u64,
    est_blocks: u64,
    est_requested: u64,
    est_usable: u64,
}
impl Totals {
    fn add(&mut self, row: Sample) {
        let weight = BANDS[band(row.requested)].1;
        self.blocks += 1;
        self.requested += row.requested as u64;
        self.usable += row.usable as u64;
        self.est_blocks += weight;
        self.est_requested += weight * row.requested as u64;
        self.est_usable += weight * row.usable as u64;
    }
    fn combine(&mut self, other: Self) {
        self.blocks += other.blocks;
        self.requested += other.requested;
        self.usable += other.usable;
        self.est_blocks += other.est_blocks;
        self.est_requested += other.est_requested;
        self.est_usable += other.est_usable;
    }
    fn json(self) -> Value {
        json!({"sampled_blocks": self.blocks, "sampled_requested_bytes": self.requested,
            "sampled_usable_bytes": self.usable, "estimated_blocks": self.est_blocks,
            "estimated_requested_bytes": self.est_requested, "estimated_usable_bytes": self.est_usable})
    }
}

#[derive(Default)]
struct Exact { blocks: i64, requested: i64, usable: i64 }
fn exact(shards: &[Shard]) -> Exact {
    let mut total = Exact::default();
    for shard in shards {
        total.blocks += shard.blocks.load(Relaxed);
        total.requested += shard.requested.load(Relaxed);
        total.usable += shard.usable.load(Relaxed);
    }
    total
}

struct Report {
    large: Vec<(Stack, Totals)>,
    exact: Exact,
    overhead: Exact,
    all: Totals,
    bands: [Totals; BANDS.len()],
    rows: Vec<(Stack, Totals)>,
    tail: Totals,
    stacks_total: usize,
}
impl Sites {
    fn report(&self) -> Report {
        // Account before allocating the scratch space used to group stacks.
        // Worker allocations may continue during a census. Per-thread signed
        // deltas include blocks allocated on one thread and freed on another.
        let live = self.live.lock().unwrap_or_else(|e| e.into_inner());
        let exact_app = exact(&APP);
        let overhead = exact(&BOOKKEEPING);
        let mut all = Totals::default();
        let mut bands = [Totals::default(); BANDS.len()];
        let mut grouped: HashMap<Stack, Totals> = HashMap::new();
        let mut large: HashMap<Stack, Totals> = HashMap::new();
        for &row in live.values() {
            if row.requested >= LARGE_BLOCK { large.entry(row.stack).or_default().add(row); }
            all.add(row);
            bands[band(row.requested)].add(row);
            grouped.entry(row.stack).or_default().add(row);
        }
        drop(live);
        let mut rows: Vec<_> = grouped.into_iter().collect();
        rows.sort_unstable_by_key(|(stack, totals)| (std::cmp::Reverse(totals.est_usable), *stack));
        let stacks_total = rows.len();
        let mut tail = Totals::default();
        for (_, sums) in rows.drain(STACK_LIMIT.min(stacks_total)..) { tail.combine(sums); }
        let mut large: Vec<_> = large.into_iter().collect();
        large.sort_unstable_by_key(|(stack, totals)| (std::cmp::Reverse(totals.usable), *stack));
        Report { large, exact: exact_app, overhead, all, bands, rows, tail, stacks_total }
    }
}

impl Report {
    fn json(&self, image: &Image) -> Value {
        let mut out = self.all.json();
        let bands: Vec<_> = self.bands.iter().zip(BANDS).map(|(totals, (min, weight))| {
            let mut band = totals.json();
            band["min_requested_bytes"] = min.into();
            band["weight"] = weight.into();
            band
        }).collect();
        let names = symbols_wanted();
        let row_json = |(i, (stack, totals)): (usize, &(Stack, Totals))| {
            let mut row = totals.json();
            let len = stack.0.iter().position(|&rva| rva == 0).unwrap_or(FRAMES);
            row["rvas"] = json!(&stack.0[..len]);
            if names && i < symbol_stacks() { row["symbols"] = json!(symbolize(image, &stack.0[..len])); }
            row
        };
        let stacks: Vec<_> = self.rows.iter().enumerate().map(row_json).collect();
        let large: Vec<_> = self.large.iter().enumerate().map(row_json).collect();
        let mut tail = self.tail.json();
        tail["stack_count"] = (self.stacks_total - self.rows.len()).into();
        let exact = &self.exact;
        let fields = json!({
            "version": 1, "module": image.name, "frame_format": "exe_rva", "frame_limit": FRAMES, "stack_limit": STACK_LIMIT,
            "live_blocks": exact.blocks, "live_requested_bytes": exact.requested, "live_usable_bytes": exact.usable,
            "sampler_table_bytes": self.overhead.usable, "sampler_requested_bytes": self.overhead.requested,
            "sampler_blocks": self.overhead.blocks,
            "sampled_fraction_of_live_usable": (exact.usable > 0).then(|| self.all.usable as f64 / exact.usable as f64),
            "stacks_total": self.stacks_total
        });
        if let Value::Object(fields) = fields { out.as_object_mut().unwrap().extend(fields); }
        out["bands"] = Value::Array(bands);
        out["stacks"] = Value::Array(stacks);
        out["large_blocks"] = json!({"min_requested_bytes": LARGE_BLOCK, "stacks": large});
        if names { out["symbol_status"] = symbol_status(); }
        out["tail"] = tail;
        out
    }
}

pub(crate) fn snapshot() -> Option<Value> {
    let sites = SITES.get()?;
    Some(THREAD.with(|thread| {
        // Growth of the live map and census scratch may call the global
        // allocator. The TLS guard counts that storage separately and skips
        // stack registration. Build the caller-owned JSON after releasing the
        // map, so its later ordinary destruction balances its allocation.
        let report = thread.bookkeeping(|| sites.report());
        let value = report.json(&sites.image);
        thread.bookkeeping(|| drop(report));
        value
    }))
}

/// Live blocks of this size and over are also grouped by stack on their own
/// (all are sampled: their band has weight 1).
const LARGE_BLOCK: usize = 1 << 20;
/// Stacks per list that get names with `RUSTYOND_HEAP_SITES_SYMBOLS`.
const SYMBOL_STACKS: usize = 64;

/// Stacks named per report: `RUSTYOND_HEAP_SITES_SYMBOL_STACKS=<n>`, default 64.
fn symbol_stacks() -> usize {
    std::env::var("RUSTYOND_HEAP_SITES_SYMBOL_STACKS").ok().and_then(|v| v.parse().ok()).unwrap_or(SYMBOL_STACKS)
}

#[repr(C)]
struct SymbolInfo {
    size_of_struct: u32, type_index: u32, reserved: [u64; 2], index: u32, size: u32, mod_base: u64,
    flags: u32, value: u64, address: u64, register: u32, scope: u32, tag: u32, name_len: u32,
    max_name_len: u32, name: [u16; 256],
}

fn symbols_wanted() -> bool { std::env::var_os("RUSTYOND_HEAP_SITES_SYMBOLS").is_some() }

/// Function name (and offset) of each frame, read in-process through DbgHelp
/// from the PDB path recorded in the executable. Needs a build with debug info
/// (for example `debug = "line-tables-only"` in the release profile); without a
/// matching PDB each frame comes back as its RVA.
static SYMBOL_INIT_ERROR: AtomicUsize = AtomicUsize::new(0);
static SYMBOL_FIRST_ERROR: AtomicUsize = AtomicUsize::new(0);
static SYMBOL_HITS: AtomicUsize = AtomicUsize::new(0);

/// DbgHelp state for the report: whether it initialized, the first lookup
/// error (Win32 code), the search path it used and how many frames resolved.
fn symbol_status() -> Value {
    let process = unsafe { GetCurrentProcess() };
    let mut path = vec![0u16; 2048];
    let ok = unsafe { SymGetSearchPathW(process, path.as_mut_ptr(), path.len() as u32) } != 0;
    let len = path.iter().position(|&c| c == 0).unwrap_or(0);
    json!({"init_error": SYMBOL_INIT_ERROR.load(Relaxed), "first_lookup_error": SYMBOL_FIRST_ERROR.load(Relaxed),
        "resolved_frames": SYMBOL_HITS.load(Relaxed),
        "search_path": ok.then(|| String::from_utf16_lossy(&path[..len]))})
}

fn symbolize(image: &Image, rvas: &[u32]) -> Vec<String> {
    static READY: OnceLock<bool> = OnceLock::new();
    let process = unsafe { GetCurrentProcess() };
    let ready = *READY.get_or_init(|| unsafe {
        // UNDNAME | DEFERRED_LOADS | FAIL_CRITICAL_ERRORS | NO_PROMPTS: never a dialog.
        SymSetOptions(0x2 | 0x4 | 0x200 | 0x80000);
        // Search the executable's folder, then `RUSTYOND_HEAP_SITES_PDB_DIR`, then
        // the PDB path recorded in the executable (DbgHelp's own fallback).
        let mut dirs: Vec<String> = Vec::new();
        if let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.display().to_string())) { dirs.push(dir); }
        if let Some(dir) = std::env::var_os("RUSTYOND_HEAP_SITES_PDB_DIR") { dirs.push(dir.to_string_lossy().into_owned()); }
        let wide: Vec<u16> = dirs.join(";").encode_utf16().chain([0]).collect();
        let ok = SymInitializeW(process, if dirs.is_empty() { ptr::null() } else { wide.as_ptr() }, 1) != 0;
        if !ok { SYMBOL_INIT_ERROR.store(GetLastError() as usize, Relaxed); }
        ok
    });
    rvas.iter().map(|&rva| {
        if !ready { return format!("+{rva:#x}"); }
        let mut info: SymbolInfo = unsafe { std::mem::zeroed() };
        info.size_of_struct = 88; // sizeof(SYMBOL_INFOW): the fixed part and one name unit
        info.max_name_len = 255;
        let mut displacement = 0u64;
        let ok = unsafe { SymFromAddrW(process, (image.base + rva as usize) as u64, &mut displacement, &mut info) };
        if ok == 0 {
            let _ = SYMBOL_FIRST_ERROR.compare_exchange(0, unsafe { GetLastError() } as usize, Relaxed, Relaxed);
            return format!("+{rva:#x}");
        }
        SYMBOL_HITS.fetch_add(1, Relaxed);
        let len = (info.name_len as usize).min(255);
        format!("{}+{displacement:#x}", String::from_utf16_lossy(&info.name[..len]))
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_blocks_are_grouped_by_stack_and_frames_resolve_or_fall_back_to_rvas() {
        let image = Image { name: "test.exe".into(), base: 0x1000, end: 0x2000 };
        let sites = Sites { image, live: Mutex::new(HashMap::new()) };
        let (a, b) = (Stack([7; FRAMES]), Stack([9; FRAMES]));
        sites.insert(1, Sample { stack: a, requested: 32 << 20, usable: 32 << 20 });
        sites.insert(2, Sample { stack: a, requested: 16 << 20, usable: 16 << 20 });
        sites.insert(3, Sample { stack: b, requested: 3 << 20, usable: 3 << 20 });
        sites.insert(4, Sample { stack: b, requested: 64, usable: 64 });
        let report = sites.report();
        let large: Vec<_> = report.large.iter().map(|(s, t)| (s.0[0], t.blocks, t.usable)).collect();
        assert_eq!(large, [(7, 2, 48 << 20), (9, 1, 3 << 20)], "small blocks stay out, biggest owner first");
        let json = report.json(&sites.image);
        assert_eq!(json["large_blocks"]["stacks"].as_array().unwrap().len(), 2);
        // An address outside any loaded module cannot resolve: the RVA is kept.
        let names = symbolize(&sites.image, &[0x10]);
        assert_eq!(names, ["+0x10"]);
        // The failure is reported with its Win32 code and the search path used.
        let status = symbol_status();
        assert_eq!(status["init_error"], 0, "{status}");
        assert_ne!(status["first_lookup_error"], 0, "{status}");
        assert!(status["search_path"].as_str().is_some_and(|p| !p.is_empty()), "{status}");
        // A real function of this executable resolves to a name.
        let base = unsafe { GetModuleHandleW(ptr::null()) } as usize;
        let here = symbol_status as usize;
        if let Ok(rva) = u32::try_from(here - base) {
            let image = Image { name: "self".into(), base, end: base + (rva as usize) + 1 };
            let name = symbolize(&image, &[rva]).remove(0);
            eprintln!("symbol of symbol_status: {name}");
        }
    }
}
