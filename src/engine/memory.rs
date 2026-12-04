//! Optional, tick-boundary memory census. A completed JSON request identifies a sample.
use std::path::PathBuf;
use serde_json::{Value, json};
use crate::runtime::{CodeRef, Cont, Fields, MapMutation, MutationKey, TaskState, Val, Vm};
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
    path: Option<PathBuf>,
    previous: Vec<u8>,
    unload_interval: u64,
    last_unload: u64,
}

impl Census {
    pub(crate) fn from_env() -> Option<Self> {
        let path = std::env::var_os("RUSTYOND_MEM_REQUEST").map(PathBuf::from);
        let unload_interval = std::env::var("RUSTYOND_MEM_UNLOAD_INTERVAL").ok()
            .map_or(0, |s| s.parse().expect("invalid RUSTYOND_MEM_UNLOAD_INTERVAL"));
        (path.is_some() || unload_interval != 0).then_some(Self {
            path, previous: Vec::new(), unload_interval, last_unload: 0,
        })
    }

    pub(crate) fn poll(&mut self, vm: &Vm<'_>, server: Option<&Server>) {
        if self.unload_interval != 0 {
            let unload = vm.world.ref_counts.borrow().completed_unloads;
            if unload < self.last_unload { self.last_unload = 0; }
            if unload - self.last_unload >= self.unload_interval {
                self.last_unload = unload;
                let unix_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default().as_millis() as u64;
                vm.memory_sample("post-unload", Some(json!({ "unload": unload, "unix_ms": unix_ms })), server);
            }
        }
        let Some(path) = &self.path else { return };
        let Ok(bytes) = std::fs::read(path) else { return };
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

pub(crate) fn stores(vm: &Vm<'_>, server: Option<&Server>, requested: bool) -> Value {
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
    for id in dead.unset_below(lists.len()) {
        if counts.list(id as u32) != 0 || counts.is_pinned(id as u32) { continue; }
        let list = &lists[id];
        zero_lists += 1;
        if list.spilled() { zero_items += list.capacity() * size_of::<crate::runtime::Val>(); }
        zero_assoc += assoc.get(id).map_or(0, |a| a.heap_bytes());
        // Garbage subsystem queue entries have [time, datum, destroy-time].
        if matches!(list.as_slice(), [time, datum, duration] if time.tag == 0x2a && datum.tag == 0x29 && duration.tag == 0x2a) {
            zero_gc_entries += 1;
        }
    }
    let mut zero_objects = 0usize;
    let mut class_counts = if requested { vec![[0u32; 4]; vm.class_paths.len() + 1] } else { Vec::new() };
    let id_of = |name: &str| if requested {
        vm.class_paths.iter().position(|p| p == name).map(|n| n as u32)
    } else { None };
    let holder_class = id_of("/datum/lighting_object");
    let lighting_subsystem = id_of("/datum/controller/subsystem/lighting");
    let names = |name| if requested { vm.string_ids(name) } else { Vec::new() };
    let affected_turf = names(crate::engine::lighting::names::HOLDER_TURF);
    let lighting_object = names(crate::engine::lighting::names::HOLDER);
    let underlay = names(crate::engine::lighting::names::HOLDER_MASK);
    let queue = names("objects_queue");
    // Use raw fields here. Ordinary DM reads of turf.lighting_object can
    // materialize a renderer-owned holder and change the census itself.
    let field = |id, names: &[u32]| names.iter().find_map(|&name| heap.own(id, name).filter(|v| v.tag != 0));
    let mut holder_z = std::collections::BTreeMap::<i32, [u32; 5]>::new();
    let mut queued_holders = std::collections::HashSet::new();
    let grid = vm.world.grid.borrow();
    // Coordinate turfs are rooted by the grid and have no arena reference counter.
    heap.visit_live_rows(|id, class| {
        let zero = counts.object(id) == 0;
        zero_objects += usize::from(zero);
        if !requested { return; }
        let row = &mut class_counts[(class as usize).min(vm.class_paths.len())];
        row[0] += 1;
        if Some(class) == holder_class {
            let turf = field(id, &affected_turf).filter(|v| v.tag == 0x29 && heap.kind_of(v.data) == 0x0a);
            let z = turf.and_then(|v| grid.positions.coords(v.data)).map_or(0, |p| p.2);
            let h = holder_z.entry(z).or_default();
            h[0] += 1;
            h[1] += u32::from(turf.is_some_and(|v| field(v.data, &lighting_object) == Some(Val::object(id))));
            h[2] += u32::from(field(id, &underlay).filter(|v| v.tag == 0x29)
                .and_then(|v| heap.class_of(v.data)).is_some_and(|c| vm.world.dir_set.is_mutable_class(c)));
            h[3] += u32::from(zero);
            h[4] += u32::from(zero && counts.tick_pending_object(id));
        } else if Some(class) == lighting_subsystem
            && let Some(q) = field(id, &queue).filter(|v| v.tag == 0x28)
            && let Some(items) = lists.get(q.data as usize) {
            queued_holders.extend(items.iter().filter(|v| v.tag == 0x29 && heap.class_of(v.data) == holder_class)
                .map(|v| v.data));
        }
        if zero {
            row[1] += 1;
            row[2] += u32::from(counts.tick_pending_object(id));
            row[3] += u32::from(heap.loc_of(id).is_some());
        }
    });
    let by_class: std::collections::BTreeMap<_, _> = class_counts.into_iter().enumerate()
        .filter(|(_, row)| row[0] != 0)
        .map(|(class, row)| (vm.class_paths.get(class).map_or("<native>", String::as_str), row)).collect();
    let strings = vm.world.dyn_strings.borrow();
    let string_cache = vm.string_cache.borrow();
    let mut string_stats = strings.memory();
    string_stats["static_count"] = json!(vm.strings.len());
    string_stats["static_alias_index_bytes"] = json!(vm.static_string_ids.get().map_or(0, |index| index.bytes()));
    string_stats["static_bytes"] = json!(size_of_val(vm.strings) + vm.strings.iter().map(String::capacity).sum::<usize>());
    string_stats["cached_count"] = json!(usize::from(string_cache.is_some()));
    string_stats["cached_bytes"] = json!(string_cache.as_ref().map_or(0, |(_, text)|
        text.capacity() + size_of::<String>() + 2 * size_of::<usize>()));
    string_stats["producers"] = json!(strings.producers(vm.proc_paths));
    let pending = vm.pending.borrow();
    let journal = vm.world.mutations.borrow();
    let index = vm.world.mutation_index.borrow();
    let contents = vm.world.contents.borrow();
    json!({
        "allocator": allocator_stats(),
        "refcount_underflows": crate::runtime::refcount::underflows(),
        "zero_stored_counts": {"live_objects": zero_objects, "live_unpinned_lists": zero_lists,
            "list_item_bytes": zero_items, "assoc_heap_bytes": zero_assoc, "gc_shape_lists": zero_gc_entries},
        "objects": {"slot_bytes": size_of::<crate::runtime::ObjSlot>(), "capacity": heap.arena_capacity(),
                    "index_bytes": heap.arena_index_bytes(), "history_bytes": heap.arena_history_bytes(),
                    "arena_bytes": heap.arena_bytes(),
                    "live_field_bytes": objects.live_field_bytes, "dead_field_bytes": objects.dead_field_bytes,
                    "fields": objects.fields},
        "lists": {"empty": lists.len() - lists.allocated().filter(|v| !v.is_empty()).count(),
                  "items": lists.allocated().map(|v| v.len()).sum::<usize>(), "header_bytes": lists.header_bytes(),
                  "assoc_nonempty": assoc.allocated().filter(|a| !a.is_empty()).count(),
                  "assoc_heap_bytes": assoc.allocated().map(|a| a.heap_bytes()).sum::<usize>(),
                  "dead_bitmap_bytes": dead.bytes(),
                  "assoc_only_count": vm.world.assoc_only.borrow().len(),
                  "assoc_only_bytes": vm.world.assoc_only.borrow().bytes()},
        "strings": string_stats,
        "text_refs": vm.world.lent_ids.memory_stats(),
        "appearances": vm.appearances.borrow().memory_stats(),
        "object_lifetimes": requested.then(|| json!({"columns": ["live", "zero_stored", "queued_zero", "zero_with_loc"], "by_class": by_class})),
        "vm_animation_step_bytes": vm.world.animations.step_bytes(),
        "appearance_owners": requested.then(|| vm.appearance_owner_census()),
        "overlay_lifetimes": requested.then(|| vm.appearances.borrow().overlay_census(vm)),
        "lighting_holder_lifetimes": requested.then(|| json!({"columns": ["live", "reciprocal_turf", "live_mutable_underlay", "zero_stored", "queued_zero"],
            "by_affected_z": holder_z, "unlocated_z": 0, "distinct_in_objects_queue": queued_holders.len()})),
        "resources": {"dynamic_count": vm.icon_store.dynamic.borrow().len(),
                      "archive": vm.icon_store.resources.get().and_then(|r| r.as_ref().ok()).map(|r| r.memory_stats())},
        "grid": {"cells": grid.turfs.len(), "bytes": vec_bytes(&grid.turfs),
                 "coordinate_storage_bytes": vm.world.tiles.as_ref().map_or(0, |t| t.storage_bytes()),
                 "bound_column_bytes": vm.world.bindings.column_bytes(),
                 "positions": grid.positions.len(), "position_bytes": map_bytes(&grid.positions),
                 "members": contents.entry_count(), "contents_bytes": contents.members_iter()
                    .map(|(_, ids)| size_of::<(u32,Vec<u32>)>() + vec_bytes(ids)).sum::<usize>()},
        "journal": {"events": journal.len(), "event_bytes": journal.capacity() * size_of::<MapMutation>(),
                    "keys": index.len(), "index_bytes": index.capacity() * size_of::<(MutationKey,usize)>()},
        "scene": server.and_then(|server| server.scene_memory(vm)),
        "vm_tables": {"vector_bytes": vec_bytes(&vm.world.vectors.borrow()),
                      "vars_proxy_bytes": map_bytes(&vm.world.vars_proxies.borrow()),
                      "alist_index_bytes": vm.world.alist_ids.borrow().capacity() * size_of::<u32>(),
                      "verb_list_owner_bytes": map_bytes(&vm.verb_list_owners.borrow())},
        "scheduler": {"tasks": pending.len(), "frames": pending.iter().map(|t| t.frames.len()).sum::<usize>(),
                      "bytes": pending.iter().map(|t| size_of::<TaskState>() + vec_bytes(&t.frames)
                        + t.frames.iter().map(continuation_bytes).sum::<usize>()
                        + t.prompt.as_ref().map_or(0, |p| vec_bytes(&p.choices))).sum::<usize>()}
    })
}
