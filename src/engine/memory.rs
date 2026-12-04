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
                "malloc_requested": stats["malloc_requested"], "windows_process_heap": process_heap(),
                "page_walk": page_walk()}))
}

/// One bin of the allocator's page walk: pages, bytes the pages have made
/// available for blocks, and bytes in allocated blocks, by full block size.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub(crate) struct PageBin { pub block_size: usize, pub pages: usize, pub committed: usize, pub used: usize }

/// Group page areas by block size. `areas` yields (full block size, committed
/// bytes, allocated block count). Sizes above 64 KiB share one bin per power of
/// two so the table stays small; the bins are sorted by block size.
pub(crate) fn page_bins(areas: impl IntoIterator<Item = (usize, usize, usize)>) -> Vec<PageBin> {
    let mut bins = std::collections::BTreeMap::<usize, PageBin>::new();
    for (block, committed, used) in areas {
        let key = if block <= 64 << 10 { block } else { block.next_power_of_two() };
        let bin = bins.entry(key).or_insert(PageBin { block_size: key, ..PageBin::default() });
        bin.pages += 1;
        bin.committed += committed;
        bin.used += used.saturating_mul(block);
    }
    bins.into_values().collect()
}

/// Walk every page of every mimalloc heap: committed page bytes against bytes
/// in allocated blocks, per size class. The difference is free space inside
/// pages (fragmentation); the allocator's committed total less the page total
/// is retained free pages and metadata. Diagnostic only: `page->used` is read
/// without the owning thread, so a page another thread is changing can be off
/// by a few blocks. The visitors do not allocate while mimalloc holds its lock.
fn page_walk() -> Option<Value> {
    use std::ffi::c_void;
    #[repr(C)]
    struct Area { blocks: *mut c_void, reserved: usize, committed: usize, used: usize,
                  block_size: usize, full_block_size: usize, reserved1: *mut c_void }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Subproc(*mut c_void);
    unsafe extern "C" {
        fn mi_subproc_main() -> Subproc;
        fn mi_subproc_visit_heaps(subproc: Subproc, visitor: extern "C" fn(*mut c_void, *mut c_void) -> bool,
                                  arg: *mut c_void) -> bool;
        fn mi_heap_visit_blocks(heap: *mut c_void, visit_blocks: bool,
                                visitor: extern "C" fn(*const c_void, *const Area, *mut c_void, usize, *mut c_void) -> bool,
                                arg: *mut c_void) -> bool;
    }
    struct Sink { rows: Vec<(usize, usize, usize)>, dropped: usize, heaps: usize }
    extern "C" fn area(_: *const c_void, area: *const Area, block: *mut c_void, _: usize, arg: *mut c_void) -> bool {
        // SAFETY: mimalloc passes a valid area and our sink for the duration of the call.
        let (area, sink) = unsafe { (&*area, &mut *(arg as *mut Sink)) };
        if !block.is_null() { return true; }
        // Never grow the vector here: the heap lock is held.
        if sink.rows.len() < sink.rows.capacity() {
            sink.rows.push((area.full_block_size, area.committed, area.used));
        } else { sink.dropped += 1; }
        true
    }
    extern "C" fn heap(heap: *mut c_void, arg: *mut c_void) -> bool {
        // SAFETY: arg is the sink below; the heap is live while its lock is held.
        unsafe { (*(arg as *mut Sink)).heaps += 1; mi_heap_visit_blocks(heap, false, area, arg) }
    }
    let mut sink = Sink { rows: Vec::with_capacity(1 << 17), dropped: 0, heaps: 0 };
    let start = std::time::Instant::now();
    // SAFETY: both callbacks match mimalloc's declarations and the sink outlives the call.
    let ok = unsafe { mi_subproc_visit_heaps(mi_subproc_main(), heap, (&mut sink as *mut Sink).cast()) };
    let micros = start.elapsed().as_micros() as u64;
    let bins = page_bins(sink.rows.iter().copied());
    let committed: usize = bins.iter().map(|b| b.committed).sum();
    let used: usize = bins.iter().map(|b| b.used).sum();
    Some(json!({"complete": ok && sink.dropped == 0, "heaps": sink.heaps, "pages": sink.rows.len(),
        "dropped_pages": sink.dropped, "walk_us": micros,
        "page_bytes": committed, "block_bytes": used, "free_in_pages": committed.saturating_sub(used),
        "columns": ["block_size", "pages", "committed", "used"],
        "bins": bins.iter().map(|b| [b.block_size, b.pages, b.committed, b.used]).collect::<Vec<_>>()}))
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

/// Used length against reserved capacity for the large growable stores, in
/// bytes, so growth from doubling shows apart from growth in content.
fn capacity_census(vm: &Vm<'_>) -> Value {
    let lists = vm.world.dmlists.borrow();
    let (mut len, mut cap) = (0usize, 0usize);
    for list in lists.allocated().filter(|v| v.spilled()) {
        len += list.len() * size_of::<Val>();
        cap += list.capacity() * size_of::<Val>();
    }
    let vectors = vm.world.vectors.borrow();
    let pixlocs = vm.world.pixlocs.borrow();
    json!({"columns": ["len_bytes", "capacity_bytes"],
        "list_spilled_items": [len, cap],
        "vectors": [vectors.len() * size_of::<crate::runtime::Vector>(), vec_bytes(&vectors)],
        "pixlocs": [pixlocs.len() * size_of::<crate::runtime::Pixloc>(), vec_bytes(&pixlocs)],
        "strings": vm.world.dyn_strings.borrow().capacity_stats(),
        "appearances": vm.appearances.borrow().capacity_stats()})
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
                      "pixloc_bytes": vec_bytes(&vm.world.pixlocs.borrow()),
                      "generator_bytes": vec_bytes(&vm.generators.borrow()),
                      "wire_field_id_bytes": map_bytes(&vm.wire_field_ids.borrow()) + vm.wire_field_ids.borrow().iter()
                          .map(|(k, v)| k.capacity() + size_of_val(v.as_ref()) + 2 * size_of::<usize>()).sum::<usize>(),
                      "wire_default_bytes": map_bytes(&vm.wire_defaults.borrow()),
                      "vars_proxy_bytes": map_bytes(&vm.world.vars_proxies.borrow()),
                      "alist_index_bytes": vm.world.alist_ids.borrow().capacity() * size_of::<u32>(),
                      "verb_list_owner_bytes": map_bytes(&vm.verb_list_owners.borrow())},
        // Counts live apart from vm_tables: readers sum that object as bytes.
        "vm_table_counts": {"vectors": vm.world.vectors.borrow().len(), "pixlocs": vm.world.pixlocs.borrow().len(),
                      "generators": vm.generators.borrow().len(), "wire_field_names": vm.wire_field_ids.borrow().len(),
                      "wire_defaults": vm.wire_defaults.borrow().len(),
                      "tile_image_rows": vm.world.tiles.as_ref().map_or(0, |t| t.image_rows())},
        "capacity": capacity_census(vm),
        "value_gc": vm.value_scan.borrow().last.clone(),
        "scheduler": {"tasks": pending.len(), "frames": pending.iter().map(|t| t.frames.len()).sum::<usize>(),
                      "bytes": pending.iter().map(|t| size_of::<TaskState>() + vec_bytes(&t.frames)
                        + t.frames.iter().map(continuation_bytes).sum::<usize>()
                        + t.prompt.as_ref().map_or(0, |p| vec_bytes(&p.choices))).sum::<usize>()}
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_bins_group_by_block_size_and_count_used_bytes() {
        let bins = page_bins([(16, 65536, 100), (16, 65536, 4096), (80, 8000, 10), (100_000, 131072, 1), (120_000, 131072, 1)]);
        assert_eq!(bins, vec![
            PageBin { block_size: 16, pages: 2, committed: 131072, used: 16 * 4196 },
            PageBin { block_size: 80, pages: 1, committed: 8000, used: 800 },
            PageBin { block_size: 131072, pages: 2, committed: 262144, used: 220_000 },
        ]);
    }

    #[test]
    fn census_reports_every_append_only_table_and_capacity() {
        crate::runtime::with_test_vm(|vm| {
            let s = stores(vm, None, false);
            for key in ["pixloc_bytes", "generator_bytes", "wire_field_id_bytes", "wire_default_bytes"] {
                assert!(s["vm_tables"][key].is_u64(), "vm_tables.{key}");
            }
            for key in ["vectors", "pixlocs", "generators", "tile_image_rows"] {
                assert!(s["vm_table_counts"][key].is_u64(), "vm_table_counts.{key}");
            }
            for key in ["entry_bytes", "index_bytes", "transform_bytes", "view_bytes"] {
                assert!(s["appearances"][key].is_u64(), "appearances.{key}");
            }
            assert!(s["capacity"]["strings"]["page_text"].is_array());
            assert!(s["capacity"]["list_spilled_items"].is_array());
            assert!(page_walk().is_some_and(|w| w["page_bytes"].as_u64().unwrap() >= w["block_bytes"].as_u64().unwrap()));
        });
    }
}
