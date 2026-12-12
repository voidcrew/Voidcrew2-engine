//! Report-only value scan (design-reclaim 3.2, build step 1). At a scheduler
//! boundary with no interpreter frame, native call or level operation active,
//! visit every holder of a `Val` once and set a bit per dynamic string,
//! appearance and pixloc id seen. Nothing is freed. Each cycle prints one
//! `[value-gc]` line: what a sweep would free, how long the scan stopped the
//! VM thread, and (in guard mode) every later read of a string id the scan
//! found unheld. Switch: `RUSTYOND_VALUE_GC=observe|guard`; the scan runs after
//! every `RUSTYOND_VALUE_GC_INTERVAL` (default 1) completed unload collections,
//! or at every quiescent tick with `RUSTYOND_TEST_VALUE_GC=tick`.
//!
//! Holders are classed in two groups. Live holders: native stores and sleeping
//! tasks (`for_each_transient_value`), globals, class defaults, every object
//! row (deleted rows too), list items and associations, tile fields, animation
//! steps, and the entries of appearances a live holder names (transitively).
//! Tables that never free: appearance entries nobody names, tile image rows and
//! the wire field and default caches. A string held only by the second group is
//! `table_only`; one held by neither is `unheld` and is what a string sweep could
//! free once the tables can let go of nothing they still name.
use std::cell::Cell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use serde_json::{Value, json};

use super::appearance::APPEARANCE;
use super::state::{PIXLOC_TAG, Val, Vm};

mod pages;
pub(crate) use pages::{FieldPage, FieldPages};
pub(crate) use pages::PAGE as FIELD_PAGE_SIZE;
use pages::PAGE;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Mode { Off, Observe, Guard }

pub(crate) fn mode() -> Mode {
    static MODE: std::sync::OnceLock<Mode> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("RUSTYOND_VALUE_GC").as_deref() {
        Ok("observe") => Mode::Observe,
        Ok("guard") => Mode::Guard,
        Ok("off") | Err(_) => Mode::Off,
        Ok(other) => panic!("invalid RUSTYOND_VALUE_GC={other} (off, observe, guard)"),
    })
}

/// Record the creating proc or native site of each string and appearance row.
pub(crate) fn producers_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RUSTYOND_STRING_PRODUCERS").is_some())
}

/// `RUSTYOND_STRING_PAGE_BYTES=<n>`: short string text goes in pages allocated
/// once at exactly `n` bytes (at least 4096) and sealed when the next row does
/// not fit, instead of pages grown by doubling and then shrunk. Every page is
/// then one allocator size class, so a page freed by reclaim can be reused by
/// the next one. Unset or 0: off.
pub(crate) fn string_page_bytes() -> usize {
    static BYTES: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *BYTES.get_or_init(|| match std::env::var("RUSTYOND_STRING_PAGE_BYTES") {
        Err(_) => 0,
        Ok(text) => match text.parse::<usize>() {
            Ok(0) => 0,
            Ok(n) if n >= 4096 => n,
            _ => panic!("invalid RUSTYOND_STRING_PAGE_BYTES={text} (0, or at least 4096)"),
        },
    })
}

/// Free unheld strings (design step 3): on by default, `RUSTYOND_STRING_RECLAIM=off`
/// turns it off. Runs the scan on the same schedule as `RUSTYOND_VALUE_GC` (observe
/// unless that switch says guard, in which case released ids are never reissued).
pub(crate) fn string_reclaim() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| match std::env::var("RUSTYOND_STRING_RECLAIM").as_deref() {
        Ok("on") | Err(_) => true,
        Ok("off") => false,
        Ok(other) => panic!("invalid RUSTYOND_STRING_RECLAIM={other} (off, on)"),
    })
}

/// Bytes of live rows copied out of sparse string pages per sweep.
const COMPACT_BUDGET: usize = 4 << 20;
/// Default periodic scan interval in ticks when no planet unloads occur
/// (`RUSTYOND_VALUE_GC_TICKS`; `0` disables the periodic/allocation fallback).
const PERIODIC_TICKS_DEFAULT: u64 = 200;
/// Dynamic string insertions since the last scan that trigger an earlier
/// periodic scan once at least `ALLOC_TRIGGER_MIN_TICKS` have elapsed.
const ALLOC_TRIGGER_STRINGS: u64 = 8192;
const ALLOC_TRIGGER_MIN_TICKS: u64 = 20;

/// How long a scan no unload asked for may wait, in ticks and in strings made
/// since the last one.
#[derive(Clone, Copy)]
struct Age { ticks: u64, strings: u64 }

/// A served world scans in the spare time after a tick once this old. The scan
/// stops the game thread for tens of milliseconds, so inside a tick it made
/// that tick long; the strings it frees are a few megabytes a minute.
const SPARE_AGE: Age = Age { ticks: 1200, strings: 64 * 1024 };
/// A served world that never has that much spare time scans at the ordinary
/// tick boundary once this old.
const BUSY_AGE: Age = Age { ticks: 6000, strings: 1024 * 1024 };
/// Assumed stop of a scan before the first one of the round is timed.
const FIRST_PAUSE: std::time::Duration = std::time::Duration::from_millis(30);
/// Spare time left over after a scan, for the next tick to start on time.
const SPARE_MARGIN: std::time::Duration = std::time::Duration::from_millis(3);

/// `RUSTDREAM_DISABLE=value_gc_spare_time`: scan on the fixed period inside the tick.
fn spare_time_scans() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("RUSTYOND_VALUE_GC_TICKS").is_none()
            && crate::tick_gate::feature_enabled("value_gc_spare_time")
    })
}

fn serial() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RUSTYOND_VALUE_GC_SERIAL").is_some())
}

/// Run the serial mark after the parallel one and require the same marks (M11).
fn check() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RUSTYOND_VALUE_GC_CHECK").is_some() || cfg!(test))
}

/// `RUSTYOND_VALUE_GC_THREADS=<n>`: the parallel mark runs on n threads of its
/// own (the VM thread and n - 1 scoped threads) instead of the job pool.
/// Unset or 0: the job pool.
fn scan_threads() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("RUSTYOND_VALUE_GC_THREADS").ok().map_or(0, |v| v.parse()
        .unwrap_or_else(|_| panic!("invalid RUSTYOND_VALUE_GC_THREADS={v} (a thread count)"))))
}

/// How the parallel mark walks list storage.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ListWalk {
    /// Every issued list ID through the index (the original walk).
    Ids,
    /// Physical item rows, then association rows: the same holders as the serial mark.
    Rows,
    /// `Rows`, skipping rows found holding no string, appearance or pixloc by an
    /// earlier scan and not handed out mutably since (`ListRows` clears the bit
    /// on every `get_mut`, so on every write).
    SkipPlain,
    /// `SkipPlain`, and also skip rows that held text when scanned and are not
    /// handed out mutably since: their text is counted per string in a
    /// `CleanTable`, and the first `get_mut` or `take` of such a row takes it
    /// back out. A string with a non-zero count is held. A row holding an
    /// appearance or pixloc is never made clean, so their marks stay exact.
    SkipClean,
}

/// `RUSTYOND_VALUE_GC_ROWS`: `clean` (the default: rows, skipping plain and
/// clean rows), `skip` (skipping plain rows), `1` (every row), `0`/`off` (IDs).
fn list_walk() -> ListWalk {
    static WALK: std::sync::OnceLock<ListWalk> = std::sync::OnceLock::new();
    *WALK.get_or_init(|| match std::env::var("RUSTYOND_VALUE_GC_ROWS").as_deref() {
        Ok("0") | Ok("off") => ListWalk::Ids,
        Ok("1") | Ok("on") => ListWalk::Rows,
        Ok("skip") => ListWalk::SkipPlain,
        Err(_) | Ok("clean") => ListWalk::SkipClean,
        Ok(other) => panic!("invalid RUSTYOND_VALUE_GC_ROWS={other} (off, 1, skip, clean)"),
    })
}

/// `RUSTYOND_VALUE_GC_SWEEP_SLICE_US=<us>`: string release and page
/// compaction leave the scan's pause and run at the following scheduler
/// boundaries, at most this many microseconds each. A row is released only if
/// it is still condemned (not read or made again since the scan). Default 1000;
/// 0: the sweep runs inside the pause.
fn sweep_slice_us() -> u64 {
    static N: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("RUSTYOND_VALUE_GC_SWEEP_SLICE_US").ok().map_or(1000, |v| v.parse()
        .unwrap_or_else(|_| panic!("invalid RUSTYOND_VALUE_GC_SWEEP_SLICE_US={v} (microseconds)"))))
}

/// Warm-up before the first scan of a round, when `RUSTYOND_VALUE_GC_APPEARANCES=cached`
/// or `RUSTYOND_VALUE_GC_ROWS=skip|clean` is on: at quiet scheduler boundaries
/// without a scan, at most this many microseconds each, build what that first
/// scan would otherwise build inside its pause (the class-default values, the
/// appearance cache, the list rows' plain and clean bits).
/// `RUSTYOND_VALUE_GC_WARM_US=<us>`, default 1000; 0 turns it off. It does
/// nothing unless one of those switches is on.
fn warm_slice_us() -> u64 {
    static N: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("RUSTYOND_VALUE_GC_WARM_US").ok().map_or(1000, |v| v.parse()
        .unwrap_or_else(|_| panic!("invalid RUSTYOND_VALUE_GC_WARM_US={v} (microseconds)"))))
}

/// `RUSTYOND_VALUE_GC_OBJECT_STATS=1`: measurement only. Each scan counts the
/// object slots and tiles that hold no string, appearance or pixloc (field
/// names included), and, from a fingerprint of their fields kept per slot,
/// those unchanged since the previous scan. Default off.
fn object_stats() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("RUSTYOND_VALUE_GC_OBJECT_STATS").is_ok_and(|v| v == "1"))
}

/// Appearance entries added to the cache per warm step (the deadline is checked
/// between steps). 1024 took up to 81 ms in one step during init.
const WARM_APPEARANCE_BATCH: usize = 64;

/// Ticks between the starts of two warm passes over the list rows.
const WARM_PASS_GAP_TICKS: u64 = 20;

/// `RUSTYOND_VALUE_GC_APPEARANCES=cached`: appearance entries are immutable
/// and never freed, so the strings and pixlocs they name are collected once per
/// entry into a cache that each scan extends by the entries added since, and
/// the scan marks the cache as a table holder instead of walking every entry
/// and closing over the live ones. Release decisions are the same; the report
/// then counts text held only by appearances as `table_only` and does not
/// follow nested appearances. On by default; `=walk` turns it off.
fn cached_appearances() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| match std::env::var("RUSTYOND_VALUE_GC_APPEARANCES").as_deref() {
        Ok("cached") | Err(_) => true,
        Ok("walk") => false,
        Ok(other) => panic!("invalid RUSTYOND_VALUE_GC_APPEARANCES={other} (walk, cached)"),
    })
}

fn every_tick() -> bool {
    static TICK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *TICK.get_or_init(|| std::env::var("RUSTYOND_TEST_VALUE_GC").is_ok_and(|v| v == "tick"))
}

fn interval() -> u64 {
    static N: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("RUSTYOND_VALUE_GC_INTERVAL").ok()
        .map_or(1, |v| v.parse::<u64>().expect("invalid RUSTYOND_VALUE_GC_INTERVAL").max(1)))
}

/// Periodic tick interval for dynamic-string reclamation when no planet unloads
/// occur (`RUSTYOND_VALUE_GC_TICKS`, default 200; 0 disables periodic/alloc fallback).
pub(crate) fn periodic_ticks() -> u64 {
    static N: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("RUSTYOND_VALUE_GC_TICKS").ok()
        .map_or(PERIODIC_TICKS_DEFAULT, |v| v.parse::<u64>()
            .unwrap_or_else(|_| panic!("invalid RUSTYOND_VALUE_GC_TICKS={v} (ticks, or 0 for off)"))))
}

// ---- creating sites -------------------------------------------------------

/// Native code that creates values outside the proc it runs under.
pub(crate) const SITE_LIGHTING: u32 = 1;
pub(crate) const SITE_LEVEL_STACK: u32 = 2;
pub(crate) const SITE_LEVEL_BRIDGE: u32 = 3;
const SITE_NAMES: [&str; 4] = ["", "<native: lighting holder>", "<native: level stack>", "<native: level bridge>"];
pub(crate) const NATIVE: u32 = 0x8000_0000;

thread_local! { static SITE: Cell<u32> = const { Cell::new(0) }; }

/// Attribute values made while this guard lives to a native site.
pub(crate) struct Site(u32);
impl Site {
    pub(crate) fn enter(code: u32) -> Self { Site(SITE.with(|s| s.replace(code))) }
}
impl Drop for Site {
    fn drop(&mut self) { SITE.with(|s| s.set(self.0)); }
}

/// The origin recorded for a new row: a native site when one is active, else the proc.
pub(crate) fn origin_of(proc: usize) -> u32 {
    let site = SITE.with(Cell::get);
    if site != 0 { NATIVE | site } else { u32::try_from(proc).unwrap_or(u32::MAX) }
}

fn origin_name(origin: u32, procs: &[String]) -> String {
    if origin == u32::MAX { return "<no proc>".into(); }
    if origin & NATIVE != 0 {
        return SITE_NAMES.get((origin & !NATIVE) as usize).copied().unwrap_or("<native>").into();
    }
    procs.get(origin as usize).cloned().unwrap_or_else(|| format!("<proc {origin}>"))
}

// ---- bit sets -------------------------------------------------------------

#[derive(Default, Clone)]
pub(crate) struct Bits(Vec<u64>);
impl Bits {
    pub(crate) fn with_len(n: usize) -> Self { Bits(vec![0; n.div_ceil(64)]) }
    #[inline]
    pub(crate) fn set(&mut self, i: usize) -> bool {
        let Some(w) = self.0.get_mut(i / 64) else { return false };
        let bit = 1u64 << (i % 64);
        let new = *w & bit == 0;
        *w |= bit;
        new
    }
    #[inline]
    pub(crate) fn get(&self, i: usize) -> bool { self.0.get(i / 64).is_some_and(|w| w & (1 << (i % 64)) != 0) }
    #[inline]
    pub(crate) fn clear(&mut self, i: usize) { if let Some(w) = self.0.get_mut(i / 64) { *w &= !(1 << (i % 64)); } }
    pub(crate) fn count(&self) -> usize { self.0.iter().map(|w| w.count_ones() as usize).sum() }
}

// ---- guard: reads of ids the scan found unheld ----------------------------

/// String rows the last scan found unheld. A read by id of one is a holder the
/// scan missed (`rescued`); an intern hit is the text being made again
/// (`revived`). Either makes the row live again. Workers read text inside
/// frozen windows, so the bits are atomic.
pub(crate) struct Condemned {
    bits: Vec<AtomicU64>,
    rescued: AtomicU64,
    revived: AtomicU64,
    sites: Mutex<Vec<(u32, String, u64)>>,
}

impl Condemned {
    fn new(bits: &Bits) -> Self {
        Self { bits: bits.0.iter().map(|&w| AtomicU64::new(w)).collect(), rescued: AtomicU64::new(0),
            revived: AtomicU64::new(0), sites: Mutex::new(Vec::new()) }
    }

    #[inline]
    fn take(&self, index: usize) -> bool {
        let Some(word) = self.bits.get(index / 64) else { return false };
        let bit = 1u64 << (index % 64);
        word.load(Relaxed) & bit != 0 && word.fetch_and(!bit, Relaxed) & bit != 0
    }

    /// Still condemned: neither read nor made again since the scan that condemned it.
    #[inline]
    fn still(&self, index: usize) -> bool {
        self.bits.get(index / 64).is_some_and(|w| w.load(Relaxed) & (1 << (index % 64)) != 0)
    }

    #[inline]
    pub(crate) fn read(&self, index: usize) {
        if !self.take(index) { return; }
        self.rescued.fetch_add(1, Relaxed);
        let proc = crate::crash_record::current_proc();
        let thread = std::thread::current().name().unwrap_or("unnamed").to_string();
        let mut sites = self.sites.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(row) = sites.iter_mut().find(|(p, t, _)| *p == proc && *t == thread) {
            row.2 += 1;
        } else if sites.len() < 64 {
            sites.push((proc, thread, 1));
        }
    }

    #[inline]
    pub(crate) fn revive(&self, index: usize) {
        if self.take(index) { self.revived.fetch_add(1, Relaxed); }
    }

    fn report(&self, procs: &[String]) -> Value {
        let sites = self.sites.lock().unwrap_or_else(|e| e.into_inner());
        json!({"rescued": self.rescued.load(Relaxed), "revived": self.revived.load(Relaxed),
            "rescue_sites": sites.iter().map(|(p, t, n)| json!({"proc": origin_name(*p, procs), "thread": t, "reads": n}))
                .collect::<Vec<_>>()})
    }
}

// ---- the scan ---------------------------------------------------------------

#[derive(Default)]
pub(crate) struct ScanState {
    cycles: u64,
    last_unloads: u64,
    last_allocs: u64,
    /// Strings and appearances unheld in the previous cycle, for the two-phase count.
    previous_strings: Bits,
    previous_appearances: Bits,
    pub(crate) last: Option<Value>,
    last_tick: Option<u64>,
    /// The serve loop offers spare time, so the tick boundary may wait for it.
    spare_offered: bool,
    /// How long the last scan stopped the game thread.
    last_pause: Option<std::time::Duration>,
    deferred: u64,
    guard_totals: [u64; 2],
    /// Distinct string, appearance and pixloc values in class defaults.
    class_default_values: Option<std::rc::Rc<Vec<Val>>>,
    /// Deferred sweep (`sweep_slice_us`): rows to release, then compaction.
    sweep: DeferredSweep,
    /// Tests: the slice budget instead of the environment switch.
    slice_us: Option<u64>,
    /// `ListWalk::SkipClean`: text counts of clean list rows.
    clean_table: Option<std::sync::Arc<super::lists::CleanTable>>,
    /// `cached_appearances`: what entries below `upto` name.
    appearance_cache: AppearanceCache,
    /// Warm-up before the first scan (`warm_slice_us`).
    warm: Warm,
    /// Tests: the warm budget instead of the environment switch.
    warm_us: Option<u64>,
    /// `object_stats`: field fingerprints per object slot and per tile slot.
    fingerprints: [Vec<AtomicU64>; 2],
    test_object_stats: bool,
}

impl ScanState {
    fn aged(&self, age: Age, now: u64, allocations: u64) -> bool {
        let elapsed = now.saturating_sub(self.last_tick.unwrap_or(0));
        age.ticks > 0 && now > 0 && (
            elapsed >= age.ticks
            || (elapsed >= ALLOC_TRIGGER_MIN_TICKS
                && allocations.saturating_sub(self.last_allocs) >= age.strings)
        )
    }
}

#[derive(Default)]
struct Warm {
    /// Class-default rows read so far and the distinct values they hold.
    defaults_cursor: usize,
    defaults_seen: std::collections::HashSet<(u8, u32)>,
    /// Next physical list row of the current pass, and where the pass started.
    list_cursor: usize,
    list_pass_started: Option<u64>,
    list_tick: Option<u64>,
    list_slice_rows: usize,
    list_passes: u64,
    list_rows: u64,
    slices: u64,
    page_cursor: usize,
    page_passes: u64,
    page_batch: usize,
    page_tick: Option<u64>,
    page_max_ms: f64,
    total_ms: f64,
    max_slice_ms: f64,
    max_slice_tick: u64,
    /// Longest step of each stage: class defaults, appearance cache, list slice, and
    /// the wait for the job pool to freeze inside a list slice.
    max_stage_ms: [f64; 4],
}

impl Warm {
    fn report(&self, upto: usize) -> Value {
        json!({"slices": self.slices, "total_ms": self.total_ms, "max_slice_ms": self.max_slice_ms,
            "field_page_passes": self.page_passes, "max_field_page_slice_ms": self.page_max_ms,
            "class_default_rows": self.defaults_cursor, "appearance_cache_upto": upto,
            "list_passes": self.list_passes, "list_rows_visited": self.list_rows, "list_slice_rows": self.list_slice_rows,
            "max_slice_tick": self.max_slice_tick, "max_defaults_ms": self.max_stage_ms[0],
            "max_appearances_ms": self.max_stage_ms[1], "max_list_slice_ms": self.max_stage_ms[2],
            "max_list_freeze_wait_ms": self.max_stage_ms[3]})
    }
}

#[derive(Default)]
struct AppearanceCache {
    upto: usize,
    strings: Vec<u64>, // by dynamic string index
    pixlocs: Vec<u64>,
    names: usize,
    values: u64,
}

impl AppearanceCache {
    fn set(words: &mut Vec<u64>, i: usize) {
        if words.len() <= i / 64 { words.resize(i / 64 + 1, 0); }
        words[i / 64] |= 1 << (i % 64);
    }

    fn extend(&mut self, statics: u32, entries: &[super::state::Fields]) {
        self.extend_some(statics, entries, usize::MAX);
    }

    /// `extend` by at most `max` entries.
    fn extend_some(&mut self, statics: u32, entries: &[super::state::Fields], max: usize) {
        if entries.len() < self.upto { *self = Self::default(); }
        let end = entries.len().min(self.upto.saturating_add(max));
        for fields in &entries[self.upto..end] {
            for (field, v) in fields.entries() {
                if let Some(i) = field.checked_sub(statics) { Self::set(&mut self.strings, i as usize); self.names += 1; }
                self.values += 1;
                match v.tag {
                    0x06 | 0x0d | 0x27 => if let Some(i) = v.data.checked_sub(statics) { Self::set(&mut self.strings, i as usize); },
                    PIXLOC_TAG => Self::set(&mut self.pixlocs, v.data as usize),
                    _ => {}
                }
            }
        }
        self.upto = end;
    }

    fn mark(&self, m: &mut Marks) {
        for (w, c) in m.strings[1].0.iter_mut().zip(&self.strings) { *w |= c; }
        for (w, c) in m.pixlocs.0.iter_mut().zip(&self.pixlocs) { *w |= c; }
    }
}

#[derive(Default)]
struct DeferredSweep {
    rows: Vec<u32>,
    compact: bool,
    slices: u64,
    max_slice_ms: f64,
    total_ms: f64,
    released: u64,
    released_bytes: u64,
    kept: u64,
    evacuated_pages: u64,
    evacuated_bytes: u64,
    dropped: u64,
}

impl DeferredSweep {
    fn report(&self) -> Value {
        json!({"slices": self.slices, "max_slice_ms": self.max_slice_ms, "total_ms": self.total_ms,
            "released": self.released, "released_bytes": self.released_bytes, "kept_read_or_remade": self.kept,
            "evacuated_pages": self.evacuated_pages, "evacuated_bytes": self.evacuated_bytes,
            "unfinished_rows_dropped": self.dropped})
    }
}

/// Holder kinds, for the per-holder value counts.
const HOLDERS: [&str; 9] = ["transient", "globals", "class_defaults", "objects_and_tiles", "lists",
    "animations", "live_appearances", "dead_appearances", "permanent_tables"];

pub(crate) struct Marks {
    statics: u32,
    pub(crate) strings: [Bits; 2],     // [live, table]
    appearances: [Bits; 2],
    pixlocs: Bits,
    names: usize,
    values: [u64; HOLDERS.len()],
    work: Vec<u32>,
    /// Wall time of each mark step, and for the parallel step the summed
    /// worker time per holder kind and the number of threads that took part.
    phases: Vec<(&'static str, f64)>,
}

impl Marks {
    fn empty_like(&self) -> Self {
        let n = |b: &Bits| Bits(vec![0; b.0.len()]);
        Marks { statics: self.statics, strings: [n(&self.strings[0]), n(&self.strings[1])],
            appearances: [n(&self.appearances[0]), n(&self.appearances[1])], pixlocs: n(&self.pixlocs),
            names: 0, values: [0; HOLDERS.len()], work: Vec::new(), phases: Vec::new() }
    }

    /// M11: the parallel mark found everything the serial mark found.
    fn assert_covers(&self, serial: &Marks) {
        for (kind, mine, theirs) in [("string", &self.strings[0], &serial.strings[0]),
            ("appearance", &self.appearances[0], &serial.appearances[0]), ("pixloc", &self.pixlocs, &serial.pixlocs)] {
            let missed = mine.0.iter().zip(&theirs.0).map(|(a, b)| (b & !a).count_ones()).sum::<u32>();
            assert_eq!(missed, 0, "parallel value scan missed {missed} {kind} ids the serial scan marked");
        }
    }

    #[inline]
    fn string(&mut self, id: u32, table: usize) {
        if let Some(i) = id.checked_sub(self.statics) { self.strings[table].set(i as usize); }
    }

    /// `table` is 0 for a live holder, 1 for a table that never frees.
    #[inline]
    fn value(&mut self, v: Val, table: usize, holder: usize) {
        self.values[holder] += 1;
        match v.tag {
            0x06 | 0x0d | 0x27 => self.string(v.data, table),
            APPEARANCE => {
                if self.appearances[table].set(v.data as usize) && table == 0 { self.work.push(v.data); }
            }
            PIXLOC_TAG => { self.pixlocs.set(v.data as usize); }
            _ => {}
        }
    }

    /// A string id used as a field key.
    #[inline]
    fn name(&mut self, id: u32, table: usize) {
        if id >= self.statics { self.names += 1; self.string(id, table); }
    }
}

impl Vm<'_> {
    /// Called at the scheduler boundary after the tick collector. Runs a scan
    /// when one is due and the boundary is quiescent.
    pub(crate) fn value_scan_if_due(&self) {
        if mode() == Mode::Off && !string_reclaim() { return; }
        let unloads = self.world.ref_counts.borrow().completed_unloads;
        let now = self.now.get();
        let allocs = self.world.dyn_strings.borrow().allocations;
        let (due, by_unload) = {
            let state = self.value_scan.borrow();
            if every_tick() {
                (state.last_tick != Some(now), false)
            } else if unloads.saturating_sub(state.last_unloads) >= interval() {
                (true, true)
            } else {
                let age = if state.spare_offered { BUSY_AGE } else {
                    Age { ticks: periodic_ticks(), strings: ALLOC_TRIGGER_STRINGS }
                };
                (state.aged(age, now, allocs), false)
            }
        };
        if !due || !self.value_scan_quiet() { return; }
        self.value_scan_now(unloads, by_unload);
    }

    /// Serve loop, after a tick and the commands that came with it: run an aged
    /// scan if it fits in `spare`, the time left before the next tick is due.
    pub(crate) fn value_scan_in_spare_time(&self, spare: std::time::Duration) {
        if (mode() == Mode::Off && !string_reclaim()) || every_tick() || !spare_time_scans() { return; }
        let now = self.now.get();
        {
            let mut state = self.value_scan.borrow_mut();
            state.spare_offered = true;
            if spare < state.last_pause.unwrap_or(FIRST_PAUSE) + SPARE_MARGIN
                || !state.aged(SPARE_AGE, now, self.world.dyn_strings.borrow().allocations) { return; }
        }
        if !self.value_scan_quiet() { return; }
        let unloads = self.world.ref_counts.borrow().completed_unloads;
        self.value_scan_now(unloads, false);
    }

    fn value_scan_now(&self, unloads: u64, by_unload: bool) {
        let now = self.now.get();
        let started = std::time::Instant::now();
        match self.scan_values() {
            Ok(report) => {
                if mode() != Mode::Off || by_unload {
                    eprintln!("[value-gc] {report}");
                }
                let mut state = self.value_scan.borrow_mut();
                state.last_unloads = unloads;
                state.last_tick = Some(now);
                state.last_pause = Some(started.elapsed());
                state.last_allocs = self.world.dyn_strings.borrow().allocations;
                state.last = Some(report);
            }
            Err(reason) => {
                let mut state = self.value_scan.borrow_mut();
                state.deferred += 1;
                if !every_tick() && state.deferred.is_power_of_two() {
                    eprintln!("[value-gc] deferred {} times: {reason}", state.deferred);
                }
            }
        }
    }

    fn value_scan_quiet(&self) -> bool {
        self.exec.current_frame.get() == 0 && self.exec.active.try_borrow().is_ok_and(|a| a.is_empty())
            && self.exec.call_stack.try_borrow().is_ok_and(|c| c.is_empty())
    }

    /// One slice of a deferred sweep (`RUSTYOND_VALUE_GC_SWEEP_SLICE_US`), at a
    /// quiet scheduler boundary other than the scan's own: release rows that
    /// are still condemned, then compact sparse pages, within the time budget.
    pub(crate) fn value_sweep_step(&self) {
        let budget = { let s = self.value_scan.borrow(); s.slice_us.unwrap_or_else(sweep_slice_us) };
        if budget == 0 { return; }
        {
            let state = self.value_scan.borrow();
            if (state.sweep.rows.is_empty() && !state.sweep.compact) || state.last_tick == Some(self.now.get()) { return; }
        }
        if !self.value_scan_quiet() { return; }
        let start = std::time::Instant::now();
        let budget = std::time::Duration::from_micros(budget);
        let mut state = self.value_scan.borrow_mut();
        let sweep = &mut state.sweep;
        let mut pool = self.world.dyn_strings.borrow_mut();
        let dmb = self.strings;
        let mut changed = false;
        let mut n = 0u32;
        while let Some(&index) = sweep.rows.last() {
            n += 1;
            if n % 64 == 0 && start.elapsed() >= budget { break; }
            sweep.rows.pop();
            let index = index as usize;
            // A read or an intern hit since the scan cleared the bit: keep the row.
            let condemned = pool.guard.as_ref().is_some_and(|g| g.still(index));
            if !condemned { sweep.kept += 1; continue; }
            if let Some(bytes) = pool.release(dmb, index) {
                // Released rows leave the condemned set, as in the in-pause sweep.
                if let Some(g) = pool.guard.as_ref() { g.take(index); }
                sweep.released += 1;
                sweep.released_bytes += bytes as u64;
                changed = true;
            }
        }
        if sweep.rows.is_empty() && sweep.compact && start.elapsed() < budget {
            // Compaction in steps of 256 KiB copied until the budget runs out.
            loop {
                let (pages, copied) = pool.compact(256 << 10);
                sweep.evacuated_pages += pages as u64;
                sweep.evacuated_bytes += copied as u64;
                changed |= pages > 0;
                if pages == 0 { sweep.compact = false; break; }
                if start.elapsed() >= budget { break; }
            }
        }
        drop(pool);
        if changed { self.string_cache.replace(None); }
        let ms = start.elapsed().as_secs_f64() * 1e3;
        sweep.slices += 1;
        sweep.total_ms += ms;
        sweep.max_slice_ms = sweep.max_slice_ms.max(ms);
    }

    /// Collect class-default values from the warm cursor on, until `deadline`
    /// (checked every 64 classes) or the end; at the end the set is final.
    /// Class defaults never change once the world runs.
    fn class_defaults_step(&self, state: &mut ScanState, deadline: Option<std::time::Instant>) {
        if state.class_default_values.is_some() { return; }
        let rows = &self.world.class_defaults;
        let warm = &mut state.warm;
        let mut n = 0u32;
        while let Some(row) = rows.get(warm.defaults_cursor) {
            n += 1;
            if n % 64 == 0 && deadline.is_some_and(|d| std::time::Instant::now() >= d) { return; }
            for &(_, v) in row {
                if matches!(v.tag, 0x06 | 0x0d | 0x27 | APPEARANCE | PIXLOC_TAG) { warm.defaults_seen.insert((v.tag, v.data)); }
            }
            warm.defaults_cursor += 1;
        }
        let seen = std::mem::take(&mut warm.defaults_seen);
        state.class_default_values = Some(std::rc::Rc::new(seen.into_iter().map(|(tag, data)| Val { tag, data }).collect()));
    }

    /// The clean table, its counts sized for `strings` dynamic strings.
    fn sized_clean_table(&self, statics: u32, strings: usize) -> std::sync::Arc<super::lists::CleanTable> {
        let table = self.value_scan.borrow_mut().clean_table
            .get_or_insert_with(|| std::sync::Arc::new(super::lists::CleanTable::new(statics))).clone();
        let n = strings.div_ceil(64) * 64;
        let mut counts = table.counts.write().unwrap_or_else(|e| e.into_inner());
        if counts.len() < n { counts.resize_with(n, Default::default); }
        drop(counts);
        table
    }

    /// One warm-up slice (`warm_slice_us`) at a quiet boundary without a scan
    /// or a sweep slice: class defaults, then the appearance cache, then (only
    /// before the round's first scan) a part of a pass over the list rows that
    /// sets their plain and clean bits exactly as a scan would, keeping no marks.
    pub(crate) fn value_warm_step(&self) {
        if mode() == Mode::Off && !string_reclaim() { return; }
        self.warm_step_with(list_walk(), cached_appearances());
        if list_walk() == ListWalk::SkipClean && !serial() && !object_stats() { self.warm_field_pages(); }
    }

    /// Prepare one pass at startup, then only while an unload is draining.
    /// A write after a page was prepared invalidates it. Any remaining dirty
    /// pages are read directly at the original collection boundary.
    pub(super) fn warm_field_pages(&self) {
        let now = self.now.get();
        let pending = self.world.ref_counts.borrow().unload_pending();
        let (cursor, batch, budget) = {
            let s = self.value_scan.borrow();
            let w = &s.warm;
            let budget = s.warm_us.unwrap_or_else(warm_slice_us);
            if budget == 0 || w.page_tick == Some(now) || s.last_tick == Some(now)
                || !pending && (w.page_passes != 0 || s.class_default_values.is_none()) { return; }
            (w.page_cursor, if w.page_batch == 0 { 32 } else { w.page_batch }, budget)
        };
        if !self.value_scan_quiet() { return; }
        let started = std::time::Instant::now();
        self.heap().prepare_value_pages();
        let statics = self.strings.len() as u32;
        let mut next = 0;
        self.engine.jobs.with_frozen_world(self.world.shared(), |read, cx| {
            let (objects, tiles) = read.value_page_counts();
            let total = objects + tiles;
            let start = cursor.min(total);
            let end = (start + batch).min(total);
            cx.par_for(end - start, 2, |_, range, _| {
                for i in range {
                    let i = i + start;
                    let (tile, page) = if i >= objects { (true, i - objects) } else { (false, i) };
                    if let Some((entry, schema)) = read.value_page(tile, page) {
                        entry.lock().unwrap().prepare(statics, schema, |field| read.value_page_fields(tile, page, field));
                    }
                }
            });
            if end < total { next = end; }
        });
        let us = started.elapsed().as_micros() as u64;
        let mut state = self.value_scan.borrow_mut();
        let w = &mut state.warm;
        w.page_tick = Some(now);
        w.page_cursor = next;
        w.page_passes += u64::from(next == 0);
        w.page_max_ms = w.page_max_ms.max(us as f64 / 1000.0);
        w.page_batch = if us > budget { (batch / 2).max(1) }
            else if us < budget / 2 { (batch * 2).min(8192) } else { batch };
    }

    fn warm_step_with(&self, walk: ListWalk, cached: bool) {
        let skip = matches!(walk, ListWalk::SkipPlain | ListWalk::SkipClean);
        if !cached && !skip { return; }
        let now = self.now.get();
        let pending = self.world.ref_counts.borrow().unload_pending();
        let budget = {
            let s = self.value_scan.borrow();
            let budget = s.warm_us.unwrap_or_else(warm_slice_us);
            if budget == 0 || s.last_tick == Some(now) || !s.sweep.rows.is_empty() || s.sweep.compact { return; }
            let lists_due = skip && (s.cycles == 0 || (pending && s.warm.list_tick != Some(now)))
                && s.warm.list_pass_started.is_none_or(|t| s.warm.list_cursor > 0 || now >= t + WARM_PASS_GAP_TICKS);
            if s.class_default_values.is_some() && !lists_due
                && (!cached || s.appearance_cache.upto >= self.appearances.borrow().entries.len()) { return; }
            budget
        };
        if !self.value_scan_quiet() { return; }
        let start = std::time::Instant::now();
        let deadline = start + std::time::Duration::from_micros(budget);
        let statics = self.strings.len() as u32;
        // Each stage makes progress when it runs (at least 63 classes, 1024
        // appearance entries per batch or one list slice), so a tiny budget still finishes.
        let mut worked = false;
        let ms_since = |t: std::time::Instant| t.elapsed().as_secs_f64() * 1e3;
        {
            let mut state = self.value_scan.borrow_mut();
            if state.class_default_values.is_none() {
                self.class_defaults_step(&mut state, Some(deadline));
                worked = true;
                let ms = ms_since(start);
                state.warm.max_stage_ms[0] = state.warm.max_stage_ms[0].max(ms);
            }
            let stage = std::time::Instant::now();
            if cached && state.class_default_values.is_some() {
                let store = self.appearances.borrow();
                while state.appearance_cache.upto < store.entries.len() && (!worked || std::time::Instant::now() < deadline) {
                    state.appearance_cache.extend_some(statics, &store.entries, WARM_APPEARANCE_BATCH);
                    worked = true;
                }
            }
            let ms = ms_since(stage);
            state.warm.max_stage_ms[1] = state.warm.max_stage_ms[1].max(ms);
        }
        let lists_due = {
            let s = self.value_scan.borrow();
            skip && (s.cycles == 0 || (pending && s.warm.list_tick != Some(now))) && s.class_default_values.is_some()
                && s.warm.list_pass_started.is_none_or(|t| s.warm.list_cursor > 0 || now >= t + WARM_PASS_GAP_TICKS)
        };
        if lists_due && (!worked || std::time::Instant::now() < deadline) {
            let stage = std::time::Instant::now();
            self.warm_list_rows(walk, now, budget);
            let ms = ms_since(stage);
            let mut state = self.value_scan.borrow_mut();
            state.warm.max_stage_ms[2] = state.warm.max_stage_ms[2].max(ms);
        }
        let ms = start.elapsed().as_secs_f64() * 1e3;
        let mut state = self.value_scan.borrow_mut();
        if ms > state.warm.max_slice_ms { state.warm.max_slice_tick = now; }
        state.warm.slices += 1;
        state.warm.total_ms += ms;
        state.warm.max_slice_ms = state.warm.max_slice_ms.max(ms);
    }

    /// Visit the next physical list rows of the warm pass in a frozen window:
    /// a row the scan would find holding no marked value becomes plain, a row
    /// holding only text becomes clean (`SkipClean`), rows already plain or
    /// clean are passed over. The slice size adapts to the time budget.
    fn warm_list_rows(&self, walk: ListWalk, now: u64, budget_us: u64) {
        let started = std::time::Instant::now();
        let statics = self.strings.len() as u32;
        let strings = self.world.dyn_strings.borrow().len();
        let clean_table = (walk == ListWalk::SkipClean).then(|| self.sized_clean_table(statics, strings));
        self.lists().prepare_plain_rows(clean_table.as_ref());
        let (cursor, slice) = {
            let mut state = self.value_scan.borrow_mut();
            let w = &mut state.warm;
            if w.list_cursor == 0 { w.list_pass_started = Some(now); }
            if w.list_slice_rows == 0 { w.list_slice_rows = 65_536; }
            (w.list_cursor, w.list_slice_rows)
        };
        let mut end_out = cursor;
        let mut total_out = 0;
        let mut frozen_ms = 0.0;
        let window = std::time::Instant::now();
        self.engine.jobs.with_frozen_world(self.world.shared(), |read, cx| {
            frozen_ms = window.elapsed().as_secs_f64() * 1e3;
            let (item_rows, assoc_rows) = read.lists().physical_rows();
            let total = item_rows + assoc_rows;
            let start = cursor.min(total);
            let end = (start + slice).min(total);
            (end_out, total_out) = (end, total);
            cx.par_for(end - start, 4096, |_, range, _| {
                let counts = clean_table.as_ref().map(|t| t.counts.read().unwrap_or_else(|e| e.into_inner()));
                let l = read.lists();
                for (assoc, base, count) in [(false, 0usize, item_rows), (true, item_rows, assoc_rows)] {
                    let first = (range.start + start).saturating_sub(base).min(count);
                    let chunk_end = (range.end + start).saturating_sub(base).min(count);
                    if first >= chunk_end { continue; }
                    l.visit_unclassified(assoc, first..chunk_end, counts.is_some(), |row| {
                        // The scan's tests: any text, appearance or pixloc is a marked
                        // value; only rows whose marked values are all text become clean.
                        let (mut any, mut not_text) = (false, false);
                        let mut see = |v: Val| match v.tag {
                            0x06 | 0x0d | 0x27 => any = true,
                            APPEARANCE | PIXLOC_TAG => { any = true; not_text = true; }
                            _ => {}
                        };
                        if assoc {
                            for (k, v) in l.physical_associations(row) { see(k); see(v); }
                        } else {
                            for &v in l.physical_positions(row) { see(v); }
                        }
                        if !any { l.set_physical_plain(assoc, row); }
                        else if !not_text && let Some(c) = &counts { l.set_physical_clean(assoc, row, c); }
                    });
                }
            });
        });
        let took_us = started.elapsed().as_micros() as u64;
        let mut state = self.value_scan.borrow_mut();
        let w = &mut state.warm;
        w.list_tick = Some(now);
        w.max_stage_ms[3] = w.max_stage_ms[3].max(frozen_ms);
        w.list_rows += (end_out - cursor.min(end_out)) as u64;
        if end_out >= total_out { w.list_cursor = 0; w.list_passes += 1; } else { w.list_cursor = end_out; }
        // Aim each slice at about the budget.
        if took_us > budget_us { w.list_slice_rows = (w.list_slice_rows / 2).max(4096); }
        else if took_us < budget_us / 2 { w.list_slice_rows = (w.list_slice_rows * 2).min(1 << 22); }
    }

    fn scan_values(&self) -> Result<Value, &'static str> {
        let (m, mark, holders, transient) = self.mark_values()?;
        Ok(self.scan_report(&m, mark, holders, transient))
    }

    #[allow(clippy::type_complexity)]
    pub(crate) fn mark_values(&self) -> Result<(Marks, std::time::Duration, std::time::Duration, std::time::Duration), &'static str> {
        self.mark_values_on(scan_threads())
    }

    /// `mark_values` with the parallel step on `threads` own threads (0: the job pool).
    #[allow(clippy::type_complexity)]
    pub(crate) fn mark_values_on(&self, threads: usize) -> Result<(Marks, std::time::Duration, std::time::Duration, std::time::Duration), &'static str> {
        self.mark_values_with(threads, list_walk())
    }

    /// `mark_values_on` with the list layout chosen (`rows`: physical rows).
    #[allow(clippy::type_complexity)]
    pub(crate) fn mark_values_with(&self, threads: usize, rows: ListWalk) -> Result<(Marks, std::time::Duration, std::time::Duration, std::time::Duration), &'static str> {
        self.mark_values_full(threads, rows, cached_appearances())
    }

    #[allow(clippy::type_complexity)]
    fn mark_values_full(&self, threads: usize, rows: ListWalk, cached: bool) -> Result<(Marks, std::time::Duration, std::time::Duration, std::time::Duration), &'static str> {
        let start = std::time::Instant::now();
        let statics = self.strings.len() as u32;
        let strings_len = self.world.dyn_strings.borrow().len();
        let appearance_len = self.appearances.borrow().entries.len();
        let pixloc_len = self.world.pixlocs.borrow().len();
        let mut m = Marks {
            statics,
            strings: [Bits::with_len(strings_len), Bits::with_len(strings_len)],
            appearances: [Bits::with_len(appearance_len), Bits::with_len(appearance_len)],
            pixlocs: Bits::with_len(pixloc_len), names: 0, values: [0; HOLDERS.len()], work: Vec::new(),
            phases: Vec::new(),
        };
        let mut lap = std::time::Instant::now();
        let mut phase = |m: &mut Marks, name: &'static str| {
            m.phases.push((name, lap.elapsed().as_secs_f64() * 1e3));
            lap = std::time::Instant::now();
        };
        // 1. Native stores, world fields, sleeping tasks. Fails while busy.
        self.for_each_transient_value(&mut |v| m.value(v, 0, 0))?;
        // A sleeping frame's index register is not a refcount root but keeps text.
        for task in self.pending.try_borrow().map_err(|_| "pending")?.iter() {
            for c in &task.frames { m.value(c.f.cache_key.get(), 0, 0); }
        }
        if let Some((_, id, _, _)) = self.world.dyn_strings.borrow().last_join { m.string(id, 0); }
        let serial_transient = start.elapsed();
        phase(&mut m, "transient");
        // 2. Globals and class defaults. Class defaults never change after boot,
        // so the distinct values they hold are collected once.
        for &v in self.world.globals.borrow().iter() { m.value(v, 0, 1); }
        phase(&mut m, "globals");
        let defaults = {
            let mut state = self.value_scan.borrow_mut();
            self.class_defaults_step(&mut state, None);
            state.class_default_values.clone().unwrap_or_default()
        };
        for v in defaults.iter() { m.value(*v, 0, 2); }
        phase(&mut m, "class_defaults");
        // 3-4. Every object row and tile (field names and values) and every list
        // (positions and both sides of associations): in parallel on the job
        // pool unless RUSTYOND_VALUE_GC_SERIAL is set.
        if serial() {
            self.mark_holders_serial(&mut m);
        } else {
            self.mark_holders_parallel(&mut m, threads, rows);
            if check() {
                let mut serial_marks = m.empty_like();
                self.mark_holders_serial(&mut serial_marks);
                m.assert_covers(&serial_marks);
            }
        }
        phase(&mut m, "holders_wall");
        // 5. Animation steps.
        assert!(self.world.animations.for_each_value(|v| m.value(v, 0, 5)),
            "animations busy during quiescent value scan");
        phase(&mut m, "animations");
        let holders = start.elapsed();
        // 6. Close over appearances named by a live holder.
        let store = self.appearances.borrow();
        if cached {
            // 6-7 for appearances: the per-entry cache, extended by new entries.
            m.work.clear();
            let mut state = self.value_scan.borrow_mut();
            let cache = &mut state.appearance_cache;
            cache.extend(statics, &store.entries);
            cache.mark(&mut m);
            m.values[7] = cache.values;
        }
        while let Some(id) = m.work.pop() {
            if let Some(fields) = store.entries.get(id as usize) {
                for (field, v) in fields.entries() { m.name(field, 0); m.value(v, 0, 6); }
            }
        }
        phase(&mut m, "appearance_closure");
        // 7. Tables that never free: unnamed appearance entries, tile image rows, wire caches.
        for (id, fields) in store.entries.iter().enumerate() {
            if cached { break; }
            if m.appearances[0].get(id) { continue; }
            for (field, v) in fields.entries() { m.name(field, 1); m.value(v, 1, 7); }
        }
        drop(store);
        if let Some(tiles) = &self.world.tiles {
            tiles.visit_image_rows(|field, v| { m.name(field, 1); m.value(v, 1, 8); });
        }
        for ids in self.wire_field_ids.borrow().values() {
            for &id in ids.iter() { m.string(id, 1); }
        }
        for v in self.wire_defaults.borrow().values().flatten() { m.value(*v, 1, 8); }
        phase(&mut m, "permanent_tables");
        let mark = start.elapsed();
        Ok((m, mark, holders, serial_transient))
    }

    fn mark_holders_serial(&self, m: &mut Marks) {
        self.heap().for_each_stored(|field, v| { m.name(field, 0); m.value(v, 0, 3); });
        for items in self.world.dmlists.borrow().allocated() {
            for &v in items.iter() { m.value(v, 0, 4); }
        }
        for tree in self.world.assoc.borrow().allocated() {
            for (k, v) in tree.iter() { m.value(k, 0, 4); m.value(v, 0, 4); }
        }
    }

    /// The same holders as `mark_holders_serial`, read through a frozen world
    /// by the job pool: arena slots (deleted ones too, which keep detached
    /// values), lists, then tile slots, in chunks with atomic bit sets.
    fn mark_holders_parallel(&self, m: &mut Marks, threads: usize, walk: ListWalk) {
        let rows = walk != ListWalk::Ids;
        let skip = matches!(walk, ListWalk::SkipPlain | ListWalk::SkipClean);
        let clean_table = (walk == ListWalk::SkipClean).then(|| self.sized_clean_table(m.statics, m.strings[0].0.len() * 64));
        if skip {
            self.lists().prepare_plain_rows(clean_table.as_ref());
        }
        let skipped = AtomicU64::new(0);
        let skipped_clean = AtomicU64::new(0);
        let atomic = |bits: &Bits| bits.0.iter().map(|&w| AtomicU64::new(w)).collect::<Vec<_>>();
        let (strings, appearances, pixlocs) = (atomic(&m.strings[0]), atomic(&m.appearances[0]), atomic(&m.pixlocs));
        let statics = m.statics;
        let counts = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)]; // objects+tiles, lists, names
        // Lists: rows (or IDs) visited, values in rows holding no string,
        // appearance or pixloc, and rows holding one.
        let list_stats = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];
        let mut layout = (0usize, 0usize, 0usize);
        let set = |words: &[AtomicU64], i: usize| -> bool {
            let Some(w) = words.get(i / 64) else { return false };
            let bit = 1u64 << (i % 64);
            w.load(Relaxed) & bit == 0 && w.fetch_or(bit, Relaxed) & bit == 0
        };
        let new_apps = Mutex::new(Vec::new());
        let busy_ns = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)]; // objects, lists (items), tiles, association rows
        let helpers = Mutex::new(std::collections::HashSet::new());
        let window = std::time::Instant::now();
        let mut frozen_at = 0.0;
        let stats = object_stats() || self.value_scan.borrow().test_object_stats;
        let mut prints = if stats { std::mem::take(&mut self.value_scan.borrow_mut().fingerprints) } else { Default::default() };
        // Objects then tiles: slots, slots holding a marked value, unchanged
        // plain slots, unchanged marked slots, values in plain slots.
        let slot_stats: [[AtomicU64; 5]; 2] = Default::default();
        let cached_pages = walk == ListWalk::SkipClean && !stats;
        let pages_used = AtomicU64::new(0);
        let pages_walked = AtomicU64::new(0);
        self.engine.jobs.with_frozen_world(self.world.shared(), |read, cx| {
            frozen_at = window.elapsed().as_secs_f64() * 1e3;
            let (object_pages, tile_pages) = read.value_page_counts();
            let objects = if cached_pages { object_pages * PAGE } else { read.arena_len() };
            if stats {
                prints[0].resize_with(objects as usize, Default::default);
                prints[1].resize_with(read.tile_slots(), Default::default);
            }
            let prints = &prints;
            // ID layout: every issued list ID. Row layout: item rows, then association rows.
            let (item_rows, assoc_rows) = if rows { read.lists().physical_rows() } else { (read.lists().len(), 0) };
            let lists_end = objects + item_rows + assoc_rows;
            let tiles_start = if cached_pages { lists_end.next_multiple_of(PAGE) } else { lists_end };
            let len = tiles_start + if cached_pages { tile_pages * PAGE } else { read.tile_slots() };
            layout = (item_rows, assoc_rows, len);
            let body = |range: std::ops::Range<usize>| {
                let chunk_start = std::time::Instant::now();
                let kind = if range.start < objects { 0 } else if range.start < objects + item_rows || !rows { 1 }
                    else if range.start < tiles_start { 3 } else { 2 };
                let counts_guard = clean_table.as_ref().map(|t| t.counts.read().unwrap_or_else(|e| e.into_inner()));
                let mut clean_here = 0u64;
                let mut found = Vec::new();
                let (mut values, mut list_values, mut names) = (0u64, 0u64, 0u64);
                let (mut list_units, mut plain_values, mut marked_rows) = (0u64, 0u64, 0u64);
                let mut skipped_here = 0u64;
                // Returns whether the value is of a marked kind; notes appearances and pixlocs.
                let not_text = Cell::new(false);
                let mut value = |v: Val, n: &mut u64| -> bool {
                    *n += 1;
                    match v.tag {
                        0x06 | 0x0d | 0x27 => { if let Some(i) = v.data.checked_sub(statics) { set(&strings, i as usize); } true }
                        APPEARANCE => { not_text.set(true); if set(&appearances, v.data as usize) { found.push(v.data); } true }
                        PIXLOC_TAG => { not_text.set(true); set(&pixlocs, v.data as usize); true }
                        _ => false,
                    }
                };
                let mut slot_counts = [[0u64; 5]; 2];
                let objects_range = range.start.min(objects)..range.end.min(objects);
                let tiles_range = range.start.max(tiles_start)..range.end;
                if cached_pages {
                    let mut used_here = 0u64;
                    let mut walked_here = 0u64;
                    let object_pages = objects_range.clone().step_by(PAGE).map(|i| (false, i / PAGE));
                    let tile_pages = tiles_range.clone().step_by(PAGE).map(|i| (true, (i - tiles_start) / PAGE));
                    for (tile, page) in object_pages.chain(tile_pages) {
                        if let Some((entry, schema)) = read.value_page(tile, page) {
                            let guard = entry.lock().unwrap();
                            if let Some((held, field_names, fields)) = guard.marked(statics, schema) {
                                let mut marked = 0;
                                for &(tag, data) in held { value(Val { tag, data }, &mut marked); }
                                names += field_names;
                                values += fields;
                                used_here += 1;
                                continue;
                            }
                        }
                        read.value_page_fields(tile, page, |field, v| {
                            if let Some(i) = field.checked_sub(statics) { names += 1; set(&strings, i as usize); }
                            value(v, &mut values);
                        });
                        walked_here += 1;
                    }
                    if used_here != 0 { pages_used.fetch_add(used_here, Relaxed); }
                    if walked_here != 0 { pages_walked.fetch_add(walked_here, Relaxed); }
                } else {
                    for index in objects_range.chain(tiles_range) {
                        let (mut slot_any, mut print, mut slot_values) = (false, 0xcbf2_9ce4_8422_2325u64, 0u64);
                        let mut field_value = |field: u32, v: Val| {
                            if let Some(i) = field.checked_sub(statics) { names += 1; set(&strings, i as usize); slot_any = true; }
                            slot_any |= value(v, &mut values);
                            if stats {
                                slot_values += 1;
                                for word in [field as u64, v.tag as u64, v.data as u64] {
                                    print = (print ^ word).wrapping_mul(0x0100_0000_01b3).rotate_left(17);
                                }
                            }
                        };
                        let mut note = |kind: usize, slot: usize, any: bool, print: u64, n: u64| {
                            let Some(cell) = prints[kind].get(slot) else { return };
                            let unchanged = cell.swap(print, Relaxed) == print;
                            let c = &mut slot_counts[kind];
                            c[0] += 1;
                            if any { c[1] += 1; if unchanged { c[3] += 1; } } else { c[4] += n; if unchanged { c[2] += 1; } }
                        };
                        if index < objects {
                            let live = read.allocated_arena_fields(index as u32, &mut field_value).is_some();
                            if stats && live { note(0, index, slot_any, print, slot_values); }
                        } else if let Some(id) = read.tile_slot(index - tiles_start) {
                            read.own_fields(id, &mut field_value);
                            if stats { note(1, index - tiles_start, slot_any, print, slot_values); }
                        }
                    }
                }
                let l = read.lists();
                for (assoc, base, count) in [(false, objects, item_rows), (true, objects + item_rows, assoc_rows)] {
                    let first = range.start.saturating_sub(base).min(count);
                    let end = range.end.saturating_sub(base).min(count);
                    let mut visit = |row: usize| {
                        let before = list_values;
                        let mut any = false;
                        if rows {
                            not_text.set(false);
                            if assoc {
                                for (k, v) in l.physical_associations(row) {
                                    any |= value(k, &mut list_values); any |= value(v, &mut list_values);
                                }
                            } else {
                                for &v in l.physical_positions(row) { any |= value(v, &mut list_values); }
                            }
                            if skip && !any { l.set_physical_plain(assoc, row); }
                            if any && !not_text.get() && let Some(c) = &counts_guard { l.set_physical_clean(assoc, row, c); }
                        } else {
                            let id = row as u32;
                            for &v in l.positions(id).unwrap_or_default() { any |= value(v, &mut list_values); }
                            if let Some(tree) = l.associations(id) {
                                for (k, v) in tree { any |= value(k, &mut list_values); any |= value(v, &mut list_values); }
                            }
                        }
                        list_units += 1;
                        if any { marked_rows += 1; } else { plain_values += list_values - before; }
                    };
                    if skip {
                        let (plain, clean) = l.visit_unclassified(assoc, first..end, counts_guard.is_some(), visit);
                        skipped_here += plain;
                        clean_here += clean;
                    } else {
                        (first..end).for_each(&mut visit);
                    }
                }
                if stats {
                    for (kind, c) in slot_counts.iter().enumerate() {
                        for (n, total) in c.iter().zip(&slot_stats[kind]) { if *n != 0 { total.fetch_add(*n, Relaxed); } }
                    }
                }
                counts[0].fetch_add(values, Relaxed);
                counts[1].fetch_add(list_values, Relaxed);
                counts[2].fetch_add(names, Relaxed);
                if skipped_here != 0 { skipped.fetch_add(skipped_here, Relaxed); }
                if clean_here != 0 { skipped_clean.fetch_add(clean_here, Relaxed); }
                if list_units != 0 {
                    list_stats[0].fetch_add(list_units, Relaxed);
                    list_stats[1].fetch_add(plain_values, Relaxed);
                    list_stats[2].fetch_add(marked_rows, Relaxed);
                }
                if !found.is_empty() { new_apps.lock().unwrap().extend(found); }
                busy_ns[kind].fetch_add(chunk_start.elapsed().as_nanos() as u64, Relaxed);
                helpers.lock().unwrap().insert(std::thread::current().id());
            };
            const CHUNK: usize = 4096;
            const _: () = assert!(CHUNK % PAGE == 0);
            match threads {
                0 => cx.par_for(len, CHUNK, |_, range, _| body(range)),
                n => {
                    // Own threads for the frozen window, so the mark does not wait
                    // for pool workers that are busy with background jobs.
                    let next = std::sync::atomic::AtomicUsize::new(0);
                    let run = || loop {
                        let start = next.fetch_add(CHUNK, Relaxed);
                        if start >= len { break; }
                        body(start..(start + CHUNK).min(len));
                    };
                    std::thread::scope(|scope| {
                        for _ in 1..n { scope.spawn(run); }
                        run();
                    });
                }
            }
        });
        m.phases.push(("parallel_freeze_wait", frozen_at));
        if stats {
            self.value_scan.borrow_mut().fingerprints = prints;
            const NAMES: [[&str; 5]; 2] = [
                ["stats_objects_slots", "stats_objects_marked", "stats_objects_unchanged_plain", "stats_objects_unchanged_marked", "stats_objects_values_in_plain"],
                ["stats_tiles_slots", "stats_tiles_marked", "stats_tiles_unchanged_plain", "stats_tiles_unchanged_marked", "stats_tiles_values_in_plain"]];
            for (names, c) in NAMES.iter().zip(&slot_stats) {
                for (name, n) in names.iter().zip(c) { m.phases.push((*name, n.load(Relaxed) as f64)); }
            }
        }
        for (name, ns) in [("parallel_objects_cpu", &busy_ns[0]), ("parallel_lists_cpu", &busy_ns[1]), ("parallel_tiles_cpu", &busy_ns[2]),
            ("parallel_assoc_rows_cpu", &busy_ns[3])] {
            m.phases.push((name, ns.load(Relaxed) as f64 / 1e6));
        }
        m.phases.push(("parallel_threads", helpers.into_inner().unwrap().len() as f64));
        m.phases.push(("list_layout_rows", match walk { ListWalk::Ids => 0.0, ListWalk::Rows => 1.0, ListWalk::SkipPlain => 2.0, ListWalk::SkipClean => 3.0 }));
        m.phases.push(("list_rows_skipped_plain", skipped.load(Relaxed) as f64));
        m.phases.push(("list_rows_skipped_clean", skipped_clean.load(Relaxed) as f64));
        m.phases.push(("list_units", list_stats[0].load(Relaxed) as f64));
        m.phases.push(("list_item_rows", layout.0 as f64));
        m.phases.push(("list_assoc_rows", layout.1 as f64));
        m.phases.push(("list_values_in_plain_units", list_stats[1].load(Relaxed) as f64));
        m.phases.push(("list_units_with_marked_kind", list_stats[2].load(Relaxed) as f64));
        m.phases.push(("field_pages_cached", pages_used.load(Relaxed) as f64));
        m.phases.push(("field_pages_walked", pages_walked.load(Relaxed) as f64));
        m.phases.push(("parallel_units", layout.2 as f64));
        let back = |words: Vec<AtomicU64>| Bits(words.into_iter().map(AtomicU64::into_inner).collect());
        m.strings[0] = back(strings);
        if let Some(table) = &clean_table {
            // Text in clean rows: every string with a non-zero count is held.
            let start = std::time::Instant::now();
            let clean_counts = table.counts.read().unwrap_or_else(|e| e.into_inner());
            let mut held = 0u64;
            for (i, c) in clean_counts.iter().enumerate() {
                if c.load(Relaxed) != 0 { held += 1; m.strings[0].set(i); }
            }
            m.phases.push(("clean_counted_strings", held as f64));
            m.phases.push(("clean_counts_ms", start.elapsed().as_secs_f64() * 1e3));
        }
        m.appearances[0] = back(appearances);
        m.pixlocs = back(pixlocs);
        m.work.extend(new_apps.into_inner().unwrap());
        m.values[3] += counts[0].load(Relaxed);
        m.values[4] += counts[1].load(Relaxed);
        m.names += counts[2].load(Relaxed) as usize;
    }

    fn scan_report(&self, m: &Marks, mark: std::time::Duration, holders: std::time::Duration,
                   transient: std::time::Duration) -> Value {
        let report_start = std::time::Instant::now();
        let pool = self.world.dyn_strings.borrow();
        let n = pool.len().min(m.strings[0].0.len() * 64);
        let mut state = self.value_scan.borrow_mut();
        state.cycles += 1;
        // Strings: classes, bytes, kinds and (with RUSTYOND_STRING_PRODUCERS) producers.
        let mut class_counts = [[0u64; 2]; 3]; // [live, table_only, unheld] x [count, bytes]
        let mut kinds = [[0u64; 2]; 3];        // unheld by kind
        let mut unheld = Bits::with_len(n);
        let mut would_release = [0u64; 2];
        let mut by_origin = std::collections::HashMap::<u32, [u64; 6]>::new();
        let checked = pool.len().min(n);
        for i in 0..checked {
            if pool.is_free(i) { continue; }
            let class = if m.strings[0].get(i) { 0 } else if m.strings[1].get(i) { 1 } else { 2 };
            let (kind, bytes) = pool.row_size(i);
            class_counts[class][0] += 1;
            class_counts[class][1] += bytes as u64;
            if class == 2 {
                unheld.set(i);
                kinds[kind as usize][0] += 1;
                kinds[kind as usize][1] += bytes as u64;
                if state.previous_strings.get(i) { would_release[0] += 1; would_release[1] += bytes as u64; }
            }
            if let Some(origin) = pool.origin.as_ref().and_then(|o| o.get(i)) {
                let row = by_origin.entry(*origin).or_default();
                row[class * 2] += 1;
                row[class * 2 + 1] += bytes as u64;
            }
        }
        let procs = self.proc_paths;
        let top = |by_origin: &std::collections::HashMap<u32, [u64; 6]>, sort: usize| {
            let mut rows: Vec<_> = by_origin.iter().collect();
            rows.sort_unstable_by_key(|(o, r)| (std::cmp::Reverse(r[sort]), **o));
            rows.into_iter().take(40).map(|(o, r)| json!({"origin": origin_name(*o, procs),
                "live": [r[0], r[1]], "table_only": [r[2], r[3]], "unheld": [r[4], r[5]]})).collect::<Vec<_>>()
        };
        let string_producers = (!by_origin.is_empty()).then(|| json!({
            "by_unheld_count": top(&by_origin, 4), "by_unheld_bytes": top(&by_origin, 5), "by_live_count": top(&by_origin, 0)}));
        // Appearances.
        let store = self.appearances.borrow();
        let an = store.entries.len().min(m.appearances[0].0.len() * 64);
        let mut app_counts = [0u64; 3];
        let mut app_values = [0u64; 3];
        let mut app_unheld = Bits::with_len(an);
        let mut app_would_release = 0u64;
        let mut app_origin = std::collections::HashMap::<u32, [u64; 6]>::new();
        for i in 0..an {
            let class = if m.appearances[0].get(i) { 0 } else if m.appearances[1].get(i) { 1 } else { 2 };
            app_counts[class] += 1;
            let stored = store.entries[i].len() as u64;
            app_values[class] += stored;
            if class == 2 {
                app_unheld.set(i);
                if state.previous_appearances.get(i) { app_would_release += 1; }
            }
            if let Some(origin) = store.origin.as_ref().and_then(|o| o.get(i)) {
                let row = app_origin.entry(*origin).or_default();
                row[class * 2] += 1;
                row[class * 2 + 1] += stored;
            }
        }
        drop(store);
        let appearance_producers = (!app_origin.is_empty()).then(|| json!({
            "columns": "[entries, stored values]", "by_unheld": top(&app_origin, 4), "by_live": top(&app_origin, 0),
            "by_table_only": top(&app_origin, 2)}));
        // Guard and reclaim: report reads of the previous condemned set, release
        // what it still holds and this scan found unheld again (two phases), then
        // condemn the rest of this scan's unheld rows.
        drop(pool);
        let mut reclaim = Value::Null;
        let reclaiming = self.world.dyn_strings.borrow().reclaiming();
        let guard = if mode() == Mode::Guard || reclaiming {
            let sweep_start = std::time::Instant::now();
            let mut pool = self.world.dyn_strings.borrow_mut();
            let previous = pool.guard.take();
            let report = previous.as_ref().map(|g| g.report(procs));
            if let Some(r) = &report {
                state.guard_totals[0] += r["rescued"].as_u64().unwrap_or(0);
                state.guard_totals[1] += r["revived"].as_u64().unwrap_or(0);
            }
            if reclaiming && state.slice_us.unwrap_or_else(sweep_slice_us) > 0 {
                // Deferred: queue the rows to release; the new guard (built
                // from `unheld`, which still holds them) watches them for reads
                // until a later slice releases them.
                let sweep = &mut state.sweep;
                sweep.dropped += sweep.rows.len() as u64;
                sweep.rows.clear();
                if let Some(previous) = &previous {
                    for i in 0..checked {
                        if unheld.get(i) && previous.still(i) && !pool.is_pinned(i) { sweep.rows.push(i as u32); }
                    }
                }
                sweep.rows.reverse(); // popped from the end: lowest index first
                sweep.compact = true;
                reclaim = json!({"queued": sweep.rows.len(), "sweep_ms": sweep_start.elapsed().as_secs_f64() * 1e3,
                    "deferred_sweep": sweep.report(), "totals": pool.reclaim_stats()});
            } else if reclaiming {
                let dmb = self.strings;
                let (mut released, mut bytes) = (0u64, 0u64);
                if let Some(previous) = &previous {
                    for i in 0..checked {
                        if unheld.get(i) && previous.still(i) && let Some(b) = pool.release(dmb, i) {
                            unheld.clear(i);
                            released += 1;
                            bytes += b as u64;
                        }
                    }
                }
                let (pages, copied) = pool.compact(COMPACT_BUDGET);
                self.string_cache.replace(None);
                reclaim = json!({"released": released, "released_bytes": bytes, "evacuated_pages": pages,
                    "evacuated_bytes": copied, "sweep_ms": sweep_start.elapsed().as_secs_f64() * 1e3,
                    "totals": pool.reclaim_stats()});
            }
            pool.guard = Some(Box::new(Condemned::new(&unheld)));
            Some(json!({"since_last_cycle": report, "rescued_total": state.guard_totals[0],
                "revived_total": state.guard_totals[1]}))
        } else { None };
        state.previous_strings = unheld;
        state.previous_appearances = app_unheld;
        let pixlocs = self.world.pixlocs.borrow().len();
        json!({
            "cycle": state.cycles, "mode": format!("{:?}", mode()).to_lowercase(), "tick": self.now.get(),
            "unloads": self.world.ref_counts.borrow().completed_unloads,
            "warm": state.warm.report(state.appearance_cache.upto),
            "pause_ms": {"mark": mark.as_secs_f64() * 1e3, "transient": transient.as_secs_f64() * 1e3,
                "holders": holders.as_secs_f64() * 1e3, "report": report_start.elapsed().as_secs_f64() * 1e3,
                "phases": m.phases.iter().map(|(k, v)| (k.to_string(), json!(v))).collect::<serde_json::Map<_, _>>()},
            "values_scanned": HOLDERS.iter().zip(m.values).map(|(k, v)| (k.to_string(), json!(v))).collect::<serde_json::Map<_, _>>(),
            "dynamic_field_names": m.names,
            "strings": {"columns": "[count, text bytes]", "dynamic": checked,
                "live": class_counts[0], "table_only": class_counts[1], "unheld": class_counts[2],
                "unheld_short": kinds[0], "unheld_archived": kinds[1], "unheld_computed": kinds[2],
                "would_release": would_release, "producers": string_producers},
            "appearances": {"entries": an, "live": app_counts[0], "table_only": app_counts[1], "unheld": app_counts[2],
                "stored_values": app_values, "would_release": app_would_release, "producers": appearance_producers},
            "pixlocs": {"rows": pixlocs, "live": m.pixlocs.count()},
            "guard": guard,
            "reclaim": reclaim,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::with_test_vm;

    fn text(vm: &Vm<'_>, s: &str) -> (Val, usize) {
        let id = vm.alloc_string(s.into());
        (Val { tag: 0x06, data: id }, (id - vm.strings.len() as u32) as usize)
    }

    #[test]
    fn scan_marks_each_holder_kind_and_leaves_unheld_text() {
        with_test_vm(|vm| {
            let (in_global, g) = text(vm, "wp202 scan: global");
            let (in_list, l) = text(vm, "wp202 scan: list item");
            let (in_key, k) = text(vm, "wp202 scan: assoc key");
            let (in_field, o) = text(vm, "wp202 scan: object field");
            let (in_appearance, a) = text(vm, "wp202 scan: dead appearance");
            let (_, u) = text(vm, "wp202 scan: nobody");
            vm.world.globals.borrow_mut()[0] = in_global;
            let list = vm.lists().create(vec![in_list], false);
            vm.lists().set_assoc(list, in_key, Val::num(1.));
            let name = vm.alloc_name("wp202_field");
            vm.heap().alloc(crate::runtime::BUILTIN_CLIENT_CLASS, &[(name, in_field)]);
            vm.appearances.borrow_mut().entries.push(vec![(name, in_appearance)].into());
            let (m, ..) = vm.mark_values().expect("quiescent");
            for i in [g, l, k, o] { assert!(m.strings[0].get(i), "live holder string {i} not marked"); }
            assert!(m.strings[0].get((name - vm.strings.len() as u32) as usize), "dynamic field name");
            assert!(!m.strings[0].get(a) && m.strings[1].get(a), "unnamed appearance entry is a table holder");
            assert!(!m.strings[0].get(u) && !m.strings[1].get(u), "unheld text");
            let report = vm.scan_report(&m, Default::default(), Default::default(), Default::default());
            assert!(report["strings"]["unheld"][0].as_u64().unwrap() >= 1);
            let phases = report["pause_ms"]["phases"].as_object().expect("phase times");
            for name in ["transient", "globals", "class_defaults", "holders_wall", "animations", "appearance_closure",
                "permanent_tables", "parallel_objects_cpu", "parallel_lists_cpu", "parallel_tiles_cpu", "parallel_threads"] {
                assert!(phases.get(name).and_then(Value::as_f64).is_some_and(|v| v >= 0.0), "phase {name}");
            }
            assert_eq!(report["strings"]["would_release"][0], 0, "first cycle condemns, releases nothing");
            let (m, ..) = vm.mark_values().unwrap();
            let again = vm.scan_report(&m, Default::default(), Default::default(), Default::default());
            assert!(again["strings"]["would_release"][0].as_u64().unwrap() >= 1, "unheld twice counts as releasable");
        });
    }

    #[test]
    fn prepared_arena_pages_follow_field_names_replacement_and_detached_tombstones() {
        with_test_vm(|vm| {
            let field = vm.alloc_name("gc_page_dynamic_field");
            let (before, before_id) = text(vm, "gc page initial");
            let (after, after_id) = text(vm, "gc page changed");
            let id = vm.heap().alloc(vm.world.default_area, &[(field, before)]);
            for _ in 0..PAGE { vm.heap().alloc(vm.world.default_area, &[]); }
            vm.request_unload_collection();
            vm.warm_field_pages();

            let marks = || {
                let snapshot = vm.mark_values_with(0, ListWalk::SkipClean).unwrap().0;
                let raw = vm.mark_values_with(0, ListWalk::Rows).unwrap().0;
                assert_eq!(snapshot.strings[0].0, raw.strings[0].0);
                assert_eq!(snapshot.appearances[0].0, raw.appearances[0].0);
                assert_eq!(snapshot.pixlocs.0, raw.pixlocs.0);
                assert_eq!((snapshot.names, snapshot.values[3]), (raw.names, raw.values[3]));
                assert!(snapshot.phases.iter().any(|&(k, v)| k == "field_pages_cached" && v > 0.0));
                snapshot
            };
            assert!(marks().strings[0].get(before_id));
            vm.heap().replace(id, vm.world.default_area, &[(field, after)]);
            let changed = marks();
            assert!(!changed.strings[0].get(before_id) && changed.strings[0].get(after_id));
            vm.now.set(vm.now.get() + 1);
            vm.warm_field_pages();
            vm.heap().tombstone(id);
            assert!(!marks().strings[0].get(after_id));
            vm.heap().allocated_set(id, field, before);
            assert!(marks().strings[0].get(before_id));
        });
    }

    #[test]
    fn list_row_layout_marks_exactly_what_the_id_layout_and_serial_mark_find() {
        with_test_vm(|vm| {
            let mut held = Vec::new();
            let mut killed = Vec::new();
            // Enough lists to span several storage blocks; some die, which
            // swaps the last physical row into the hole.
            for n in 0..3000u32 {
                let (t, i) = text(vm, &format!("wp202 rows: item {n}"));
                let list = match n % 3 {
                    0 => vm.lists().create(vec![t, Val::num(n as f32)], false),
                    1 => vm.lists().create((0..5).map(|x| Val::num(x as f32)).chain([t]).collect(), false),
                    _ => { let l = vm.lists().create(vec![], false); vm.lists().set_assoc(l, Val::num(n as f32), t); l }
                };
                if n % 7 == 0 { vm.lists().kill(list); killed.push(i); } else { held.push(i); }
            }
            // A number-only list is visited and counted as plain.
            vm.lists().create((0..4).map(|x| Val::num(x as f32)).collect(), false);
            let (by_id, ..) = vm.mark_values_with(0, ListWalk::Ids).expect("quiescent");
            let (by_row, ..) = vm.mark_values_with(0, ListWalk::Rows).expect("quiescent");
            let (own, ..) = vm.mark_values_with(3, ListWalk::Rows).expect("quiescent");
            let mut serial = by_row.empty_like();
            vm.mark_holders_serial(&mut serial);
            for i in &held { assert!(by_row.strings[0].get(*i), "row layout missed held text {i}"); }
            for i in &killed { assert!(!by_row.strings[0].get(*i), "a killed list's text {i} stays marked"); }
            assert_eq!(by_row.strings[0].0, by_id.strings[0].0, "row and id layouts differ");
            assert_eq!(own.strings[0].0, by_row.strings[0].0, "own threads differ");
            for (a, b) in by_row.strings[0].0.iter().zip(&serial.strings[0].0) { assert_eq!(a & b, *b, "serial mark not covered"); }
            let phase = |m: &Marks, name: &str| m.phases.iter().find(|(k, _)| *k == name).map(|(_, v)| *v).unwrap();
            assert_eq!(phase(&by_row, "list_layout_rows"), 1.0);
            assert!(phase(&by_row, "list_values_in_plain_units") >= 4.0, "number-only rows counted as plain");
            assert!(phase(&by_row, "list_units") < phase(&by_id, "list_units") * 2.0 + 1.0);
        });
    }

    #[test]
    fn clean_list_rows_are_counted_once_and_give_their_text_back_when_written_or_killed() {
        with_test_vm(|vm| {
            let phase = |m: &Marks, name: &str| m.phases.iter().find(|(k, _)| *k == name).map(|(_, v)| *v).unwrap();
            let mut ids = Vec::new();
            for n in 0..3000u32 {
                let (t, i) = text(vm, &format!("wp202 clean: {n}"));
                let list = if n % 2 == 0 { vm.lists().create(vec![t, Val::num(1.)], false) } else {
                    let l = vm.lists().create(vec![], false); vm.lists().set_assoc(l, t, Val::num(n as f32)); l };
                ids.push((list, i));
            }
            // A row holding an appearance and text is never made clean (the
            // check against the serial mark in tests covers appearances too).
            let app_id = vm.appearances.borrow().entries.len() as u32;
            vm.appearances.borrow_mut().entries.push(Vec::new().into());
            let (app_text, _) = text(vm, "wp202 clean: beside an appearance");
            vm.lists().create(vec![Val { tag: APPEARANCE, data: app_id }, app_text], false);
            let shared = text(vm, "wp202 clean: in two lists");
            let a = vm.lists().create(vec![shared.0], false);
            let b = vm.lists().create(vec![shared.0], false);
            let scan = |walk| vm.mark_values_with(0, walk).unwrap().0;
            let first = scan(ListWalk::SkipClean);
            assert_eq!(phase(&first, "list_rows_skipped_clean"), 0.0);
            let second = scan(ListWalk::SkipClean);
            assert!(phase(&second, "list_rows_skipped_clean") >= 3000.0, "clean text rows skipped on the next scan");
            assert!(second.appearances[0].get(app_id as usize), "appearance in a list row stays marked");
            for (_, i) in &ids { assert!(second.strings[0].get(*i), "text in a clean row {i} not held"); }
            assert_eq!(second.strings[0].0, scan(ListWalk::Rows).strings[0].0);
            // Overwrite one, kill one (its row is swapped with the last), clear an association list.
            let (gone_write, gone_kill, gone_assoc) = (ids[10], ids[20], ids[31]);
            vm.lists().replace_items(gone_write.0, vec![Val::num(5.)]);
            vm.lists().kill(gone_kill.0);
            vm.lists().clear(gone_assoc.0);
            vm.lists().kill(a); // the shared text is still in b
            let (late, i_late) = text(vm, "wp202 clean: written into a clean row");
            vm.lists().insert_items(ids[40].0, 0, &[late]);
            let third = scan(ListWalk::SkipClean);
            for (_, i) in [gone_write, gone_kill, gone_assoc] { assert!(!third.strings[0].get(i), "text {i} still counted after its row let go"); }
            assert!(third.strings[0].get(shared.1) && third.strings[0].get(i_late) && third.strings[0].get(ids[40].1));
            assert_eq!(third.strings[0].0, scan(ListWalk::Rows).strings[0].0, "counts give exactly the full walk's marks");
            vm.lists().kill(b);
            let fourth = scan(ListWalk::SkipClean);
            assert!(!fourth.strings[0].get(shared.1), "text of the last clean holder is let go");
            assert_eq!(fourth.strings[0].0, scan(ListWalk::Rows).strings[0].0);
        });
    }

    #[test]
    fn plain_list_rows_are_skipped_until_written_and_text_written_later_is_marked() {
        with_test_vm(|vm| {
            let phase = |m: &Marks, name: &str| m.phases.iter().find(|(k, _)| *k == name).map(|(_, v)| *v).unwrap();
            let numbers = |n: u32| (0..n).map(|x| Val::num(x as f32)).collect::<Vec<_>>();
            let plain: Vec<u32> = (0..2500).map(|n| vm.lists().create(numbers(n % 5 + 1), false)).collect();
            let assoc_plain = vm.lists().create(vec![], false);
            vm.lists().set_assoc(assoc_plain, Val::num(1.), Val::num(2.));
            let (with_text, i_text) = text(vm, "wp202 skip: held from the start");
            let holder = vm.lists().create(vec![with_text], false);
            let first = vm.mark_values_with(0, ListWalk::SkipPlain).unwrap().0;
            assert_eq!(phase(&first, "list_rows_skipped_plain"), 0.0, "nothing is known plain before a scan");
            assert!(first.strings[0].get(i_text));
            let second = vm.mark_values_with(0, ListWalk::SkipPlain).unwrap().0;
            assert!(phase(&second, "list_rows_skipped_plain") >= 2500.0, "plain rows skipped on the next scan");
            assert!(second.strings[0].get(i_text), "a row holding text is never skipped");
            // Text written into rows found plain: an item row and an association row.
            let (late, i_late) = text(vm, "wp202 skip: written into a plain list");
            vm.lists().insert_items(plain[1234], 0, &[late]);
            let (late_value, i_value) = text(vm, "wp202 skip: written as an association value");
            vm.lists().set_assoc(assoc_plain, Val::num(3.), late_value);
            // Killing lists moves the last physical row into each hole with its bit.
            for &id in plain.iter().step_by(97) { if id != plain[1234] { vm.lists().kill(id); } }
            let _ = holder;
            let third = vm.mark_values_with(0, ListWalk::SkipPlain).unwrap().0;
            for (i, what) in [(i_late, "item row"), (i_value, "association row"), (i_text, "held text")] {
                assert!(third.strings[0].get(i), "text written into a plain {what} was not marked");
            }
            let rows = vm.mark_values_with(0, ListWalk::Rows).unwrap().0;
            assert_eq!(third.strings[0].0, rows.strings[0].0, "skipping plain rows marks what the full row walk marks");
        });
    }

    #[test]
    fn cached_appearance_marks_keep_the_same_text_as_walking_every_entry() {
        with_test_vm(|vm| {
            let name = vm.alloc_name("wp202_cache_field");
            let mut push = |s: &str| {
                let (t, i) = text(vm, s);
                vm.appearances.borrow_mut().entries.push(vec![(name, t)].into());
                i
            };
            let first = push("wp202 cache: first entry");
            let (m_walk, ..) = vm.mark_values_full(0, ListWalk::Ids, false).unwrap();
            let (m_cache, ..) = vm.mark_values_full(0, ListWalk::Ids, true).unwrap();
            let second = push("wp202 cache: added after the cache was built");
            let (m_walk2, ..) = vm.mark_values_full(0, ListWalk::Ids, false).unwrap();
            let (m_cache2, ..) = vm.mark_values_full(0, ListWalk::Ids, true).unwrap();
            let union = |m: &Marks| m.strings[0].0.iter().zip(&m.strings[1].0).map(|(a, b)| a | b).collect::<Vec<_>>();
            assert_eq!(union(&m_walk), union(&m_cache), "same kept set");
            assert_eq!(union(&m_walk2), union(&m_cache2), "same kept set after a new entry");
            for (m, i) in [(&m_cache, first), (&m_cache2, first), (&m_cache2, second)] {
                assert!(m.strings[1].get(i), "entry text {i} is a table holder");
            }
            assert_eq!(vm.value_scan.borrow().appearance_cache.upto, vm.appearances.borrow().entries.len());
        });
    }

    #[test]
    fn reclaim_clean_rows_sliced_sweep_and_cached_appearances_are_on_by_default() {
        let unset = |k: &str| std::env::var_os(k).is_none();
        if unset("RUSTYOND_STRING_RECLAIM") { assert!(string_reclaim()); }
        if unset("RUSTYOND_VALUE_GC_ROWS") { assert_eq!(list_walk(), ListWalk::SkipClean); }
        if unset("RUSTYOND_VALUE_GC_SWEEP_SLICE_US") { assert_eq!(sweep_slice_us(), 1000); }
        if unset("RUSTYOND_VALUE_GC_APPEARANCES") { assert!(cached_appearances()); }
        if unset("RUSTYOND_VALUE_GC_WARM_US") { assert_eq!(warm_slice_us(), 1000); }
        if unset("RUSTYOND_VALUE_GC_TICKS") { assert_eq!(periodic_ticks(), PERIODIC_TICKS_DEFAULT); }
    }

    #[test]
    fn object_stats_count_plain_slots_and_slots_unchanged_since_the_last_scan() {
        with_test_vm(|vm| {
            let phase = |m: &Marks, name: &str| m.phases.iter().find(|(k, _)| *k == name).map(|(_, v)| *v).unwrap();
            vm.value_scan.borrow_mut().test_object_stats = true;
            let name = vm.alloc_name("wp202_stats_field");
            let class = crate::runtime::BUILTIN_CLIENT_CLASS;
            let (t, _) = text(vm, "wp202 stats: text");
            let with_text = vm.heap().alloc(class, &[(name, t)]);
            // A dynamic field name is a marked value too, so the plain object has no own fields.
            let plain = vm.heap().alloc(class, &[]);
            let first = vm.mark_values_with(0, ListWalk::Ids).unwrap().0;
            let base = |m: &Marks, k: &str| phase(m, k);
            assert!(base(&first, "stats_objects_slots") >= 2.0);
            assert!(base(&first, "stats_objects_marked") >= 1.0);
            assert_eq!(base(&first, "stats_objects_unchanged_plain") + base(&first, "stats_objects_unchanged_marked"), 0.0,
                "nothing is unchanged on the first scan");
            let second = vm.mark_values_with(0, ListWalk::Ids).unwrap().0;
            let (plain_2, marked_2) = (base(&second, "stats_objects_unchanged_plain"), base(&second, "stats_objects_unchanged_marked"));
            assert!(plain_2 >= 1.0 && marked_2 >= 1.0, "both objects unchanged");
            assert_eq!(base(&second, "stats_objects_slots"), plain_2 + marked_2, "every slot unchanged");
            vm.heap().set(plain, name, Val::num(3.));
            vm.heap().set(with_text, name, text(vm, "wp202 stats: other text").0);
            let third = vm.mark_values_with(0, ListWalk::Ids).unwrap().0;
            assert_eq!(base(&third, "stats_objects_unchanged_plain"), plain_2 - 1.0, "a written plain slot changed (now marked)");
            assert_eq!(base(&third, "stats_objects_unchanged_marked"), marked_2 - 1.0, "a written marked slot changed");
        });
    }

    #[test]
    fn warm_up_builds_the_first_scans_caches_and_row_bits_in_slices_with_the_same_marks() {
        with_test_vm(|vm| {
            let phase = |m: &Marks, name: &str| m.phases.iter().find(|(k, _)| *k == name).map(|(_, v)| *v).unwrap();
            let name = vm.alloc_name("wp202_warm_field");
            let mut ids = Vec::new();
            for n in 0..3000u32 {
                let (t, i) = text(vm, &format!("wp202 warm: {n}"));
                let list = if n % 2 == 0 { vm.lists().create(vec![t, Val::num(1.)], false) } else {
                    let l = vm.lists().create(vec![], false); vm.lists().set_assoc(l, t, Val::num(n as f32)); l };
                ids.push((list, i));
            }
            for n in 0..2000u32 {
                let (t, _) = text(vm, &format!("wp202 warm appearance: {n}"));
                vm.appearances.borrow_mut().entries.push(vec![(name, t)].into());
            }
            let app_id = vm.appearances.borrow().entries.len() as u32 - 1;
            vm.lists().create(vec![Val { tag: APPEARANCE, data: app_id }, text(vm, "wp202 warm: beside an appearance").0], false);
            vm.lists().create(vec![Val::num(3.)], false); // plain
            // A budget of 1 us: every step stops early and resumes where it stopped.
            vm.value_scan.borrow_mut().warm_us = Some(1);
            let mut steps = 0;
            while vm.value_scan.borrow().warm.list_passes == 0 {
                vm.warm_step_with(ListWalk::SkipClean, true);
                steps += 1;
                assert!(steps < 100_000, "warm-up never finished a pass");
            }
            {
                let s = vm.value_scan.borrow();
                assert!(steps > 1 && s.warm.slices as usize == steps, "the work was split over slices");
                assert!(s.class_default_values.is_some(), "class defaults built before the scan");
                assert_eq!(s.appearance_cache.upto, vm.appearances.borrow().entries.len(), "appearance cache built");
                assert!(s.warm.list_rows >= 3000);
                let mut batch = AppearanceCache::default();
                batch.extend_some(vm.strings.len() as u32, &vm.appearances.borrow().entries, WARM_APPEARANCE_BATCH);
                assert_eq!(batch.upto, WARM_APPEARANCE_BATCH, "one warm step adds a bounded batch");
                let r = s.warm.report(s.appearance_cache.upto);
                for k in ["max_defaults_ms", "max_appearances_ms", "max_list_slice_ms", "max_list_freeze_wait_ms"] {
                    assert!(r[k].as_f64().is_some_and(|v| v >= 0.0), "warm report {k}");
                }
            }
            // Text written into a warmed clean row afterwards is still found.
            let (late, i_late) = text(vm, "wp202 warm: written after the warm pass");
            vm.lists().insert_items(ids[40].0, 0, &[late]);
            vm.lists().replace_items(ids[10].0, vec![Val::num(5.)]);
            let (first, ..) = vm.mark_values_full(0, ListWalk::SkipClean, true).unwrap();
            assert!(phase(&first, "list_rows_skipped_clean") >= 2990.0, "the first scan skips the warmed rows");
            assert!(phase(&first, "list_rows_skipped_plain") >= 1.0);
            let (walk, ..) = vm.mark_values_full(0, ListWalk::Rows, false).unwrap();
            let union = |m: &Marks| m.strings[0].0.iter().zip(&m.strings[1].0).map(|(a, b)| a | b).collect::<Vec<_>>();
            assert_eq!(union(&first), union(&walk), "same kept strings as a full walk");
            assert_eq!(first.strings[0].0, {
                let (rows, ..) = vm.mark_values_full(0, ListWalk::Rows, true).unwrap(); rows.strings[0].0.clone() }, "same live strings");
            assert!(first.appearances[0].get(app_id as usize), "appearance in a list row stays marked");
            assert!(first.strings[0].get(i_late) && first.strings[0].get(ids[40].1) && !first.strings[0].get(ids[10].1));
            // After the first scan the list passes stop outside unload campaigns.
            vm.value_scan.borrow_mut().cycles = 1;
            let rows = vm.value_scan.borrow().warm.list_rows;
            vm.warm_step_with(ListWalk::SkipClean, true);
            assert_eq!(vm.value_scan.borrow().warm.list_rows, rows);
            // A pending unload classifies newly created list rows once per tick
            // and leaves steady-state ticks untouched again after completion.
            let mut post_texts = Vec::new();
            for n in 0..256u32 {
                let (t, i) = text(vm, &format!("wp221 unload warm list: {n}"));
                vm.lists().create(vec![t], false);
                post_texts.push(i);
            }
            vm.now.set(100);
            vm.request_unload_collection();
            let passes_before = vm.value_scan.borrow().warm.list_passes;
            vm.warm_step_with(ListWalk::SkipClean, true);
            let rows_once = vm.value_scan.borrow().warm.list_rows;
            assert!(rows_once > rows, "pending unload warms new list rows");
            vm.warm_step_with(ListWalk::SkipClean, true);
            assert_eq!(vm.value_scan.borrow().warm.list_rows, rows_once, "at most one list warm slice per tick during unload");
            for tick in 101..120 {
                if vm.value_scan.borrow().warm.list_passes > passes_before { break; }
                vm.now.set(tick);
                vm.warm_step_with(ListWalk::SkipClean, true);
            }
            assert!(vm.value_scan.borrow().warm.list_passes > passes_before);
            let (after_unload_warm, ..) = vm.mark_values_full(0, ListWalk::SkipClean, true).unwrap();
            let (after_walk, ..) = vm.mark_values_full(0, ListWalk::Rows, true).unwrap();
            assert_eq!(after_unload_warm.strings[0].0, after_walk.strings[0].0, "unload-warmed list marks equal a full walk");
            for i in post_texts { assert!(after_unload_warm.strings[0].get(i)); }
        });
    }

    #[test]
    fn deferred_sweep_releases_after_the_pause_and_keeps_rows_read_since_the_scan() {
        with_test_vm(|vm| {
            let pool = std::mem::take(&mut *vm.world.dyn_strings.borrow_mut());
            *vm.world.dyn_strings.borrow_mut() = pool.with_reclaim(true);
            vm.value_scan.borrow_mut().slice_us = Some(10_000_000);
            let statics = vm.strings.len() as u32;
            let made = |s: &str| {
                vm.exec.cur_proc.set(0);
                let id = vm.alloc_string(s.into());
                vm.exec.cur_proc.set(usize::MAX);
                id
            };
            let held = made("wp202 deferred: held");
            let dropped = made("wp202 deferred: dropped");
            let read_later = made("wp202 deferred: read after the scan");
            let remade = made("wp202 deferred: made again after the scan");
            vm.world.globals.borrow_mut()[0] = Val { tag: 0x06, data: held };
            let scan = || { let (m, ..) = vm.mark_values().unwrap(); vm.scan_report(&m, Default::default(), Default::default(), Default::default()) };
            scan();
            let second = scan();
            assert!(second["reclaim"]["queued"].as_u64().unwrap() >= 3, "{second}");
            let index = |id: u32| (id - statics) as usize;
            for id in [dropped, read_later, remade] {
                assert!(!vm.world.dyn_strings.borrow().is_free(index(id)), "released inside the pause");
            }
            assert_eq!(vm.string_of(read_later), "wp202 deferred: read after the scan");
            assert_eq!(made("wp202 deferred: made again after the scan"), remade);
            vm.value_sweep_step();
            let pool = vm.world.dyn_strings.borrow();
            assert!(pool.is_free(index(dropped)), "a still condemned row is released by the slice");
            for id in [held, read_later, remade] { assert!(!pool.is_free(index(id)), "{id} released"); }
            assert_eq!(pool.find(vm.strings, "wp202 deferred: dropped"), None);
            drop(pool);
            let state = vm.value_scan.borrow();
            assert!(state.sweep.rows.is_empty() && !state.sweep.compact, "one large slice finishes the queue");
            assert_eq!(state.sweep.kept, 2);
            assert!(state.sweep.released >= 1 && state.sweep.slices == 1);
            drop(state);
            // The next scan does not count the released row as condemned or unheld.
            let third = scan();
            assert_eq!(third["reclaim"]["totals"]["late_reads"], 0);
            assert_eq!(vm.world.dyn_strings.borrow().reclaim_stats()["late_reads"], 0);
        });
    }

    #[test]
    fn reclaim_releases_text_unheld_for_two_scans_and_reissues_its_id() {
        with_test_vm(|vm| {
            let pool = std::mem::take(&mut *vm.world.dyn_strings.borrow_mut());
            *vm.world.dyn_strings.borrow_mut() = pool.with_reclaim(true);
            vm.value_scan.borrow_mut().slice_us = Some(0); // the sweep inside the pause
            let statics = vm.strings.len() as u32;
            // Made inside a DM proc, so collectable (no proc means native, pinned).
            let made = |s: &str| {
                vm.exec.cur_proc.set(0);
                let id = vm.alloc_string(s.into());
                vm.exec.cur_proc.set(usize::MAX);
                id
            };
            let held = made("wp202 reclaim: held");
            let dropped = made("wp202 reclaim: dropped");
            let revived = made("wp202 reclaim: revived");
            let native = vm.alloc_string("wp202 reclaim: native".into());
            let name = made("wp202 reclaim: name");
            vm.world.dyn_strings.borrow_mut().pin(vm.strings, name);
            vm.world.globals.borrow_mut()[0] = Val { tag: 0x06, data: held };
            let scan = || { let (m, ..) = vm.mark_values().unwrap(); vm.scan_report(&m, Default::default(), Default::default(), Default::default()) };
            let first = scan();
            assert_eq!(first["reclaim"]["released"], 0, "the first scan only condemns");
            assert_eq!(made("wp202 reclaim: revived"), revived, "an intern hit revives a condemned row");
            let second = scan();
            assert!(second["reclaim"]["released"].as_u64().unwrap() >= 1);
            let pool = vm.world.dyn_strings.borrow();
            let index = |id: u32| (id - statics) as usize;
            assert!(pool.is_free(index(dropped)));
            for id in [held, revived, native, name] { assert!(!pool.is_free(index(id)), "{id} released"); }
            assert_eq!(pool.find(vm.strings, "wp202 reclaim: dropped"), None);
            assert_eq!(pool.get(index(held)).as_deref(), Some("wp202 reclaim: held"));
            let fresh = statics + pool.len() as u32;
            drop(pool);
            assert_eq!(vm.string_of(held), "wp202 reclaim: held");
            // The freed id is reissued (the last one released first), with the new text.
            let again = made("wp202 reclaim: new text");
            assert!(again < fresh, "reissued a released id");
            assert_eq!(vm.string_of(again), "wp202 reclaim: new text");
            assert_eq!(vm.world.dyn_strings.borrow().reclaim_stats()["late_reads"], 0);
        });
    }

    #[test]
    fn condemned_rows_count_rescues_and_revivals_once() {
        let mut bits = Bits::with_len(130);
        bits.set(3);
        bits.set(129);
        let guard = Condemned::new(&bits);
        guard.read(4);
        guard.read(3);
        guard.read(3);
        guard.revive(129);
        guard.revive(129);
        let report = guard.report(&[]);
        assert_eq!(report["rescued"], 1);
        assert_eq!(report["revived"], 1);
        assert_eq!(report["rescue_sites"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn periodic_and_allocation_triggers_reclaim_strings_without_unloads() {
        with_test_vm(|vm| {
            let pool = std::mem::take(&mut *vm.world.dyn_strings.borrow_mut());
            *vm.world.dyn_strings.borrow_mut() = pool.with_reclaim(true);
            vm.value_scan.borrow_mut().slice_us = Some(10_000_000);
            let statics = vm.strings.len() as u32;
            let made = |vm: &Vm<'_>, s: &str| {
                vm.exec.cur_proc.set(0);
                let id = vm.alloc_string(s.into());
                vm.exec.cur_proc.set(usize::MAX);
                id
            };
            let held = made(vm, "wp231 periodic: held");
            let dropped = made(vm, "wp231 periodic: dropped");
            vm.world.globals.borrow_mut()[0] = Val { tag: 0x06, data: held };
            assert_eq!(vm.world.ref_counts.borrow().completed_unloads, 0);

            // Before 200 ticks (with <8192 allocations and 0 unloads), no scan runs.
            vm.now.set(199);
            vm.value_scan_if_due();
            assert_eq!(vm.value_scan.borrow().cycles, 0);

            // At tick 200: Cycle 1 condemns unheld strings without any planet unload.
            vm.now.set(200);
            vm.value_scan_if_due();
            assert_eq!(vm.value_scan.borrow().cycles, 1);

            // At tick 400: Cycle 2 queues unheld strings; tick 401 sweeps and frees them.
            vm.now.set(400);
            vm.value_scan_if_due();
            assert_eq!(vm.value_scan.borrow().cycles, 2);
            vm.now.set(401);
            vm.value_sweep_step();
            assert!(vm.world.dyn_strings.borrow().is_free((dropped - statics) as usize),
                "periodic trigger must release unheld string with zero unloads");
            assert!(!vm.world.dyn_strings.borrow().is_free((held - statics) as usize));

            // Allocation-pressure trigger: >=8192 new strings after >=20 ticks.
            let mut batch1 = Vec::with_capacity(ALLOC_TRIGGER_STRINGS as usize);
            for i in 0..ALLOC_TRIGGER_STRINGS {
                batch1.push(made(vm, &format!("wp231 burst1:{i}")));
            }
            vm.now.set(419); // elapsed 19 < ALLOC_TRIGGER_MIN_TICKS (20)
            vm.value_scan_if_due();
            assert_eq!(vm.value_scan.borrow().cycles, 2);

            vm.now.set(420); // elapsed 20 >= 20 and alloc delta >= 8192 -> Cycle 3 condemns batch1
            vm.value_scan_if_due();
            assert_eq!(vm.value_scan.borrow().cycles, 3);

            for i in 0..ALLOC_TRIGGER_STRINGS {
                let _ = made(vm, &format!("wp231 burst2:{i}"));
            }
            vm.now.set(440); // another 20 ticks + 8192 allocs -> Cycle 4 queues batch1
            vm.value_scan_if_due();
            assert_eq!(vm.value_scan.borrow().cycles, 4);
            vm.now.set(441);
            vm.value_sweep_step();
            let freed_from_batch1 = {
                let pool = vm.world.dyn_strings.borrow();
                batch1.iter().filter(|&&id| pool.is_free((id - statics) as usize)).count()
            };
            assert_eq!(freed_from_batch1, ALLOC_TRIGGER_STRINGS as usize,
                "allocation-pressure trigger must reclaim burst without unloads");
            assert_eq!(vm.world.ref_counts.borrow().completed_unloads, 0);
        });
    }

    #[test]
    fn a_served_world_scans_in_spare_time_and_inside_a_tick_only_when_far_overdue() {
        with_test_vm(|vm| {
            let pool = std::mem::take(&mut *vm.world.dyn_strings.borrow_mut());
            *vm.world.dyn_strings.borrow_mut() = pool.with_reclaim(true);
            let cycles = |vm: &Vm<'_>| vm.value_scan.borrow().cycles;
            let ample = std::time::Duration::from_secs(60);
            let pause = |vm: &Vm<'_>, ms| vm.value_scan.borrow_mut().last_pause = Some(std::time::Duration::from_millis(ms));

            // The loop's first offer moves the tick boundary off its short period.
            vm.now.set(PERIODIC_TICKS_DEFAULT);
            vm.value_scan_in_spare_time(ample);
            vm.value_scan_if_due();
            assert_eq!(cycles(vm), 0);

            // Old enough, but the last scan took longer than the time left.
            vm.now.set(SPARE_AGE.ticks);
            pause(vm, 30);
            vm.value_scan_in_spare_time(std::time::Duration::from_millis(32));
            vm.value_scan_if_due();
            assert_eq!(cycles(vm), 0);
            vm.value_scan_in_spare_time(std::time::Duration::from_millis(33));
            assert_eq!(cycles(vm), 1);

            // No spare time for long enough: the tick boundary does it.
            pause(vm, 30);
            vm.now.set(SPARE_AGE.ticks + BUSY_AGE.ticks - 1);
            vm.value_scan_in_spare_time(std::time::Duration::ZERO);
            vm.value_scan_if_due();
            assert_eq!(cycles(vm), 1);
            vm.now.set(SPARE_AGE.ticks + BUSY_AGE.ticks);
            vm.value_scan_if_due();
            assert_eq!(cycles(vm), 2);

            // A finished unload is still collected at its own boundary.
            vm.now.set(vm.now.get() + 1);
            vm.world.ref_counts.borrow_mut().completed_unloads += interval();
            vm.value_scan_if_due();
            assert_eq!(cycles(vm), 3);
        });
    }

    #[test]
    fn origin_prefers_an_active_native_site() {
        assert_eq!(origin_of(7), 7);
        {
            let _site = Site::enter(SITE_LIGHTING);
            assert_eq!(origin_of(7), NATIVE | SITE_LIGHTING);
            assert_eq!(origin_name(origin_of(7), &[]), "<native: lighting holder>");
        }
        assert_eq!(origin_of(usize::MAX), u32::MAX);
    }
}
