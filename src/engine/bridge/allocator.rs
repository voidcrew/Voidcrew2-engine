//! Mimalloc collection must run on the thread which owns the pages.
use std::ffi::c_void;
use std::time::{Duration, Instant};
use crate::runtime::{IndexPacking, Vm};

#[repr(C)]
struct Area {
    blocks: *mut c_void,
    reserved: usize,
    committed: usize,
    used: usize,
    block_size: usize,
    full_block_size: usize,
    reserved1: *mut c_void,
}

unsafe extern "C" {
    fn mi_collect(force: bool);
    fn mi_theap_get_default() -> *mut c_void;
    fn mi_theap_visit_blocks(heap: *const c_void, visit_blocks: bool,
        visitor: unsafe extern "C" fn(*const c_void, *const Area, *mut c_void, usize, *mut c_void) -> bool,
        arg: *mut c_void) -> bool;
}

pub(crate) fn collect_thread() {
    // This process uses mimalloc for its Rust global allocator. Its public
    // API flushes cross-thread frees and retires empty pages in this thread's
    // heap, then purges arena slices already released by other threads.
    unsafe { mi_collect(true) }
}

/// The game-thread collect after a planet unload. Not forced: a forced collect
/// also decommits every free arena slice at once (30-55 ms on the game thread in
/// each unload tick with 40 players); mimalloc's own delayed purge and the idle
/// worker purges return those slices later.
pub(crate) fn collect_game_thread() {
    let _span = crate::slow_tick::span("allocator_purge");
    unsafe { mi_collect(false) }
}

#[derive(Default, Copy, Clone)]
struct Bin { pages: usize, slots: usize, used: usize, sparse: usize }

/// Per-owner enumeration of page areas, with no individual block walk.
/// The visitor uses only a fixed stack array and never allocates on the heap
/// it is enumerating. Page capacity excludes unprovisioned regions.
fn page_bins() -> [Bin; usize::BITS as usize] {
    unsafe extern "C" fn area(_: *const c_void, a: *const Area, _: *mut c_void, _: usize, arg: *mut c_void) -> bool {
        let a = unsafe { &*a };
        let bins = unsafe { &mut *arg.cast::<[Bin; usize::BITS as usize]>() };
        let ceil_log2 = usize::BITS - a.full_block_size.saturating_sub(1).leading_zeros();
        let index = (ceil_log2 as usize).min(bins.len() - 1);
        let b = &mut bins[index];
        let used = a.full_block_size.saturating_mul(a.used);
        b.pages += 1;
        b.slots += a.committed;
        b.used += used;
        if used <= a.committed / 2 { b.sparse += a.committed.saturating_sub(used); }
        true
    }
    let mut bins = [Bin::default(); usize::BITS as usize];
    // Only the calling thread can mutate its own page queues. Other
    // threads can return remote blocks, which remain pending until collection.
    unsafe { mi_theap_visit_blocks(mi_theap_get_default(), false, area, std::ptr::from_mut(&mut bins).cast()) };
    bins
}

pub(crate) fn page_slot_capacity() -> usize {
    page_bins().iter().map(|b| b.slots).sum()
}

/// Each stage holds cursors or counters only. The next scheduler boundary
/// reacquires the current rows; no VM borrow or candidate reference survives.
enum PackingStage {
    Start,
    Fields { next: usize, end: usize },
    Index { associations: bool, pass: IndexPacking },
    Pixels { remaining: usize },
    Done,
}

pub(crate) struct UnloadPacking {
    stage: PackingStage,
    diagnostic: bool,
    fields: [usize; 3],
    indices: [(usize, usize); 2],
    pixels: [usize; 3],
    elapsed: [Duration; 3],
}

impl UnloadPacking {
    pub(crate) fn new(diagnostic: bool) -> Self {
        Self { stage: PackingStage::Start, diagnostic, fields: [0; 3],
            indices: [(0, 0); 2], pixels: [0; 3], elapsed: Default::default() }
    }

    pub(crate) fn step(&mut self, vm: &Vm<'_>, deadline: Instant) -> bool {
        while Instant::now() < deadline {
            let started = self.diagnostic.then(Instant::now);
            match &mut self.stage {
                PackingStage::Start => {
                    self.stage = PackingStage::Fields { next: 0, end: vm.heap().field_compaction_slots() };
                }
                PackingStage::Fields { next, end } => {
                    let _span = crate::slow_tick::span("unload_field_packing");
                    // A shrinking arena can end an in-progress pass early.
                    *end = (*end).min(vm.heap().field_compaction_slots());
                    let result = vm.heap().compact_field_buffers(next, *end, deadline);
                    for (total, delta) in self.fields.iter_mut().zip(result) { *total += delta; }
                    if let Some(t) = started { self.elapsed[0] += t.elapsed(); }
                    if *next < *end { return false; }
                    self.stage = PackingStage::Index { associations: false, pass: IndexPacking::default() };
                }
                PackingStage::Index { associations, pass } => {
                    let _span = crate::slow_tick::span("unload_index_packing");
                    let done = vm.lists().compact_index_until(*associations, pass, deadline);
                    if let Some(t) = started { self.elapsed[1] += t.elapsed(); }
                    if !done { return false; }
                    self.indices[usize::from(*associations)] = pass.totals();
                    self.stage = if *associations {
                        PackingStage::Pixels { remaining: vm.icon_store.icons.borrow().pending_retirements() }
                    } else {
                        PackingStage::Index { associations: true, pass: IndexPacking::default() }
                    };
                }
                PackingStage::Pixels { remaining } => {
                    let _span = crate::slow_tick::span("unload_pixel_packing");
                    let result = vm.icon_store.icons.borrow_mut().pack_retired(remaining, deadline);
                    for (total, delta) in self.pixels.iter_mut().zip(result) { *total += delta; }
                    if let Some(t) = started { self.elapsed[2] += t.elapsed(); }
                    if *remaining != 0 { return false; }
                    self.stage = PackingStage::Done;
                    if self.diagnostic {
                        let [(list_pages, list_saved), (assoc_pages, assoc_saved)] = self.indices;
                        let [field_ms, list_ms, pixel_ms] = self.elapsed.map(|t| t.as_secs_f64() * 1000.);
                        eprintln!("[unload-packing] {}", serde_json::json!({
                            "repacked_field_buffers": self.fields[0], "field_bytes_copied": self.fields[1],
                            "field_capacity_bytes_saved": self.fields[2], "field_ms": field_ms,
                            "list_index_pages_packed": list_pages, "list_index_capacity_saved": list_saved,
                            "assoc_index_pages_packed": assoc_pages, "assoc_index_capacity_saved": assoc_saved,
                            "list_index_ms": list_ms, "retired_pixel_slots_packed": self.pixels[0],
                            "pixel_bytes_examined": self.pixels[1], "pixel_bytes_saved": self.pixels[2],
                            "pixel_packing_ms": pixel_ms,
                        }));
                    }
                }
                PackingStage::Done => return true,
            }
        }
        matches!(self.stage, PackingStage::Done)
    }
}
