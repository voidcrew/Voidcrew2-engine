//! `refcount(x)`: how many references BYOND holds to a value, not counting the one
//! `refcount()` itself pushed.
//!
//! The VM maintains a counter per object and list, updated whenever a stored
//! object/list value is created, overwritten or destroyed. Object fields, list
//! vectors and assoc trees, contents membership, globals and frame slots update
//! the counter directly. Values held only in the current operand stack or
//! augmented-assignment register are added at the query, as dd.exe's own stack
//! holds them. Zero-count containers are reclaimed at the next safe point, which
//! is what makes an unreachable list stop contributing its items (probe T17).
//!
//! Rules measured against dd.exe (tests/probes_diff/refcount):
//! - a list item counts once per occurrence; an associated key counts twice (vector
//!   and tree) and its value once; an `/alist` entry counts its key and value once;
//! - an object var counts, `loc` included (an item inside `box` is a reference to
//!   `box`); being in a `loc`'s contents counts one more for the item itself;
//! - an area has one built-in reference; turfs, the world, numbers, text and type
//!   paths are always 0.
//!
//! The old reachability scanner remains behind `RUSTYOND_REFCOUNT_AUDIT` as a
//! debug oracle; it is not used for normal queries.

use std::cell::RefCell;

use super::exec_ctx::ExecCtx;
use super::state::*;

static GUARD_WALKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static GUARD_SAVES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static GUARD_NANOS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static AUDIT_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static TRACK_FAILS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static UNDERFLOWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static COLLAPSE_LOG: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SETTLE_QUERIES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SETTLE_POPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SETTLE_STALE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SETTLE_CANDIDATES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SETTLE_DEFERRED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SETTLE_BUDGET: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SETTLE_KILLED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SETTLE_DRAIN_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static QUERY_DIRECT_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static QUERY_ROOTS_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static QUERY_NATIVE_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn track_debug() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("RUSTYOND_REFCOUNT_GUARD_LOG").is_some()
            || std::env::var_os("RUSTYOND_REFCOUNT_AUDIT").is_some()
    })
}

fn collapse_debug() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("RUSTYOND_REFCOUNT_COLLAPSE")
            .is_ok_and(|value| value != "0")
    })
}

/// Minimum queued zero transitions before a large world settles on proc exit.
/// Raising it trades peak memory for fewer root scans during boot; `0` disables
/// proc-exit settling entirely, leaving explicit `refcount()`/`del` safe points.
fn exit_settle_threshold() -> usize {
    static THRESHOLD: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *THRESHOLD.get_or_init(|| {
        std::env::var("RUSTYOND_REFCOUNT_EXIT_THRESHOLD")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(4096)
    })
}

fn settle_stats() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("RUSTYOND_REFCOUNT_SETTLE_STATS").is_some())
}

/// How many reclamations to print. The default stays small; a boot diagnosis
/// can raise it with `RUSTYOND_REFCOUNT_COLLAPSE_LOG_LIMIT`.
fn collapse_log() -> bool {
    static LIMIT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let limit = *LIMIT.get_or_init(|| {
        std::env::var("RUSTYOND_REFCOUNT_COLLAPSE_LOG_LIMIT")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(50)
    });
    collapse_debug() && COLLAPSE_LOG.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < limit
}
static WATCH_OBJECT: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
static WATCH_LOGS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn watch_object() -> Option<u32> {
    let id = *WATCH_OBJECT.get_or_init(|| {
        std::env::var("RUSTYOND_REFCOUNT_WATCH")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(u32::MAX)
    });
    (id != u32::MAX).then_some(id)
}

fn watch_log(id: u32, action: &str, count: u32) {
    if watch_object() == Some(id) && WATCH_LOGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 200 {
        eprintln!("[refcount-watch] {action} id={id} count={count}");
    }
}

/// Maintained DM reference counts. These count every stored object/list value:
/// object fields, list vectors and assoc keys/values, contents membership,
/// globals and frame slots. `refcount()` reads this table; it never walks the
/// heap.
#[derive(Default)]
pub(crate) struct RefCounts {
    objects: Vec<u32>,
    lists: Vec<u32>,
    /// Lists owned by native stores (interned appearances, vis indexes, wire
    /// snapshots) rather than a DM slot. They have no zero-transition to observe,
    /// so they are never collapsed.
    pinned: std::collections::HashSet<u32>,
    /// Containers whose count reached zero, tagged with the frame that dropped
    /// them. They are reclaimed at a safe point, after the current expression
    /// and stack can no longer revive them.
    zero: Vec<(u8, u32, usize)>,
    /// Zero-count values owned by a frame that is still on the call stack. They
    /// stay parked until that frame exits, instead of being re-popped and
    /// rescanned by every nested `refcount()` query.
    deferred: Vec<(u8, u32, usize)>,
    /// Monotonic count of zero transitions, so a frame can tell whether it
    /// produced work worth settling at its exit.
    candidate_seq: u64,
    /// Objects whose `Del()` is already running. A re-entrant query must not
    /// reclaim the same object a second time before its `Del()` has returned.
    collapsing: std::collections::HashSet<u32>,
    /// Mobs with a truthy `key`/`ckey`. BYOND roots these in its login table, so
    /// they must be visible to `refcount()` without scanning every object.
    keyed_mobs: std::collections::HashSet<u32>,
}

impl RefCounts {
    fn grow_objects(&mut self, id: u32) {
        if self.objects.len() <= id as usize {
            self.objects.resize(id as usize + 1, 0);
        }
    }

    fn grow_lists(&mut self, id: u32) {
        if self.lists.len() <= id as usize {
            self.lists.resize(id as usize + 1, 0);
        }
    }

    pub(crate) fn add(&mut self, value: Val) {
        match value.tag {
            0x29 => {
                self.grow_objects(value.data);
                self.objects[value.data as usize] =
                    self.objects[value.data as usize].saturating_add(1);
                watch_log(value.data, "add", self.objects[value.data as usize]);
            }
            0x28 if value.data != u32::MAX => {
                self.grow_lists(value.data);
                self.lists[value.data as usize] = self.lists[value.data as usize].saturating_add(1);
            }
            _ => {}
        }
    }

    pub(crate) fn remove(&mut self, value: Val) {
        match value.tag {
            0x29 => {
                if let Some(count) = self.objects.get_mut(value.data as usize) {
                    if *count == 0 && track_debug() && UNDERFLOWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 20 {
                        eprintln!("[refcount-underflow] object id={} (already zero)", value.data);
                    }
                    *count = count.saturating_sub(1);
                    watch_log(value.data, "remove", *count);
                    if *count == 0 {
                        self.queue(0x29, value.data, current_frame());
                    }
                }
            }
            0x28 if value.data != u32::MAX => {
                if let Some(count) = self.lists.get_mut(value.data as usize) {
                    if *count == 0 && track_debug() && UNDERFLOWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 20 {
                        eprintln!("[refcount-underflow] list id={} (already zero)", value.data);
                    }
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        self.queue(0x28, value.data, current_frame());
                    }
                }
            }
            _ => {}
        }
    }

    pub(crate) fn object(&self, id: u32) -> u32 {
        self.objects.get(id as usize).copied().unwrap_or(0)
    }

    pub(crate) fn list(&self, id: u32) -> u32 {
        self.lists.get(id as usize).copied().unwrap_or(0)
    }

    fn queue(&mut self, tag: u8, id: u32, origin: usize) {
        self.zero.push((tag, id, origin));
        self.candidate_seq += 1;
    }

    pub(crate) fn candidate_seq(&self) -> u64 {
        self.candidate_seq
    }

    fn pop_zero(&mut self) -> Option<(u8, u32, usize)> {
        self.zero.pop()
    }

    fn has_zero(&self) -> bool {
        !self.zero.is_empty()
    }

    fn zero_len(&self) -> usize {
        self.zero.len()
    }

    fn discard_zero(&mut self) -> usize {
        let count = self.zero.len();
        self.zero.clear();
        count
    }

    pub(crate) fn memory_stats(&self) -> serde_json::Value {
        serde_json::json!({
            "object_slots": self.objects.len(), "list_slots": self.lists.len(),
            "counter_bytes": (self.objects.capacity() + self.lists.capacity()) * size_of::<u32>(),
            "queued": self.zero.len(), "deferred": self.deferred.len(),
            "queue_bytes": (self.zero.capacity() + self.deferred.capacity()) * size_of::<(u8, u32, usize)>(),
            "pinned_lists": self.pinned.len(), "keyed_mobs": self.keyed_mobs.len(),
            "proc_exit_threshold": exit_settle_threshold(),
        })
    }

    /// Move values parked for `frame` back into the active queue as that frame
    /// ends. Its own operand stack is gone, so the exit scan can check them
    /// against the caller's roots exactly once.
    pub(crate) fn promote_deferred(&mut self, frame: usize) {
        let mut index = 0;
        while index < self.deferred.len() {
            if self.deferred[index].2 == frame {
                let (tag, id, origin) = self.deferred.swap_remove(index);
                self.queue(tag, id, origin);
            } else {
                index += 1;
            }
        }
    }

    fn begin_collapse(&mut self, id: u32) -> bool {
        self.collapsing.insert(id)
    }

    fn end_collapse(&mut self, id: u32) {
        self.collapsing.remove(&id);
    }

    fn is_collapsing(&self, id: u32) -> bool {
        self.collapsing.contains(&id)
    }

    pub(crate) fn pin_list(&mut self, id: u32) {
        self.pinned.insert(id);
    }

    pub(crate) fn is_pinned(&self, id: u32) -> bool {
        self.pinned.contains(&id)
    }

    fn set_keyed_mob(&mut self, id: u32, keyed: bool) {
        if keyed {
            self.keyed_mobs.insert(id);
        } else {
            self.keyed_mobs.remove(&id);
        }
    }

    fn keyed_mobs(&self) -> impl Iterator<Item = u32> + '_ {
        self.keyed_mobs.iter().copied()
    }

    fn pinned_lists(&self) -> impl Iterator<Item = u32> + '_ {
        self.pinned.iter().copied()
    }
}

thread_local! {
    /// The VM currently executing on this thread. Every world is single-threaded.
    static ACTIVE_COUNTS: RefCell<Option<*const RefCell<RefCounts>>> = const { RefCell::new(None) };
}

fn current_frame() -> usize {
    ExecCtx::try_current().map_or(0, |exec| exec.current_frame.get())
}

/// Whether `frame` is still on the call stack as a caller. Candidates owned by
/// such a frame stay queued: its operand stack is invisible to a nested safe
/// point and may still hold the value.
fn frame_is_active(frame: usize) -> bool {
    ExecCtx::current().active.borrow().iter().any(|&ptr| ptr as usize == frame)
}

pub(crate) struct CurrentFrame {
    exec: std::rc::Rc<ExecCtx>,
    previous: usize,
}

impl CurrentFrame {
    pub(crate) fn enter(f: &Frame) -> Self {
        let exec = ExecCtx::current();
        let previous = exec.current_frame.replace(f as *const Frame as usize);
        CurrentFrame { exec, previous }
    }
}

impl Drop for CurrentFrame {
    fn drop(&mut self) {
        self.exec.current_frame.set(self.previous);
    }
}

pub(crate) fn activate(counts: &RefCell<RefCounts>) {
    ACTIVE_COUNTS.with(|active| *active.borrow_mut() = Some(counts as *const _));
}

pub(crate) fn track_replace(old: Option<Val>, new: Option<Val>) {
    ACTIVE_COUNTS.with(|active| {
        let Some(counts) = *active.borrow() else { return };
        // SAFETY: the world outlives every VM operation and only the VM thread
        // mutates the counter table.
        let counts = unsafe { &*counts };
        if let Ok(mut counts) = counts.try_borrow_mut() {
            if let Some(old) = old {
                counts.remove(old);
            }
            if let Some(new) = new {
                counts.add(new);
            }
        } else if track_debug() && TRACK_FAILS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 20 {
            eprintln!("[refcount-track] dropped update: counter table already borrowed");
        }
    });
}

pub(crate) fn track_add(value: Val) {
    track_replace(None, Some(value));
}

pub(crate) fn track_remove(value: Val) {
    track_replace(Some(value), None);
}

/// A mob's key/ckey is a root held by BYOND's login table. Keep the small set
/// current at the write site instead of scanning every object during a query.
pub(crate) fn set_keyed_mob(id: u32, keyed: bool) {
    ACTIVE_COUNTS.with(|active| {
        let Some(counts) = *active.borrow() else { return };
        // SAFETY: the world outlives every VM operation and only the VM thread
        // mutates the counter table.
        let counts = unsafe { &*counts };
        if let Ok(mut counts) = counts.try_borrow_mut() {
            counts.set_keyed_mob(id, keyed);
        }
    });
}

/// Native stores own this list without a DM slot; never collapse it.
pub(crate) fn pin_list(id: u32) {
    ACTIVE_COUNTS.with(|active| {
        let Some(counts) = *active.borrow() else { return };
        // SAFETY: the world outlives every VM operation and only the VM thread
        // mutates the counter table.
        let counts = unsafe { &*counts };
        if let Ok(mut counts) = counts.try_borrow_mut() {
            counts.pin_list(id);
        }
    });
}

/// A root slot is about to lose `value`. The table does not own root counts, so
/// queue the value for a zero-state check instead of decrementing it. Tracked
/// owners already queue their own zero transition; skip values they still hold.
pub(crate) fn candidate(value: Val) {
    if !matches!(value.tag, 0x29 | 0x28) || (value.tag == 0x28 && value.data == u32::MAX) {
        return;
    }
    ACTIVE_COUNTS.with(|active| {
        let Some(counts) = *active.borrow() else { return };
        // SAFETY: the world outlives every VM operation and only the VM thread
        // mutates the counter table.
        let counts = unsafe { &*counts };
        if let Ok(mut counts) = counts.try_borrow_mut() {
            let count = match value.tag {
                0x29 => counts.object(value.data),
                0x28 => counts.list(value.data),
                _ => 1,
            };
            if count == 0 {
                counts.queue(value.tag, value.data, current_frame());
            }
        }
    });
}

impl Vm<'_> {
    /// Establish maintained counts once the world and boot heap exist.
    pub(crate) fn rebuild_ref_counts(&self) {
        activate(&self.world.ref_counts);
        for (id, slot) in self.objects.borrow_mut().iter_mut().enumerate() {
            slot.fields.set_owner(id as u32);
        }
        for &value in self.globals.borrow().iter() {
            track_add(value);
        }
        // DMB defaults (and `var/static` writes resolved through them) are live
        // references. Reads fall back to them instead of copying into each
        // instance, so they must be counted once here.
        self.for_each_class_default_value(track_add);
        self.appearances.borrow().for_each_value(track_add);
        // Turf loc is the map's area link, not a DM reference. Areas instead
        // own one fixed map reference each.
        for (id, slot) in self.objects.borrow().iter().enumerate() {
            let kind = self.class_tags_rc.get(slot.class_id as usize).copied().unwrap_or(0);
            if kind == 0x0A
                && let Some(loc) = slot.fields.get(&self.loc_id_spatial)
            {
                track_remove(*loc);
            }
            if kind == 0x0B && slot.class_id != DELETED_CLASS {
                self.world.ref_counts.borrow_mut().add(Val::object(id as u32));
            }
            if kind == 0x08 && slot.class_id != DELETED_CLASS {
                let keyed = self.key_ids.iter().chain(self.ckey_ids.iter()).any(|field| {
                    slot.fields.get(field).is_some_and(|value| value.truthy())
                });
                if keyed {
                    self.world.ref_counts.borrow_mut().set_keyed_mob(id as u32, true);
                }
            }
        }
        self.lists().track_all();
        self.contents.borrow().track_all();
        // Lists that predate tracker activation never got a creation zero-check.
        // Queue them once; referenced lists will be skipped by their count.
        let list_count = self.dmlists.borrow().len();
        let mut counts = self.world.ref_counts.borrow_mut();
        for id in 0..list_count as u32 {
            counts.queue(0x28, id, 0);
        }
    }
}

pub(crate) fn with_frames<T>(visit: impl FnOnce(&[&Frame]) -> T) -> T {
    let exec = ExecCtx::current();
    let active = exec.active.borrow();
    // SAFETY: each pointer is registered by an ActiveFrame guard whose
    // shared frame borrow outlives this call. No reference is retained here.
    let mut frames: Vec<&Frame> = active.iter().map(|&frame| unsafe { &*frame }).collect();
    // A resumed chain registers its current frame and the frames it is
    // returning into; a caller may also register itself around a nested
    // call. Visit each live frame once so `refcount()` does not double-count.
    frames.sort_by_key(|frame| *frame as *const Frame as usize);
    frames.dedup_by_key(|frame| *frame as *const Frame as usize);
    visit(&frames)
}

/// Logical call order, independent of the address-sorted GC root enumeration.
pub(crate) fn with_call_frames<T>(visit: impl FnOnce(&[&Frame]) -> T) -> T {
    let exec = ExecCtx::current();
    let active = exec.active.borrow();
    let mut seen = std::collections::HashSet::new();
    let frames: Vec<&Frame> = active.iter().copied()
        .filter(|frame| seen.insert(*frame))
        // SAFETY: ActiveFrame guards keep these shared frame borrows live.
        .map(|frame| unsafe { &*frame })
        .collect();
    visit(&frames)
}

/// Registers a caller frame for the duration of a call made from it. The frame is
/// borrowed shared for the guard's whole lifetime, so reading it from a nested
/// `refcount()` is sound.
pub(crate) struct ActiveFrame<'a> {
    exec: std::rc::Rc<ExecCtx>,
    _frame: std::marker::PhantomData<&'a Frame>,
}

impl<'a> ActiveFrame<'a> {
    pub(crate) fn enter(frame: &'a Frame) -> Self {
        let exec = ExecCtx::current();
        exec.active.borrow_mut().push(frame as *const Frame);
        ActiveFrame { exec, _frame: std::marker::PhantomData }
    }
}

impl Drop for ActiveFrame<'_> {
    fn drop(&mut self) {
        self.exec.active.borrow_mut().pop();
    }
}

fn key(v: Val) -> u64 {
    (u64::from(v.tag) << 32) | u64::from(v.data)
}

/// Values a frame holds directly. The compiler's `cache` is a borrow used for
/// chained expressions, not an owning reference: it can keep a dead value
/// visible after the last real reference is dropped, so candidate checks skip
/// it while `refcount()` still counts it as dd.exe does.
fn for_each_frame_value_inner(f: &Frame, include_cache: bool, mut visit: impl FnMut(Val)) {
    for &value in &f.locals {
        visit(value);
    }
    // Once `args` has been realized as a list, the list owns the argument
    // values and `Frame::argument()` reads them from it. `f.args` is only the
    // snapshot the list was built from; counting both double-counts T5.
    if f.args_list.get().is_none() {
        for &value in &f.args {
            visit(value);
        }
    }
    for value in [f.src, f.usr, f.dot] {
        visit(value);
    }
    if include_cache {
        visit(f.cache.get());
    }
}

fn for_each_frame_value(f: &Frame, visit: impl FnMut(Val)) {
    for_each_frame_value_inner(f, true, visit);
}

/// Native frame slots that are not part of `refcount()`'s answer but still keep
/// a container alive: `args` as a realized list, the cached list key, and
/// snapshot values held by `for()` iterators.
fn for_each_frame_native_value(f: &Frame, mut visit: impl FnMut(Val)) {
    if let Some(id) = f.args_list.get() {
        visit(Val { tag: 0x28, data: id });
    }
    visit(f.cache_key.get());
    for iter in f.iters.iter().chain(f.saved_iters.iter()) {
        for &value in &iter.items {
            visit(value);
        }
    }
}

/// Queue every root a finished frame held. A resumed copy in `pending` is still
/// in the native root set, so releasing the original is safe.
pub(crate) fn release_frame_roots(f: &Frame) {
    for_each_frame_value(f, candidate);
    for_each_frame_native_value(f, candidate);
}

/// A suspended continuation also owns the value its call site will deliver.
pub(crate) fn release_cont_roots(cont: &Cont) {
    release_frame_roots(&cont.f);
    if let ResumeAction::PushConst(value) = cont.action {
        candidate(value);
    }
}

/// Values the current call holds outside the heap.
fn for_each_direct_value_inner(
    f: &Frame,
    stack: &[Val],
    aug: Val,
    include_cache: bool,
    mut visit: impl FnMut(Val),
) {
    for_each_frame_value_inner(f, include_cache, &mut visit);
    for &value in stack {
        visit(value);
    }
    visit(aug);
}

fn for_each_direct_value(f: &Frame, stack: &[Val], aug: Val, visit: impl FnMut(Val)) {
    for_each_direct_value_inner(f, stack, aug, true, visit);
}

/// Something that reaches heap containers from outside the heap.
struct Walk<'v, 'a> {
    vm: &'v Vm<'a>,
    seen_objects: Vec<bool>,
    seen_lists: Vec<bool>,
    work: Vec<Val>,
}

impl Walk<'_, '_> {
    fn reachable(&self, tag: u8, id: u32) -> bool {
        match tag {
            0x29 => self.seen_objects.get(id as usize).copied().unwrap_or(false),
            0x28 => self.seen_lists.get(id as usize).copied().unwrap_or(false),
            _ => false,
        }
    }

    /// The first reachable edge holding `target`, for diagnosing a missed
    /// count. This runs only when the guard actually saves a container.
    fn reference_path(&self, target: Val) -> Option<String> {
        let vm = self.vm;
        let objects = vm.objects.borrow();
        for (id, seen) in self.seen_objects.iter().enumerate() {
            if !seen {
                continue;
            }
            let Some(slot) = objects.get(id) else { continue };
            if slot.class_id == DELETED_CLASS {
                continue;
            }
            for (field, value) in slot.fields.entries() {
                if value.tag == target.tag && value.data == target.data {
                    let name = vm.string_of(field);
                    let class = vm.class_paths.get(slot.class_id as usize).map_or("?", String::as_str);
                    return Some(format!("object {class} id={id} field={name}"));
                }
            }
        }
        drop(objects);
        let lists = vm.dmlists.borrow();
        let assoc = vm.assoc.borrow();
        for (id, seen) in self.seen_lists.iter().enumerate() {
            if !seen {
                continue;
            }
            if let Some(items) = lists.get(id) {
                for (index, value) in items.iter().enumerate() {
                    if value.tag == target.tag && value.data == target.data {
                        return Some(format!("list id={id} item[{index}]"));
                    }
                }
            }
            if let Some(tree) = assoc.get(id) {
                for (key, value) in tree.iter() {
                    if key.tag == target.tag && key.data == target.data {
                        return Some(format!("list id={id} assoc key"));
                    }
                    if value.tag == target.tag && value.data == target.data {
                        return Some(format!("list id={id} assoc value"));
                    }
                }
            }
        }
        drop(lists);
        drop(assoc);
        if target.tag == 0x29 {
            let contents = vm.contents.borrow();
            for (&holder, members) in contents.members_iter() {
                if members.contains(&target.data) {
                    return Some(format!("contents of object id={holder}"));
                }
            }
        }
        for (slot, &value) in vm.globals.borrow().iter().enumerate() {
            if value.tag == target.tag && value.data == target.data {
                let name = vm.global_vars.entries.iter()
                    .find(|entry| entry.1 == slot)
                    .and_then(|entry| vm.strings.get(entry.0 as usize))
                    .map_or("?", String::as_str);
                return Some(format!("global slot={slot} name={name}"));
            }
        }
        Some("root or map seed (not a heap container edge)".into())
    }

    fn reach(&mut self, v: Val) {
        match v.tag {
            0x29 => {
                if let Some(seen) = self.seen_objects.get_mut(v.data as usize) && !*seen {
                    *seen = true;
                    self.work.push(v);
                }
            }
            0x28 => {
                if let Some(seen) = self.seen_lists.get_mut(v.data as usize) && !*seen {
                    *seen = true;
                    self.work.push(v);
                }
            }
            _ => {}
        }
    }

    /// Walks everything reachable and calls `count` once per reference held by a
    /// reachable container. Counting and queuing happen in the same pass; an
    /// intermediate per-node value vector made every snapshot allocate and copy
    /// every field/list entry a second time.
    fn run(&mut self, mut count: impl FnMut(Val)) {
        let vm = self.vm;
        let objects = vm.objects.borrow();
        let lists = vm.dmlists.borrow();
        let assoc = vm.assoc.borrow();
        let contents = vm.contents.borrow();
        let tags = &vm.class_tags_rc;
        let loc_id = vm.loc_id_spatial;
        while let Some(v) = self.work.pop() {
            if v.tag == 0x29 {
                let Some(slot) = objects.get(v.data as usize) else { continue };
                if slot.class_id == DELETED_CLASS {
                    continue;
                }
                let kind = tags.get(slot.class_id as usize).copied().unwrap_or(0);
                for (id, value) in slot.fields.entries() {
                    // A turf's `loc` is its area, which keeps one fixed count.
                    if id == loc_id && kind == 0x0A {
                        continue;
                    }
                    count(value);
                    self.reach(value);
                }
                if matches!(kind, 0x08 | 0x09)
                    && slot.fields.get(&loc_id).is_some_and(|loc| loc.tag == 0x29)
                {
                    // The item's entry in its loc's contents.
                    count(v);
                }
                if kind == 0x0B {
                    count(v);
                }
                for &member in contents.get(v.data) {
                    self.reach(Val { tag: 0x29, data: member });
                }
            } else {
                let id = v.data as usize;
                // Being in a vis_locs is not a reference (DM reference, vis_locs).
                if let Some(items) = lists.get(id).filter(|_| !contents.vis.is_locs_view(v.data)) {
                    for &value in items {
                        count(value);
                        self.reach(value);
                    }
                }
                if let Some(tree) = assoc.get(id) {
                    for (k, value) in tree.iter() {
                        count(k);
                        count(value);
                        self.reach(k);
                        self.reach(value);
                    }
                }
            }
        }
    }
}

impl<'a> Vm<'a> {
    /// Values held by DMB class defaults. These are shared by every instance
    /// that has not shadowed the field, so a fresh object can still reach them
    /// long after the object that first used them went away.
    fn for_each_class_default_value(&self, mut visit: impl FnMut(Val)) {
        for row in self.class_defaults.iter() {
            for &(_, value) in row {
                visit(value);
            }
        }
    }

    /// Values held outside the table: world vars, client config sets, active
    /// frames and sleeping tasks.
    fn for_each_root_value(&self, visit: impl FnMut(Val)) {
        self.for_each_root_value_filtered(0, None, visit);
    }

    /// A settle query only cares about its target and the current candidate
    /// batch. Checking those ids directly keeps the keyed-mob scan off the hot
    /// proc-exit path; scanning every object there made large boots much slower.
    fn for_each_root_value_filtered(
        &self,
        _wanted: u64,
        _candidates: Option<&std::collections::HashSet<u64>>,
        mut visit: impl FnMut(Val),
    ) {
        for &value in self.world.fields.values() {
            visit(value);
        }
        for &value in self.world.dynamic_fields.borrow().values() {
            visit(value);
        }
        for set in self.config_sets.borrow().values() {
            for &value in set.values() {
                visit(value);
            }
        }
        for outbound in self.outbound.borrow().iter() {
            if let Outbound::InputPrompt { choices, .. } = outbound {
                for (_, _, _, value) in choices {
                    visit(*value);
                }
            }
        }
        self.stat.borrow().for_each_value(&mut visit);
        // A mob with a key/ckey is rooted by BYOND's login table even when no DM
        // variable points at it. The set is maintained at the key/ckey write site,
        // so a query never has to scan every object in a large world.
        if let Ok(objects) = self.objects.try_borrow() {
            let counts = self.world.ref_counts.borrow();
            for id in counts.keyed_mobs() {
                let Some(slot) = objects.get(id as usize) else { continue };
                if slot.class_id == DELETED_CLASS
                    || self.class_tags_rc.get(slot.class_id as usize) != Some(&0x08)
                {
                    continue;
                }
                let keyed = self.key_ids.iter().chain(self.ckey_ids.iter()).any(|field| {
                    slot.fields.get(field).is_some_and(|value| value.truthy())
                });
                if keyed {
                    visit(Val::object(id));
                }
            }
        }
        {
            let mut frames = self.exec.active.borrow().clone();
            frames.sort();
            frames.dedup();
            for frame in frames {
                // SAFETY: every pointer belongs to a live `ActiveFrame` guard, which
                // holds a shared borrow of the frame until it is popped.
                for_each_frame_value(unsafe { &*frame }, &mut visit);
            }
        }
        for task in self.pending.borrow().iter() {
            for cont in &task.frames {
                for_each_frame_value(&cont.f, &mut visit);
                for &value in &cont.stack {
                    visit(value);
                }
            }
        }
    }

    /// Root values for the reachability oracle. Globals are counted by the
    /// maintained table on the normal path; the walker must seed them too or it
    /// cannot see global-only owners.
    fn for_each_audit_root_value(&self, mut visit: impl FnMut(Val)) {
        for &value in self.globals.borrow().iter() {
            visit(value);
        }
        self.for_each_root_value(&mut visit);
    }

    fn walk(&self) -> Walk<'_, 'a> {
        let mut walk = Walk {
            vm: self,
            seen_objects: vec![false; self.objects.borrow().len()],
            seen_lists: vec![false; self.dmlists.borrow().len()],
            work: Vec::new(),
        };
        // The map keeps its turfs and areas, and through their contents everything
        // placed on it; connected clients keep their mobs.
        let objects = self.objects.borrow();
        for (id, slot) in objects.iter().enumerate() {
            let kind = self.class_tags_rc.get(slot.class_id as usize).copied().unwrap_or(0);
            if slot.class_id != DELETED_CLASS && matches!(kind, 0x0A | 0x0B) {
                walk.reach(Val { tag: 0x29, data: id as u32 });
            }
        }
        for (id, slot) in objects.iter().enumerate() {
            if slot.class_id == DELETED_CLASS
                || self.class_tags_rc.get(slot.class_id as usize) != Some(&0x08)
            {
                continue;
            }
            let keyed = self.key_ids.iter().chain(self.ckey_ids.iter()).any(|field| {
                slot.fields.get(field).is_some_and(|value| value.truthy())
            });
            if keyed {
                walk.reach(Val { tag: 0x29, data: id as u32 });
            }
        }
        drop(objects);
        for &client in self.vm_clients.borrow().iter() {
            walk.reach(Val { tag: 0x29, data: client });
        }
        for &value in self.globals.borrow().iter() {
            walk.reach(value);
        }
        self.for_each_class_default_value(|value| walk.reach(value));
        // Interned appearances and vis indexes own lists outside any DM slot.
        for id in self.world.ref_counts.borrow().pinned_lists() {
            walk.reach(Val { tag: 0x28, data: id });
        }
        self.appearances.borrow().for_each_value(|value| walk.reach(value));
        walk
    }

    /// Debug oracle: the old reachability walk. Only used when
    /// `RUSTYOND_REFCOUNT_AUDIT` is set.
    fn refcount_walk(&self, f: &Frame, stack: &[Val], aug: Val, target: Val) -> u32 {
        let mut walk = self.walk();
        let wanted = key(target);
        let mut count = 0u32;
        let mut seed = |value: Val| {
            if key(value) == wanted {
                count += 1;
            }
            walk.reach(value);
        };
        for_each_direct_value(f, stack, aug, &mut seed);
        self.for_each_audit_root_value(&mut seed);
        walk.run(|value| {
            if key(value) == wanted {
                count += 1;
            }
        });
        count
    }

    /// Where a root-held value lives. Diagnostic only.
    fn root_source(&self, target: Val) -> Option<String> {
        if target.tag == 0x28 && self.world.ref_counts.borrow().is_pinned(target.data) {
            return Some("pinned native appearance/vis list".into());
        }
        let mut appearance = false;
        self.appearances.borrow().for_each_value(|value| {
            if value.tag == target.tag && value.data == target.data {
                appearance = true;
            }
        });
        if appearance {
            return Some("interned appearance store".into());
        }
        for (slot, &value) in self.globals.borrow().iter().enumerate() {
            if value.tag == target.tag && value.data == target.data {
                let name = self.global_vars.entries.iter()
                    .find(|entry| entry.1 == slot)
                    .and_then(|entry| self.strings.get(entry.0 as usize))
                    .map_or("?", String::as_str);
                return Some(format!("global name={name}"));
            }
        }
        for (&id, &value) in self.world.fields.iter() {
            if value.tag == target.tag && value.data == target.data {
                return Some(format!("world.{}", self.string_of(id)));
            }
        }
        for (&id, &value) in self.world.dynamic_fields.borrow().iter() {
            if value.tag == target.tag && value.data == target.data {
                return Some(format!("world.dynamic.{}", self.string_of(id)));
            }
        }
        for (name, set) in self.config_sets.borrow().iter() {
            for (id, &value) in set.iter() {
                if value.tag == target.tag && value.data == target.data {
                    return Some(format!("config {name}.{id}"));
                }
            }
        }
        for (class, row) in self.class_defaults.iter().enumerate() {
            for (field, value) in row {
                if value.tag == target.tag && value.data == target.data {
                    let path = self.class_paths.get(class).map_or("?", String::as_str);
                    return Some(format!("class default {path}.{}", self.string_of(*field)));
                }
            }
        }
        for (idx, outbound) in self.outbound.borrow().iter().enumerate() {
            if let Outbound::InputPrompt { choices, .. } = outbound {
                for (_, _, _, value) in choices {
                    if value.tag == target.tag && value.data == target.data {
                        return Some(format!("outbound input #{idx}"));
                    }
                }
            }
        }
        if self.stat.borrow().contains_value(target) {
            return Some("stat panel".into());
        }
        let mut found = None;
        with_frames(|frames| {
            for frame in frames {
                for_each_frame_value(frame, |value| {
                    if found.is_none() && value.tag == target.tag && value.data == target.data {
                        let proc = self.proc_paths.get(frame.proc_index).map_or("?", String::as_str);
                        found = Some(format!("frame {proc}"));
                    }
                });
            }
        });
        if found.is_some() {
            return found;
        }
        for task in self.pending.borrow().iter() {
            for cont in &task.frames {
                for &value in cont.stack.iter().chain(std::iter::once(&cont.f.src))
                    .chain(cont.f.args.iter()).chain(cont.f.locals.iter())
                {
                    if value.tag == target.tag && value.data == target.data {
                        let proc = self.proc_paths.get(cont.proc).map_or("?", String::as_str);
                        return Some(format!("sleeping task {proc}"));
                    }
                }
                let c = cont.f.cache.get();
                if c.tag == target.tag && c.data == target.data {
                    return Some("sleeping task cache".into());
                }
            }
        }
        None
    }

    /// Print every stored reference to `target`, with the holder's own table
    /// count. Diagnostic only (`RUSTYOND_REFCOUNT_HOLDERS=<id>`).
    fn debug_holders(&self, target: Val) {
        let objects = self.objects.borrow();
        let lists = self.dmlists.borrow();
        let assoc = self.assoc.borrow();
        let counts = self.world.ref_counts.borrow();
        for (id, slot) in objects.iter().enumerate() {
            if slot.class_id == DELETED_CLASS {
                continue;
            }
            for (field, value) in slot.fields.entries() {
                if value.tag == target.tag && value.data == target.data {
                    let class = self.class_paths.get(slot.class_id as usize).map_or("?", String::as_str);
                    let root = self.root_source(Val::object(id as u32)).unwrap_or_else(|| "-".into());
                    eprintln!(
                        "[refcount-holder] object id={id} class={class} count={} field={} root={root}",
                        counts.object(id as u32),
                        self.string_of(field)
                    );
                }
            }
        }
        for (id, items) in lists.iter().enumerate() {
            for (index, value) in items.iter().enumerate() {
                if value.tag == target.tag && value.data == target.data {
                    eprintln!(
                        "[refcount-holder] list id={id} count={} item[{index}] len={} root={}",
                        counts.list(id as u32),
                        items.len(),
                        self.root_source(Val { tag: 0x28, data: id as u32 }).unwrap_or_else(|| "-".into())
                    );
                }
            }
            if let Some(tree) = assoc.get(id) {
                for (key, value) in tree.iter() {
                    if key.tag == target.tag && key.data == target.data {
                        eprintln!("[refcount-holder] list id={id} count={} assoc-key", counts.list(id as u32));
                    }
                    if value.tag == target.tag && value.data == target.data {
                        eprintln!("[refcount-holder] list id={id} count={} assoc-value", counts.list(id as u32));
                    }
                }
            }
        }
    }

    /// Native owners that `refcount()` deliberately does not report, but that
    /// must still stop collapse. Every store is borrowed defensively: a caller in
    /// the middle of updating one of them may have re-entered `refcount()`.
    fn for_each_native_root_value(&self, f: &Frame, include_frame: bool, mut visit: impl FnMut(Val)) {
        if include_frame {
            for_each_frame_native_value(f, &mut visit);
        }
        with_frames(|frames| {
            for frame in frames {
                for_each_frame_native_value(frame, &mut visit);
            }
        });
        if let Ok(pending) = self.pending.try_borrow() {
            for task in pending.iter() {
                for cont in &task.frames {
                    for_each_frame_native_value(&cont.f, &mut visit);
                    if let ResumeAction::PushConst(value) = cont.action {
                        visit(value);
                    }
                }
                if let Some(prompt) = &task.prompt {
                    for &value in &prompt.choices {
                        visit(value);
                    }
                }
            }
        }
        if let Some(value) = self.exec.pending_throw.get() {
            visit(value);
        }
        if let Some(value) = self.exec.move_obstacle.get() {
            visit(value);
        }
        self.regex_store.try_for_each_value(&mut visit);
        // Interned appearance values and animation snapshots are already in the
        // maintained table: appearance interning calls `track_add`, and an
        // animation step calls it when pushed and `track_remove` when released.
        // Their pinned overlay lists never enter the candidate queue.
        if let Ok(images) = self.client_images.try_borrow() {
            images.for_each_value(&mut visit);
        }
        super::byondapi::for_each_native_value(&mut visit);
    }

    /// Scan every value held outside the heap once. This serves both sides of
    /// a `refcount()` query: the target's stack/root occurrences, and the root
    /// check for any zero-count candidates. `candidates` is small, so keeping
    /// only its keys avoids building a HashSet of every root on the world.
    fn scan_query_roots(
        &self,
        f: &Frame,
        stack: &[Val],
        aug: Val,
        target: Val,
        candidates: Option<&std::collections::HashSet<u64>>,
        frame_roots: bool,
        extra_roots: &[Val],
        count_target: bool,
    ) -> (u32, u32, std::collections::HashSet<u64>) {
        let wanted = key(target);
        let stats = settle_stats();
        let mut direct = 0;
        let mut outer = 0;
        let mut root_hits = std::collections::HashSet::new();
        let direct_start = stats.then(std::time::Instant::now);
        if frame_roots {
            for_each_direct_value(f, stack, aug, |value| {
                if count_target && key(value) == wanted {
                    direct += 1;
                }
            });
            // The compiler cache is a transient borrow: `refcount()` counts it,
            // but it must not keep a dropped value alive for collapse checks.
            for_each_direct_value_inner(f, stack, aug, false, |value| {
                let k = key(value);
                if candidates.is_some_and(|set| set.contains(&k)) {
                    root_hits.insert(k);
                }
            });
        } else {
            // A finished frame's locals/args are being released, so they must
            // not defer their own candidates. Values handed back to the caller
            // and every still-live caller frame do own references.
            let mut note = |value: Val| {
                let k = key(value);
                if count_target && k == wanted {
                    direct += 1;
                }
                if candidates.is_some_and(|set| set.contains(&k)) {
                    root_hits.insert(k);
                }
            };
            for &value in extra_roots {
                note(value);
            }
            with_frames(|frames| {
                for frame in frames {
                    if std::ptr::eq(*frame, f) {
                        continue;
                    }
                    // The caller's compiler cache is a transient borrow.
                    for_each_frame_value_inner(frame, false, &mut note);
                }
            });
        }
        if let Some(start) = direct_start {
            QUERY_DIRECT_NS.fetch_add(start.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
        }
        let roots_start = stats.then(std::time::Instant::now);
        self.for_each_root_value_filtered(wanted, candidates, |value| {
            if count_target && key(value) == wanted {
                outer += 1;
            }
            if candidates.is_some_and(|set| set.contains(&key(value))) {
                root_hits.insert(key(value));
            }
        });
        if let Some(start) = roots_start {
            QUERY_ROOTS_NS.fetch_add(start.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
        }
        // Native owners are excluded from `refcount()`'s answer. They only matter
        // when deciding whether a zero-count candidate can be collapsed, so a
        // plain query with no candidates must not walk client images, byondapi
        // held values or suspended frames.
        if candidates.is_some() {
            let native_start = stats.then(std::time::Instant::now);
            self.for_each_native_root_value(f, frame_roots, |value| {
                if candidates.is_some_and(|set| set.contains(&key(value))) {
                    root_hits.insert(key(value));
                }
            });
            if let Some(start) = native_start {
                QUERY_NATIVE_NS.fetch_add(start.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
            }
        }
        (direct, outer, root_hits)
    }

    /// Reclaim a zero-count container the way DD's value release does: its
    /// outgoing references are removed, so dependent containers can become zero
    /// too. Work stays in the queue until the map/contents borrows are free.
    /// The stack and root occurrences of `target` are returned through `direct`
    /// and `outer` so the caller does not have to scan them a second time.
    fn settle_refcounts(
        &self,
        f: &Frame,
        stack: &[Val],
        aug: Val,
        target: Val,
        direct: &mut u32,
        outer: &mut u32,
        frame_roots: bool,
        extra_roots: &[Val],
        count_target: bool,
    ) {
        let stats = settle_stats();
        let query = if stats {
            SETTLE_QUERIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
        } else {
            0
        };
        let report = |stage: &str| {
            if query != 0 && query % 10 == 0 {
                let load = |counter: &std::sync::atomic::AtomicU64| {
                    counter.load(std::sync::atomic::Ordering::Relaxed)
                };
                eprintln!(
                    "[refcount-settle] stage={stage} queries={} popped={} stale={} deferred={} candidates={} killed={} budget={} us/q drain={} direct={} roots={} native={}",
                    query,
                    load(&SETTLE_POPPED),
                    load(&SETTLE_STALE),
                    load(&SETTLE_DEFERRED),
                    load(&SETTLE_CANDIDATES),
                    load(&SETTLE_KILLED),
                    load(&SETTLE_BUDGET),
                    load(&SETTLE_DRAIN_NS) / (query * 1000),
                    load(&QUERY_DIRECT_NS) / (query * 1000),
                    load(&QUERY_ROOTS_NS) / (query * 1000),
                    load(&QUERY_NATIVE_NS) / (query * 1000),
                );
            }
        };
        // Auto-reclamation is still under native-root audit. On a large world a
        // missed owner must not delete live state; keep counts maintained but do
        // not collapse until the audit covers every owner. Small test worlds
        // keep exercising the full path.
        if std::env::var_os("RUSTYOND_REFCOUNT_COLLAPSE")
            .is_none_or(|value| value == "0")
            && self.objects.borrow().len() + self.dmlists.borrow().len() >= 200_000
        {
            // Counts stay maintained, but nothing is reclaimed. Still drain the
            // queue so long-lived worlds do not accumulate stale candidates.
            let drain_start = stats.then(std::time::Instant::now);
            let discarded = self.world.ref_counts.borrow_mut().discard_zero();
            if stats {
                SETTLE_POPPED.fetch_add(discarded as u64, std::sync::atomic::Ordering::Relaxed);
            }
            if let Some(start) = drain_start {
                SETTLE_DRAIN_NS.fetch_add(start.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
            }
            if count_target {
                let (d, o, _) = self.scan_query_roots(f, stack, aug, target, None, frame_roots, extra_roots, true);
                *direct = d;
                *outer = o;
            } else {
                *direct = 0;
                *outer = 0;
            }
            report("gated");
            return;
        }
        // Collect zero-count, reclaimable entries first. Root membership is
        // checked later against one set, so a large candidate batch does not
        // rescan every frame and native owner for each entry.
        let mut candidates = Vec::new();
        let mut deferred = Vec::new();
        let mut budget = 0usize;
        let drain_start = stats.then(std::time::Instant::now);
        loop {
            let next = self.world.ref_counts.borrow_mut().pop_zero();
            let Some((tag, id, origin)) = next else { break };
            budget += 1;
            if stats {
                SETTLE_POPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            if budget > 1_000_000 {
                // Do not lose the entry we just popped; another query can retry it.
                if stats {
                    SETTLE_BUDGET.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                self.world.ref_counts.borrow_mut().queue(tag, id, origin);
                break;
            }
            let count = {
                let counts = self.world.ref_counts.borrow();
                if tag == 0x29 { counts.object(id) } else { counts.list(id) }
            };
            if count != 0 {
                if stats {
                    SETTLE_STALE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                continue;
            }
            // The frame being settled is either passing its operand stack to
            // `scan_query_roots` (`refcount()`/`del`) or has just released its
            // roots (proc exit). It is in the active set only because its caller
            // holds a guard; treating it as an invisible suspended frame made
            // every candidate it produced get parked and re-popped thousands of
            // times during a TG boot.
            if frame_is_active(origin) && origin != f as *const Frame as usize {
                // A caller's operand stack is not visible here and may own the
                // value, so park the check until that frame exits.
                if stats {
                    SETTLE_DEFERRED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                deferred.push((tag, id, origin));
                continue;
            }
            if tag == 0x28 {
                if id == u32::MAX || self.lists().is_dead(id) || self.world.ref_counts.borrow().is_pinned(id) {
                    continue;
                }
            } else {
                let Some((class, kind, deleted)) = self.objects.borrow().get(id as usize).map(|slot| {
                    (
                        slot.class_id,
                        self.class_tags_rc.get(slot.class_id as usize).copied().unwrap_or(0),
                        slot.class_id == DELETED_CLASS,
                    )
                }) else {
                    continue;
                };
                if deleted
                    || self.world.ref_counts.borrow().is_collapsing(id)
                    || kind == 0x0A
                    || kind == 0x0B
                    || self.class_is_client(class)
                {
                    continue;
                }
            }
            if stats {
                SETTLE_CANDIDATES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            candidates.push((tag, id, origin));
        }
        if let Some(start) = drain_start {
            SETTLE_DRAIN_NS.fetch_add(start.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
        }
        if !deferred.is_empty() {
            self.world.ref_counts.borrow_mut().deferred.extend(deferred);
        }
        if candidates.is_empty() {
            if count_target {
                let (d, o, _) = self.scan_query_roots(f, stack, aug, target, None, frame_roots, extra_roots, true);
                *direct = d;
                *outer = o;
            } else {
                *direct = 0;
                *outer = 0;
            }
            report("deferred");
            return;
        }
        let candidate_keys: std::collections::HashSet<u64> = candidates
            .iter()
            .map(|&(tag, id, _)| {
                let value = if tag == 0x29 {
                    Val::object(id)
                } else {
                    Val { tag: 0x28, data: id }
                };
                key(value)
            })
            .collect();
        let (d, o, root_hits) =
            self.scan_query_roots(
                f,
                stack,
                aug,
                target,
                Some(&candidate_keys),
                frame_roots,
                extra_roots,
                count_target,
            );
        *direct = d;
        *outer = o;

        // The reachability guard is a diagnostic safety net, not part of the
        // normal path. A counter bug is diagnosed with
        // RUSTYOND_REFCOUNT_GUARD=1; production queries must not traverse the
        // heap. RUSTYOND_REFCOUNT_AUDIT independently compares the table with
        // the walker (and catches over-counts as well as under-counts).
        let guard_enabled = std::env::var_os("RUSTYOND_REFCOUNT_GUARD").is_some()
            || std::env::var_os("RUSTYOND_REFCOUNT_GUARD_LOG").is_some()
            || std::env::var_os("RUSTYOND_REFCOUNT_GUARD_STATS").is_some();
        let guard = if guard_enabled {
            let started = std::time::Instant::now();
            let mut walk = self.walk();
            if frame_roots {
                for_each_direct_value(f, stack, aug, |value| walk.reach(value));
            } else {
                for &value in extra_roots {
                    walk.reach(value);
                }
                with_frames(|frames| {
                    for frame in frames {
                        if std::ptr::eq(*frame, f) {
                            continue;
                        }
                        for_each_frame_value_inner(frame, false, |value| walk.reach(value));
                    }
                });
            }
            self.for_each_root_value(|value| walk.reach(value));
            self.for_each_native_root_value(f, frame_roots, |value| walk.reach(value));
            // The audit walker seeds all maintained roots, including the native
            // snapshots the candidate path now knows through counters.
            if let Ok(appearances) = self.appearances.try_borrow() {
                appearances.for_each_value(&mut |value| walk.reach(value));
            }
            super::animate::for_each_value(&mut |value| walk.reach(value));
            walk.run(|_| {});
            let elapsed = started.elapsed();
            GUARD_WALKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            GUARD_NANOS.fetch_add(elapsed.as_nanos().min(u128::from(u64::MAX)) as u64, std::sync::atomic::Ordering::Relaxed);
            crate::latency::record("refcount guard walk", elapsed);
            if std::env::var_os("RUSTYOND_REFCOUNT_GUARD_STATS").is_some() {
                let walks = GUARD_WALKS.load(std::sync::atomic::Ordering::Relaxed);
                let saves = GUARD_SAVES.load(std::sync::atomic::Ordering::Relaxed);
                let nanos = GUARD_NANOS.load(std::sync::atomic::Ordering::Relaxed);
                if walks % 20 == 0 {
                    eprintln!(
                        "[refcount-guard] walks={walks} saves={saves} cpu_us={} last_us={}",
                        nanos / 1000,
                        elapsed.as_micros()
                    );
                }
            }
            Some(walk)
        } else {
            None
        };

        for (tag, id, _) in candidates {
            let target = if tag == 0x29 {
                Val::object(id)
            } else {
                Val { tag: 0x28, data: id }
            };
            if root_hits.contains(&key(target)) {
                // A root still owns this value. Leave it alone; when that root
                // releases it, release_frame_roots queues it again. Requeueing
                // here would rescan every root-held value on each query.
                if stats {
                    SETTLE_DEFERRED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                continue;
            }
            if guard.as_ref().is_some_and(|walk| walk.reachable(tag, id)) {
                GUARD_SAVES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if std::env::var_os("RUSTYOND_REFCOUNT_GUARD_LOG").is_some() {
                    let target = if tag == 0x29 { Val::object(id) } else { Val { tag: 0x28, data: id } };
                    let edge = guard.as_ref().and_then(|walk| walk.reference_path(target))
                        .unwrap_or_else(|| "unknown".into());
                    if tag == 0x29 {
                        let (class, created, fields) = self.objects.borrow().get(id as usize)
                            .map_or(("?", 0, 0), |slot| (
                                self.class_paths.get(slot.class_id as usize).map_or("?", String::as_str),
                                slot.created,
                                slot.fields.len(),
                            ));
                        eprintln!(
                            "[refcount-guard] saved object id={id} class={class} created={created} fields={fields} edge={edge}"
                        );
                    } else {
                        let count = self.world.ref_counts.borrow().list(id);
                        eprintln!(
                            "[refcount-guard] saved list id={id} count={count} items={} edge={edge}",
                            self.dmlists.borrow().get(id as usize).map_or(0, Vec::len)
                        );
                    }
                }
                continue;
            }
            if tag == 0x28 {
                if id == u32::MAX || self.lists().is_dead(id) || self.world.ref_counts.borrow().is_pinned(id) {
                    continue;
                }
                if collapse_log() {
                    let lists = self.dmlists.borrow();
                    let preview = lists.get(id as usize).map_or_else(Vec::new, |items| {
                        items.iter().take(6).map(|v| format!("{:02x}:{}", v.tag, v.data)).collect()
                    });
                    eprintln!(
                        "[refcount-collapse] list id={id} items={} preview={preview:?}",
                        lists.get(id as usize).map_or(0, Vec::len)
                    );
                }
                self.lists().kill(id);
                if stats {
                    SETTLE_KILLED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            } else {
                let Some((class, kind, deleted)) = self.objects.borrow().get(id as usize).map(|slot| {
                    (
                        slot.class_id,
                        self.class_tags_rc.get(slot.class_id as usize).copied().unwrap_or(0),
                        slot.class_id == DELETED_CLASS,
                    )
                }) else {
                    continue;
                };
                if deleted
                    || self.world.ref_counts.borrow().is_collapsing(id)
                    || kind == 0x0A
                    || kind == 0x0B
                    || self.class_is_client(class)
                {
                    continue;
                }
                if collapse_log() {
                    let objects = self.objects.borrow();
                    let slot = objects.get(id as usize);
                    eprintln!(
                        "[refcount-collapse] object id={id} class={} created={} fields={}",
                        self.class_paths.get(class as usize).map_or("?", String::as_str),
                        slot.map_or(0, |slot| slot.created),
                        slot.map_or(0, |slot| slot.fields.len())
                    );
                }
                if !self.world.ref_counts.borrow_mut().begin_collapse(id) {
                    continue;
                }
                // DD runs `Del()` when the last reference is released, before
                // the object's fields are dropped. `forget_object()` only clears
                // side tables, so the proc has to be invoked explicitly here.
                if let Some(proc) = self.class_method(class as usize, "Del") {
                    let suspended = self.exec.suspended.replace(false);
                    let result = self.call_frame(proc, Vec::new(), 0, Val::object(id), f);
                    self.exec.suspended.set(suspended);
                    let _ = result;
                }
                self.world.ref_counts.borrow_mut().end_collapse(id);
                if self.objects.borrow().get(id as usize)
                    .is_none_or(|slot| slot.class_id == DELETED_CLASS)
                {
                    continue;
                }
                self.forget_object(id);
                if stats {
                    SETTLE_KILLED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                if let Some(slot) = self.objects.borrow_mut().get_mut(id as usize) {
                    slot.class_id = DELETED_CLASS;
                    slot.fields.clear();
                    slot.fields = Default::default();
                }
            }
        }
        report("done");
    }

    /// `refcount(target)` evaluated in frame `f` with operand stack `stack` (the
    /// argument already popped) and `aug` the frame's last augmented operand.
    pub(crate) fn refcount(&self, f: &Frame, stack: &[Val], aug: Val, target: Val) -> u32 {
        let counted = match target.tag {
            0x28 => target.data != u32::MAX,
            0x29 => {
                let kind = self.objects.borrow().get(target.data as usize).map(|slot| {
                    if slot.class_id == DELETED_CLASS {
                        0
                    } else {
                        self.class_tags_rc.get(slot.class_id as usize).copied().unwrap_or(0x20)
                    }
                });
                kind.is_some_and(|kind| kind != 0 && kind != 0x0A)
            }
            _ => false,
        };
        if !counted {
            return 0;
        }
        let mut local = 0u32;
        let mut outer = 0u32;
        self.settle_refcounts(f, stack, aug, target, &mut local, &mut outer, true, &[], true);

        let heap = {
            let counts = self.world.ref_counts.borrow();
            match target.tag {
                0x29 => counts.object(target.data),
                0x28 => counts.list(target.data),
                _ => 0,
            }
        };
        if std::env::var_os("RUSTYOND_REFCOUNT_DEBUG").is_some() {
            eprintln!(
                "[refcount] tag=0x{:02x} id={} local={local} outer={outer} heap={heap}",
                target.tag, target.data
            );
        }
        let total = local + outer + heap;
        if std::env::var_os("RUSTYOND_REFCOUNT_AUDIT").is_some() {
            let every = std::env::var("RUSTYOND_REFCOUNT_AUDIT_EVERY")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|&v| v != 0)
                .unwrap_or(1);
            let call = AUDIT_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if call % every == 0 {
                let walked = self.refcount_walk(f, stack, aug, target);
                if walked != total {
                    let (kind, detail) = if target.tag == 0x29 {
                        let class = self.objects.borrow().get(target.data as usize)
                            .and_then(|slot| self.class_paths.get(slot.class_id as usize))
                            .map_or("?", String::as_str);
                        ("object", class.to_string())
                    } else {
                        ("list", self.dmlists.borrow().get(target.data as usize).map_or(0, Vec::len).to_string())
                    };
                    eprintln!(
                        "[refcount-audit] tag=0x{:02x} id={} {kind}={detail} table={} walk={} delta={}",
                        target.tag, target.data, total, walked, i64::from(total) - i64::from(walked)
                    );
                    if target.tag == 0x29
                        && std::env::var("RUSTYOND_REFCOUNT_HOLDERS").ok()
                            .and_then(|v| v.parse::<u32>().ok()) == Some(target.data)
                    {
                        self.debug_holders(target);
                    }
                }
            }
        }
        total
    }

    /// Drain zero-count candidates at an explicit `del` safe point. The current
    /// frame is still live, so its locals and operand stack stay roots.
    pub(crate) fn settle_zero_queue_in_frame(&self, f: &Frame, stack: &[Val], aug: Val) {
        if !self.world.ref_counts.borrow().has_zero() {
            return;
        }
        let mut direct = 0;
        let mut outer = 0;
        self.settle_refcounts(
            f,
            stack,
            aug,
            Val::null(),
            &mut direct,
            &mut outer,
            true,
            &[],
            false,
        );
    }

    /// Drain zero-count candidates as a proc returns. The ending frame's slots
    /// are no longer roots; only the value handed back to the caller is.
    pub(crate) fn settle_zero_queue_on_exit(&self, f: &Frame, returned: Val) {
        self.world.ref_counts.borrow_mut().promote_deferred(f as *const Frame as usize);
        // Small worlds keep the immediate proc-exit semantics the probes cover.
        // A large world settles at explicit `refcount()`/`del` safe points and
        // only here when the queue grows past a bound: an unconditional root
        // scan per return still stalled TG even after native snapshots became
        // maintained counts, without changing what those safe points observe.
        let threshold = exit_settle_threshold();
        if threshold == 0
            || (self.objects.borrow().len() + self.dmlists.borrow().len() >= 200_000
                && self.world.ref_counts.borrow().zero_len() < threshold)
        {
            return;
        }
        if !self.world.ref_counts.borrow().has_zero() {
            return;
        }
        let mut direct = 0;
        let mut outer = 0;
        self.settle_refcounts(
            f,
            &[],
            Val::null(),
            Val::null(),
            &mut direct,
            &mut outer,
            false,
            &[returned, f.src],
            false,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discarded_candidates_leave_counts_and_frame_deferrals_intact() {
        let mut counts = RefCounts::default();
        counts.add(Val::object(7));
        for id in 0..10_000 { counts.queue(0x28, id, 0); }
        counts.deferred.push((0x28, 10_001, 42));
        let sequence = counts.candidate_seq;
        assert_eq!(counts.discard_zero(), 10_000);
        assert!(!counts.has_zero());
        assert_eq!(counts.object(7), 1);
        assert_eq!(counts.deferred, vec![(0x28, 10_001, 42)]);
        assert_eq!(counts.candidate_seq, sequence);
        assert_eq!(counts.discard_zero(), 0);
    }

    #[test]
    #[ignore = "release root iteration microbenchmark; run explicitly with --ignored --nocapture"]
    fn benchmark_root_iteration() {
        use std::{hint::black_box, time::Instant};
        let mut counts = RefCounts::default();
        for id in 0..128 {
            counts.set_keyed_mob(id, true);
            counts.pin_list(id);
        }
        let mut times = [Vec::new(), Vec::new()];
        for run in 0..3 {
            for borrowed in if run % 2 == 0 { [false, true] } else { [true, false] } {
                let start = Instant::now();
                let mut sum = 0u64;
                for _ in 0..100_000 {
                    if borrowed {
                        for id in counts.keyed_mobs() { sum += u64::from(black_box(id)); }
                        for id in counts.pinned_lists() { sum += u64::from(black_box(id)); }
                    } else {
                        let mobs: Vec<_> = counts.keyed_mobs().collect();
                        let lists: Vec<_> = counts.pinned_lists().collect();
                        for id in mobs { sum += u64::from(black_box(id)); }
                        for id in lists { sum += u64::from(black_box(id)); }
                    }
                }
                assert_eq!(sum, 128 * 127 * 100_000);
                times[usize::from(borrowed)].push(start.elapsed().as_secs_f64());
            }
        }
        println!("root_iteration copied_seconds={:?} borrowed_seconds={:?}", times[0], times[1]);
    }
}
