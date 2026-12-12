//! `refcount(x)`: how many references BYOND holds to a value, not counting the one
//! `refcount()` itself pushed.
//!
//! The VM maintains a counter per object and list, updated whenever a stored
//! object/list value is created, overwritten or destroyed. Object fields, list
//! vectors and assoc trees, contents membership and globals update the counter
//! directly. Frame slots and operand-stack roots are counted at query time.
//! Zero-count containers are reclaimed at the next safe point, which makes an
//! unreachable list stop contributing its items (probe T17).
//!
//! Rules measured against dd.exe (tests/probes_diff/refcount, keyownership):
//! - a list item counts once per occurrence; an ordinary association's key is
//!   borrowed from that vector and its value counts once; an `/alist` entry
//!   counts its key and value once;
//! - an object var counts, `loc` included (an item inside `box` is a reference to
//!   `box`); being in a `loc`'s contents counts one more for the item itself;
//! - an area has one built-in reference; turfs, the world, numbers, text and type
//!   paths are always 0.
//!
//! The old reachability scanner remains behind `RUSTYOND_REFCOUNT_AUDIT` as a
//! debug oracle; it is not used for normal queries.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};

mod counters;
mod edges;
mod holders;
use counters::Counters;
pub(crate) use holders::{Holder, HolderSet};
use super::id_pages::IdBits;
use super::exec_ctx::ExecCtx;
use super::state::*;

fn visit_root_store<T>(
    store: Result<std::cell::Ref<'_, T>, std::cell::BorrowError>,
    visit: impl FnOnce(&T),
) -> bool {
    let Ok(values) = store else { return false };
    visit(&values);
    true
}

static GUARD_WALKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static GUARD_SAVES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static GUARD_NANOS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static AUDIT_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum CollectorMode { Off, On, Guard }

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TextDispatch { Ready, Pending, TickCollector }

#[cfg(test)]
mod tile_tests;

fn collector_mode() -> CollectorMode {
    #[cfg(test)]
    if tile_tests::GUARDED.get() { return CollectorMode::Guard; }
    static MODE: std::sync::OnceLock<CollectorMode> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("RUSTYOND_LARGE_GC").as_deref() {
        Ok("on") | Err(std::env::VarError::NotPresent) => CollectorMode::On,
        Ok("guard") => CollectorMode::Guard,
        Ok("off") => CollectorMode::Off,
        Err(std::env::VarError::NotUnicode(_)) => panic!("RUSTYOND_LARGE_GC must be off, on, or guard"),
        Ok(other) => panic!("unknown RUSTYOND_LARGE_GC={other:?}; expected off, on, or guard"),
    })
}

/// Reference count underflows seen by this process (each one is printed when it happens).
pub(crate) fn underflows() -> u64 {
    UNDERFLOWS.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(not(test))]
fn strict_underflow() -> bool {
    static STRICT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *STRICT.get_or_init(|| std::env::var("RUSTYOND_STRICT_GAME").as_deref() == Ok("1"))
}

fn large_threshold() -> usize {
    static LIMIT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| std::env::var("RUSTYOND_TEST_GC_THRESHOLD")
        .ok().map_or(200_000, |s| s.parse().expect("invalid test GC threshold")))
}

fn collapse_debug() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("RUSTYOND_REFCOUNT_COLLAPSE")
            .is_ok_and(|value| value != "0")
    })
}

pub(super) fn reclamation_allowed(allocated: usize) -> bool {
    allocated < large_threshold() || collector_mode() != CollectorMode::Off || collapse_debug()
}

/// Keep the diagnostic opt-out for immediate small-world proc-exit settling.
fn exit_settle_threshold() -> usize {
    static THRESHOLD: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *THRESHOLD.get_or_init(|| {
        std::env::var("RUSTYOND_REFCOUNT_EXIT_THRESHOLD")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(4096)
    })
}

fn settle_guard_enabled() -> bool {
    static GUARD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *GUARD.get_or_init(|| ["RUSTYOND_REFCOUNT_GUARD", "RUSTYOND_REFCOUNT_GUARD_LOG", "RUSTYOND_REFCOUNT_GUARD_STATS"]
        .iter().any(|name| std::env::var_os(name).is_some()))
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
/// and globals. Normal queries combine this table with frame and other roots.
#[derive(Default)]
pub(crate) struct RefCounts {
    /// Execution context that owns the origins of this world's zero transitions.
    exec: std::rc::Weak<ExecCtx>,
    // Underflow reporting may run inside a mutable arena borrow.
    class_paths: std::rc::Rc<Vec<String>>,
    object_classes: super::heap::SparseIds,
    alists: std::rc::Weak<crate::engine::phase::PhaseCell<HashSet<u32>>>,
    objects: Counters,
    lists: Counters,
    object_holders: holders::HolderTable,
    list_holders: holders::HolderTable,
    /// Dead holder IDs (`[0]` lists, `[1]` objects) for compacting `HolderTable`
    /// multi-holder slots before falling back to overflow.
    dead_holders: [IdBits; 2],
    /// Typed appearance edges do not participate in datum/list collapse.
    appearance_values: HashMap<u32, u32>,
    /// Lists owned by native stores (interned appearances, vis indexes, wire
    /// snapshots) rather than a DM slot. They have no zero-transition to observe,
    /// so they are never collapsed.
    pinned: std::collections::HashSet<u32>,
    /// Containers whose count reached zero, tagged with the frame that dropped
    /// them. They are reclaimed at a safe point, after the current expression
    /// and stack can no longer revive them.
    zero: Vec<(u8, u32, usize)>,
    /// In small worlds a published reference can observe a release within the
    /// calling proc. Retain just the live handles whose spelling has escaped.
    text_targets: HashSet<u64>,
    /// Small-world images waiting on an external alias of a native overlay list.
    /// An owner installs this entry only after every direct image reference has gone.
    view_waiters: HashMap<u32, u32>,
    text_addresses_used: bool,
    text_zero: Vec<(u8, u32, usize)>,
    /// Zero-count values owned by a frame that is still on the call stack. They
    /// stay parked until that frame exits, instead of being re-popped and
    /// rescanned by every nested `refcount()` query.
    deferred: Vec<(u8, u32, usize)>,
    /// Frames represented in `deferred`. Unrelated returns skip the ordered promotion scan.
    deferred_frames: HashSet<usize>,
    /// Once the heap becomes large, stack addresses are no longer queue keys.
    /// Only a quiescent scheduler pass can consume this work.
    large: Option<Pending>,
    collected_tick: Option<u64>,
    unload: Option<UnloadCollection>,
    last_unload_request: Option<u64>,
    last_unload_completion: Option<u64>,
    /// Physical storage maintenance is independent of DM collection. The tick
    /// stamp prevents several scheduler pumps from spending its budget twice.
    packing: Option<(u64, crate::engine::bridge::allocator::UnloadPacking)>,
    pub(crate) completed_unloads: u64,
    last_deferred: Option<u64>,
    reported_limits: HashSet<&'static str>,
    deferred_ticks: usize,
    guard_candidates: u64,
    detached_overlay_views: u64,
    guard_walks: u64,
    tick_passes: u64,
    budget_stops: u64,
    /// How long the last pass took, and the first tick since which passes have
    /// left work behind.
    last_slice: std::time::Duration,
    behind_since: Option<u64>,
    sample_holder: Option<u32>,
    edges: edges::Edges,
    // Stable IDs. Explicit DM deletion never sets these bits.
    released: [IdBits; 2],
    /// Additional bounded work for a DM refcount query within the current tick.
    query_checks_left: usize,
    /// Soft Del already started. A parked Del must finish before final disposal.
    finalizing: HashSet<u32>,
    /// A user Del may omit the built-in parent. DD keeps that identity and
    /// reports 0x70000000 even after the last reference is cleared. Until
    /// we witness the built-in call, the override owns its disposition.
    soft_dels: HashSet<u32>,
    /// A DMB without a static "tag" can intern that name later. Do not seed
    /// the shared locate-by-tag cache with a permanent empty field list.
    no_static_tag: bool,
    /// Monotonic count of zero transitions, so a frame can tell whether it
    /// produced work worth settling at its exit.
    candidate_seq: u64,
    /// Objects whose `Del()` is already running. A re-entrant query must not
    /// reclaim the same object a second time before its `Del()` has returned.
    collapsing: std::collections::HashSet<u32>,
    /// Mobs with a truthy `key`/`ckey`. BYOND roots these in its login table, so
    /// they must be visible to `refcount()` without scanning every object.
    keyed_mobs: std::collections::HashSet<u32>,
    /// Object vars views carry an uncounted raw owner ID.
    pub(crate) proxy_owners: HashSet<u32>,
    ambiguous_proxy_owners: HashSet<u32>,
    pub(crate) band_lists: Option<(HashMap<u32, Vec<(u32, u32)>>, std::rc::Rc<crate::engine::level::bands::Watch>)>,
    pub(crate) cleanup: Option<crate::engine::level::bridge::cleanup::Journal>,
    vars_memos: HashMap<u32, Val>,
}

/// Extra work at scheduler safe points after the game releases a planet.
/// Ordinary ticks retain their existing budget. A full pass with only
/// protected retries ends the campaign immediately.
#[derive(Default)]
struct UnloadCollection {
    /// Requests from later ticks that arrived while this campaign was running.
    waiting: usize,
    diagnostic: bool,
    allocator_diagnostic: bool,
    initial: usize,
    slices: usize,
    /// Sum of the slices' time allowances.
    allowed: std::time::Duration,
    popped: usize,
    objects: usize,
    lists: usize,
    retries: usize,
    work_us: u128,
    max_slice_us: u128,
}

/// One bit per stable identity and at most one FIFO entry per nonempty word.
/// Queueing the same value a million times still occupies one bit.
#[derive(Default)]
struct Pending {
    words: [IdBits; 2],
    ready: [VecDeque<u32>; 2],
    len: usize,
}

use crate::engine::tiles::is_tile;

impl Pending {
    fn contains_list(&self, id: u32) -> bool {
        self.words[0].contains(id)
    }
    fn insert(&mut self, tag: u8, id: u32) {
        if tag == 0x29 && is_tile(id) { return; }
        let kind = usize::from(tag == 0x29);
        let word = self.words[kind].word(id);
        if word & (1 << (id % 64)) == 0 {
            if word == 0 { self.ready[kind].push_back(id / 64); }
            self.words[kind].insert(id);
            self.len += 1;
        }
    }

    fn pop(&mut self, objects_first: bool) -> Option<Val> {
        let mut kind = usize::from(objects_first);
        if self.ready[kind].is_empty() { kind ^= 1; }
        let page = *self.ready[kind].front()?;
        let word = self.words[kind].word(page * 64);
        let id = page * 64 + word.trailing_zeros();
        self.words[kind].remove(id);
        if word.is_power_of_two() { self.ready[kind].pop_front(); }
        self.len -= 1;
        Some(Val { tag: 0x28 + kind as u8, data: id })
    }
}

impl RefCounts {
    pub(super) fn unload_pending(&self) -> bool { self.unload.is_some() }

    pub(crate) fn register_vars_view(&mut self, owner: u32, view: Val) {
        if collector_mode() == CollectorMode::Guard { self.edges.dirty(true, owner); }
        if let Some(old) = self.vars_memos.insert(owner, view) { self.remove(old); }
        self.add(view);
        if !is_tile(owner) && !self.proxy_owners.insert(owner) { self.ambiguous_proxy_owners.insert(owner); }
    }

    pub(crate) fn vars_memo(&self, owner: u32) -> Option<Val> {
        self.vars_memos.get(&owner).copied()
    }

    pub(crate) fn clear_vars_memo(&mut self, owner: u32) {
        if let Some(view) = self.vars_memos.remove(&owner) {
            if collector_mode() == CollectorMode::Guard { self.edges.dirty(true, owner); }
            self.remove(view);
        }
    }

    /// Remove and return every `vars` view list registered to `owner` on
    /// explicit deletion, releasing the internal memo edge as well.
    pub(crate) fn take_vars_views(
        &mut self,
        owner: u32,
        proxies: &HashMap<u32, VarProxy>,
    ) -> smallvec::SmallVec<[u32; 2]> {
        let mut out = smallvec::SmallVec::new();
        let ambiguous = self.ambiguous_proxy_owners.remove(&owner);
        self.proxy_owners.remove(&owner);
        if let Some(view) = self.vars_memos.remove(&owner) {
            if collector_mode() == CollectorMode::Guard { self.edges.dirty(true, owner); }
            self.remove(view);
            if view.tag == 0x28 {
                out.push(view.data);
            }
        }
        if ambiguous {
            for (&list_id, &proxy) in proxies {
                if proxy == VarProxy::Obj(owner) && !out.contains(&list_id) {
                    out.push(list_id);
                }
            }
        }
        out
    }

    pub(crate) fn unpin_list(&mut self, id: u32) {
        self.pinned.remove(&id);
    }

    pub(crate) fn stored_count(&self, v: Val) -> u32 {
        match v.tag {
            0x29 if !is_tile(v.data) => self.object(v.data),
            0x28 if v.data != u32::MAX => self.list(v.data),
            _ => 0,
        }
    }

    pub(crate) fn clear_tile_vars_memos(&mut self, rect: crate::engine::level::Rect) {
        if self.vars_memos.len() < usize::from(rect.w) * usize::from(rect.h) {
            let owners: Vec<_> = self.vars_memos.keys().copied().filter(|&id| rect.contains(id)).collect();
            for owner in owners { self.clear_vars_memo(owner); }
        } else {
            for owner in rect.ids() { self.clear_vars_memo(owner); }
        }
    }

    pub(crate) fn with_class_paths(class_paths: std::rc::Rc<Vec<String>>) -> Self {
        Self { class_paths, released: std::array::from_fn(|_| IdBits::for_heap()), ..Self::default() }
    }

    pub(crate) fn remember_class(&mut self, id: u32, class: u32) {
        if class == DELETED_CLASS {
            self.forget_class(id);
        } else {
            self.dead_holders[1].remove(id);
            self.object_classes.set(id as usize, class);
        }
    }

    pub(crate) fn forget_class(&mut self, id: u32) {
        self.object_classes.take(id as usize);
        self.dead_holders[1].insert(id);
    }

    pub(crate) fn observe_text_target(&mut self, value: Val) {
        if self.large.is_none() {
            self.text_addresses_used = true;
            self.text_targets.insert(key(value));
        }
    }

    /// After an address escapes, DM can derive a neighbour's unformatted
    /// address with integer arithmetic. A real owner release can expose that
    /// neighbour's death even if ref() was never called on the handle itself.
    fn queue_owner_release(&mut self, value: Val) {
        let origin = self.frame_origin();
        self.queue(value.tag, value.data, origin);
        if self.text_addresses_used && !self.text_targets.contains(&key(value)) {
            self.schedule_text_check(value.tag, value.data, origin);
        }
    }

    fn schedule_text_check(&mut self, tag: u8, id: u32, origin: usize) {
        if let Some(exec) = self.exec.upgrade() {
            self.text_zero.push((tag, id, origin));
            exec.text_dispatch.set(TextDispatch::Pending);
        }
    }

    pub(crate) fn forget_text_target(&mut self, value: Val) {
        if !self.text_targets.is_empty() { self.text_targets.remove(&key(value)); }
    }

    fn release_view_alias(&mut self, value: Val) {
        if value.tag == 0x28 && !self.view_waiters.is_empty()
            && let Some(owner) = self.view_waiters.remove(&value.data)
            && self.objects.is_zero(owner) {
            self.queue_owner_release(Val::object(owner));
        }
    }

    fn underflow_class(&self, value: Val) -> &str {
        if value.tag == 0x28 {
            return if self.alists.upgrade().is_some_and(|a| a.try_borrow().is_ok_and(|ids| ids.contains(&value.data))) {
                "/alist"
            } else { "/list" };
        }
        match self.object_classes.get(value.data as usize) {
            Some(BUILTIN_CLIENT_CLASS) => "/client",
            Some(id) if id != DELETED_CLASS => self.class_paths.get(id as usize).map_or("<unknown class>", String::as_str),
            _ => "<unallocated object>",
        }
    }

    pub(crate) fn native_del(&mut self, src: Val) -> bool {
        src.tag == 0x29 && self.soft_dels.remove(&src.data)
    }

    pub(crate) fn forget_finalizer(&mut self, id: u32) {
        self.finalizing.remove(&id);
        self.soft_dels.remove(&id);
    }

    pub(crate) fn forget_finalizers_in(&mut self, rect: crate::engine::level::Rect) {
        if !self.finalizing.is_empty() {
            self.finalizing.retain(|&id| !rect.contains(id));
        }
        if !self.soft_dels.is_empty() {
            self.soft_dels.retain(|&id| !rect.contains(id));
        }
    }

    #[inline]
    pub(crate) fn mark_object_dirty(&mut self, id: u32) {
        if collector_mode() == CollectorMode::Guard {
            self.edges.dirty(true, id);
        }
    }

    #[inline]
    pub(crate) fn mark_list_dirty(&mut self, id: u32) {
        if let Some((lists, watch)) = &self.band_lists
            && watch.active()
            && let Some(owners) = lists.get(&id)
        {
            for &(_, owner) in owners {
                watch.write(owner);
            }
        }
        if collector_mode() == CollectorMode::Guard {
            self.edges.dirty(false, id);
        }
    }

    pub(crate) fn guard_dirty(table: &RefCell<Self>, object: bool, id: u32) {
        if !object {
            let counts = table.borrow();
            if let Some(journal) = &counts.cleanup { journal.list_write(id); }
            if let Some((lists,watch)) = &counts.band_lists && watch.active()
                && let Some(owners) = lists.get(&id) {
                for &(_, owner) in owners { watch.write(owner); }
            }
        }
        if collector_mode() == CollectorMode::Guard { table.borrow_mut().edges.dirty(object, id); }
    }

    pub(crate) fn guard_dirty_global(table: &RefCell<Self>, slot: usize) {
        if collector_mode() == CollectorMode::Guard { table.borrow_mut().edges.dirty_global(slot); }
    }

    fn refresh_edges(&mut self, vm: &Vm<'_>) {
        self.edges.refresh(vm, &self.vars_memos);
    }

    fn mark_released(&mut self, v: Val) {
        self.released[usize::from(v.tag == 0x29)].insert(v.data);
    }

    fn released(&self, v: Val) -> bool {
        self.released[usize::from(v.tag == 0x29)].contains(v.data)
    }

    fn frame_origin(&self) -> usize {
        // The tick collector queues stable IDs and never consults a frame address.
        if self.large.is_some() { return 0; }
        self.exec.upgrade().map_or(0, |exec| exec.current_frame.get())
    }

    #[inline]
    pub(crate) fn record_holder(&mut self, holder: Holder, value: Val) {
        let dead_lists = &self.dead_holders[0];
        let dead_objects = &self.dead_holders[1];
        let is_live = |h: Holder| match h {
            Holder::List(id) => !dead_lists.contains(id),
            Holder::Object(id) => !dead_objects.contains(id),
            Holder::Tile(_) | Holder::TileImage(_) => true,
        };
        match value.tag {
            0x29 if !is_tile(value.data) => self.object_holders.record(value.data, holder, is_live),
            0x28 if value.data != u32::MAX => self.list_holders.record(value.data, holder, is_live),
            _ => {}
        }
    }

    #[inline]
    pub(crate) fn add_in(&mut self, holder: Holder, value: Val) {
        let dead_lists = &self.dead_holders[0];
        let dead_objects = &self.dead_holders[1];
        let is_live = |h: Holder| match h {
            Holder::List(id) => !dead_lists.contains(id),
            Holder::Object(id) => !dead_objects.contains(id),
            Holder::Tile(_) | Holder::TileImage(_) => true,
        };
        match value.tag {
            0x29 if !is_tile(value.data) => {
                let count = self.objects.increment(value.data);
                watch_log(value.data, "add", count);
                self.object_holders.record(value.data, holder, is_live);
            }
            0x28 if value.data != u32::MAX => {
                self.lists.increment(value.data);
                self.list_holders.record(value.data, holder, is_live);
            }
            super::appearance::APPEARANCE => {
                *self.appearance_values.entry(value.data).or_default() += 1;
            }
            _ => {}
        }
    }

    #[inline]
    fn forget_holder_slot(&mut self, value: Val) {
        match value.tag {
            0x29 if !is_tile(value.data) => self.object_holders.clear(value.data),
            0x28 if value.data != u32::MAX => self.list_holders.clear(value.data),
            _ => {}
        }
    }

    pub(crate) fn forget_holders(&mut self, dead: &[Val]) {
        for &v in dead {
            self.forget_holder_slot(v);
        }
    }

    pub(crate) fn holders_for(&self, targets: &[Val]) -> HolderSet {
        let mut out = HolderSet::default();
        for &v in targets {
            match v.tag {
                0x29 if !is_tile(v.data) => self.object_holders.collect(v.data, v, &mut out),
                0x28 if v.data != u32::MAX => self.list_holders.collect(v.data, v, &mut out),
                _ => {}
            }
        }
        out.dedup();
        out
    }

    pub(crate) fn describe_value(&self, value: Val) -> String {
        self.underflow_class(value).to_owned()
    }

    pub(crate) fn add(&mut self, value: Val) {
        match value.tag {
            0x29 if !is_tile(value.data) => {
                let count = self.objects.increment(value.data);
                watch_log(value.data, "add", count);
            }
            0x28 if value.data != u32::MAX => {
                self.lists.increment(value.data);
            }
            super::appearance::APPEARANCE => {
                *self.appearance_values.entry(value.data).or_default() += 1;
            }
            _ => {}
        }
    }

    pub(crate) fn remove(&mut self, value: Val) {
        if value.tag == super::appearance::APPEARANCE {
            if let std::collections::hash_map::Entry::Occupied(mut count) =
                self.appearance_values.entry(value.data)
            {
                if *count.get() == 1 { count.remove(); } else { *count.get_mut() -= 1; }
            }
            return;
        }
        if !counted::tracked(value) { return; }
        let object = value.tag == 0x29;
        let counts = if object { &mut self.objects } else { &mut self.lists };
        let Some(count) = counts.decrement(value.data) else {
            UNDERFLOWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let kind = if object { "object" } else { "/list" };
            let class = self.underflow_class(value);
            let role = if crate::engine::handover::is_builder() { "builder" } else { "live" };
            let message = format!("[rustyond] reference count underflow {kind} id={} class={class}", value.data);
            if collector_mode() == CollectorMode::Guard { panic!("{message}"); }
            // An underflow means a store site skipped its barrier. Tests and strict
            // runs fail on it; a normal run prints it and counts it (end-of-run line).
            #[cfg(test)]
            panic!("{message}");
            #[cfg(not(test))]
            {
                let released = self.released(value);
                let dead_holder = self.dead_holders[usize::from(object)].contains(value.data);
                let pinned = !object && self.pinned.contains(&value.data);
                let holders = self.holders_for(&[value]);
                let dm_ctx = self.exec.upgrade().map(|exec| {
                    let cur = exec.cur_proc.get();
                    let stack = exec
                        .call_stack
                        .try_borrow()
                        .map(|s| format!("{:?}", &s[s.len().saturating_sub(8)..]))
                        .unwrap_or_else(|_| "<borrowed>".into());
                    let trace = exec
                        .trace
                        .try_borrow()
                        .map(|t| {
                            t.iter()
                                .rev()
                                .take(8)
                                .map(|tf| format!("p{}:f{}:L{}", tf.proc, tf.file, tf.line))
                                .collect::<Vec<_>>()
                                .join(" <- ")
                        })
                        .unwrap_or_else(|_| "<borrowed>".into());
                    format!("cur_proc={cur} call_stack={stack} trace=[{trace}]")
                }).unwrap_or_else(|| "exec=<dropped>".into());
                eprintln!("{message}");
                eprintln!(
                    "[rustyond] underflow-diag role={role} released={released} dead_holder={dead_holder} pinned={pinned} holders={holders:?} {dm_ctx}"
                );
                if strict_underflow() {
                    crate::engine::report::fail(&[format!("[rustyond] strict game check failed: {message}")]);
                }
                return;
            }
        };
        if object { watch_log(value.data, "remove", count); }
        self.release_view_alias(value);
        if count == 0 {
            self.forget_holder_slot(value);
            self.queue_owner_release(value);
        }
    }

    pub(crate) fn tick_pending_object(&self, id: u32) -> bool {
        self.large.as_ref().is_some_and(|pending| pending.words[1].contains(id))
    }

    pub(crate) fn object(&self, id: u32) -> u32 {
        self.objects.get(id)
    }

    pub(crate) fn list(&self, id: u32) -> u32 {
        self.lists.get(id)
    }

    fn queue(&mut self, tag: u8, id: u32, origin: usize) {
        if tag == 0x29 && is_tile(id) { return; }
        if self.large.is_none() && collector_mode() != CollectorMode::Off {
            let other_slots = if tag == 0x29 { self.lists.len() } else { self.objects.len() };
            if id as usize + other_slots >= large_threshold() { self.enter_large_world(); }
        }
        if let Some(pending) = &mut self.large {
            pending.insert(tag, id);
        } else {
            self.zero.push((tag, id, origin));
            if !self.text_targets.is_empty() && self.text_targets.contains(&key(Val { tag, data: id })) {
                self.schedule_text_check(tag, id, origin);
            }
        }
        self.candidate_seq += 1;
    }

    #[inline]
    fn candidate(&mut self, value: Val) {
        if !counted::tracked(value) { return; }
        self.release_view_alias(value);
        if self.stored_zero(value) { self.queue(value.tag, value.data, self.frame_origin()); }
    }

    #[inline]
    fn stored_zero(&self, value: Val) -> bool {
        if value.tag == 0x29 { self.objects.is_zero(value.data) } else { self.lists.is_zero(value.data) }
    }

    /// A scalar-returning leaf has no local writes or safe points. Once in tick
    /// mode, releasing its incoming roots only marks stable IDs for a later pass.
    pub(super) fn release_leaf_roots(&mut self, args: &[Val], src: Val, usr: Val) -> bool {
        if self.large.is_none() { return false; }
        for &value in args { self.candidate(value); }
        self.candidate(src);
        self.candidate(usr);
        true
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

    fn enter_large_world(&mut self) {
        if self.large.is_some() { return; }
        self.deferred_frames = HashSet::new();
        let mut pending = Pending { words: std::array::from_fn(|_| IdBits::for_heap()), ..Default::default() };
        for (tag, id, _) in std::mem::take(&mut self.zero).into_iter()
            .chain(std::mem::take(&mut self.deferred))
        {
            if (if tag == 0x29 { self.object(id) } else { self.list(id) }) == 0 {
                pending.insert(tag, id);
            }
        }
        self.large = Some(pending);
        self.text_targets = HashSet::new();
        self.text_addresses_used = false;
        self.text_zero = Vec::new();
        self.view_waiters = HashMap::new();
        if let Some(exec) = self.exec.upgrade() {
            exec.text_dispatch.set(TextDispatch::TickCollector);
        }
        self.query_checks_left = 256;
    }

    pub(crate) fn memory_stats(&self) -> serde_json::Value {
        serde_json::json!({
            "object_slots": self.objects.len(), "list_slots": self.lists.len(),
            "counter_bytes": self.objects.storage_bytes() + self.lists.storage_bytes(),
            "holder_index_bytes": self.object_holders.storage_bytes() + self.list_holders.storage_bytes(),
            "dead_holders_bytes": self.dead_holders.iter().map(IdBits::bytes).sum::<usize>(),
            "list_counter_bytes": self.lists.storage_bytes(), "object_counter_bytes": self.objects.storage_bytes(),
            "release_bitmap_bytes": self.released.iter().map(IdBits::bytes).sum::<usize>(),
            "guard_edge_bytes": self.edges.storage_bytes(),
            "diagnostic_class_bytes": self.object_classes.bytes(),
            "queued": self.zero.len() + self.large.as_ref().map_or(0, |p| p.len), "deferred": self.deferred.len(),
            "queue_bytes": (self.zero.capacity() + self.deferred.capacity()) * size_of::<(u8, u32, usize)>()
                + self.deferred_frames.capacity() * size_of::<usize>()
                + self.large.as_ref().map_or(0, |p| p.words.iter().map(IdBits::bytes).sum::<usize>()
                    + p.ready.iter().map(|queue| queue.capacity() * 4).sum::<usize>()),
            "pinned_lists": self.pinned.len(), "keyed_mobs": self.keyed_mobs.len(),
            "proc_exit_threshold": exit_settle_threshold(),
            "tick_collector": self.large.is_some(), "tick_passes": self.tick_passes,
            "guard_candidates": self.guard_candidates, "guard_forward_walks": self.guard_walks,
            "detached_overlay_views": self.detached_overlay_views,
            "budget_stops": self.budget_stops, "refcount_underflows": UNDERFLOWS.load(std::sync::atomic::Ordering::Relaxed),
            "soft_del_holds": self.soft_dels.len(),
            "vars_view_owners": self.proxy_owners.len(),
        })
    }

    fn defer(&mut self, entries: impl IntoIterator<Item = (u8, u32, usize)>) {
        for entry in entries { self.defer_one(entry); }
    }

    fn defer_one(&mut self, entry: (u8, u32, usize)) {
        if self.deferred.last().is_none_or(|last| last.2 != entry.2) {
            self.deferred_frames.insert(entry.2);
        }
        self.deferred.push(entry);
    }

    fn has_deferred_for(&self, frame: usize) -> bool {
        self.deferred_frames.contains(&frame)
    }

    /// Move values parked for `frame` back into the active queue as that frame
    /// ends. Its own operand stack is gone, so the exit scan can check them
    /// against the caller's roots exactly once.
    pub(crate) fn promote_deferred(&mut self, frame: usize) {
        if !self.deferred_frames.remove(&frame) { return; }
        let mut index = 0;
        while index < self.deferred.len() {
            if self.deferred[index].2 == frame {
                let (tag, id, origin) = self.deferred.swap_remove(index);
                if self.stored_zero(Val { tag, data: id }) {
                    self.queue(tag, id, origin);
                }
            } else {
                index += 1;
            }
        }
    }

    /// Park zero-count operands already on a resumed frame's stack under `frame`
    /// so child calls during the resumed slice cannot prematurely reclaim them,
    /// and `promote_deferred(frame)` will reclaim them when `frame` exits even if
    /// a mid-sleep settle dropped their earlier queue entry.
    pub(crate) fn defer_resumed_stack(&mut self, frame: usize, stack: &[Val]) {
        if self.large.is_some() || stack.is_empty() {
            return;
        }
        for &value in stack {
            if counted::tracked(value) && self.stored_zero(value) {
                self.zero.retain(|&(tag, id, _)| tag != value.tag || id != value.data);
                self.defer_one((value.tag, value.data, frame));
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

    pub(crate) fn forget_dead_list(&mut self, id: u32) {
        self.dead_holders[0].insert(id);
        self.pinned.remove(&id);
        if self.pinned.capacity() > 1024 && self.pinned.len() < self.pinned.capacity() / 4 {
            self.pinned.shrink_to_fit();
        }
    }

    #[cfg(test)]
    pub(crate) fn pinned_stats(&self) -> (usize, usize) {
        (self.pinned.len(), self.pinned.capacity())
    }

    pub(crate) fn is_pinned(&self, id: u32) -> bool {
        self.pinned.contains(&id)
    }

    pub(crate) fn set_keyed_mob(&mut self, id: u32, keyed: bool) {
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

// Only for callers without a world parameter (regex cursor drop). Resolves
// through the bound ExecCtx's weak world link rather than a separate thread-local.
fn with_legacy_world(f: impl FnOnce(&WorldState)) {
    let Some(exec) = ExecCtx::try_current() else { return }; // Detached DMB construction.
    let world = exec.world().expect("bound execution context has no live world");
    f(&world);
}

/// Whether `frame` is still on the call stack as a caller. Candidates owned by
/// such a frame stay queued: its operand stack is invisible to a nested safe
/// point and may still hold the value.
fn frame_is_active(exec: &ExecCtx, frame: usize) -> bool {
    exec.active.borrow().iter().any(|&ptr| ptr as usize == frame)
}

pub(crate) struct CurrentFrame<'a> {
    exec: &'a ExecCtx,
    previous: usize,
    previous_first_list: u32,
    previous_first_object: u32,
    releases_at_entry: usize,
}

impl<'a> CurrentFrame<'a> {
    pub(crate) fn enter(exec: &'a ExecCtx, f: &Frame) -> Self {
        let previous = exec.current_frame.replace(f as *const Frame as usize);
        let first_list = f.world.dmlists.try_borrow().map_or(u32::MAX, |s| s.len() as u32);
        let first_object = f.heap().allocation_bound().unwrap_or(u32::MAX);
        let previous_first_list = exec.first_frame_list.replace(first_list);
        let previous_first_object = exec.first_frame_object.replace(first_object);
        let releases_at_entry = exec.released_locals.borrow().len();
        CurrentFrame { exec, previous, previous_first_list, previous_first_object, releases_at_entry }
    }
}

impl Drop for CurrentFrame<'_> {
    fn drop(&mut self) {
        self.exec.current_frame.set(self.previous);
        self.exec.first_frame_list.set(self.previous_first_list);
        self.exec.first_frame_object.set(self.previous_first_object);
        self.exec.released_locals.borrow_mut().truncate(self.releases_at_entry);
    }
}

/// The count barriers for every caller with an owning world or heap. Never keep
/// a counter borrow across a visitor, list operation, or DM call.
pub(crate) mod counted {
    use super::{Holder, RefCell, RefCounts, Val};

    #[inline]
    pub(crate) fn tracked(v: Val) -> bool {
        (v.tag == 0x29 && !super::is_tile(v.data)) || (v.tag == 0x28 && v.data != u32::MAX)
    }

    #[inline]
    pub(crate) fn tracked_stored(v: Val) -> bool {
        tracked(v) || v.tag == super::super::appearance::APPEARANCE
    }

    #[inline]
    pub(crate) fn track_replace(table: &RefCell<RefCounts>, old: Option<Val>, new: Option<Val>) {
        if !old.is_some_and(tracked_stored) && !new.is_some_and(tracked_stored) { return; }
        let mut counts = table.borrow_mut();
        if let Some(old) = old { counts.remove(old); }
        if let Some(new) = new { counts.add(new); }
    }

    #[inline]
    pub(crate) fn track_replace_in(
        table: &RefCell<RefCounts>,
        holder: Holder,
        old: Option<Val>,
        new: Option<Val>,
    ) {
        if !old.is_some_and(tracked_stored) && !new.is_some_and(tracked_stored) { return; }
        let mut counts = table.borrow_mut();
        if let Some(old) = old { counts.remove(old); }
        if let Some(new) = new { counts.add_in(holder, new); }
    }

    #[inline]
    pub(crate) fn track_add(table: &RefCell<RefCounts>, value: Val) {
        if tracked_stored(value) { table.borrow_mut().add(value); }
    }

    #[inline]
    pub(crate) fn track_add_in(table: &RefCell<RefCounts>, holder: Holder, value: Val) {
        if tracked_stored(value) { table.borrow_mut().add_in(holder, value); }
    }

    #[inline]
    pub(crate) fn record_holder(table: &RefCell<RefCounts>, holder: Holder, value: Val) {
        if tracked(value) { table.borrow_mut().record_holder(holder, value); }
    }

    #[inline]
    pub(crate) fn track_remove(table: &RefCell<RefCounts>, value: Val) {
        if tracked_stored(value) { table.borrow_mut().remove(value); }
    }

    /// Dropping a frame root queues an already-zero container, never decrements it.
    #[inline]
    pub(crate) fn candidate(table: &RefCell<RefCounts>, value: Val) {
        if !tracked(value) { return; }
        table.borrow_mut().candidate(value);
    }
}

// The regex cursor drop callback has no world parameter.
pub(crate) fn candidate(value: Val) {
    if counted::tracked(value) {
        with_legacy_world(|world| counted::candidate(&world.ref_counts, value));
    }
}

impl Vm<'_> {
    /// Establish maintained counts once the world and boot heap exist.
    pub(crate) fn rebuild_ref_counts(&self) {
        {
            let mut counts = self.world.ref_counts.borrow_mut();
            counts.exec = std::rc::Rc::downgrade(&self.exec);
            if counts.large.is_some() { self.exec.text_dispatch.set(TextDispatch::TickCollector); }
            counts.alists = std::rc::Rc::downgrade(&self.world.alist_ids);
        }
        self.exec.set_world(&self.world);
        let heap = self.heap();
        heap.claim_boot_fields();
        let add = |v| counted::track_add(&self.world.ref_counts, v);
        for &value in self.world.globals.borrow().iter() { add(value); }
        // DMB defaults (and `var/static` writes resolved through them) are live
        // references. Reads fall back to them instead of copying into each
        // instance, so they must be counted once here.
        self.for_each_class_default_value(add);
        for &id in self.world.range_members.borrow().iter() { add(Val::object(id)); }
        self.appearances.borrow().for_each_value(add);
        for id in 0..heap.arena_len() {
            let Some(class) = heap.class_of(id) else { continue };
            match self.world.class_tags.get(class as usize) {
                Some(0x0b) => add(Val::object(id)),
                Some(0x08) if self.mob_has_key(id) => self.world.ref_counts.borrow_mut().set_keyed_mob(id, true),
                _ => {}
            }
        }
        self.lists().track_all();
        self.world.contents.borrow().track_all(&self.world.ref_counts);
        // Lists that predate tracker activation never got a creation zero-check.
        // Queue them once; referenced lists will be skipped by their count.
        let list_count = self.world.dmlists.borrow().len();
        let mut counts = self.world.ref_counts.borrow_mut();
        for id in 0..list_count as u32 {
            counts.queue(0x28, id, 0);
        }
    }
}

fn with_frames<T>(exec: &ExecCtx, visit: impl FnOnce(&[&Frame]) -> T) -> T {
    let active = exec.active.borrow();
    // Most nested calls have just one caller. No allocation or sort is needed.
    match active.as_slice() {
        [] => return visit(&[]),
        [frame] => return visit(&[unsafe { &**frame }]), // Kept alive by its ActiveFrame.
        _ => {}
    }
    // SAFETY: each pointer is registered by an ActiveFrame guard whose
    // shared frame borrow outlives this call. No reference is retained here.
    let mut frames: smallvec::SmallVec<[&Frame; 8]> =
        active.iter().map(|&frame| unsafe { &*frame }).collect();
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
    exec: &'a ExecCtx,
    _frame: std::marker::PhantomData<&'a Frame>,
}

impl<'a> ActiveFrame<'a> {
    pub(crate) fn enter(exec: &'a ExecCtx, frame: &'a Frame) -> Self {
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

/// A finalizer released explicitly by a local assignment can acquire another
/// local before the rest of the frame is dropped. Retain that ordering for
/// fresh datums. The general pending bitmap still owns every transition.
pub(crate) fn dropped_local(f: &Frame, old: Val) {
    if !counted::tracked(old) { return; }
    {
        let mut counts = f.world.ref_counts.borrow_mut();
        counts.release_view_alias(old);
        if counts.stored_zero(old) {
            counts.queue_owner_release(old);
        }
    }
    if old.tag != 0x29 || is_tile(old.data) { return; }
    let counts = f.world.ref_counts.borrow();
    if counts.large.is_none() || !counts.objects.is_zero(old.data) { return; }
    let Some(exec) = counts.exec.upgrade() else { return };
    let frame = f as *const Frame as usize;
    if exec.current_frame.get() == frame && old.data >= exec.first_frame_object.get() {
        let mut releases = exec.released_locals.borrow_mut();
        releases.push((frame, old.data));
    }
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
        for &value in f.args.iter() {
            visit(value);
        }
    }
    for value in [f.src, f.usr, f.dot, f.aug_rhs] {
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
    queue_frame_roots(f, &mut f.world.ref_counts.borrow_mut());
}

fn queue_frame_roots(f: &Frame, counts: &mut RefCounts) {
    for_each_frame_value(f, |v| counts.candidate(v));
    for_each_frame_native_value(f, |v| counts.candidate(v));
}

impl Vm<'_> {
    /// Queue ordinary and suspended frame roots under one borrow. Tick-mode
    /// candidates are already pending. Only an explicit local release can run
    /// a finalizer here. Drop the table borrow before calling any user code.
    pub(super) fn release_call_frame(&self, f: &Frame, returned: Option<Val>, entry_seq: u64) {
        let mut counts = self.world.ref_counts.borrow_mut();
        queue_frame_roots(f, &mut counts);
        let Some(value) = returned else {
            // A yielding or unwinding frame's stack address will not be seen again;
            // promote any entries deferred to it so they are not stranded.
            if counts.large.is_none() {
                counts.promote_deferred(f as *const Frame as usize);
            }
            return;
        };
        if counts.large.is_some() {
            let changed = counts.candidate_seq > entry_seq;
            drop(counts);
            if changed { self.run_released_finalizers(f, value); }
        } else {
            counts.promote_deferred(f as *const Frame as usize);
            let changed = counts.candidate_seq > entry_seq;
            drop(counts);
            if changed { self.settle_zero_queue_on_exit(f, value); }
        }
    }
}

/// Counted operand roots held across a reentrant call (`operator[]=`, uncaught
/// `world/Error` during indexed writes). Visible to `refcount()` and queued as
/// release candidates when dropped.
pub(crate) struct CountedRoots<'a> {
    slots: &'a RefCell<Vec<Val>>,
    counts: &'a RefCell<RefCounts>,
    start: usize,
    active: bool,
}

impl<'a> CountedRoots<'a> {
    pub(crate) fn enter_one(exec: &'a ExecCtx, counts: &'a RefCell<RefCounts>, value: Val) -> Self {
        if !counted::tracked(value) {
            return Self { slots: &exec.counted_roots, counts, start: 0, active: false };
        }
        let mut slots = exec.counted_roots.borrow_mut();
        let start = slots.len();
        slots.push(value);
        Self { slots: &exec.counted_roots, counts, start, active: true }
    }
}

impl Drop for CountedRoots<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut slots = self.slots.borrow_mut();
        for value in slots.drain(self.start..) {
            counted::candidate(self.counts, value);
        }
    }
}

/// Roots held by native code across a reentrant call. Nesting and early returns
/// restore the previous set. These keep values alive without affecting refcount().
pub(crate) struct HostRoots<'a> {
    slots: &'a RefCell<Vec<Val>>,
    start: usize,
}

/// Evaluation operands which a native opcode may pop into Rust temporaries
/// before it calls back into DM. Small-world releases can settle in that call.
pub(super) struct DispatchOperands<'a> {
    roots: HostRoots<'a>,
    vm: &'a ExecCtx,
    counts: &'a RefCell<RefCounts>,
    epoch: u64,
}

impl Drop for DispatchOperands<'_> {
    fn drop(&mut self) {
        if self.vm.text_settles.get() != self.epoch {
            let mut counts = self.counts.borrow_mut();
            for &v in &self.roots.slots.borrow()[self.roots.start..] {
                if counted::tracked(v) && counts.stored_zero(v) { counts.queue_owner_release(v); }
            }
        }
    }
}

impl<'a> HostRoots<'a> {
    pub(crate) fn enter(exec: &'a ExecCtx) -> Self {
        Self { slots: &exec.host_roots, start: exec.host_roots.borrow().len() }
    }

    pub(crate) fn add(&self, v: Val) {
        if counted::tracked_stored(v) { self.slots.borrow_mut().push(v); }
    }

    pub(crate) fn continuation(&self, c: &Cont) {
        for_each_frame_value(&c.f, |v| self.add(v));
        for_each_frame_native_value(&c.f, |v| self.add(v));
        for &v in &c.stack { self.add(v); }
        if let ResumeAction::PushConst(v) = c.action { self.add(v); }
        if let Some(r) = c.f.proc_ref.borrow().as_ref() {
            self.add(r.src.get());
            self.add(r.usr.get());
        }
    }
}

impl Drop for HostRoots<'_> {
    fn drop(&mut self) { self.slots.borrow_mut().truncate(self.start); }
}

/// A suspended continuation also owns its operand stack and the value its call site will deliver.
pub(crate) fn release_cont_roots(cont: &Cont) {
    release_frame_roots(&cont.f);
    for &value in &cont.stack {
        counted::candidate(&cont.f.world.ref_counts, value);
    }
    if let ResumeAction::PushConst(value) = cont.action {
        counted::candidate(&cont.f.world.ref_counts, value);
    }
}

/// Values the current call holds outside the heap.
fn for_each_direct_value_inner(
    f: &Frame,
    stack: &[Val],
    include_cache: bool,
    mut visit: impl FnMut(Val),
) {
    for_each_frame_value_inner(f, include_cache, &mut visit);
    for &value in stack {
        visit(value);
    }
}

fn for_each_direct_value(f: &Frame, stack: &[Val], visit: impl FnMut(Val)) {
    for_each_direct_value_inner(f, stack, true, visit);
}

#[derive(Default)]
struct ReleaseGuard<'v, 'a> {
    direct: HashSet<u64>,
    walk: Option<Walk<'v, 'a>>,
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
            0x29 if is_tile(id) => self.vm.heap().exists(id),
            0x29 => self.seen_objects.get(id as usize).copied().unwrap_or(false),
            0x28 => self.seen_lists.get(id as usize).copied().unwrap_or(false),
            _ => false,
        }
    }

    /// The first reachable edge holding `target`, for diagnosing a missed
    /// count. This runs only when the guard actually saves a container.
    fn reference_path(&self, target: Val) -> Option<String> {
        let vm = self.vm;
        let heap = vm.heap();
        let mut fields = Vec::new();
        let mut tiles = HashSet::new();
        let counts = vm.world.ref_counts.borrow();
        vm.tile_root_owners(&counts.vars_memos, &mut tiles);
        let marked = self.seen_objects.iter().enumerate().filter_map(|(id, &seen)| seen.then_some(id as u32));
        for id in marked.chain(tiles) {
            let Some(class) = heap.class_of(id) else { continue };
            heap.strong_fields(id, class, &mut fields);
            if counts.vars_memo(id) == Some(target) { return Some(format!("object id={id} vars view")); }
            if target.tag == 0x28 {
                let contents = vm.world.contents.borrow();
                if contents.vis.contents_list(id as u32) == Some(target.data) {
                    return Some(format!("object id={id} vis_contents view"));
                }
                if contents.vis.locs_list(id as u32) == Some(target.data) {
                    return Some(format!("object id={id} vis_locs view"));
                }
                if contents.contents_view(id as u32) == Some(target.data) {
                    return Some(format!("object id={id} contents view"));
                }
            }
            for &(field, value) in &fields {
                if value == target {
                    let name = vm.string_of(field);
                    let class = vm.class_paths.get(class as usize).map_or("?", String::as_str);
                    return Some(format!("object {class} id={id} field={name}"));
                }
            }
        }
        let lists = vm.world.dmlists.borrow();
        let assoc = vm.world.assoc.borrow();
        let alists = vm.world.alist_ids.borrow();
        for (id, seen) in self.seen_lists.iter().enumerate() {
            if !seen {
                continue;
            }
            if target.tag == 0x29 && vm.world.vars_proxies.borrow().get(&(id as u32)) == Some(&VarProxy::Obj(target.data)) {
                return Some(format!("vars view list id={id} owner"));
            }
            if let Some(items) = lists.get(id).filter(|_| !vm.world.contents.borrow().vis.is_locs_view(id as u32)) {
                for (index, value) in items.iter().enumerate() {
                    if value.tag == target.tag && value.data == target.data {
                        return Some(format!("list id={id} item[{index}]"));
                    }
                }
            }
            if let Some(tree) = assoc.get(id) {
                let alist = alists.contains(&(id as u32));
                for (key, value) in tree.iter() {
                    if alist && key.tag == target.tag && key.data == target.data {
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
        drop(alists);
        if target.tag == 0x29 {
            let contents = vm.world.contents.borrow();
            for (&holder, members) in contents.members_iter() {
                if members.contains(&target.data) {
                    return Some(format!("contents of object id={holder}"));
                }
            }
        }
        for (slot, &value) in vm.world.globals.borrow().iter().enumerate() {
            if value.tag == target.tag && value.data == target.data {
                let name = vm.world.global_vars.entries.iter()
                    .find(|entry| entry.1 == slot)
                    .and_then(|entry| vm.strings.get(entry.0 as usize))
                    .map_or("?", String::as_str);
                return Some(format!("global slot={slot} name={name}"));
            }
        }
        None
    }

    fn reach(&mut self, v: Val) {
        match v.tag {
            0x29 if is_tile(v.data) => {} // Map roots are seeded once by walk().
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
    /// reachable container. Reuse one field buffer for the whole walk.
    fn run(&mut self, mut count: impl FnMut(Val)) {
        let vm = self.vm;
        let heap = vm.heap();
        let mut fields = Vec::new();
        let lists = vm.world.dmlists.borrow();
        let assoc = vm.world.assoc.borrow();
        let alists = vm.world.alist_ids.borrow();
        let contents = vm.world.contents.borrow();
        while let Some(v) = self.work.pop() {
            if v.tag == 0x29 {
                let kind = heap.kind_of(v.data);
                if kind == 0 { continue; }
                heap.strong_fields(v.data, heap.class_of(v.data).unwrap(), &mut fields);
                if let Some(view) = vm.world.ref_counts.borrow().vars_memo(v.data) {
                    count(view);
                    self.reach(view);
                }
                for &(_, value) in &fields {
                    count(value);
                    self.reach(value);
                }
                if matches!(kind, 0x08 | 0x09) && heap.loc_of(v.data).is_some() {
                    // The item's entry in its loc's contents.
                    count(v);
                }
                if kind == 0x0B {
                    count(v);
                }
                for list in [
                    contents.vis.contents_list(v.data),
                    contents.vis.locs_list(v.data),
                    contents.contents_view(v.data),
                ]
                    .into_iter().flatten()
                {
                    let view = Val { tag: 0x28, data: list };
                    count(view);
                    self.reach(view);
                }
                for &member in contents.get(v.data) {
                    self.reach(Val { tag: 0x29, data: member });
                }
            } else {
                let id = v.data as usize;
                if let Some(VarProxy::Obj(owner)) = vm.world.vars_proxies.borrow().get(&v.data) {
                    self.reach(Val::object(*owner));
                }
                // Being in a vis_locs is not a reference (DM reference, vis_locs).
                if let Some(items) = lists.get(id).filter(|_| !contents.vis.is_locs_view(v.data)) {
                    for &value in items {
                        count(value);
                        self.reach(value);
                    }
                }
                if let Some(tree) = assoc.get(id) {
                    let alist = alists.contains(&v.data);
                    for (k, value) in tree.iter() {
                        if alist {
                            count(k);
                            self.reach(k);
                        }
                        count(value);
                        self.reach(value);
                    }
                }
            }
        }
    }
}

impl<'a> Vm<'a> {
    fn uses_tick_collector(&self) -> bool {
        if self.world.ref_counts.borrow().large.is_some() { return true; }
        if collector_mode() == CollectorMode::Off || self.heap().arena_len() as usize + self.world.dmlists.borrow().len() < large_threshold() { return false; }
        self.world.ref_counts.borrow_mut().enter_large_world();
        true
    }

    #[inline]
    pub(crate) fn check_gc_read(&self, f: &Frame, v: Val) {
        if counted::tracked(v) && self.world.ref_counts.borrow().released(v) {
            self.report_released_read(f, v);
        }
    }

    #[cold]
    fn report_released_read(&self, f: &Frame, v: Val) {
        self.diagnose(f, format!("read of collector-released value tag={:#x} id={}", v.tag, v.data));
    }

    // A negative mark stays valid while the collector only removes edges.
    // Recheck any old positive mark before diagnosing a reachable release.
    fn check_gc_candidate<'v>(&'v self, guard: &mut Option<ReleaseGuard<'v, 'a>>, roots: &HashSet<u64>, v: Val) {
        if collector_mode() == CollectorMode::Guard {
            let batch = guard.get_or_insert_with(|| {
                let mut direct = HashSet::new();
                let mut add = |v| { if counted::tracked(v) { direct.insert(key(v)); } };
                for &client in self.vm_clients.borrow().iter() { add(Val::object(client)); }
                for &id in self.world.range_members.borrow().iter() { add(Val::object(id)); }
                assert!(self.world.animations.for_each_value(&mut add),
                    "animations busy during quiescent release guard");
                self.world.ref_counts.borrow_mut().refresh_edges(self);
                ReleaseGuard { direct, walk: None }
            });
            let possible = {
                let mut counts = self.world.ref_counts.borrow_mut();
                counts.guard_candidates += 1;
                // A destroyed container may just have removed the last physical
                // edge to this candidate. Re-read changed pages before walking.
                if counts.edges.might_hold(v) { counts.refresh_edges(self); }
                // A datum and its memoized vars view have a real mutual edge.
                // If each is the other's *only* physical predecessor, every path
                // into that pair must start at one of them.
                let direct = |value| roots.contains(&key(value)) || batch.direct.contains(&key(value));
                let isolated_pair = v.tag == 0x29 && counts.edges.one_incoming_edge(v)
                    && counts.vars_memo(v.data).is_some_and(|view| {
                        view.tag == 0x28 && self.world.vars_proxies.borrow().get(&view.data) == Some(&VarProxy::Obj(v.data))
                            && counts.edges.one_incoming_edge(view) && !direct(view)
                            && !counts.is_pinned(view.data) && !self.world.contents.borrow().is_live_view(view.data)
                    });
                (counts.edges.might_hold(v) && !isolated_pair) || direct(v)
                    || (v.tag == 0x28 && (counts.is_pinned(v.data) || self.world.contents.borrow().is_live_view(v.data)))
                    || (v.tag == 0x29 && (counts.keyed_mobs.contains(&v.data) || counts.soft_dels.contains(&v.data)))
            };
            if v.tag == 0x29 && (matches!(self.heap().kind_of(v.data), 0x08 | 0x09)
                || self.is_image_view_owner(v.data)) {
                self.check_movable_view_aliases(v, batch, roots);
            }
            if !possible && (v.tag != 0x29 || !self.has_gc_tag(v.data)) {
                return;
            }
            if batch.walk.as_ref().is_none_or(|old| old.reachable(v.tag, v.data)) {
                let walk = self.guard_walk(roots, &[]);
                if walk.reachable(v.tag, v.data) {
                    self.reject_gc_candidate(v, self.guard_native_holder(v)
                        .or_else(|| self.root_source(v)).or_else(|| walk.reference_path(v)));
                }
                batch.walk = Some(walk);
            }
        }
    }

    /// A held native view preserves its owner. An overlay registration pins a
    /// view even with no DM alias, so a normal mark of the view cannot tell us
    /// whether that registration can be detached. Look for a predecessor other
    /// than the owning field, then walk with just this owner's view pins removed.
    fn check_movable_view_aliases(&self, owner: Val, batch: &ReleaseGuard, roots: &HashSet<u64>) {
        let heap = self.heap();
        let [over, under, ..] = self.special_list_ids();
        let mut views = Vec::new();
        let mut suspect = Vec::new();
        for (list, is_under) in self.appearances.borrow().owner_views(owner.data) {
            let v = Val { tag: 0x28, data: list };
            views.push(list);
            let field = if is_under { under } else { over };
            let own = u32::from(heap.own(owner.data, field) == Some(v));
            if self.world.ref_counts.borrow().edges.has_external_edge(v, own)
                || roots.contains(&key(v)) || batch.direct.contains(&key(v)) {
                suspect.push(v);
            }
        }
        if !suspect.is_empty() {
            let walk = self.guard_walk(roots, &views);
            for v in suspect {
                if walk.reachable(v.tag, v.data) {
                    let holder = walk.reference_path(v).or_else(|| self.guard_native_holder(v))
                        .unwrap_or_else(|| "guarded frame operand".to_owned());
                    self.reject_gc_candidate(owner, Some(format!("{holder} holds native view id={}", v.data)));
                }
            }
        }
    }

    fn guard_walk(&self, roots: &HashSet<u64>, ignore_view_pins: &[u32]) -> Walk<'_, 'a> {
        self.world.ref_counts.borrow_mut().guard_walks += 1;
        let mut walk = self.walk_except_view_pins(ignore_view_pins);
        for &id in &self.world.ref_counts.borrow().soft_dels { walk.reach(Val::object(id)); }
        for &bits in roots {
            walk.reach(Val { tag: (bits >> 32) as u8, data: bits as u32 });
        }
        assert!(self.world.animations.for_each_value(|v| walk.reach(v)),
            "animations busy during quiescent guard walk");
        walk.run(|_| {});
        walk
    }

    fn reject_gc_candidate(&self, v: Val, holder: Option<String>) -> ! {
        let class = if v.tag == 0x28 {
            if self.lists().is_alist(v.data) { "/alist" } else { "/list" }
        } else {
            self.heap().class_of(v.data).and_then(|i| self.class_paths.get(i as usize)).map_or("?", String::as_str)
        };
        panic!("[rustyond] reachable collector candidate id={} class={class} holder={}", v.data,
            holder.as_deref().unwrap_or("guarded frame operand"));
    }

    fn guard_release<'v>(&'v self, guard: &mut Option<ReleaseGuard<'v, 'a>>, roots: &HashSet<u64>, v: Val) {
        self.check_gc_candidate(guard, roots, v);
        self.world.ref_counts.borrow_mut().mark_released(v);
    }

    fn stored_zero(&self, v: Val) -> bool {
        let counts = self.world.ref_counts.borrow();
        counts.stored_zero(v)
    }

    /// Look at the effective value immediately before release. This covers
    /// class/map defaults and native field writes as well as DM assignment.
    pub(crate) fn has_gc_tag(&self, id: u32) -> bool {
        if self.world.tag_ids.get().is_none() && !self.world.ref_counts.borrow().no_static_tag {
            let ids: Vec<_> = self.strings.iter().enumerate()
                .filter_map(|(i, s)| (s == "tag").then_some(i as u32)).collect();
            if ids.is_empty() {
                self.world.ref_counts.borrow_mut().no_static_tag = true;
            } else {
                let _ = self.world.tag_ids.set(ids);
            }
        }
        let ids = self.world.tag_ids.get().map_or(&[][..], Vec::as_slice);
        let value = if ids.is_empty() {
            let Ok(intern) = self.world.dyn_strings.try_borrow() else { return true };
            intern.find(self.strings, "tag").and_then(|field| self.heap().get(id, field))
        } else {
            ids.iter().find_map(|&field| self.heap().get(id, field))
        };
        value.is_some_and(|v| v.tag == 0x06 && self.truthy(&v))
    }

    /// At the first scheduler pump of a new tick, running operands have been
    /// unwound and *all* parked chains are still in TaskQueue. No RefCell guard
    /// escapes the inventory. A busy inventory makes the whole pass ineligible.
    fn transient_roots(&self) -> Result<HashSet<u64>, &'static str> {
        if collector_mode() == CollectorMode::Guard &&
            (self.world.globals.try_borrow().is_err() || self.heap().allocation_bound().is_none()
                || self.world.contents.try_borrow().is_err() || self.world.dmlists.try_borrow().is_err()
                || self.world.assoc.try_borrow().is_err() || self.world.alist_ids.try_borrow().is_err()
                || self.appearances.try_borrow().is_err()
                || self.world.vars_proxies.try_borrow().is_err() || self.vm_clients.try_borrow().is_err()) {
            return Err("physical reference inventory");
        }
        let mut roots = HashSet::new();
        self.for_each_transient_value(&mut |v: Val| { if counted::tracked(v) { roots.insert(key(v)); } })?;
        Ok(roots)
    }

    /// Every value held by a native store, a sleeping task or a world field at a
    /// scheduler boundary. The tick collector keeps the objects and lists; the
    /// value scan (`reclaim.rs`) keeps every tag. Fails while an inventory is busy.
    pub(super) fn for_each_transient_value(&self, visit: &mut dyn FnMut(Val)) -> Result<(), &'static str> {
        if !self.exec.ctx.try_borrow().map_err(|_| "native contexts")?.is_empty() { return Err("active native call"); }
        if self.savefiles.try_borrow().map_err(|_| "savefiles")?.operation_active() { return Err("active savefile operation"); }
        let mut visit = |v: Val| visit(v);
        for &v in self.exec.host_roots.try_borrow().map_err(|_| "host_roots")?.iter() { visit(v); }
        for &v in self.exec.counted_roots.try_borrow().map_err(|_| "counted_roots")?.iter() { visit(v); }
        visit(self.world.log.get());
        for &v in self.world.initial_fields.values() { visit(v); }
        for &v in self.world.dynamic_fields.try_borrow().map_err(|_| "dynamic_fields")?.values() { visit(v); }
        for set in self.config_sets.try_borrow().map_err(|_| "config_sets")?.values() {
            for &v in set.values() { visit(v); }
        }
        for msg in self.outbound.try_borrow().map_err(|_| "outbound")?.iter() {
            if let Outbound::InputPrompt { choices, .. } = msg {
                for (_, _, _, v) in choices { visit(*v); }
            }
        }
        self.stat.try_borrow().map_err(|_| "stat")?.for_each_value(&mut visit);
        self.client_images.try_borrow().map_err(|_| "client_images")?.for_each_value(&mut visit);
        self.lifecycle.try_hook_roots(&mut visit).ok_or("lifecycle hooks")?;
        self.engine.bands.roots(&mut visit).ok_or("level operation")?;
        self.engine.handover.try_visit_roots(&mut visit).ok_or("handover session")?;
        if let Some(liquids) = self.world.liquids.get() {
            liquids.try_borrow().map_err(|_| "liquids")?.looks.visit_roots(&mut visit);
        }
        self.regex_store.try_for_each_value(&mut visit).ok_or("regex cursors")?;
        self.world.byondapi.try_native_roots(&self.exec, &mut visit).ok_or("Byondapi jobs or references")?;
        self.world.animations.try_owner_roots(&mut visit).ok_or("animations")?;
        for v in [self.exec.pending_throw.get(), self.exec.move_obstacle.get()].into_iter().flatten() { visit(v); }
        for task in self.pending.try_borrow().map_err(|_| "pending")?.iter() {
            for c in &task.frames {
                for_each_frame_value(&c.f, &mut visit);
                for_each_frame_native_value(&c.f, &mut visit);
                for &v in &c.stack { visit(v); }
                if let ResumeAction::PushConst(v) = c.action { visit(v); }
                if let Some(r) = c.f.proc_ref.try_borrow().map_err(|_| "proc reference")?.as_ref() {
                    visit(r.src.get());
                    visit(r.usr.get());
                }
            }
            if let Some(p) = &task.prompt { for &v in &p.choices { visit(v); } }
        }
        if let Some(id) = self.world.global_vars.list.get() { visit(Val { tag: 0x28, data: id }); }
        Ok(())
    }

    fn check_scheduler_boundary(&self) -> Result<(), &'static str> {
        if self.exec.current_frame.get() != 0 || !self.exec.active.try_borrow().map_err(|_| "active")?.is_empty()
            || !self.exec.call_stack.try_borrow().map_err(|_| "call_stack")?.is_empty()
        { return Err("active interpreter frame"); }
        Ok(())
    }

    pub(super) fn tick_roots(&self) -> Result<HashSet<u64>, &'static str> {
        self.check_scheduler_boundary()?;
        self.transient_roots()
    }

    /// Root keys (`tag`/`data`) held by active DM frames, sleeping tasks, and
    /// native stores during a synchronous bridge call. Fails if any store is
    /// already mutably borrowed or a native Byondapi context is active.
    pub(crate) fn active_and_transient_roots(&self, extra_frame: &Frame) -> Result<HashSet<u64>, &'static str> {
        let mut roots = HashSet::new();
        let mut record = |v: Val| {
            if counted::tracked(v) {
                roots.insert(key(v));
            }
        };
        self.for_each_transient_value(&mut record)?;
        if self.exec.active.try_borrow().is_err() {
            return Err("active frames");
        }
        with_frames(&self.exec, |frames| {
            for frame in frames {
                for_each_frame_value(frame, &mut record);
                for_each_frame_native_value(frame, &mut record);
            }
        });
        for_each_frame_value(extra_frame, &mut record);
        for_each_frame_native_value(extra_frame, &mut record);
        Ok(roots)
    }

    pub(crate) fn root_key(v: Val) -> u64 {
        key(v)
    }

    pub(crate) fn ordinary_list(&self, id: u32) -> bool {
        self.lists().is_live(id) && !self.world.ref_counts.borrow().is_pinned(id)
            && !self.world.contents.borrow().is_live_view(id) && !self.world.vars_proxies.borrow().contains_key(&id)
    }

    pub(super) fn list_has_mutation_protocol(&self, id: u32) -> bool {
        self.world.contents.borrow().is_live_view(id) || self.world.args_lists.borrow().contains(id)
            || self.overlay_list_owner(id).is_some()
            || self.client_image_list_owner(id).is_some() || self.client_screen_owner(id).is_some()
            || self.verb_list_owners.borrow().contains_key(&id)
            || self.world.verb_lists.borrow().contains(id)
            || self.known_filter_list_owner(Val { tag: 0x28, data: id }).is_some()
    }

    fn datum_can_finalize(&self, id: u32, class: u32) -> bool {
        let path = self.class_paths.get(class as usize).map(String::as_str).unwrap_or("");
        let ordinary = path == "/datum" || path.starts_with("/datum/");
        // Matrices use ordinary counted fields except for the VM's permanently
        // shared default transforms, which have an uncounted reserved ID range.
        let matrix = path == "/matrix" && !(self.shared_transform.get()..self.shared_transform_end).contains(&id)
            && id != self.shared_transform.get();
        if self.has_gc_tag(id) { return false; }
        match self.heap().kind_of(id) {
            _ if self.world.dir_set.is_mutable_class(class) => self.heap().loc_of(id).is_none(),
            // Image.loc is a weak, one-way attachment. Client images lists hold
            // the image itself; applying it to overlays holds its copied look.
            _ if self.world.dir_set.is_image_class(class) => true,
            // Sound output copies the play fields. An /icon wrapper owns an
            // ordinary field naming independent raw pixels. Neither output
            // mechanism keeps the wrapper itself once its DM owners leave.
            0x20 => (ordinary || matrix || matches!(path, "/sound" | "/icon")) && !self.class_is_client(class),
            0x08 | 0x09 => self.nullspace_leaf(id),
            _ => false,
        }
    }

    // delete_movable recursively destroys contents. Only empty nullspace leaves
    // qualify; keys and connected clients have their own native lifetimes.
    fn nullspace_leaf(&self, id: u32) -> bool {
        let contents = self.world.contents.borrow();
        self.heap().loc_of(id).is_none() && contents.get(id).is_empty()
            // Objects can declare ordinary fields named key or ckey.
            && !(self.heap().kind_of(id) == 0x08 && self.mob_has_key(id))
            && !self.vm_clients.borrow().contains(&id)
    }

    /// Internal references to the backing list consist of its field and, for
    /// vis_contents, the visibility index. An external alias owns the receiver.
    fn for_each_owner_view(&self, id: u32, mut visit: impl FnMut(u32, u32)) {
        let [over, under, _, _, vis, ..] = self.special_list_ids();
        let heap = self.heap();
        let owns = |list, field| u32::from(heap.own(id, field) == Some(Val { tag: 0x28, data: list }));
        for (list, is_under) in self.appearances.borrow().owner_views(id) {
            visit(list, owns(list, if is_under { under } else { over }));
        }
        if let Some(list) = self.world.contents.borrow().vis.contents_list(id) {
            visit(list, 1 + owns(list, vis));
        }
    }

    fn is_image_view_owner(&self, id: u32) -> bool {
        self.heap().class_of(id).is_some_and(|class| self.world.dir_set.is_image_class(class))
    }

    /// A small world's immediate release is retried when the escaped view's
    /// local, cache or stored alias departs. The owner's own field and the
    /// renderer registration together do not keep an image alive.
    fn movable_views_hold(&self, id: u32, roots: &HashSet<u64>) -> bool {
        let mut counts = self.world.ref_counts.borrow_mut();
        let mut held = false;
        self.for_each_owner_view(id, |list, internal| {
            let v = Val { tag: 0x28, data: list };
            if counts.list(list) > internal || roots.contains(&key(v)) {
                if counts.large.is_none() { counts.view_waiters.insert(list, id); }
                held = true;
            }
        });
        held
    }

    /// Called at quiescence only after ruling out both stored and transient
    /// holders. A replaced field or retired owner no longer needs its native
    /// registration. A DM alias keeps the protocol until that alias goes away.
    fn detach_unheld_overlay(&self, list: u32) -> bool {
        let Some((owner, under)) = self.overlay_list_owner(list) else { return false };
        let fields = self.special_list_ids();
        if self.heap().own(owner, fields[usize::from(under)]) == Some(Val { tag: 0x28, data: list }) {
            return false;
        }
        self.appearances.borrow_mut().detach_view(list);
        let mut counts = self.world.ref_counts.borrow_mut();
        counts.pinned.remove(&list);
        counts.detached_overlay_views += 1;
        true
    }

    pub(crate) fn retire_private_movable_views(&self, id: u32) {
        self.appearances.borrow_mut().detach_owner_views(id, |list| {
            self.world.ref_counts.borrow_mut().pinned.remove(&list);
            counted::candidate(&self.world.ref_counts, Val { tag: 0x28, data: list });
        });
        // Tombstoning drops the remaining memo fields. Each private list goes
        // through the normal candidate queue and its own guard before release.
    }

    /// DD's vars view keeps its owner alive while the view is held, even when
    /// the datum has no stored owners of its own. The owner's memo is an
    /// implementation detail. That one edge, by itself, never escapes the pair.
    pub(crate) fn vars_view_holds(&self, id: u32, roots: &HashSet<u64>) -> bool {
        if (matches!(self.heap().kind_of(id), 0x08 | 0x09)
            || self.is_image_view_owner(id))
            && self.movable_views_hold(id, roots) {
            return true;
        }
        let counts = self.world.ref_counts.borrow();
        if !counts.proxy_owners.contains(&id) { return false; }
        if counts.ambiguous_proxy_owners.contains(&id) { return true; }
        let Some(view) = counts.vars_memo(id) else { return true };
        self.world.vars_proxies.borrow().get(&view.data) != Some(&VarProxy::Obj(id))
            || counts.list(view.data) != 1 || counts.is_pinned(view.data) || roots.contains(&key(view))
    }

    /// In DM a reference to D.vars is also a reference to D. RustDream uses
    /// a list and an owner memo for that view. Count the external list edges
    /// (stored or on a DM frame), excluding exactly that internal memo edge.
    fn vars_owner_refcount(&self, f: &Frame, stack: &[Val], id: u32) -> u32 {
        let counts = self.world.ref_counts.borrow();
        if counts.large.is_none() || !counts.proxy_owners.contains(&id) { return 0; }
        let memo = counts.vars_memo(id);
        let view_count = |view: Val| {
            let (direct, outer, _) = self.scan_query_roots(f, stack, view, None, true, &[], true);
            counts.list(view.data).saturating_sub(u32::from(memo == Some(view))) + direct + outer
        };
        let owner = VarProxy::Obj(id);
        let views = self.world.vars_proxies.borrow();
        if counts.ambiguous_proxy_owners.contains(&id) {
            return views.iter().filter(|(_, proxy)| **proxy == owner)
                .map(|(&index, _)| view_count(Val { tag: 0x28, data: index })).sum();
        }
        memo.filter(|v| v.tag == 0x28 && views.get(&v.data) == Some(&owner)).map_or(0, view_count)
    }

    fn begin_soft_del(&self, id: u32) {
        let mut counts = self.world.ref_counts.borrow_mut();
        counts.finalizing.insert(id);
        counts.soft_dels.insert(id);
    }

    fn collector_del(&self, proc: usize, src: Val, caller: &Frame) {
        let suspended = self.exec.suspended.replace(false);
        let tries = self.exec.open_tries.replace(0);
        let thrown = self.exec.pending_throw.take();
        let saved = HostRoots::enter(&self.exec);
        if let Some(v) = thrown { saved.add(v); }
        let origin = self.exec.error_origin.take();
        // call_as_program reports an uncaught interpreter error before returning.
        let depth = self.exec.call_stack.borrow().len() + 1;
        if let Err(error) = self.call_frame(proc, Vec::new(), depth, src, caller) {
            self.report_frame_error(proc, caller, &error);
        }
        self.exec.error_origin.replace(origin);
        self.exec.pending_throw.set(thrown);
        self.exec.open_tries.set(tries);
        self.exec.suspended.set(suspended);
    }

    fn frame_inventory(&self, f: &Frame, stack: &[Val], extra: Val) -> Option<HashSet<u64>> {
        drop(self.exec.active.try_borrow().ok()?);
        let mut roots = self.transient_roots().ok()?;
        let mut protect = |v| { if counted::tracked(v) { roots.insert(key(v)); } };
        for_each_direct_value(f, stack, &mut protect);
        for_each_frame_native_value(f, &mut protect);
        protect(extra);
        with_frames(&self.exec, |frames| {
            for frame in frames {
                for_each_frame_value(frame, &mut protect);
                for_each_frame_native_value(frame, &mut protect);
            }
        });
        Some(roots)
    }

    /// Includes temporary values outside the maintained heap counts. A busy
    /// store cannot prove absence and preserves the previous lookup behavior.
    pub(super) fn has_appearance_value(&self, f: &Frame, stack: &[Val], target: Val) -> bool {
        let Ok(counts) = self.world.ref_counts.try_borrow() else { return true };
        if counts.appearance_values.contains_key(&target.data) { return true; }
        drop(counts);
        let mut found = false;
        let mut test = |value| { found |= value == target; };
        fn visit_frame(frame: &Frame, test: &mut impl FnMut(Val)) {
            for &value in &frame.locals { test(value); }
            if frame.args_list.get().is_none() {
                for &value in frame.args.iter() { test(value); }
            }
            for value in [frame.src, frame.usr, frame.dot] { test(value); }
        }
        visit_frame(f, &mut test);
        for &value in stack { test(value); }
        for &value in self.world.initial_fields.values() { test(value); }
        let mut complete = true;
        complete &= visit_root_store(self.exec.counted_roots.try_borrow(), |roots| {
            for &value in roots.iter() { test(value); }
        });
        complete &= visit_root_store(self.world.dynamic_fields.try_borrow(), |fields| {
            for &value in fields.values() { test(value); }
        });
        complete &= visit_root_store(self.config_sets.try_borrow(), |sets| {
            for set in sets.values() {
                for &value in set.values() { test(value); }
            }
        });
        complete &= visit_root_store(self.outbound.try_borrow(), |outbound| {
            for item in outbound.iter() {
                if let Outbound::InputPrompt { choices, .. } = item {
                    for (_, _, _, value) in choices { test(*value); }
                }
            }
        });
        complete &= visit_root_store(self.stat.try_borrow(), |stat| stat.for_each_value(&mut test));
        with_frames(&self.exec, |frames| {
            for frame in frames {
                if !std::ptr::eq(f, *frame) { visit_frame(frame, &mut test); }
            }
        });
        complete &= visit_root_store(self.pending.try_borrow(), |pending| {
            for task in pending.iter() {
                for cont in &task.frames {
                    visit_frame(&cont.f, &mut test);
                    for &value in &cont.stack { test(value); }
                }
            }
        });
        // Caller operand prefixes and parked operand stacks are not in locals.
        let native_complete = self.for_each_native_root_value(f, true, &mut test).is_some();
        found || !complete || !native_complete
    }

    /// A text address is weak. At a lookup in tick mode, a newly allocated
    /// appearance or matrix cannot occur on an older caller's hidden operand stack.
    /// Inspect the current operands and all native roots before retiring its row.
    pub(super) fn observe_appearance_lifetime(&self, f: &Frame, stack: &[Val], target: Val, container: Val) -> Val {
        if target.tag != 0x29 || is_tile(target.data) { return target; }
        {
            let counts = self.world.ref_counts.borrow();
            if !counts.tick_pending_object(target.data) || counts.object(target.data) != 0
                || counts.finalizing.contains(&target.data) || counts.soft_dels.contains(&target.data) {
                return target;
            }
        }
        let Some(class) = self.heap().class_of(target.data) else { return Val::null() };
        let mutable = self.world.dir_set.is_mutable_class(class);
        let matrix = self.is_matrix_value(f, target) && !self.is_shared_transform(target.data);
        if !(mutable || matrix) || !self.datum_can_finalize(target.data, class)
            || self.exec.current_frame.get() != f as *const Frame as usize
            || (target.data < self.exec.first_frame_object.get() && !self.exec.active.borrow().is_empty())
            || self.class_method(class as usize, "Del").is_some() {
            return target;
        }
        let Some(roots) = self.frame_inventory(f, stack, container) else { return target };
        if roots.contains(&key(target)) || self.vars_view_holds(target.data, &roots) { return target; }
        self.guard_release(&mut None, &roots, target);
        if mutable { self.retire_private_movable_views(target.data); }
        self.forget_datum(target.data, class);
        self.heap().tombstone(target.data);
        Val::null()
    }

    fn run_released_finalizers(&self, f: &Frame, returned: Val) {
        let frame = f as *const Frame as usize;
        let released = {
            let mut releases = self.exec.released_locals.borrow_mut();
            if releases.last().is_none_or(|(origin, _)| *origin != frame) { return; }
            let first = releases.iter().rposition(|(origin, _)| *origin != frame).map_or(0, |i| i + 1);
            releases.split_off(first)
        };
        for (_, id) in released {
            let v = Val::object(id);
            let Some(class) = self.heap().class_of(id) else { continue };
            if !self.stored_zero(v) || !self.datum_can_finalize(id, class)
                // A caller may have evaluated a derived view on its Rust
                // operand stack. Inspect movable owners only at quiescence.
                || matches!(self.heap().kind_of(id), 0x08 | 0x09) || self.world.dir_set.is_image_class(class)
                || self.world.ref_counts.borrow().finalizing.contains(&id)
                || self.world.ref_counts.borrow().proxy_owners.contains(&id) { continue; }
            let Some(proc) = self.class_method(class as usize, "Del") else { continue };
            let Some(roots) = self.frame_inventory(f, &[], returned) else { return };
            if roots.contains(&key(v)) { continue; }
            // The native parent may explicitly destroy src inside the callback.
            // Prove eligibility before giving user code that authority.
            self.check_gc_candidate(&mut None, &roots, v);
            self.begin_soft_del(id);
            self.collector_del(proc, v, f);
            // Physical release is checked again at quiescence, including the
            // saved src of a Del that yielded and references it republished.
        }
    }

    fn gc_limit(&self, reason: &'static str) {
        if self.world.ref_counts.borrow_mut().reported_limits.insert(reason) {
            eprintln!("[rustyond] GC delays destruction: {reason}");
        }
    }

    /// A caller's hidden Rust operands existed before this call began. A list
    /// allocated since entry cannot be one of those operands. At the refcount
    /// opcode the interpreter supplies *this* call's complete operand stack.
    /// Release small, recent containers here so a Cut followed by refcount()
    /// can observe the removal before the next tick. Older IDs stay pending.
    fn collect_query_lists(&self, f: &Frame, stack: &[Val], target: Val) {
        if self.exec.current_frame.get() != f as *const Frame as usize {
            self.gc_limit("query in a frame without a registered operand stack");
            return;
        }
        // A nested builtin can retain a guard across DM re-entry. Check that
        // each store this path will edit is writable before scanning it.
        if self.heap().allocation_bound().is_none() || self.world.globals.try_borrow().is_err() || self.appearances.try_borrow().is_err()
            || !self.lists().can_mutate_storage()
            || self.world.contents.try_borrow().is_err() || self.world.vars_proxies.try_borrow().is_err()
        { return; }
        let end = self.world.dmlists.borrow().len() as u32;
        let first = self.exec.first_frame_list.get().max(end.saturating_sub(256));
        if first > self.exec.first_frame_list.get() { self.gc_limit("recent list window"); }
        if first >= end { return; }
        let mut ids = Vec::new();
        {
            let mut counts = self.world.ref_counts.borrow_mut();
            if counts.query_checks_left == 0 {
                drop(counts);
                self.gc_limit("per-tick list query budget");
                return;
            }
            let pending = counts.large.as_ref().unwrap();
            let lists = self.world.dmlists.borrow();
            let assoc = self.world.assoc.borrow();
            for id in (first..end).rev() {
                if pending.contains_list(id) && counts.lists.is_zero(id)
                    && (lists.get(id as usize).is_some_and(|items| items.contains(&target))
                        || assoc.get(id as usize).is_some_and(|row| row.contains_any(&[target])))
                { ids.push(id); }
                if ids.len() >= counts.query_checks_left { break; }
            }
            counts.query_checks_left -= ids.len();
        }
        if ids.is_empty() { return; }
        let Some(roots) = self.frame_inventory(f, stack, target) else { return };
        let mut guard = None;
        for id in ids {
            let v = Val { tag: 0x28, data: id };
            if !roots.contains(&key(v)) && self.stored_zero(v) && self.ordinary_list(id) {
                self.guard_release(&mut guard, &roots, v);
                self.lists().collect(id);
            }
        }
    }

    pub(crate) fn request_unload_collection(&self) {
        let now = self.now.get();
        let mut counts = self.world.ref_counts.borrow_mut();
        if counts.last_unload_request.replace(now) == Some(now) { return; }
        if let Some(unload) = &mut counts.unload {
            unload.waiting += 1;
        } else {
            let allocator_diagnostic = std::env::var_os("RUSTYOND_MEM_ALLOCATOR").is_some();
            counts.unload = Some(UnloadCollection {
                initial: counts.large.as_ref().map_or(0, |p| p.len),
                diagnostic: allocator_diagnostic || std::env::var_os("RUSTYOND_UNLOAD_GC_DIAG").is_some(),
                allocator_diagnostic, ..Default::default()
            });
        }
    }

    fn finish_unload_collection(&self) {
        let mut counts = self.world.ref_counts.borrow_mut();
        let now = self.now.get();
        // Idle collectors may be pumped more than once at a world time.
        // Expose at most one unload to the value mark at that boundary.
        if counts.last_unload_completion == Some(now) { return; }
        let Some(unload) = counts.unload.take() else { return };
        counts.last_unload_completion = Some(now);
        counts.completed_unloads += 1;
        let pending = counts.large.as_ref().map_or(0, |p| p.len);
        if unload.waiting > 0 {
            counts.unload = Some(UnloadCollection {
                waiting: unload.waiting - 1, diagnostic: unload.diagnostic,
                allocator_diagnostic: unload.allocator_diagnostic, initial: pending, ..Default::default()
            });
        }
        // Object/list identities and the value mark become visible at this
        // boundary. Only optional storage relocation continues on later ticks.
        counts.packing.get_or_insert_with(|| (self.now.get(),
            crate::engine::bridge::allocator::UnloadPacking::new(unload.allocator_diagnostic)));
        drop(counts);
        self.engine.jobs.request_allocator_collection(unload.allocator_diagnostic);
        if unload.diagnostic {
            eprintln!("[unload-gc] {}", serde_json::json!({
                "slices": unload.slices, "popped": unload.popped, "objects": unload.objects, "lists": unload.lists,
                "root_retries": unload.retries, "pending_before": unload.initial, "pending_after": pending,
                "gc_ms": unload.work_us as f64 / 1000., "max_slice_us": unload.max_slice_us
            }));
        }
    }

    /// Time one pass may take. `full` is the ordinary allowance. After a tick
    /// that filled its interval the pass keeps to `SHORT`: the unreachable values
    /// wait, and the lighter ticks that follow catch up. A world that stays full
    /// for `BEHIND_TICKS` gets the whole allowance back, so the queue is bounded.
    ///
    /// `RUSTDREAM_DISABLE=gc_light_ticks` always allows `full`.
    fn collector_slice(&self, full: std::time::Duration) -> std::time::Duration {
        const SHORT: std::time::Duration = std::time::Duration::from_millis(2);
        const BEHIND_TICKS: u64 = 2400;
        let busy = self.world.ticker.busy.get();
        if busy.is_zero() || crate::engine::rustdream_disabled("gc_light_ticks") { return full; }
        let counts = self.world.ref_counts.borrow();
        if counts.behind_since.is_some_and(|t| self.now.get() >= t + BEHIND_TICKS) { return full; }
        let interval = std::time::Duration::from_secs_f64((f64::from(self.world.tick_lag.get()) / 10.0).max(0.001));
        // What the last tick would have had left without its own pass.
        (interval + counts.last_slice).saturating_sub(busy).clamp(SHORT.min(full), full)
    }

    pub(crate) fn collect_tick(&self) {
        let now = self.now.get();
        let packing_deadline = self.world.ref_counts.borrow().packing.as_ref()
            .filter(|(last, _)| *last != now)
            .map(|_| std::time::Instant::now() + std::time::Duration::from_millis(8));
        self.collect_tick_objects();
        {
            let _span = crate::slow_tick::span("value_scan");
            self.value_scan_if_due();
        }
        {
            let _span = crate::slow_tick::span("value_sweep");
            self.value_sweep_step();
        }
        {
            let _span = crate::slow_tick::span("value_warm");
            self.value_warm_step();
        }
        if let Some(deadline) = packing_deadline
            && self.check_scheduler_boundary().is_ok()
            && self.exec.ctx.try_borrow().is_ok_and(|ctx| ctx.is_empty())
        {
            let work = self.world.ref_counts.borrow_mut().packing.take_if(|(last, _)| *last != now);
            let Some((_, mut work)) = work else { return };
            let _span = crate::slow_tick::span("unload_packing");
            let slice = deadline.min(std::time::Instant::now() + std::time::Duration::from_millis(2));
            if std::time::Instant::now() >= slice || !work.step(self, slice) {
                self.world.ref_counts.borrow_mut().packing = Some((now, work));
            }
        }
    }

    fn collect_tick_objects(&self) {
        let _timer = crate::serve_samples::WireStage::TickCollector.time();
        let now = self.now.get();
        if now == 0 || self.world.ref_counts.borrow().collected_tick == Some(now) { return; }
        if !self.uses_tick_collector() {
            // Releasing a legacy container can enqueue its children *after* the
            // current settle batch was assembled. A returning proc without new
            // zero transitions never drains them. Use the next idle scheduler
            // boundary to continue that cascade with no hidden caller operands.
            if collector_mode() != CollectorMode::Off && self.world.ref_counts.borrow().has_zero()
                && self.tick_roots().is_ok() {
                self.world.ref_counts.borrow_mut().collected_tick = Some(now);
                let frame = self.standalone_frame(WORLD, 0);
                self.settle_zero_queue_on_exit(&frame, Val::null());
            }
            if self.world.ref_counts.borrow().unload.is_some() && self.tick_roots().is_ok() {
                self.finish_unload_collection();
            }
            return;
        }
        let diagnostic = self.world.ref_counts.borrow().unload.as_ref().map(|u| u.diagnostic);
        let unloading = diagnostic.is_some();
        let measure = diagnostic == Some(true);
        if self.world.ref_counts.borrow().large.as_ref().is_none_or(|p| p.len == 0) {
            let mut counts = self.world.ref_counts.borrow_mut();
            counts.last_slice = std::time::Duration::ZERO;
            counts.behind_since = None;
            drop(counts);
            if unloading && self.tick_roots().is_ok() { self.finish_unload_collection(); }
            return;
        }
        let start = std::time::Instant::now();
        let mut roots = match self.tick_roots() {
            Ok(roots) => roots,
            Err(reason) => {
                let mut counts = self.world.ref_counts.borrow_mut();
                if counts.last_deferred != Some(now) {
                    counts.last_deferred = Some(now);
                    counts.deferred_ticks += 1;
                    if counts.deferred_ticks >= 8 && counts.deferred_ticks.is_power_of_two() {
                        eprintln!("[rustyond] GC deferred {} ticks: {reason}", counts.deferred_ticks);
                    }
                }
                return;
            }
        };
        {
            let mut counts = self.world.ref_counts.borrow_mut();
            counts.tick_passes += 1;
            vm_count!(gc_tick_passes);
            counts.collected_tick = Some(now);
            counts.query_checks_left = 256;
            counts.deferred_ticks = 0;
            counts.last_deferred = None;
        }
        let mut guard = None;
        let mut retry = Vec::new();
        let mut frame = None;
        let mut popped = 0;
        let mut retired_objects = 0;
        let mut retired_lists = 0;
        let mut exhausted = false;
        let list_batch_cap = if collector_mode() == CollectorMode::Guard { 1 } else { 64 };
        let mut ordinary_lists = Vec::with_capacity(list_batch_cap);
        let mut dropped_items = Vec::new();
        let mut dropped_assoc = Vec::new();
        let full_slice = std::time::Duration::from_millis(if unloading { 5 } else { 7 });
        let slice_budget = self.collector_slice(full_slice);
        // Finish an entire object/list scheduling group before yielding, and
        // recheck immediately after any DM Del callback.
        const CLOCK_INTERVAL: usize = 16;
        let mut check_clock = false;
        static TEST_BATCH: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        let batch = *TEST_BATCH.get_or_init(|| std::env::var("RUSTYOND_TEST_GC_BATCH")
            .ok().map_or(131072, |n| n.parse::<usize>().expect("invalid test GC batch").max(1)));
        let flush_lists = |vm: &Vm<'_>,
                           pending_lists: &mut Vec<u32>,
                           dropped_items: &mut Vec<crate::runtime::Positions>,
                           dropped_assoc: &mut Vec<crate::runtime::Assoc>,
                           retired_lists: &mut usize| {
            if pending_lists.is_empty() {
                return;
            }
            let n = vm.lists().collect_ordinary_batch(pending_lists, dropped_items, dropped_assoc);
            if measure {
                *retired_lists += n;
            }
            pending_lists.clear();
            if dropped_items.len() + dropped_assoc.len() >= 1024 {
                let items = std::mem::take(dropped_items);
                let assoc = std::mem::take(dropped_assoc);
                vm.engine.jobs.defer_drop((items, assoc));
            }
        };
        for i in 0..=batch {
            if i == batch {
                flush_lists(self, &mut ordinary_lists, &mut dropped_items, &mut dropped_assoc, &mut retired_lists);
                self.world.ref_counts.borrow_mut().budget_stops += 1;
                self.gc_limit("tick candidate limit");
                break;
            }
            if i != 0 && (i % CLOCK_INTERVAL == 0 || check_clock) && start.elapsed() >= slice_budget {
                flush_lists(self, &mut ordinary_lists, &mut dropped_items, &mut dropped_assoc, &mut retired_lists);
                self.world.ref_counts.borrow_mut().budget_stops += 1;
                self.gc_limit("tick time budget");
                break;
            }
            check_clock = false;
            // Lists carry the outgoing references. Give them most of a slice
            // while allowing standalone datums to make progress every tick.
            let Some(v) = self.world.ref_counts.borrow_mut().large.as_mut().and_then(|p| p.pop(i % 16 == 0)) else {
                if !ordinary_lists.is_empty() {
                    flush_lists(self, &mut ordinary_lists, &mut dropped_items, &mut dropped_assoc, &mut retired_lists);
                    continue;
                }
                exhausted = true;
                break;
            };
            if measure { popped += 1; }
            if !self.stored_zero(v) { continue; }
            if roots.contains(&key(v)) {
                retry.push(v);
                continue;
            }
            let id = v.data;
            if v.tag == 0x28 {
                let expired = {
                    let contents = self.world.contents.borrow();
                    (!contents.vis.expired.is_empty() && contents.vis.expired.contains(&id))
                        || (!contents.expired_views.is_empty() && contents.expired_views.contains(&id))
                };
                if expired || self.ordinary_list(id) || self.detach_unheld_overlay(id) {
                    self.guard_release(&mut guard, &roots, v);
                    if expired {
                        self.world.contents.borrow_mut().clear_expired_view(id);
                    }
                    ordinary_lists.push(id);
                    if ordinary_lists.len() >= list_batch_cap {
                        flush_lists(self, &mut ordinary_lists, &mut dropped_items, &mut dropped_assoc, &mut retired_lists);
                    }
                } else {
                    let proxy = self.world.vars_proxies.borrow().get(&id).copied();
                    if let Some(VarProxy::Obj(owner)) = proxy
                        && (!self.heap().exists(owner) || (is_tile(owner)
                            && self.world.ref_counts.borrow().vars_memo(owner) != Some(v)))
                        && !self.world.ref_counts.borrow().is_pinned(id)
                    {
                        // The owner memo has been cleared. An external stored
                        // or transient alias was already ruled out above.
                        flush_lists(self, &mut ordinary_lists, &mut dropped_items, &mut dropped_assoc, &mut retired_lists);
                        self.guard_release(&mut guard, &roots, v);
                        self.world.vars_proxies.borrow_mut().remove(&id);
                        let mut counts = self.world.ref_counts.borrow_mut();
                        counts.proxy_owners.remove(&owner);
                        counts.ambiguous_proxy_owners.remove(&owner);
                        drop(counts);
                        self.lists().collect(id);
                        if measure { retired_lists += 1; }
                    }
                }
                continue;
            }
            flush_lists(self, &mut ordinary_lists, &mut dropped_items, &mut dropped_assoc, &mut retired_lists);
            let Some(class) = self.heap().class_of(id) else {
                self.world.ref_counts.borrow_mut().finalizing.remove(&id);
                continue;
            };
            // Eligibility includes a separate spatial check for nullspace leaves.
            if !self.datum_can_finalize(id, class) { continue; }
            if self.vars_view_holds(id, &roots) { retry.push(v); continue; }
            if !self.world.ref_counts.borrow().finalizing.contains(&id)
                && let Some(proc) = self.class_method(class as usize, "Del")
            {
                self.check_gc_candidate(&mut guard, &roots, v);
                self.begin_soft_del(id);
                let f = frame.get_or_insert_with(|| self.standalone_frame(WORLD, 0));
                self.collector_del(proc, v, f);
                check_clock = true;
                // The callback can acquire any other pending value, even in an
                // uncounted native slot, or park another continuation.
                let Ok(fresh) = self.tick_roots() else { retry.push(v); break };
                roots = fresh;
                guard = None;
                if !self.heap().exists(id) {
                    self.world.ref_counts.borrow_mut().finalizing.remove(&id);
                    if measure { retired_objects += 1; }
                    continue;
                }
                if !self.stored_zero(v) || !self.datum_can_finalize(id, class) || roots.contains(&key(v))
                    || self.vars_view_holds(id, &roots) {
                    retry.push(v);
                    continue;
                }
            }
            if self.world.ref_counts.borrow().soft_dels.contains(&id) { continue; }
            self.world.ref_counts.borrow_mut().finalizing.remove(&id);
            self.guard_release(&mut guard, &roots, v);
            if matches!(self.heap().kind_of(id), 0x08 | 0x09) {
                let image_events = self.client_images.borrow().event_count();
                self.retire_private_movable_views(id);
                self.delete_movable(frame.get_or_insert_with(|| self.standalone_frame(WORLD, 0)), id);
                // Clearing an image's loc can queue a new snapshot with native
                // roots. The spatial deletion itself executes no DM.
                if self.client_images.borrow().event_count() != image_events {
                    let Ok(fresh) = self.tick_roots() else { break };
                    roots = fresh;
                    guard = None;
                }
            } else {
                if self.world.dir_set.is_image_class(class) {
                    self.retire_private_movable_views(id);
                }
                self.forget_datum(id, class);
                self.heap().tombstone(id);
            }
            if measure { retired_objects += 1; }
        }
        flush_lists(self, &mut ordinary_lists, &mut dropped_items, &mut dropped_assoc, &mut retired_lists);
        if !dropped_items.is_empty() || !dropped_assoc.is_empty() {
            self.engine.jobs.defer_drop((dropped_items, dropped_assoc));
        }
        let mut counts = self.world.ref_counts.borrow_mut();
        counts.last_slice = start.elapsed();
        counts.behind_since = if exhausted { None } else { counts.behind_since.or(Some(now)) };
        let pending = counts.large.as_mut().unwrap();
        let rooted = retry.len();
        for v in retry { pending.insert(v.tag, v.data); }
        if unloading && let Some(unload) = counts.unload.as_mut() {
            unload.slices += 1;
            unload.allowed += slice_budget;
            if measure {
                unload.popped += popped;
                unload.lists += retired_lists;
                unload.objects += retired_objects;
                unload.retries += rooted;
                let elapsed_us = start.elapsed().as_micros();
                unload.work_us += elapsed_us;
                unload.max_slice_us = unload.max_slice_us.max(elapsed_us);
            }
            // The old campaign allowed 32 slices of 20 ms each.
            if exhausted || unload.allowed >= 128 * full_slice {
                drop(counts);
                self.finish_unload_collection();
            }
        }
    }
    /// Values held by DMB class defaults. These are shared by every instance
    /// that has not shadowed the field, so a fresh object can still reach them
    /// long after the object that first used them went away.
    pub(super) fn for_each_class_default_value(&self, mut visit: impl FnMut(Val)) {
        for row in self.world.class_defaults.iter().chain(&self.world.class_initials) {
            for &(_, value) in row {
                visit(value);
            }
        }
    }

    fn mob_has_key(&self, id: u32) -> bool {
        self.world.key_ids.iter().chain(self.world.ckey_ids.iter())
            .any(|&field| self.heap().own(id, field).is_some_and(|value| value.truthy()))
    }

    /// World vars, client config sets, active frames and sleeping tasks.
    fn for_each_root_value(&self, visit: impl FnMut(Val)) -> bool {
        self.for_each_root_value_except(None, visit)
    }

    /// A settle query only cares about its target and the current candidate
    /// batch. Checking those ids directly keeps the keyed-mob scan off the hot
    /// proc-exit path; scanning every object there made large boots much slower.
    fn for_each_root_value_except(
        &self,
        direct_frame: Option<&Frame>,
        mut visit: impl FnMut(Val),
    ) -> bool {
        let mut complete = true;
        for &value in self.world.initial_fields.values() {
            visit(value);
        }
        complete &= visit_root_store(self.exec.counted_roots.try_borrow(), |roots| {
            for &value in roots.iter() {
                visit(value);
            }
        });
        complete &= visit_root_store(self.world.dynamic_fields.try_borrow(), |fields| {
            for &value in fields.values() {
                visit(value);
            }
        });
        complete &= visit_root_store(self.config_sets.try_borrow(), |sets| {
            for set in sets.values() {
                for &value in set.values() {
                    visit(value);
                }
            }
        });
        complete &= visit_root_store(self.outbound.try_borrow(), |outbound| {
            for item in outbound.iter() {
                if let Outbound::InputPrompt { choices, .. } = item {
                    for (_, _, _, value) in choices {
                        visit(*value);
                    }
                }
            }
        });
        complete &= visit_root_store(self.stat.try_borrow(), |stat| stat.for_each_value(&mut visit));
        // A mob with a key/ckey is rooted by BYOND's login table even when no DM
        // variable points at it. The set is maintained at the key/ckey write site,
        // so a query never has to scan every object in a large world.
        complete &= visit_root_store(self.world.ref_counts.try_borrow(), |counts| {
            for id in counts.keyed_mobs() {
                if self.heap().kind_of(id) == 0x08 && self.mob_has_key(id) {
                    visit(Val::object(id));
                }
            }
        });
        with_frames(&self.exec, |frames| {
            for frame in frames {
                if !direct_frame.is_some_and(|f| std::ptr::eq(f, *frame)) {
                    for_each_frame_value(frame, &mut visit);
                }
            }
        });
        complete &= visit_root_store(self.pending.try_borrow(), |pending| {
            for task in pending.iter() {
                for cont in &task.frames {
                    for_each_frame_value(&cont.f, &mut visit);
                    for &value in &cont.stack {
                        visit(value);
                    }
                }
            }
        });
        complete
    }

    /// Root values for the reachability oracle. Globals are counted by the
    /// maintained table on the normal path; the walker must seed them too or it
    /// cannot see global-only owners.
    fn for_each_audit_root_value(&self, direct_frame: &Frame, mut visit: impl FnMut(Val)) {
        for &id in self.world.range_members.borrow().iter() { visit(Val::object(id)); }
        for &value in self.world.globals.borrow().iter() {
            visit(value);
        }
        let _ = self.for_each_root_value_except(Some(direct_frame), &mut visit);
    }

    fn tile_root_owners(&self, memos: &HashMap<u32, Val>, owners: &mut HashSet<u32>) {
        let Some(tiles) = &self.world.tiles else { return };
        tiles.field_owners(owners);
        let contents = self.world.contents.borrow();
        owners.extend(contents.members_iter().map(|(&id, _)| id).filter(|&id| is_tile(id)));
        owners.extend(contents.vis.owners().filter(|&id| is_tile(id)));
        owners.extend(contents.atom_view_owners().filter(|&id| is_tile(id)));
        owners.extend(memos.keys().copied().filter(|&id| is_tile(id)));
    }

    fn walk(&self) -> Walk<'_, 'a> {
        self.walk_except_view_pins(&[])
    }

    fn walk_except_view_pins(&self, ignore_pins: &[u32]) -> Walk<'_, 'a> {
        let mut walk = Walk {
            vm: self,
            seen_objects: vec![false; self.heap().arena_len() as usize],
            seen_lists: vec![false; self.world.dmlists.borrow().len()],
            work: Vec::new(),
        };
        // The map keeps its turfs and areas, and through their contents everything
        // placed on it; connected clients keep their mobs.
        let heap = self.heap();
        for id in 0..heap.arena_len() {
            let Some(class) = heap.class_of(id) else { continue };
            let kind = self.world.class_tags.get(class as usize);
            if matches!(kind, Some(0x0a | 0x0b)) || (kind == Some(&0x08) && self.mob_has_key(id)) || self.has_gc_tag(id) {
                walk.reach(Val::object(id));
            }
        }
        if let Some(tiles) = &self.world.tiles {
            let mut owners = HashSet::new();
            self.tile_root_owners(&self.world.ref_counts.borrow().vars_memos, &mut owners);
            walk.work.extend(owners.into_iter().map(Val::object));
            tiles.visit_image_values(0, |_, value| walk.reach(value));
        }
        for &client in self.vm_clients.borrow().iter() {
            walk.reach(Val { tag: 0x29, data: client });
        }
        for &value in self.world.globals.borrow().iter() {
            walk.reach(value);
        }
        self.for_each_class_default_value(|value| walk.reach(value));
        for &id in self.world.range_members.borrow().iter() { walk.reach(Val::object(id)); }
        // Interned appearances and vis indexes own lists outside any DM slot.
        for id in self.world.ref_counts.borrow().pinned_lists() {
            if !ignore_pins.contains(&id) { walk.reach(Val { tag: 0x28, data: id }); }
        }
        self.appearances.borrow().for_each_except_view_pins(ignore_pins, |value| walk.reach(value));
        walk
    }

    /// Debug oracle: the old reachability walk. Only used when
    /// `RUSTYOND_REFCOUNT_AUDIT` is set.
    fn refcount_walk(&self, f: &Frame, stack: &[Val], target: Val) -> u32 {
        let mut walk = self.walk();
        let wanted = key(target);
        let mut count = u32::from(target.tag == 0x29 && self.has_gc_tag(target.data));
        let mut seed = |value: Val| {
            if key(value) == wanted {
                count += 1;
            }
            walk.reach(value);
        };
        for_each_direct_value(f, stack, &mut seed);
        self.for_each_audit_root_value(f, &mut seed);
        if let Some(tiles) = &self.world.tiles {
            tiles.visit_image_values(0, |_, value| seed(value));
        }
        walk.run(|value| {
            if key(value) == wanted {
                count += 1;
            }
        });
        count
    }

    /// Native slots have no DM field path. Identify the table in a fatal report.
    fn guard_native_holder(&self, target: Val) -> Option<String> {
        if let Some(tiles) = &self.world.tiles {
            let mut holder = None;
            tiles.visit_image_values(0, |image, value| {
                if value == target { holder = Some(image); }
            });
            if let Some(image) = holder { return Some(format!("registered tile image {image}")); }
        }
        if self.world.log.get() == target { return Some("world.log".into()); }
        if self.exec.host_roots.borrow().contains(&target) { return Some("resuming chain or saved throw".into()); }
        if self.exec.counted_roots.borrow().contains(&target) { return Some("counted native operand".into()); }
        if self.exec.pending_throw.get() == Some(target) { return Some("pending throw".into()); }
        if self.exec.move_obstacle.get() == Some(target) { return Some("movement obstacle".into()); }

        let hit = std::cell::Cell::new(false);
        let mut see = |v| { if v == target { hit.set(true); } };
        self.client_images.borrow().for_each_value(&mut see);
        if hit.get() { return Some("queued client image snapshot".into()); }
        let _ = self.lifecycle.try_hook_roots(&mut see);
        if hit.get() { return Some("pending lifecycle hook result".into()); }
        let _ = self.regex_store.try_for_each_value(&mut see);
        if hit.get() { return Some("regex cursor".into()); }
        let _ = self.world.byondapi.try_native_roots(&self.exec, &mut see);
        if hit.get() { return Some("native Byondapi reference".into()); }
        let _ = self.engine.handover.try_visit_roots(&mut see);
        if hit.get() { return Some("pending handover install session".into()); }
        let _ = self.world.animations.try_owner_roots(&mut see);
        let _ = self.world.animations.for_each_value(&mut see);
        if hit.get() { return Some("animation target or step".into()); }
        for task in self.pending.borrow().iter() {
            if task.prompt.as_ref().is_some_and(|p| p.choices.contains(&target)) {
                return Some("pending input prompt".into());
            }
            for c in &task.frames {
                for_each_frame_native_value(&c.f, &mut see);
                if hit.get() || matches!(c.action, ResumeAction::PushConst(v) if v == target) {
                    return Some(format!("sleeping {} continuation", self.proc_paths.get(c.proc).map_or("?", String::as_str)));
                }
            }
        }
        if target.tag == 0x29 {
            if self.vm_clients.borrow().contains(&target.data) { return Some("client table".into()); }
            if self.world.ref_counts.borrow().soft_dels.contains(&target.data) { return Some("soft-deleted identity".into()); }
            if self.has_gc_tag(target.data) { return Some("tag".into()); }
        }
        None
    }

    /// Where a root-held value lives. Diagnostic only.
    fn root_source(&self, target: Val) -> Option<String> {
        if target.tag == 0x29 && self.world.range_members.borrow().contains(&target.data) {
            return Some("last DM spatial query".into());
        }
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
        for (slot, &value) in self.world.globals.borrow().iter().enumerate() {
            if value.tag == target.tag && value.data == target.data {
                let name = self.world.global_vars.entries.iter()
                    .find(|entry| entry.1 == slot)
                    .and_then(|entry| self.strings.get(entry.0 as usize))
                    .map_or("?", String::as_str);
                return Some(format!("global name={name}"));
            }
        }
        for (&id, &value) in self.world.initial_fields.iter() {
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
        for (class, row) in self.world.class_defaults.iter().enumerate() {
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
        with_frames(&self.exec, |frames| {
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

    /// Requested unload census. Count physical edges separately from the named
    /// fields that reach them through a list. A shared list can have several names.
    pub(crate) fn appearance_owner_census(&self) -> serde_json::Value {
        use std::collections::BTreeMap;
        type Totals = [u64; 3];
        let heap = self.heap();
        let kinds: Vec<_> = self.class_paths.iter().enumerate().map(|(class, path)| {
            if self.world.dir_set.is_mutable_class(class as u32) { Some(0) }
            else if self.world.dir_set.is_image_class(class as u32) { Some(1) }
            else if path == "/matrix" { Some(2) }
            else { None }
        }).collect();
        let kind = |v: Val| {
            if v.tag != 0x29 || is_tile(v.data) { return None; }
            kinds.get(heap.class_of(v.data)? as usize).copied().flatten()
        };
        let unit = |i: usize| { let mut a = [0; 3]; a[i] = 1; a };
        let add = |a: &mut Totals, b: Totals| { for (x, y) in a.iter_mut().zip(b) { *x += y; } };
        let lists = self.world.dmlists.borrow();
        let assoc = self.world.assoc.borrow();
        let alists = self.world.alist_ids.borrow();
        let mut list_members = HashMap::new();
        let mut physical = BTreeMap::<String, Totals>::new();
        let mut named_lists = BTreeMap::<String, Totals>::new();
        let mut contents = [0; 3];
        for (id, items) in lists.iter().enumerate() {
            let mut members = [0; 3];
            for &v in items { if let Some(i) = kind(v) { members[i] += 1; } }
            if let Some(tree) = assoc.get(id) {
                let alist = alists.contains(&(id as u32));
                for (k, v) in tree.iter() {
                    if alist && let Some(i) = kind(k) { members[i] += 1; }
                    if let Some(i) = kind(v) { members[i] += 1; }
                }
            }
            if members != [0; 3] { add(&mut contents, members); list_members.insert(id as u32, members); }
        }
        physical.insert("list members".into(), contents);
        let mut record = |value: Val, label: &dyn Fn() -> String| {
            if let Some(i) = kind(value) { add(physical.entry(label()).or_default(), unit(i)); }
            if value.tag == 0x28 && let Some(members) = list_members.get(&value.data) {
                add(named_lists.entry(label()).or_default(), *members);
            }
        };
        let mut tiles = HashSet::new();
        self.tile_root_owners(&self.world.ref_counts.borrow().vars_memos, &mut tiles);
        let mut fields = Vec::new();
        for id in (0..heap.arena_len()).chain(tiles) {
            let Some(class) = heap.class_of(id) else { continue };
            heap.strong_fields(id, class, &mut fields);
            for &(field, value) in &fields {
                record(value, &|| format!("{}.{}", self.class_paths.get(class as usize)
                    .map_or("<native>", String::as_str), self.string_of(field)));
            }
        }
        for fields in &self.appearances.borrow().entries {
            for (field, value) in fields.entries() {
                record(value, &|| format!("interned appearance.{}", self.string_of(field)));
            }
        }
        for &(field, slot, _) in &self.world.global_vars.entries {
            if let Some(&v) = self.world.globals.borrow().get(slot) {
                record(v, &|| format!("global.{}", self.string_of(field)));
            }
        }
        self.for_each_class_default_value(|v| record(v, &|| "class default".into()));
        if let Some(tiles) = &self.world.tiles {
            tiles.visit_image_values(0, |_, v| record(v, &|| "registered tile image".into()));
        }
        serde_json::json!({"columns": ["mutable_appearance", "image", "matrix"],
            "direct_edges": physical, "through_one_list": named_lists})
    }

    /// Print every stored reference to `target`, with the holder's own table
    /// count. Diagnostic only (`RUSTYOND_REFCOUNT_HOLDERS=<id>`).
    fn debug_holders(&self, target: Val, mut visit_object: impl FnMut(u32)) {
        let heap = self.heap();
        let mut fields = Vec::new();
        let lists = self.world.dmlists.borrow();
        let assoc = self.world.assoc.borrow();
        let counts = self.world.ref_counts.borrow();
        let mut owners = HashSet::new();
        self.tile_root_owners(&counts.vars_memos, &mut owners);
        for id in (0..heap.arena_len()).chain(owners) {
            let Some(class) = heap.class_of(id) else { continue };
            heap.strong_fields(id, class, &mut fields);
            for &(field, value) in &fields {
                if value.tag == target.tag && value.data == target.data {
                    let class = self.class_paths.get(class as usize).map_or("?", String::as_str);
                    visit_object(id);
                    let root = self.root_source(Val::object(id)).unwrap_or_else(|| "-".into());
                    eprintln!(
                        "[refcount-holder] object id={id} class={class} count={} field={} root={root}",
                        counts.object(id),
                        self.string_of(field)
                    );
                }
            }
        }
        if let Some(tiles) = &self.world.tiles {
            tiles.visit_image_values(0, |image, value| {
                if value == target { eprintln!("[refcount-holder] registered tile image {image}"); }
            });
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
    /// must still stop collapse. The queue and image store release their mutable
    /// borrows before running DM or dispatching events.
    fn for_each_native_root_value(&self, f: &Frame, include_frame: bool, mut visit: impl FnMut(Val)) -> Option<()> {
        for &v in self.exec.host_roots.try_borrow().ok()?.iter() { visit(v); }
        if include_frame {
            for_each_frame_native_value(f, &mut visit);
        }
        with_frames(&self.exec, |frames| {
            for frame in frames {
                for_each_frame_native_value(frame, &mut visit);
            }
        });
        {
            for task in self.pending.try_borrow().ok()?.iter() {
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
        self.for_each_borrowed_native_root(visit)
    }

    // Frame and continuation roots are always enumerable. When every candidate
    // is already protected we need only the stores that can request a retry.
    fn native_roots_available(&self) -> bool {
        self.exec.host_roots.try_borrow().is_ok() && self.for_each_borrowed_native_root(|_| {}).is_some()
    }

    fn for_each_borrowed_native_root(&self, mut visit: impl FnMut(Val)) -> Option<()> {
        self.engine.bands.roots(&mut visit)?;
        self.engine.handover.try_visit_roots(&mut visit)?;
        if let Some(liquids) = self.world.liquids.get() {
            liquids.try_borrow().ok()?.looks.visit_roots(&mut visit);
        }
        self.regex_store.try_for_each_value(&mut visit)?;
        self.savefiles.try_borrow().ok()?.for_each_operation_value(&mut visit);
        // Interned appearance values and animation snapshots are already in the
        // maintained table: appearance interning calls `track_add`, and an
        // animation step calls it when pushed and `track_remove` when released.
        // Their pinned overlay lists never enter the candidate queue.
        self.client_images.try_borrow().ok()?.for_each_value(&mut visit);
        self.lifecycle.try_hook_roots(&mut visit)?;
        self.world.animations.try_owner_roots(&mut visit)?;
        self.world.byondapi.try_native_roots(&self.exec, &mut visit)
    }

    /// Scan every value held outside the heap once. This serves both sides of
    /// a `refcount()` query: the target's stack/root occurrences, and the root
    /// check for any zero-count candidates. `candidates` is small, so keeping
    /// only its keys avoids building a HashSet of every root on the world.
    fn scan_query_roots(
        &self,
        f: &Frame,
        stack: &[Val],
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
        let singleton = candidates.filter(|set| set.len() == 1).and_then(|set| set.iter().next().copied());
        let is_candidate = |v: Val| match singleton {
            Some(only) => key(v) == only,
            None => matches!(v.tag, 0x28 | 0x29) && candidates.is_some_and(|set| set.contains(&key(v))),
        };
        let direct_start = stats.then(std::time::Instant::now);
        let mut note = |value: Val| {
            if count_target && key(value) == wanted {
                direct += 1;
            }
            if is_candidate(value) {
                root_hits.insert(key(value));
            }
        };
        if frame_roots {
            for_each_direct_value_inner(f, stack, false, &mut note);
            // The compiler cache counts toward a query, but cannot defer collapse.
            if count_target && key(f.cache.get()) == wanted {
                direct += 1;
            }
        } else {
            for &value in extra_roots {
                note(value);
            }
            // Outer-root enumeration below already visits these frame slots.
            // Only a query needs their separate contribution to the direct count.
            if count_target {
                with_frames(&self.exec, |frames| {
                    for frame in frames {
                        if !std::ptr::eq(*frame, f) {
                            for_each_frame_value_inner(frame, false, &mut note);
                        }
                    }
                });
            }
        }
        if let Some(start) = direct_start {
            QUERY_DIRECT_NS.fetch_add(start.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
        }
        let roots_start = stats.then(std::time::Instant::now);
        let mut complete = self.for_each_root_value_except(Some(f), |value| {
            if count_target && key(value) == wanted {
                outer += 1;
            }
            if is_candidate(value) {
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
        if let Some(set) = candidates {
            let native_start = stats.then(std::time::Instant::now);
            complete &= self.for_each_native_root_value(f, frame_roots, |value| {
                if is_candidate(value) {
                    root_hits.insert(key(value));
                }
            }).is_some();
            if !complete {
                let mut counts = self.world.ref_counts.borrow_mut();
                for &v in set {
                    root_hits.insert(v);
                    counts.queue((v >> 32) as u8, v as u32, 0);
                }
            }
            if let Some(start) = native_start {
                QUERY_NATIVE_NS.fetch_add(start.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
            }
        }
        (direct, outer, root_hits)
    }

    /// The ending frame has released its locals. A still-running frame owns its
    /// operands but the compiler's cache is a borrow at legacy settle points.
    fn settle_guard_roots(&self, f: &Frame, stack: &[Val],
                          frame_roots: bool, extra_roots: &[Val]) -> Option<HashSet<u64>> {
        if collector_mode() != CollectorMode::Guard { return Some(HashSet::new()); }
        let mut roots = self.transient_roots().ok()?;
        let mut visit = |v| { if counted::tracked(v) { roots.insert(key(v)); } };
        for &v in extra_roots { visit(v); }
        if frame_roots {
            for_each_direct_value_inner(f, stack, false, &mut visit);
            for_each_frame_native_value(f, &mut visit);
        }
        with_frames(&self.exec, |frames| {
            for outer in frames {
                if !std::ptr::eq(*outer, f) {
                    for_each_frame_value(outer, &mut visit);
                    for_each_frame_native_value(outer, &mut visit);
                }
            }
        });
        Some(roots)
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
        target: Val,
        direct: &mut u32,
        outer: &mut u32,
        frame_roots: bool,
        extra_roots: &[Val],
        count_target: bool,
        mut text_batch: Option<Vec<(u8, u32, usize)>>,
    ) {
        vm_count!(gc_settle_queries);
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
        if frame_roots && text_batch.is_none() && !self.uses_tick_collector() {
            self.world.ref_counts.borrow_mut().promote_deferred(f as *const Frame as usize);
        }
        // A nested caller can own operands which are not in its Frame.
        if self.uses_tick_collector() {
            if count_target {
                self.collect_query_lists(f, stack, target);
                let (d, o, _) = self.scan_query_roots(f, stack, target, None, frame_roots, extra_roots, true);
                *direct = d;
                *outer = o;
            } else {
                *direct = 0;
                *outer = 0;
            }
            report("awaiting tick");
            return;
        }
        if !reclamation_allowed(self.heap().arena_len() as usize + self.world.dmlists.borrow().len()) {
            self.world.ref_counts.borrow_mut().zero.clear();
            if count_target {
                (*direct, *outer, _) = self.scan_query_roots(f, stack, target, None, frame_roots, extra_roots, true);
            }
            return;
        }
        // Collect zero-count, reclaimable entries first. Root membership is
        // checked later against one set, so a large candidate batch does not
        // rescan every frame and native owner for each entry.
        let mut candidates = smallvec::SmallVec::<[(u8, u32, usize); 8]>::new();
        let mut deferred = smallvec::SmallVec::<[(u8, u32, usize); 8]>::new();
        let mut budget = 0usize;
        let drain_start = stats.then(std::time::Instant::now);
        loop {
            let next = match &mut text_batch {
                Some(batch) => batch.pop(),
                None => self.world.ref_counts.borrow_mut().pop_zero(),
            };
            let Some((tag, id, origin)) = next else { break };
            budget += 1;
            if stats {
                SETTLE_POPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            if budget > 1_000_000 {
                self.gc_limit("legacy settle candidate limit");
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
            if text_batch.is_none() && origin != f as *const Frame as usize && frame_is_active(&self.exec, origin) {
                // A caller's operand stack is not visible here and may own the
                // value, so park the check until that frame exits.
                if stats {
                    SETTLE_DEFERRED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                deferred.push((tag, id, origin));
                continue;
            }
            if tag == 0x28 {
                if id == u32::MAX || (self.lists().is_dead(id) && !self.world.contents.borrow().is_expired_view(id))
                    || self.world.ref_counts.borrow().is_pinned(id) {
                    continue;
                }
            } else {
                let Some(class) = self.heap().class_of(id) else { continue };
                let kind = self.world.class_tags.get(class as usize).copied().unwrap_or(0x20);
                if self.world.ref_counts.borrow().is_collapsing(id)
                    || self.world.ref_counts.borrow().soft_dels.contains(&id)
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
            self.world.ref_counts.borrow_mut().defer(deferred);
        }
        if candidates.is_empty() {
            if count_target {
                let (d, o, _) = self.scan_query_roots(f, stack, target, None, frame_roots, extra_roots, true);
                *direct = d;
                *outer = o;
            } else {
                *direct = 0;
                *outer = 0;
            }
            report("deferred");
            return;
        }
        // Most parent returns only release src, which this exit explicitly protects.
        // Keep the retry path when a native owner cannot be borrowed, and keep the
        // complete inventory for diagnostics and any batch that might run Del.
        let guard_enabled = settle_guard_enabled();
        if !frame_roots && !count_target && !guard_enabled && collector_mode() != CollectorMode::Guard
            && candidates.iter().all(|&(tag, data, _)| extra_roots.contains(&Val { tag, data }))
            && self.native_roots_available()
        {
            let parent = self.caller_frame_addr(f);
            let mut counts = self.world.ref_counts.borrow_mut();
            for &(tag, data, _) in &candidates {
                if !counts.stored_zero(Val { tag, data }) {
                    continue;
                }
                if let Some(caller_addr) = parent {
                    counts.defer_one((tag, data, caller_addr));
                } else {
                    counts.zero.push((tag, data, 0));
                }
            }
            *direct = 0;
            *outer = 0;
            if stats {
                SETTLE_DEFERRED.fetch_add(candidates.len() as u64, std::sync::atomic::Ordering::Relaxed);
            }
            report("protected on exit");
            return;
        }
        let mut candidate_keys: std::collections::HashSet<u64> = candidates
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
        for &(tag, id, _) in &candidates {
            if tag == 0x29 && (self.is_image_view_owner(id) || matches!(self.heap().kind_of(id), 0x08 | 0x09)) {
                self.for_each_owner_view(id, |list, _| {
                    candidate_keys.insert(key(Val { tag: 0x28, data: list }));
                });
            }
        }
        let (d, o, mut root_hits) =
            self.scan_query_roots(
                f,
                stack,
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
        let guard = if guard_enabled && collector_mode() != CollectorMode::Guard {
            let started = std::time::Instant::now();
            let mut walk = self.walk();
            if frame_roots {
                for_each_direct_value(f, stack, |value| walk.reach(value));
            } else {
                for &value in extra_roots {
                    walk.reach(value);
                }
                with_frames(&self.exec, |frames| {
                    for frame in frames {
                        if std::ptr::eq(*frame, f) {
                            continue;
                        }
                        for_each_frame_value_inner(frame, false, |value| walk.reach(value));
                    }
                });
            }
            let mut guard_complete = self.for_each_root_value(|value| walk.reach(value));
            guard_complete &= self.for_each_native_root_value(f, frame_roots, |value| walk.reach(value)).is_some();
            // walk() already seeded every interned appearance.
            guard_complete &= self.world.animations.for_each_value(&mut |value| walk.reach(value));
            if !guard_complete {
                let mut counts = self.world.ref_counts.borrow_mut();
                for (tag, id, origin) in candidates {
                    counts.queue(tag, id, origin);
                }
                return;
            }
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

        let mut batch_guard = None;
        let mut batch_roots = self.settle_guard_roots(f, stack, frame_roots, extra_roots);
        let parent = (!frame_roots).then(|| self.caller_frame_addr(f)).flatten();
        for (tag, id, origin) in candidates {
            let Some(roots) = batch_roots.as_ref() else {
                self.world.ref_counts.borrow_mut().queue(tag, id, origin);
                continue;
            };
            let target = if tag == 0x29 {
                Val::object(id)
            } else {
                Val { tag: 0x28, data: id }
            };
            if !self.stored_zero(target) || (tag == 0x29 && self.has_gc_tag(id)) {
                continue;
            }
            if root_hits.contains(&key(target)) || roots.contains(&key(target)) {
                // Values returned to a caller, held only on an operand stack,
                // in a for-loop snapshot, or shielded by HostRoots will not be
                // re-queued by release_frame_roots when consumed; park them on
                // the owning frame so they reclaim when it exits (or on its next
                // in-frame settle).
                let transient_only = if frame_roots {
                    stack.contains(&target)
                        || f.iters.iter().any(|it| it.items.contains(&target))
                        || self.exec.host_roots.try_borrow().is_ok_and(|h| h.contains(&target))
                } else {
                    extra_roots.contains(&target)
                        || self.exec.host_roots.try_borrow().is_ok_and(|h| h.contains(&target))
                };
                if transient_only {
                    let mut counts = self.world.ref_counts.borrow_mut();
                    if counts.large.is_some() {
                        counts.queue(tag, id, 0);
                    } else if frame_roots {
                        counts.defer_one((tag, id, f as *const Frame as usize));
                    } else if let Some(caller_addr) = parent {
                        counts.defer_one((tag, id, caller_addr));
                    } else {
                        counts.zero.push((tag, id, 0));
                    }
                }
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
                        let heap = self.heap();
                        let class = heap.class_of(id).and_then(|c| self.class_paths.get(c as usize))
                            .map_or("?", String::as_str);
                        let created = heap.created_seq(id);
                        let fields = heap.own_len(id);
                        eprintln!(
                            "[refcount-guard] saved object id={id} class={class} created={created} fields={fields} edge={edge}"
                        );
                    } else {
                        let count = self.world.ref_counts.borrow().list(id);
                        eprintln!(
                            "[refcount-guard] saved list id={id} count={count} items={} edge={edge}",
                            self.world.dmlists.borrow().get(id as usize).map_or(0, |v| v.len())
                        );
                    }
                }
                continue;
            }
            if tag == 0x28 {
                if id == u32::MAX || (self.lists().is_dead(id) && !self.world.contents.borrow().is_expired_view(id))
                    || self.world.ref_counts.borrow().is_pinned(id) {
                    continue;
                }
                if collapse_log() {
                    let lists = self.world.dmlists.borrow();
                    let preview = lists.get(id as usize).map_or_else(Vec::new, |items| {
                        items.iter().take(6).map(|v| format!("{:02x}:{}", v.tag, v.data)).collect()
                    });
                    eprintln!(
                        "[refcount-collapse] list id={id} items={} preview={preview:?}",
                        lists.get(id as usize).map_or(0, |v| v.len())
                    );
                }
                self.guard_release(&mut batch_guard, roots, target);
                // A replaced turf has a stable handle, but its former vars
                // view stops identifying a live proxy when its last alias dies.
                if matches!(self.world.vars_proxies.borrow().get(&id), Some(VarProxy::Obj(owner)) if is_tile(*owner)) {
                    self.world.vars_proxies.borrow_mut().remove(&id);
                }
                self.world.contents.borrow_mut().clear_expired_view(id);
                self.lists().collect(id);
                if stats {
                    SETTLE_KILLED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            } else {
                let Some(class) = self.heap().class_of(id) else { continue };
                let kind = self.world.class_tags.get(class as usize).copied().unwrap_or(0x20);
                let image_owner = self.world.dir_set.is_image_class(class);
                let view_owner = image_owner || matches!(kind, 0x08 | 0x09);
                if self.world.ref_counts.borrow().is_collapsing(id)
                    || self.world.ref_counts.borrow().soft_dels.contains(&id)
                    || kind == 0x0A
                    || kind == 0x0B
                    || self.class_is_client(class)
                    || (view_owner && self.movable_views_hold(id, &root_hits))
                {
                    continue;
                }
                if collapse_log() {
                    eprintln!(
                        "[refcount-collapse] object id={id} class={} created={} fields={}",
                        self.class_paths.get(class as usize).map_or("?", String::as_str),
                        self.heap().created_seq(id),
                        self.heap().own_len(id)
                    );
                }
                if !self.world.ref_counts.borrow_mut().begin_collapse(id) {
                    continue;
                }
                // DD runs `Del()` when the last reference is released, before
                // the object's fields are dropped. `forget_object()` only clears
                // side tables, so the proc has to be invoked explicitly here.
                if !self.world.ref_counts.borrow().finalizing.contains(&id)
                    && let Some(proc) = self.class_method(class as usize, "Del") {
                    self.check_gc_candidate(&mut batch_guard, roots, target);
                    self.begin_soft_del(id);
                    self.collector_del(proc, Val::object(id), f);
                    batch_guard = None;
                    batch_roots = self.settle_guard_roots(f, stack, frame_roots, extra_roots);
                    root_hits = self.scan_query_roots(f, stack, target, Some(&candidate_keys),
                        frame_roots, extra_roots, false).2;
                }
                self.world.ref_counts.borrow_mut().end_collapse(id);
                if !self.heap().exists(id) {
                    self.world.ref_counts.borrow_mut().finalizing.remove(&id);
                    continue;
                }
                if self.world.ref_counts.borrow().soft_dels.contains(&id) { continue; }
                if !self.stored_zero(Val::object(id)) || self.has_gc_tag(id) || root_hits.contains(&key(Val::object(id))) {
                    counted::candidate(&self.world.ref_counts, Val::object(id));
                    continue;
                }
                if view_owner && self.movable_views_hold(id, &root_hits) { continue; }
                let Some(roots) = batch_roots.as_ref() else {
                    self.world.ref_counts.borrow_mut().queue(tag, id, origin);
                    continue;
                };
                if roots.contains(&key(target)) { continue; }
                self.guard_release(&mut batch_guard, roots, target);
                self.world.ref_counts.borrow_mut().finalizing.remove(&id);
                if view_owner { self.retire_private_movable_views(id); }
                self.forget_datum(id, class);
                if stats {
                    SETTLE_KILLED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                self.heap().tombstone(id);
            }
        }
        report("done");
    }

    /// `del(x)` releases its sole operand before dispatching `Del()`. When no
    /// other reference remains, mark the datum soft-deleted so an override that
    /// omits `..()` keeps its bias and is not auto-dispatched a second time.
    pub(crate) fn prepare_datum_del(&self, f: &Frame, target: Val) {
        if self.has_gc_tag(target.data) {
            return;
        }
        let (direct, outer, _) = self.scan_query_roots(f, &[], target, None, true, &[], true);
        if direct != 0 || outer != 0 {
            return;
        }
        let mut counts = self.world.ref_counts.borrow_mut();
        if counts.object(target.data) == 0 {
            counts.finalizing.insert(target.data);
            counts.soft_dels.insert(target.data);
        }
    }

    /// `refcount(target)` evaluated in frame `f` with operand stack `stack` (the
    /// argument already popped).
    pub(crate) fn refcount(&self, f: &Frame, stack: &[Val], target: Val) -> u32 {
        self.check_gc_read(f, target);
        let counted = match target.tag {
            0x28 => target.data != u32::MAX,
            0x29 => !matches!(self.heap().kind_of(target.data), 0 | 0x0A),
            _ => false,
        };
        if !counted {
            return 0;
        }
        let mut local = 0u32;
        let mut outer = 0u32;
        self.settle_refcounts(f, stack, target, &mut local, &mut outer, true, &[], true, None);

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
        let implicit = if target.tag == 0x29 {
            u32::from(self.has_gc_tag(target.data)) + self.vars_owner_refcount(f, stack, target.data)
        } else { 0 };
        let bias = if target.tag == 0x29
            && self.world.ref_counts.borrow().soft_dels.contains(&target.data)
        {
            0x7000_0000
        } else { 0 };
        let total = (local + outer + heap + implicit).saturating_add(bias);
        // A legitimate additional owner agrees with the count table and the
        // walker. Dump holders on a selected query even when they agree.
        static HOLDER: std::sync::OnceLock<Option<(String, u64)>> = std::sync::OnceLock::new();
        if target.tag == 0x29 && heap > 1
            && let Some((spec, after_tick)) = HOLDER.get_or_init(|| {
                let spec = std::env::var("RUSTYOND_REFCOUNT_HOLDERS").ok()?;
                Some(match spec.rsplit_once('@') {
                    Some((target, tick)) => (target.to_owned(), tick.parse().expect("invalid holder diagnostic tick")),
                    None => (spec, 0),
                })
            }) && self.now.get() >= *after_tick
        {
            let class = self.heap().class_of(target.data).and_then(|c| self.class_paths.get(c as usize));
            let selected = spec.parse::<u32>().ok() == Some(target.data)
                || (class == Some(spec) && self.world.ref_counts.borrow().sample_holder.is_none());
            if selected { self.world.ref_counts.borrow_mut().sample_holder = Some(target.data); }
            if self.world.ref_counts.borrow().sample_holder == Some(target.data) {
                eprintln!("[refcount-holder] target={} class={class:?} tick={} stored={heap}", target.data, self.now.get());
                let mut parents = Vec::new();
                self.debug_holders(target, |id| {
                    if *after_tick > 0 && parents.len() < 4 && !parents.contains(&id) { parents.push(id); }
                });
                for id in parents {
                    eprintln!("[refcount-holder] incoming references to owner={id}");
                    self.debug_holders(Val::object(id), |_| {});
                }
            }
        }
        if std::env::var_os("RUSTYOND_REFCOUNT_AUDIT").is_some() {
            let every = std::env::var("RUSTYOND_REFCOUNT_AUDIT_EVERY")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|&v| v != 0)
                .unwrap_or(1);
            let call = AUDIT_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if call % every == 0 {
                let walked = self.refcount_walk(f, stack, target).saturating_add(bias);
                if walked != total {
                    let (kind, detail) = if target.tag == 0x29 {
                        let class = self.heap().class_of(target.data)
                            .and_then(|class| self.class_paths.get(class as usize))
                            .map_or("?", String::as_str);
                        ("object", class.to_string())
                    } else {
                        ("list", self.world.dmlists.borrow().get(target.data as usize).map_or(0, |v| v.len()).to_string())
                    };
                    eprintln!(
                        "[refcount-audit] tag=0x{:02x} id={} {kind}={detail} table={} walk={} delta={}",
                        target.tag, target.data, total, walked, i64::from(total) - i64::from(walked)
                    );
                }
            }
        }
        total
    }

    /// Drain zero-count candidates at an explicit `del` safe point. The current
    /// frame is still live, so its locals and operand stack stay roots.
    pub(crate) fn settle_zero_queue_in_frame(&self, f: &Frame, stack: &[Val]) {
        {
            let counts = self.world.ref_counts.borrow();
            if !counts.has_zero() && !counts.has_deferred_for(f as *const Frame as usize) {
                return;
            }
        }
        let mut direct = 0;
        let mut outer = 0;
        self.settle_refcounts(
            f,
            stack,
            Val::null(),
            &mut direct,
            &mut outer,
            true,
            &[],
            false,
            None,
        );
    }

    pub(super) fn save_dispatch_operands(&self, stack: &[Val]) -> Option<DispatchOperands<'_>> {
        let first = stack.iter().position(|&v| counted::tracked_stored(v))?;
        let roots = HostRoots::enter(&self.exec);
        roots.slots.borrow_mut().extend(stack[first..].iter().copied().filter(|&v| counted::tracked_stored(v)));
        Some(DispatchOperands { roots, vm: &self.exec, counts: &self.world.ref_counts, epoch: self.exec.text_settles.get() })
    }

    pub(super) fn save_appearance_operands(&self, stack: &[Val]) -> Option<HostRoots<'_>> {
        let first = stack.iter().position(|&v| v.tag == super::appearance::APPEARANCE)?;
        let roots = HostRoots::enter(&self.exec);
        roots.slots.borrow_mut().extend(stack[first..].iter().copied().filter(|&v| v.tag == super::appearance::APPEARANCE));
        Some(roots)
    }

    /// Check before the next instruction can allocate or resolve a spelling.
    /// Even a numeric instruction can follow a release; Del can call DM while
    /// settling, so this rare path exposes the entire current stack.
    #[cold]
    pub(super) fn settle_text_dispatch(&self, f: &Frame, stack: &[Val]) {
        self.exec.text_dispatch.set(TextDispatch::Ready);
        let batch = std::mem::take(&mut self.world.ref_counts.borrow_mut().text_zero);
        if batch.is_empty() { return; }
        let _operands = self.save_dispatch_operands(stack);
        self.exec.text_settles.set(self.exec.text_settles.get().wrapping_add(1));
        // The compiler can already have moved a receiver out of the stack.
        // set_cache queues it again when this temporary is overwritten.
        let receiver = HostRoots::enter(&self.exec);
        receiver.add(f.cache.get());
        let (mut direct, mut outer) = (0, 0);
        self.settle_refcounts(f, stack, Val::null(), &mut direct, &mut outer, true, &[], false, Some(batch));
    }

    fn caller_frame_addr(&self, f: &Frame) -> Option<usize> {
        let frame = f as *const Frame as usize;
        self.exec
            .active
            .borrow()
            .iter()
            .rev()
            .copied()
            .map(|p| p as usize)
            .find(|&p| p != frame)
    }

    /// A parent still owns operands from its suspended frame. A returning proc
    /// also protects src and the value it passes back. If these account for
    /// every queued candidate, parking the parents needs no candidate sets.
    fn settle_protected_exit(&self, f: &Frame, returned: Val) -> bool {
        if collector_mode() != CollectorMode::On || settle_guard_enabled() || settle_stats() { return false; }
        let active = self.exec.active.borrow();
        let frame = f as *const Frame as usize;
        let parent = active.iter().rev().copied().map(|p| p as usize).find(|&p| p != frame);
        let caller = |origin: usize| origin != frame && active.iter().any(|&p| p as usize == origin);
        {
            let counts = self.world.ref_counts.borrow();
            if counts.zero.len() > 16 || !counts.zero.iter().all(|&(tag, data, origin)| {
                let value = Val { tag, data };
                value == returned || value == f.src || caller(origin)
            }) { return false; }
        }
        // When a native owner is inaccessible the regular collector schedules
        // retries, even for explicit roots. Preserve that edge case.
        if !self.native_roots_available() { return false; }
        let mut counts = self.world.ref_counts.borrow_mut();
        let mut top_level = smallvec::SmallVec::<[(u8, u32, usize); 4]>::new();
        while let Some(entry @ (tag, data, origin)) = counts.zero.pop() {
            if !counts.stored_zero(Val { tag, data }) { continue; }
            if caller(origin) {
                counts.defer_one(entry);
            } else if let Some(caller_addr) = parent {
                // Returned values and temporary receivers land on the caller's
                // operand stack; defer them to that caller so direct stack
                // consumption (e.g. `for (x in make_list())`) still reclaims them.
                counts.defer_one((tag, data, caller_addr));
            } else {
                top_level.push((tag, data, 0));
            }
        }
        for entry in top_level {
            counts.zero.push(entry);
        }
        true
    }

    /// Drain zero-count candidates as a proc returns. The ending frame's slots
    /// are no longer roots; only the value handed back to the caller is.
    pub(crate) fn settle_zero_queue_on_exit(&self, f: &Frame, returned: Val) {
        if self.uses_tick_collector() {
            self.run_released_finalizers(f, returned);
            return;
        }
        self.world.ref_counts.borrow_mut().promote_deferred(f as *const Frame as usize);
        // Small worlds keep immediate proc-exit semantics.
        let threshold = exit_settle_threshold();
        if threshold == 0 || (collector_mode() == CollectorMode::Off
            && self.heap().arena_len() as usize + self.world.dmlists.borrow().len() >= large_threshold()
            && self.world.ref_counts.borrow().zero.len() < threshold) {
            return;
        }
        if !self.world.ref_counts.borrow().has_zero() || self.settle_protected_exit(f, returned) {
            return;
        }
        let mut direct = 0;
        let mut outer = 0;
        self.settle_refcounts(
            f,
            &[],
            Val::null(),
            &mut direct,
            &mut outer,
            false,
            &[returned, f.src],
            false,
            None,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unload_completion_preserves_the_mark_boundary_and_packs_on_a_later_tick() {
        crate::runtime::with_test_vm(|vm| {
            vm.now.set(1);
            vm.request_unload_collection();
            vm.request_unload_collection();
            vm.collect_tick();
            {
                let counts = vm.world.ref_counts.borrow();
                assert_eq!(counts.completed_unloads, 1);
                assert!(!counts.unload_pending());
                assert_eq!(counts.packing.as_ref().map(|p| p.0), Some(1));
            }
            // The scheduler can pump several times at the same world time.
            vm.collect_tick();
            assert_eq!(vm.world.ref_counts.borrow().packing.as_ref().map(|p| p.0), Some(1));
            vm.now.set(2);
            vm.exec.current_frame.set(1);
            vm.collect_tick();
            assert_eq!(vm.world.ref_counts.borrow().packing.as_ref().map(|p| p.0), Some(1));
            vm.exec.current_frame.set(0);
            // Allow the optional maintenance to use several slices on a slow host.
            for now in 3..=256 {
                vm.now.set(now);
                vm.collect_tick();
                if vm.world.ref_counts.borrow().packing.is_none() { break; }
            }
            let counts = vm.world.ref_counts.borrow();
            assert!(counts.packing.is_none());
            assert_eq!(counts.completed_unloads, 1);
        });
    }

    #[test]
    fn overlapping_unloads_finish_on_distinct_ticks_in_both_collectors() {
        for large in [false, true] {
            crate::runtime::with_test_vm(|vm| {
                if large {
                    let mut counts = vm.world.ref_counts.borrow_mut();
                    counts.enter_large_world();
                    while counts.large.as_mut().unwrap().pop(false).is_some() {}
                }
                vm.now.set(1);
                vm.exec.current_frame.set(1); // Neither collector can finish yet.
                vm.request_unload_collection();
                vm.request_unload_collection();
                vm.collect_tick();
                assert_eq!(vm.world.ref_counts.borrow().completed_unloads, 0);

                vm.now.set(2);
                vm.request_unload_collection();
                vm.exec.current_frame.set(0);
                vm.collect_tick();
                vm.request_unload_collection(); // Same notification after the first completion.
                vm.collect_tick();
                {
                    let counts = vm.world.ref_counts.borrow();
                    assert_eq!(counts.completed_unloads, 1);
                    assert!(counts.unload_pending());
                }
                let check_marks = crate::runtime::reclaim::string_reclaim()
                    && std::env::var_os("RUSTYOND_VALUE_GC_INTERVAL").is_none();
                if check_marks {
                    let scan = vm.value_scan.borrow();
                    let mark = scan.last.as_ref().unwrap();
                    assert_eq!((mark["unloads"].as_u64(), mark["tick"].as_u64()), (Some(1), Some(2)));
                }

                vm.now.set(3);
                vm.collect_tick();
                vm.collect_tick();
                {
                    let counts = vm.world.ref_counts.borrow();
                    assert_eq!(counts.completed_unloads, 2);
                    assert!(!counts.unload_pending());
                }
                if check_marks {
                    let scan = vm.value_scan.borrow();
                    let mark = scan.last.as_ref().unwrap();
                    assert_eq!((mark["unloads"].as_u64(), mark["tick"].as_u64()), (Some(2), Some(3)));
                }

                vm.now.set(4);
                vm.request_unload_collection();
                vm.collect_tick();
                vm.request_unload_collection(); // Now fully idle, still the same tick.
                vm.collect_tick();
                let counts = vm.world.ref_counts.borrow();
                assert_eq!(counts.completed_unloads, 3);
                assert!(!counts.unload_pending());
            });
        }
    }

    #[test]
    fn a_full_tick_shortens_the_next_pass() {
        use std::time::Duration;
        let ms = Duration::from_millis;
        crate::runtime::with_test_vm(|vm| {
            vm.world.tick_lag.set(0.5);
            vm.now.set(10_000);
            let slice = |busy, last, behind| {
                vm.world.ticker.busy.set(ms(busy));
                let mut counts = vm.world.ref_counts.borrow_mut();
                counts.last_slice = ms(last);
                counts.behind_since = behind;
                drop(counts);
                (vm.collector_slice(ms(7)), vm.collector_slice(ms(5)))
            };
            // No served tick yet, then a light, a nearly full and an overfull one.
            assert_eq!(slice(0, 0, None), (ms(7), ms(5)));
            assert_eq!(slice(25, 7, None), (ms(7), ms(5)));
            assert_eq!(slice(50, 4, None), (ms(4), ms(4)));
            assert_eq!(slice(80, 7, None), (ms(2), ms(2)));
            // A world that never catches up gets the ordinary allowance back.
            assert_eq!(slice(80, 2, Some(9_000)), (ms(2), ms(2)));
            assert_eq!(slice(80, 2, Some(7_600)), (ms(7), ms(5)));
            crate::engine::with_feature_disabled("gc_light_ticks", || assert_eq!(slice(80, 7, None), (ms(7), ms(5))));
        });
    }

    #[test]
    fn short_passes_release_the_same_values_over_more_ticks() {
        crate::runtime::with_test_vm(|vm| {
            vm.world.tick_lag.set(0.5);
            {
                let mut counts = vm.world.ref_counts.borrow_mut();
                counts.enter_large_world();
                while counts.large.as_mut().unwrap().pop(false).is_some() {}
            }
            let lists: Vec<u32> = (0..150_000).map(|_| vm.lists().create(Vec::new(), false)).collect();
            for &id in &lists {
                vm.world.ref_counts.borrow_mut().large.as_mut().unwrap().insert(0x28, id);
            }
            let left = || vm.world.ref_counts.borrow().large.as_ref().unwrap().len;
            let (mut now, mut before) = (0, left());
            while before > 0 {
                now += 1;
                assert!(now < 100_000, "{before} values are still waiting");
                vm.now.set(now);
                vm.world.ticker.busy.set(std::time::Duration::from_millis(90));
                vm.collect_tick();
                assert!(left() < before, "a short pass made no progress");
                before = left();
                assert_eq!(vm.world.ref_counts.borrow().behind_since.is_some(), before > 0);
            }
            assert!(lists.iter().all(|&id| !vm.lists().is_live(id)));
        });
    }

    #[test]
    fn root_scan_counts_cache_without_rooting_it() {
        crate::runtime::with_test_vm(|vm| {
            let f = vm.standalone_frame(Val::null(), 0);
            let cached = Val::object(vm.heap().alloc(4, &[]));
            let stacked = Val { tag: 0x28, data: f.push_list(vec![]) };
            f.set_cache(cached);
            for set in [HashSet::from([key(cached)]), HashSet::from([key(cached), key(stacked)])] {
                let (direct, _, hits) = vm.scan_query_roots(&f, &[stacked], cached, Some(&set), true, &[], true);
                assert_eq!(direct, 1);
                assert!(!hits.contains(&key(cached)));
                assert_eq!(hits.contains(&key(stacked)), set.contains(&key(stacked)));
            }
        });
    }

    #[test]
    fn every_half_of_the_collector_switch_reads_one_threshold() {
        // RUSTYOND_TEST_GC_THRESHOLD must move both halves: the tick collector's entry
        // and the legacy policy's reclamation and exit-settle cut-offs.
        let source = include_str!("refcount.rs");
        let literal = ["200", "_000"].concat();
        assert_eq!(source.matches(&literal).count(), 1, "only large_threshold() may spell the default");
        assert!(reclamation_allowed(large_threshold().saturating_sub(1)));
    }

    #[test]
    #[should_panic(expected = "reference count underflow object id=4")]
    fn an_underflow_fails_a_test_and_is_counted() {
        let before = underflows();
        let table = RefCell::new(RefCounts::default());
        let edge = Val::object(4);
        counted::track_add(&table, edge);
        counted::track_remove(&table, edge);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| counted::track_remove(&table, edge)));
        assert!(underflows() > before);
        std::panic::resume_unwind(result.expect_err("a second release must underflow"));
    }

    #[test]
    fn zero_transitions_belong_to_the_table_even_under_a_nested_vm_binding() {
        use std::rc::Rc;
        let owner = Rc::new(ExecCtx::new());
        let other = Rc::new(ExecCtx::new());
        let table = RefCell::new(RefCounts { exec: Rc::downgrade(&owner), ..Default::default() });
        owner.current_frame.set(7);
        other.current_frame.set(11);
        let _binding = other.bind();
        let edge = Val::object(4);
        counted::track_add(&table, edge);
        counted::track_remove(&table, edge);
        counted::candidate(&table, edge);
        assert_eq!(table.borrow().zero, [(0x29, 4, 7), (0x29, 4, 7)]);
    }

    #[test]
    fn scalar_leaf_returns_preserve_incoming_roots_and_missing_arguments() {
        crate::runtime::with_test_vm(|vm| {
            use crate::bytecode::AM_ARG;
            let _bound = vm.exec.bind_world(&vm.world);
            let frame = vm.standalone_frame(Val::null(), 0);
            let list = Val { tag: 0x28, data: frame.push_list(vec![Val::num(9.0)]) };
            let src = Val::object(vm.heap().alloc(4, &[]));
            let usr = Val::object(vm.heap().alloc(4, &[]));
            {
                let mut counts = vm.world.ref_counts.borrow_mut();
                counts.enter_large_world();
                while counts.large.as_mut().unwrap().pop(false).is_some() {}
            }
            let before = vm.world.ref_counts.borrow().candidate_seq();
            let run = |code: &[u32]| vm.call_as_program(0, CallArgs::from_slice(&[list, Val::num(41.0)]),
                0, src, usr, None, Some(code)).unwrap();
            assert_eq!(run(&[0x33, AM_ARG, 1, 0x12, 0]), Val::num(41.0));
            let mut counts = vm.world.ref_counts.borrow_mut();
            assert_eq!(counts.candidate_seq(), before + 3);
            let pending = counts.large.as_mut().unwrap();
            let roots: HashSet<_> = std::iter::from_fn(|| pending.pop(false)).map(key).collect();
            assert_eq!(roots, HashSet::from([key(list), key(src), key(usr)]));
            drop(counts);
            assert_eq!(run(&[0x33, AM_ARG, 7, 0x12, 0]), Val::null());
            assert_eq!(run(&[0x50, u32::MAX, 0x12, 0]), Val::num(-1.0));
            assert_eq!(run(&[0x00]), Val::null());
            assert_eq!(run(&[0x33, AM_ARG, 0, 0x12, 0]), list);
        });
    }

    #[test]
    fn deferred_promotions_keep_the_original_queue_order() {
        let mut counts = RefCounts::default();
        counts.defer(vec![(0x29, 1, 10), (0x29, 2, 20), (0x29, 3, 10), (0x29, 4, 10)]);
        counts.promote_deferred(99);
        assert!(counts.zero.is_empty());
        counts.promote_deferred(10);
        assert_eq!(counts.zero, [(0x29, 1, 10), (0x29, 4, 10), (0x29, 3, 10)]);
        assert_eq!(counts.deferred, [(0x29, 2, 20)]);
        counts.defer(vec![(0x29, 5, 10)]);
        counts.promote_deferred(10);
        counts.promote_deferred(20);
        assert!(counts.deferred_frames.is_empty());
        assert_eq!(&counts.zero[3..], [(0x29, 5, 10), (0x29, 2, 20)]);
    }

    #[test]
    fn large_work_survives_deduplication_migration_and_a_partial_drain() {
        let mut counts = RefCounts::default();
        counts.add(Val::object(7));
        for id in 0..10_000 { counts.queue(0x28, id, 0); }
        counts.defer(vec![(0x28, 10_001, 42)]);
        let sequence = counts.candidate_seq;
        counts.enter_large_world();
        assert!(!counts.has_zero());
        assert_eq!(counts.object(7), 1);
        assert!(counts.deferred.is_empty());
        assert_eq!(counts.candidate_seq, sequence);
        let pending = counts.large.as_mut().unwrap();
        for _ in 0..100_000 { pending.insert(0x28, 10_001); }
        pending.insert(0x29, 10_001);
        assert_eq!(pending.len, 10_002);
        assert_eq!(pending.pop(false).unwrap().data, 0);
        pending.insert(0x28, 0);
        let values: HashSet<_> = std::iter::from_fn(|| pending.pop(false)).map(key).collect();
        assert_eq!(values.len(), 10_002);
        assert_eq!(pending.len, 0);
    }

    #[test]
    fn returned_temporary_list_reclaims_when_consumed_on_caller_stack() {
        crate::runtime::with_test_vm(|vm| {
            let _bound = vm.exec.bind_world(&vm.world);
            let item = Val::object(vm.heap().alloc(4, &[]));
            let outer = vm.standalone_frame(Val::null(), 0);
            let _outer_active = ActiveFrame::enter(&vm.exec, &outer);

            // Simulate a callee creating a fresh list holding `item` and
            // returning it to `outer`'s operand stack without `outer` ever
            // storing the list in a local or heap field.
            let list_id = {
                let callee = vm.standalone_frame(Val::null(), 0);
                let _cur = CurrentFrame::enter(&vm.exec, &callee);
                let seq = vm.world.ref_counts.borrow().candidate_seq();
                let list_id = callee.push_list(vec![item]);
                let returned = Val { tag: 0x28, data: list_id };
                vm.release_call_frame(&callee, Some(returned), seq);
                list_id
            };

            // Still alive while `outer` could hold it on its operand stack.
            assert!(!vm.lists().is_dead(list_id));
            assert_eq!(vm.world.ref_counts.borrow().object(item.data), 1);

            // Once `outer` consumes it from the operand stack (e.g. `for(x in f())`)
            // and `outer` settles or exits, the list is reclaimed and `item` drops to 0.
            drop(_outer_active);
            let seq = vm.world.ref_counts.borrow().candidate_seq();
            vm.release_call_frame(&outer, Some(Val::null()), seq.saturating_sub(1));
            assert!(vm.lists().is_dead(list_id), "returned temporary list leaked after caller exit");
            assert_eq!(vm.world.ref_counts.borrow().object(item.data), 0);
        });
    }

    #[test]
    fn returned_temporary_lists_reclaim_across_sleep_resumed_frames_and_large_world() {
        crate::runtime::with_test_vm(|vm| {
            let _bound = vm.exec.bind_world(&vm.world);
            let item_sleep = Val::object(vm.heap().alloc(4, &[]));
            let item_spawn = Val::object(vm.heap().alloc(4, &[]));
            let item_large = Val::object(vm.heap().alloc(4, &[]));

            // 1. Returned list parked on a suspended caller's operand stack:
            // must survive a mid-sleep settle, stay usable, and reclaim once the
            // resumed continuation completes (verified via dead_lists + object rc).
            let list_sleep = vm.lists().create(vec![item_sleep], false);
            let cont = Cont {
                code: CodeRef::Owned(std::rc::Rc::from([0x00u32])), // End (`return .`)
                pc: 0,
                stack: vec![Val { tag: 0x28, data: list_sleep }],
                f: vm.standalone_frame(Val::null(), 0),
                proc: 0,
                action: ResumeAction::None,
                hook: None,
                stat_cycle: None,
            };
            vm.pending.borrow_mut().push(TaskState {
                frames: vec![cont],
                wake: 0,
                winget: None,
                prompt: None,
            });
            {
                let churn = vm.standalone_frame(Val::null(), 0);
                let _cur = CurrentFrame::enter(&vm.exec, &churn);
                let seq = vm.world.ref_counts.borrow().candidate_seq();
                let _tmp = churn.push_list(vec![]);
                vm.release_call_frame(&churn, Some(Val::null()), seq);
            }
            assert!(!vm.lists().is_dead(list_sleep), "list on suspended stack reclaimed prematurely");
            assert_eq!(vm.lists().items(list_sleep), vec![item_sleep]);
            let task = vm.pending.borrow_mut().pop_due(0).expect("parked task");
            vm.resume_chain(task.frames);
            assert!(vm.lists().is_dead(list_sleep), "returned list leaked after resumed frame exit");
            assert!(vm.world.dead_lists.borrow().contains(list_sleep));
            assert_eq!(vm.world.ref_counts.borrow().object(item_sleep.data), 0);

            // 2. Detached resumed/spawn frame returning a fresh temporary list with no caller:
            // opcode 0x00 returns `f.dot`, which holds the fresh list; must reclaim on exit.
            let list_spawn = vm.lists().create(vec![item_spawn], false);
            let mut spawn_frame = vm.standalone_frame(Val::null(), 0);
            spawn_frame.dot = Val { tag: 0x28, data: list_spawn };
            let spawn_cont = Cont {
                code: CodeRef::Owned(std::rc::Rc::from([0x00u32])),
                pc: 0,
                stack: Vec::new(),
                f: spawn_frame,
                proc: 0,
                action: ResumeAction::None,
                hook: None,
                stat_cycle: None,
            };
            vm.resume_chain(vec![spawn_cont]);
            assert!(vm.lists().is_dead(list_spawn), "detached spawn returned list leaked");
            assert_eq!(vm.world.ref_counts.borrow().object(item_spawn.data), 0);
            let small_stats = crate::engine::memory::stores(vm, None, false);
            assert_eq!(small_stats["zero_stored_counts"]["live_unpinned_lists"], 0);

            // 3. Large-world tick collector + assoc-value query collection:
            vm.world.ref_counts.borrow_mut().enter_large_world();
            let caller = vm.standalone_frame(Val::null(), 0);
            let _cur = CurrentFrame::enter(&vm.exec, &caller);
            let list_assoc = vm.lists().create(Vec::new(), false);
            vm.lists().set(list_assoc, Val { tag: 0x06, data: vm.alloc_string("k".into()) }, item_large);
            assert!(!vm.lists().is_dead(list_assoc));
            vm.collect_query_lists(&caller, &[], item_large);
            assert!(vm.lists().is_dead(list_assoc), "large-world assoc-value list not collected on query");
            assert_eq!(vm.world.ref_counts.borrow().object(item_large.data), 0);
        });
    }

    #[test]
    fn revived_slot_clears_dead_holders_bit_before_compaction() {
        crate::runtime::with_test_vm(|vm| {
            let _bound = vm.exec.bind_world(&vm.world);
            let field = vm.alloc_name("ref");
            let target = Val::object(vm.heap().alloc(4, &[]));
            let revived = vm.heap().alloc(4, &[]);
            vm.heap().tombstone(revived);
            assert!(vm.world.ref_counts.borrow().dead_holders[1].contains(revived));

            vm.heap().replace(revived, 4, &[]);
            assert!(!vm.world.ref_counts.borrow().dead_holders[1].contains(revived));
            vm.heap().set(revived, field, target);

            // Push 130 other holders and tombstone them to trigger compaction at MAX_MULTI (128).
            for _ in 0..130 {
                let tmp = vm.heap().alloc(4, &[]);
                vm.heap().set(tmp, field, target);
                vm.heap().tombstone(tmp);
            }
            let extra = vm.heap().alloc(4, &[]);
            vm.heap().set(extra, field, target);

            vm.heap().tombstone(target.data);
            vm.scrub_deleted_refs(&[target]);
            assert_eq!(vm.heap().own(revived, field), Some(Val::null()), "revived slot lost from HolderTable during compaction");
            assert_eq!(vm.heap().own(extra, field), Some(Val::null()));
        });
    }

    #[test]
    fn incomplete_root_store_does_not_hide_other_roots_or_report_success() {
        crate::runtime::with_test_vm(|vm| {
            let busy = Val { tag: 0x28, data: vm.lists().create(vec![], false) };
            let visible = Val { tag: 0x28, data: vm.lists().create(vec![], false) };
            vm.world.dynamic_fields.borrow_mut().insert(1, busy);
            vm.config_sets.borrow_mut().entry("test".into()).or_default().insert("visible".into(), visible);
            let _hold = vm.world.dynamic_fields.borrow_mut();
            let mut seen = Vec::new();
            assert!(!vm.for_each_root_value(|value| seen.push(value)));
            assert!(!seen.contains(&busy));
            assert!(seen.contains(&visible));
        });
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
