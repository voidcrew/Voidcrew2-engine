//! Mimalloc collection must run on the thread which owns the pages.
use std::ffi::c_void;
use serde_json::{Value, json};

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

fn page_summary() -> Value {
    let bins = page_bins();
    let rows: Vec<_> = bins.iter().enumerate().filter(|(_, b)| b.pages != 0).map(|(i, b)| json!({
        "max_block_bytes": 1usize << i, "pages": b.pages, "slot_capacity_bytes": b.slots,
        "used_block_bytes": b.used, "vacant_slot_bytes": b.slots.saturating_sub(b.used),
        "vacant_on_half_empty_pages_bytes": b.sparse,
    })).collect();
    Value::Array(rows)
}

pub(crate) fn finish_vm(vm: &crate::runtime::Vm<'_>, diagnostic: bool) -> Option<Value> {
    let before = diagnostic.then(page_summary);
    let start = diagnostic.then(std::time::Instant::now);
    let (moved, copied, saved) = vm.heap().compact_field_buffers();
    let field_ms = start.map(|t| t.elapsed().as_secs_f64() * 1000.);
    let start = diagnostic.then(std::time::Instant::now);
    let [(list_pages, list_saved), (assoc_pages, assoc_saved)] = vm.lists().compact_indices();
    let list_ms = start.map(|t| t.elapsed().as_secs_f64() * 1000.);
    let start = diagnostic.then(std::time::Instant::now);
    let (icons, icon_input, icon_saved) = vm.icon_store.icons.borrow_mut().pack_retired();
    let icon_ms = start.map(|t| t.elapsed().as_secs_f64() * 1000.);
    collect_thread();
    before.map(|pages| json!({
        "repacked_field_buffers": moved, "field_bytes_copied": copied, "field_capacity_bytes_saved": saved,
        "list_index_pages_packed": list_pages, "list_index_capacity_saved": list_saved,
        "assoc_index_pages_packed": assoc_pages, "assoc_index_capacity_saved": assoc_saved, "list_index_ms": list_ms,
        "retired_pixel_slots_packed": icons, "pixel_bytes_examined": icon_input,
        "pixel_bytes_saved": icon_saved, "pixel_packing_ms": icon_ms,
        "field_ms": field_ms, "vm_pages_before": pages, "vm_pages_after": page_summary(),
    }))
}
