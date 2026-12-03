//! Optional, tick-boundary memory census. A completed JSON request identifies a sample.
use std::path::PathBuf;
use serde_json::{Value, json};
use crate::runtime::{CodeRef, Cont, Fields, MapMutation, MutationKey, TaskState, Vm};
use crate::net::server::Server;

pub(crate) fn vec_bytes<T>(values: &Vec<T>) -> usize {
    values.capacity() * size_of::<T>()
}

pub(crate) fn map_bytes<K, V>(map: &std::collections::HashMap<K, V>) -> usize {
    map.capacity() * size_of::<(K, V)>()
}

pub(crate) fn field_bytes(fields: &Fields) -> usize {
    fields.dense_bytes()
}

pub(crate) struct Census {
    path: PathBuf,
    previous: Vec<u8>,
}

impl Census {
    pub(crate) fn from_env() -> Option<Self> {
        let path = std::env::var_os("RUSTYOND_MEM_REQUEST")?;
        Some(Self { path: path.into(), previous: Vec::new() })
    }

    pub(crate) fn poll(&mut self, vm: &Vm<'_>, server: Option<&Server>) {
        let Ok(bytes) = std::fs::read(&self.path) else { return };
        if bytes == self.previous { return; }
        let Ok(request) = serde_json::from_slice::<Value>(&bytes) else { return };
        self.previous = bytes;
        vm.memory_sample("request", Some(request), server);
    }
}

/// Snapshot the allocator used by the VM. Its public C API returns a
/// mimalloc-owned C string. Ordinary release builds retain the essential OS
/// counters; a diagnostic C build with MI_STAT=1 also counts allocated blocks.
fn allocator_stats() -> Option<Value> {
    if std::env::var_os("RUSTYOND_MEM_ALLOCATOR").is_none() { return None; }
    use std::ffi::{CStr, c_char, c_void};
    unsafe extern "C" {
        fn mi_stats_get_json(size: usize, buf: *mut c_char) -> *mut c_char;
        fn mi_free(p: *mut c_void);
    }
    // The v3 process snapshot merges each visited heap's thread statistics.
    let raw = unsafe { mi_stats_get_json(0, std::ptr::null_mut()) };
    if raw.is_null() { return None; }
    let stats = serde_json::from_slice::<Value>(unsafe { CStr::from_ptr(raw) }.to_bytes()).ok();
    unsafe { mi_free(raw.cast()); }
    let stats = stats?;
    Some(json!({"mimalloc_version": stats["mimalloc_version"], "reserved": stats["reserved"],
                "committed": stats["committed"], "pages": stats["pages"],
                "page_committed": stats["page_committed"], "purged": stats["purged"],
                "malloc_normal": stats["malloc_normal"], "malloc_huge": stats["malloc_huge"],
                "malloc_requested": stats["malloc_requested"], "windows_process_heap": process_heap()}))
}

/// Optional allocator census on Windows. RSS includes image mappings and
/// touched pages. The process heap reports its live and committed allocations.
#[cfg(windows)]
fn process_heap() -> Option<Value> {
    #[repr(C)]
    #[derive(Default)]
    struct Summary {
        size: u32,
        allocated: usize,
        committed: usize,
        reserved: usize,
        maximum_reserve: usize,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetProcessHeap() -> *mut std::ffi::c_void;
        fn HeapSummary(heap: *mut std::ffi::c_void, flags: u32, summary: *mut Summary) -> i32;
    }
    let mut summary = Summary { size: size_of::<Summary>() as u32, ..Summary::default() };
    // The handle belongs to this process, and the OS fills the SDK-layout struct.
    if unsafe { HeapSummary(GetProcessHeap(), 0, &mut summary) } == 0 { return None; }
    Some(json!({"allocated_bytes": summary.allocated, "committed_bytes": summary.committed,
                "reserved_bytes": summary.reserved}))
}

#[cfg(not(windows))]
fn process_heap() -> Option<Value> { None }

fn continuation_bytes(frame: &Cont) -> usize {
    let f = &frame.f;
    let code_bytes = match &frame.code {
        CodeRef::List(_) => 0,
        CodeRef::Owned(words) => size_of_val(words.as_ref()),
    };
    code_bytes + vec_bytes(&frame.stack) + vec_bytes(&f.args) + vec_bytes(&f.locals)
        + vec_bytes(&f.tries) + vec_bytes(&f.iters) + vec_bytes(&f.saved_iters)
        + f.iters.iter().chain(&f.saved_iters).map(|it| vec_bytes(&it.items)).sum::<usize>()
}

pub(crate) fn stores(vm: &Vm<'_>, server: Option<&Server>) -> Value {
    let heap = vm.heap();
    let objects = heap.memory_sample(vm.class_paths.len());
    let lists = vm.world.dmlists.borrow();
    let assoc = vm.world.assoc.borrow();
    // A zero stored count alone does not prove reclaimability. Native and transient
    // roots are considered separately by the collector. Never settle queues here.
    let counts = vm.world.ref_counts.borrow();
    let dead = vm.world.dead_lists.borrow();
    let mut zero_lists = 0;
    let mut zero_items = 0;
    let mut zero_assoc = 0;
    let mut zero_gc_entries = 0;
    for (id, list) in lists.iter().enumerate() {
        if counts.list(id as u32) != 0 || counts.is_pinned(id as u32)
            || dead.get(id / 64).is_some_and(|bits| bits >> (id % 64) & 1 != 0) { continue; }
        zero_lists += 1;
        if list.spilled() { zero_items += list.capacity() * size_of::<crate::runtime::Val>(); }
        zero_assoc += assoc.get(id).map_or(0, |a| a.heap_bytes());
        // Garbage subsystem queue entries have [time, datum, destroy-time].
        if matches!(list.as_slice(), [time, datum, duration] if time.tag == 0x2a && datum.tag == 0x29 && duration.tag == 0x2a) {
            zero_gc_entries += 1;
        }
    }
    let mut zero_objects = 0;
    // Coordinate turfs are rooted by the grid and have no arena reference counter.
    for id in 0..heap.arena_len() {
        zero_objects += usize::from(heap.class_of(id).is_some() && counts.object(id) == 0);
    }
    let strings = vm.world.dyn_strings.borrow();
    let intern = vm.world.intern.borrow();
    let string_cache = vm.string_cache.borrow();
    let pending = vm.pending.borrow();
    let grid = vm.world.grid.borrow();
    let journal = vm.world.mutations.borrow();
    let index = vm.world.mutation_index.borrow();
    let contents = vm.world.contents.borrow();
    json!({
        "allocator": allocator_stats(),
        "zero_stored_counts": {"live_objects": zero_objects, "live_unpinned_lists": zero_lists,
            "list_item_bytes": zero_items, "assoc_heap_bytes": zero_assoc, "gc_shape_lists": zero_gc_entries},
        "objects": {"slot_bytes": size_of::<crate::runtime::ObjSlot>(), "capacity": heap.arena_capacity(),
                    "index_bytes": heap.arena_index_bytes(), "history_bytes": heap.arena_history_bytes(),
                    "arena_bytes": heap.arena_bytes(),
                    "live_field_bytes": objects.live_field_bytes, "dead_field_bytes": objects.dead_field_bytes,
                    "fields": objects.fields},
        "lists": {"empty": lists.iter().filter(|v| v.is_empty()).count(),
                  "items": lists.iter().map(|v| v.len()).sum::<usize>(), "header_bytes": lists.header_bytes(),
                  "assoc_nonempty": assoc.iter().filter(|a| !a.is_empty()).count(),
                  "assoc_heap_bytes": assoc.iter().map(|a| a.heap_bytes()).sum::<usize>(),
                  "dead_bitmap_bytes": vec_bytes(&vm.world.dead_lists.borrow()),
                  "assoc_only_count": vm.world.assoc_only.borrow().iter().map(|word| word.count_ones() as usize).sum::<usize>(),
                  "assoc_only_bytes": vec_bytes(&vm.world.assoc_only.borrow())},
        "strings": {"static_count": vm.strings.len(),
                    "static_bytes": size_of_val(vm.strings) + vm.strings.iter().map(String::capacity).sum::<usize>(),
                    "dynamic_count": strings.len(), "dynamic_header_bytes": vec_bytes(&strings),
                    "intern_count": intern.len(), "intern_table_bytes": map_bytes(&intern),
                    "cached_count": string_cache.len(), "cached_bytes": map_bytes(&string_cache)
                       + string_cache.values().map(|s| s.capacity() + size_of::<String>() + 2 * size_of::<usize>()).sum::<usize>()},
        "appearances": vm.appearances.borrow().memory_stats(),
        "resources": {"dynamic_count": vm.icon_store.dynamic.borrow().len(),
                      "archive": vm.icon_store.resources.get().and_then(|r| r.as_ref().ok()).map(|r| r.memory_stats())},
        "grid": {"cells": grid.turfs.len(), "bytes": vec_bytes(&grid.turfs),
                 "positions": grid.positions.len(), "position_bytes": map_bytes(&grid.positions),
                 "members": contents.entry_count(), "contents_bytes": contents.members_iter()
                    .map(|(_, ids)| size_of::<(u32,Vec<u32>)>() + vec_bytes(ids)).sum::<usize>()},
        "journal": {"events": journal.len(), "event_bytes": journal.capacity() * size_of::<MapMutation>(),
                    "keys": index.len(), "index_bytes": index.capacity() * size_of::<(MutationKey,usize)>()},
        "scene": server.and_then(Server::scene_memory),
        "scheduler": {"tasks": pending.len(), "frames": pending.iter().map(|t| t.frames.len()).sum::<usize>(),
                      "bytes": pending.iter().map(|t| size_of::<TaskState>() + vec_bytes(&t.frames)
                        + t.frames.iter().map(continuation_bytes).sum::<usize>()
                        + t.prompt.as_ref().map_or(0, |p| vec_bytes(&p.choices))).sum::<usize>()}
    })
}
