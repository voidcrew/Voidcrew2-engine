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
use std::collections::{HashMap, HashSet, VecDeque};

use super::exec_ctx::ExecCtx;
use super::state::*;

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
    /// Once the heap becomes large, stack addresses are no longer queue keys.
    /// Only a quiescent scheduler pass can consume this work.
    large: Option<Pending>,
    collected_tick: Option<u64>,
    /// Additional bounded work for a DM refcount query within the current tick.
    query_checks_left: usize,
    /// Soft Del already started. A parked Del must finish before final disposal.
    finalizing: HashSet<u32>,
    /// A user Del may omit the built-in parent. DD keeps that identity and
    /// reports 0x70000000 even after the last reference is cleared. Until
    /// we witness the built-in call, the override owns its disposition.
    soft_dels: std::collections::HashMap<u32, usize>,
    /// A witnessed native Del is an explicit destruction request even if the
    /// override put src into a global first. Wait for native/parked users.
    parent_deletes: VecDeque<u32>,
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
    vars_memos: HashMap<u32, Val>,
}

/// One bit per stable identity and at most one FIFO entry per nonempty word.
/// Queueing the same value a million times still occupies one bit.
#[derive(Default)]
struct Pending {
    words: Vec<u64>,
    ready: [VecDeque<u32>; 2],
    len: usize,
}

use crate::engine::tiles::is_tile;

impl Pending {
    fn contains_list(&self, id: u32) -> bool {
        self.words.get((id / 64 * 2) as usize).is_some_and(|word| word & (1 << (id % 64)) != 0)
    }
    fn insert(&mut self, tag: u8, id: u32) {
        if tag == 0x29 && is_tile(id) { return; }
        let page = (id / 64) * 2 + u32::from(tag == 0x29);
        if self.words.len() <= page as usize {
            self.words.resize(page as usize + 1, 0);
        }
        let word = &mut self.words[page as usize];
        let bit = 1u64 << (id % 64);
        if *word & bit == 0 {
            if *word == 0 { self.ready[(page % 2) as usize].push_back(page); }
            *word |= bit;
            self.len += 1;
        }
    }

    fn pop(&mut self, objects_first: bool) -> Option<Val> {
        let mut kind = usize::from(objects_first);
        if self.ready[kind].is_empty() { kind ^= 1; }
        let page = *self.ready[kind].front()?;
        let word = &mut self.words[page as usize];
        let bit = word.trailing_zeros();
        *word &= *word - 1;
        if *word == 0 { self.ready[kind].pop_front(); }
        self.len -= 1;
        Some(Val { tag: 0x28 + (page % 2) as u8, data: (page / 2) * 64 + bit })
    }
}

impl RefCounts {
    pub(crate) fn register_vars_view(&mut self, owner: u32, view: Val) {
        if let Some(old) = self.vars_memos.insert(owner, view) { self.remove(old); }
        self.add(view);
        if !self.proxy_owners.insert(owner) { self.ambiguous_proxy_owners.insert(owner); }
    }

    pub(crate) fn vars_memo(&self, owner: u32) -> Option<Val> {
        self.vars_memos.get(&owner).copied()
    }

    pub(crate) fn clear_vars_memo(&mut self, owner: u32) {
        if let Some(view) = self.vars_memos.remove(&owner) { self.remove(view); }
    }

    pub(crate) fn clear_vars_memos(&mut self, owners: impl Iterator<Item = u32>) {
        for owner in owners {
            if self.vars_memos.is_empty() { break; }
            self.clear_vars_memo(owner);
        }
    }

    pub(crate) fn forwarding_parent(&mut self, src: Val, caller: usize) {
        if src.tag == 0x29 && self.soft_dels.get(&src.data) == Some(&caller) {
            self.soft_dels.remove(&src.data);
            self.parent_deletes.push_back(src.data);
        }
    }

    fn frame_origin(&self) -> usize {
        self.exec.upgrade().map_or(0, |exec| exec.current_frame.get())
    }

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
            0x29 if !is_tile(value.data) => {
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
            0x29 if !is_tile(value.data) => {
                if let Some(count) = self.objects.get_mut(value.data as usize) {
                    if *count == 0 && track_debug() && UNDERFLOWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 20 {
                        eprintln!("[refcount-underflow] object id={} (already zero)", value.data);
                    }
                    *count = count.saturating_sub(1);
                    watch_log(value.data, "remove", *count);
                    if *count == 0 {
                        self.queue(0x29, value.data, self.frame_origin());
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
                        self.queue(0x28, value.data, self.frame_origin());
                    }
                }
            }
            _ => {}
        }
    }

    pub(crate) fn object(&self, id: u32) -> u32 {
        if is_tile(id) { return 0; }
        self.objects.get(id as usize).copied().unwrap_or(0)
    }

    pub(crate) fn list(&self, id: u32) -> u32 {
        self.lists.get(id as usize).copied().unwrap_or(0)
    }

    fn queue(&mut self, tag: u8, id: u32, origin: usize) {
        if tag == 0x29 && is_tile(id) { return; }
        if self.large.is_none() {
            let other_slots = if tag == 0x29 { self.lists.len() } else { self.objects.len() };
            if id as usize + other_slots >= 200_000 { self.enter_large_world(); }
        }
        if let Some(pending) = &mut self.large {
            pending.insert(tag, id);
        } else {
            self.zero.push((tag, id, origin));
        }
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

    fn enter_large_world(&mut self) {
        if self.large.is_some() { return; }
        let mut pending = Pending::default();
        for (tag, id, _) in std::mem::take(&mut self.zero).into_iter()
            .chain(std::mem::take(&mut self.deferred))
        {
            if (if tag == 0x29 { self.object(id) } else { self.list(id) }) == 0 {
                pending.insert(tag, id);
            }
        }
        self.large = Some(pending);
        self.query_checks_left = 256;
    }

    pub(crate) fn memory_stats(&self) -> serde_json::Value {
        serde_json::json!({
            "object_slots": self.objects.len(), "list_slots": self.lists.len(),
            "counter_bytes": (self.objects.capacity() + self.lists.capacity()) * size_of::<u32>(),
            "queued": self.zero.len() + self.large.as_ref().map_or(0, |p| p.len), "deferred": self.deferred.len(),
            "queue_bytes": (self.zero.capacity() + self.deferred.capacity()) * size_of::<(u8, u32, usize)>()
                + self.large.as_ref().map_or(0, |p| p.words.capacity() * 8
                    + p.ready.iter().map(|queue| queue.capacity() * 4).sum::<usize>()),
            "pinned_lists": self.pinned.len(), "keyed_mobs": self.keyed_mobs.len(),
            "proc_exit_threshold": exit_settle_threshold(),
            "tick_collector": self.large.is_some(),
            "soft_del_holds": self.soft_dels.len(), "parent_del_requests": self.parent_deletes.len(),
            "vars_view_owners": self.proxy_owners.len(),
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

// Only for the staged migration of callers without a world parameter. The
// WP-20 binding selects the context (including nested runs); weak links never
// own the world or its table. Remove this directory with the last legacy caller.
thread_local! {
    static LEGACY_WORLDS: RefCell<Vec<(std::rc::Weak<ExecCtx>, std::rc::Weak<WorldState>)>> =
        const { RefCell::new(Vec::new()) };
}

fn with_legacy_world(f: impl FnOnce(&WorldState)) {
    let Some(exec) = ExecCtx::try_current() else { return }; // Detached DMB construction.
    let world = LEGACY_WORLDS.with(|worlds| {
        worlds.borrow().iter().rev().find(|(ctx, _)| ctx.as_ptr() == std::rc::Rc::as_ptr(&exec))
            .and_then(|(_, world)| world.upgrade())
    }).expect("bound execution context has no live world");
    f(&world);
}

/// Whether `frame` is still on the call stack as a caller. Candidates owned by
/// such a frame stay queued: its operand stack is invisible to a nested safe
/// point and may still hold the value.
fn frame_is_active(exec: &ExecCtx, frame: usize) -> bool {
    exec.active.borrow().iter().any(|&ptr| ptr as usize == frame)
}

pub(crate) struct CurrentFrame {
    exec: std::rc::Rc<ExecCtx>,
    previous: usize,
    previous_first_list: u32,
    previous_first_object: u32,
    releases_at_entry: usize,
}

impl CurrentFrame {
    pub(crate) fn enter(f: &Frame) -> Self {
        let exec = ExecCtx::current();
        let previous = exec.current_frame.replace(f as *const Frame as usize);
        let first_list = f.dmlists.try_borrow().map_or(u32::MAX, |s| s.len() as u32);
        let first_object = f.heap().allocation_bound().unwrap_or(u32::MAX);
        let previous_first_list = exec.first_frame_list.replace(first_list);
        let previous_first_object = exec.first_frame_object.replace(first_object);
        let releases_at_entry = exec.released_locals.borrow().len();
        CurrentFrame { exec, previous, previous_first_list, previous_first_object, releases_at_entry }
    }
}

impl Drop for CurrentFrame {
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
    use super::{RefCell, RefCounts, Val};

    #[inline]
    pub(super) fn tracked(v: Val) -> bool {
        (v.tag == 0x29 && !super::is_tile(v.data)) || (v.tag == 0x28 && v.data != u32::MAX)
    }

    #[inline]
    pub(crate) fn track_replace(table: &RefCell<RefCounts>, old: Option<Val>, new: Option<Val>) {
        if !old.is_some_and(tracked) && !new.is_some_and(tracked) { return; }
        let mut counts = table.borrow_mut();
        if let Some(old) = old { counts.remove(old); }
        if let Some(new) = new { counts.add(new); }
    }

    #[inline]
    pub(crate) fn track_add(table: &RefCell<RefCounts>, value: Val) {
        if tracked(value) { table.borrow_mut().add(value); }
    }

    #[inline]
    pub(crate) fn track_remove(table: &RefCell<RefCounts>, value: Val) {
        if tracked(value) { table.borrow_mut().remove(value); }
    }

    /// Dropping a frame root queues an already-zero container, never decrements it.
    #[inline]
    pub(crate) fn candidate(table: &RefCell<RefCounts>, value: Val) {
        if !tracked(value) { return; }
        let mut counts = table.borrow_mut();
        let count = if value.tag == 0x29 { counts.object(value.data) } else { counts.list(value.data) };
        if count == 0 {
            let origin = counts.frame_origin();
            counts.queue(value.tag, value.data, origin);
        }
    }
}

// The native temporary-reference and regex cursor callbacks have no world parameter.
pub(crate) fn candidate(value: Val) {
    if counted::tracked(value) {
        with_legacy_world(|world| counted::candidate(&world.ref_counts, value));
    }
}

impl Vm<'_> {
    /// Establish maintained counts once the world and boot heap exist.
    pub(crate) fn rebuild_ref_counts(&self) {
        self.world.ref_counts.borrow_mut().exec = std::rc::Rc::downgrade(&self.exec);
        LEGACY_WORLDS.with(|worlds| {
            let mut worlds = worlds.borrow_mut();
            worlds.retain(|(ctx, world)| ctx.strong_count() != 0 && world.strong_count() != 0);
            worlds.push((std::rc::Rc::downgrade(&self.exec), std::rc::Rc::downgrade(&self.world)));
        });
        let heap = self.heap();
        heap.claim_boot_fields();
        let add = |v| counted::track_add(&self.world.ref_counts, v);
        for &value in self.globals.borrow().iter() { add(value); }
        // DMB defaults (and `var/static` writes resolved through them) are live
        // references. Reads fall back to them instead of copying into each
        // instance, so they must be counted once here.
        self.for_each_class_default_value(add);
        self.appearances.borrow().for_each_value(add);
        heap.for_each(&mut |id, class| {
            match self.class_tags_rc.get(class as usize) {
                Some(0x0b) => add(Val::object(id)),
                Some(0x08) if self.mob_has_key(id) => self.world.ref_counts.borrow_mut().set_keyed_mob(id, true),
                _ => {}
            }
        });
        self.lists().track_all();
        self.contents.borrow().track_all(&self.world.ref_counts);
        // Lists that predate tracker activation never got a creation zero-check.
        // Queue them once; referenced lists will be skipped by their count.
        let list_count = self.dmlists.borrow().len();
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

/// A finalizer released explicitly by a local assignment can acquire another
/// local before the rest of the frame is dropped. Retain that ordering for
/// fresh datums. The general pending bitmap still owns every transition.
pub(crate) fn dropped_local(f: &Frame, old: Val) {
    counted::candidate(&f.world.ref_counts, old);
    if old.tag != 0x29 || is_tile(old.data) { return; }
    let counts = f.world.ref_counts.borrow();
    if counts.large.is_none() || counts.object(old.data) != 0 { return; }
    let Some(exec) = counts.exec.upgrade() else { return };
    let frame = f as *const Frame as usize;
    if exec.current_frame.get() == frame && old.data >= exec.first_frame_object.get() {
        let mut releases = exec.released_locals.borrow_mut();
        if releases.len() < 128 { releases.push((frame, old.data)); }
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
    let release = |v| counted::candidate(&f.world.ref_counts, v);
    for_each_frame_value(f, release);
    for_each_frame_native_value(f, release);
}

/// A suspended continuation also owns the value its call site will deliver.
pub(crate) fn release_cont_roots(cont: &Cont) {
    release_frame_roots(&cont.f);
    if let ResumeAction::PushConst(value) = cont.action {
        counted::candidate(&cont.f.world.ref_counts, value);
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
        for (id, seen) in self.seen_objects.iter().enumerate() {
            if !seen { continue; }
            let Some(class) = heap.class_of(id as u32) else { continue };
            heap.own_fields(id as u32, &mut fields);
            for &(field, value) in &fields {
                if value.tag == target.tag && value.data == target.data {
                    let name = vm.string_of(field);
                    let class = vm.class_paths.get(class as usize).map_or("?", String::as_str);
                    return Some(format!("object {class} id={id} field={name}"));
                }
            }
        }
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
        let lists = vm.dmlists.borrow();
        let assoc = vm.assoc.borrow();
        let contents = vm.contents.borrow();
        let loc_id = vm.loc_id_spatial;
        while let Some(v) = self.work.pop() {
            if v.tag == 0x29 {
                let kind = heap.kind_of(v.data);
                if kind == 0 { continue; }
                if is_tile(v.data) && let Some(tiles) = &vm.world.tiles {
                    tiles.stored_fields(v.data, &mut fields);
                } else {
                    heap.own_fields(v.data, &mut fields);
                }
                if let Some(view) = vm.world.ref_counts.borrow().vars_memo(v.data) {
                    count(view);
                    self.reach(view);
                }
                for &(id, value) in &fields {
                    // A turf's `loc` is its area, which keeps one fixed count.
                    if id == loc_id && kind == 0x0A {
                        continue;
                    }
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
    fn uses_tick_collector(&self) -> bool {
        if self.world.ref_counts.borrow().large.is_some() { return true; }
        if self.heap().arena_len() as usize + self.dmlists.borrow().len() < 200_000 { return false; }
        self.world.ref_counts.borrow_mut().enter_large_world();
        true
    }

    fn stored_zero(&self, v: Val) -> bool {
        let counts = self.world.ref_counts.borrow();
        if v.tag == 0x28 { counts.list(v.data) == 0 } else { counts.object(v.data) == 0 }
    }

    /// Look at the effective value immediately before release. This covers
    /// class/map defaults and native field writes as well as DM assignment.
    fn has_gc_tag(&self, id: u32) -> bool {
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
            let Ok(intern) = self.intern.try_borrow() else { return true };
            intern.get("tag").and_then(|field| self.heap().get(id, *field))
        } else {
            ids.iter().find_map(|&field| self.heap().get(id, field))
        };
        value.is_some_and(|v| v.tag == 0x06 && self.truthy(&v))
    }

    /// At the first scheduler pump of a new tick, running operands have been
    /// unwound and *all* parked chains are still in TaskQueue. No RefCell guard
    /// escapes the inventory. A busy inventory makes the whole pass ineligible.
    fn transient_roots(&self) -> Option<HashSet<u64>> {
        if !self.exec.ctx.try_borrow().ok()?.is_empty()
            || self.savefiles.try_borrow().ok()?.operation_active()
        { return None; }
        let mut roots = HashSet::new();
        let mut visit = |v: Val| { if counted::tracked(v) { roots.insert(key(v)); } };
        visit(self.world.log.get());
        for &v in self.world.initial_fields.values() { visit(v); }
        for &v in self.world.dynamic_fields.try_borrow().ok()?.values() { visit(v); }
        for set in self.config_sets.try_borrow().ok()?.values() {
            for &v in set.values() { visit(v); }
        }
        for msg in self.outbound.try_borrow().ok()?.iter() {
            if let Outbound::InputPrompt { choices, .. } = msg {
                for (_, _, _, v) in choices { visit(*v); }
            }
        }
        self.stat.try_borrow().ok()?.for_each_value(&mut visit);
        self.client_images.try_borrow().ok()?.for_each_value(&mut visit);
        self.lifecycle.try_hook_roots(&mut visit)?;
        self.regex_store.try_for_each_value(&mut visit)?;
        super::byondapi::try_native_roots(&mut visit)?;
        super::animate::try_owner_roots(&mut visit)?;
        for v in [self.exec.pending_throw.get(), self.exec.move_obstacle.get()].into_iter().flatten() { visit(v); }
        for task in self.pending.try_borrow().ok()?.iter() {
            for c in &task.frames {
                for_each_frame_value(&c.f, &mut visit);
                for_each_frame_native_value(&c.f, &mut visit);
                for &v in &c.stack { visit(v); }
                if let ResumeAction::PushConst(v) = c.action { visit(v); }
                if let Some(r) = c.f.proc_ref.try_borrow().ok()?.as_ref() {
                    visit(r.src.get());
                    visit(r.usr.get());
                }
            }
            if let Some(p) = &task.prompt { for &v in &p.choices { visit(v); } }
        }
        if let Some(id) = self.global_vars.list.get() { visit(Val { tag: 0x28, data: id }); }
        Some(roots)
    }

    fn tick_roots(&self) -> Option<HashSet<u64>> {
        if self.exec.current_frame.get() != 0 || !self.exec.active.try_borrow().ok()?.is_empty()
            || !self.exec.call_stack.try_borrow().ok()?.is_empty()
        { return None; }
        self.transient_roots()
    }

    fn ordinary_list(&self, id: u32) -> bool {
        self.lists().is_live(id) && !self.world.ref_counts.borrow().is_pinned(id)
            && self.contents.borrow().vis.view(id).is_none() && !self.vars_proxies.borrow().contains_key(&id)
    }

    fn datum_can_finalize(&self, id: u32, class: u32) -> bool {
        let path = self.class_paths.get(class as usize).map(String::as_str).unwrap_or("");
        let ordinary = path == "/datum" || path.starts_with("/datum/");
        // Matrices use ordinary counted fields except for the VM's permanently
        // shared default transforms, which have an uncounted reserved ID range.
        let matrix = path == "/matrix" && !(self.shared_transform.get()..self.shared_transform_end).contains(&id)
            && id != self.shared_transform.get();
        (ordinary || matrix) && self.heap().kind_of(id) == 0x20 && !self.is_image_family(class)
            && !self.class_is_client(class) && !self.has_gc_tag(id)
    }

    /// DD's vars view keeps its owner alive while the view is held, even when
    /// the datum has no stored owners of its own. The owner's memo is an
    /// implementation detail. That one edge, by itself, never escapes the pair.
    fn vars_view_holds(&self, id: u32, roots: &HashSet<u64>) -> bool {
        let counts = self.world.ref_counts.borrow();
        if !counts.proxy_owners.contains(&id) { return false; }
        if counts.ambiguous_proxy_owners.contains(&id) { return true; }
        let Some(view) = counts.vars_memo(id) else { return true };
        self.vars_proxies.borrow().get(&view.data) != Some(&VarProxy::Obj(id))
            || counts.list(view.data) != 1 || counts.is_pinned(view.data) || roots.contains(&key(view))
    }

    /// In DM a reference to D.vars is also a reference to D. RustDream uses
    /// a list and an owner memo for that view. Count the external list edges
    /// (stored or on a DM frame), excluding exactly that internal memo edge.
    fn vars_owner_refcount(&self, f: &Frame, stack: &[Val], aug: Val, id: u32) -> u32 {
        let counts = self.world.ref_counts.borrow();
        if counts.large.is_none() || !counts.proxy_owners.contains(&id) { return 0; }
        let memo = counts.vars_memo(id);
        let view_count = |view: Val| {
            let (direct, outer, _) = self.scan_query_roots(f, stack, aug, view, None, true, &[], true);
            counts.list(view.data).saturating_sub(u32::from(memo == Some(view))) + direct + outer
        };
        let owner = VarProxy::Obj(id);
        let views = self.vars_proxies.borrow();
        if counts.ambiguous_proxy_owners.contains(&id) {
            return views.iter().filter(|(_, proxy)| **proxy == owner)
                .map(|(&index, _)| view_count(Val { tag: 0x28, data: index })).sum();
        }
        memo.filter(|v| v.tag == 0x28 && views.get(&v.data) == Some(&owner)).map_or(0, view_count)
    }

    fn begin_soft_del(&self, id: u32, proc: usize) {
        // Only forwarding from the last DM implementation reaches the native
        // parent. A child calling another override cannot authorize disposal.
        let mut terminal = proc;
        loop {
            let class = self.proc_class.get(terminal).copied().unwrap_or(0xffff);
            let next = self.previous_proc.get(terminal).copied().flatten().or_else(|| {
                let parent = *self.class_parents.get(class as usize)?;
                (parent != 0xffff).then(|| self.class_method(parent as usize, "Del")).flatten()
            });
            let Some(parent) = next else { break };
            terminal = parent;
        }
        let mut counts = self.world.ref_counts.borrow_mut();
        counts.finalizing.insert(id);
        counts.soft_dels.insert(id, terminal);
    }

    fn frame_inventory(&self, f: &Frame, stack: &[Val], aug: Val, extra: Val) -> Option<HashSet<u64>> {
        drop(self.exec.active.try_borrow().ok()?);
        let mut roots = self.transient_roots()?;
        let mut protect = |v| { if counted::tracked(v) { roots.insert(key(v)); } };
        for_each_direct_value(f, stack, aug, &mut protect);
        for_each_frame_native_value(f, &mut protect);
        protect(extra);
        for trace in self.exec.trace.try_borrow().ok()?.iter() { protect(trace.aug_rhs); }
        with_frames(&self.exec, |frames| {
            for frame in frames {
                for_each_frame_value(frame, &mut protect);
                for_each_frame_native_value(frame, &mut protect);
            }
        });
        Some(roots)
    }

    fn run_released_finalizers(&self, f: &Frame, returned: Val) {
        let frame = f as *const Frame as usize;
        let released = {
            let mut releases = self.exec.released_locals.borrow_mut();
            if releases.last().is_none_or(|(origin, _)| *origin != frame) { return; }
            let first = releases.partition_point(|(origin, _)| *origin != frame);
            releases.split_off(first)
        };
        for (_, id) in released {
            let v = Val::object(id);
            let Some(class) = self.heap().class_of(id) else { continue };
            if !self.stored_zero(v) || !self.datum_can_finalize(id, class)
                || self.world.ref_counts.borrow().finalizing.contains(&id)
                || self.world.ref_counts.borrow().proxy_owners.contains(&id) { continue; }
            let Some(proc) = self.class_method(class as usize, "Del") else { continue };
            let Some(roots) = self.frame_inventory(f, &[], Val::null(), returned) else { return };
            if roots.contains(&key(v)) { continue; }
            self.begin_soft_del(id, proc);
            let suspended = self.exec.suspended.replace(false);
            let _ = self.call_frame(proc, Vec::new(), 0, v, f);
            self.exec.suspended.set(suspended);
            // Physical release is checked again at quiescence, including the
            // saved src of a Del that yielded and references it republished.
        }
    }

    /// A caller's hidden Rust operands existed before this call began. A list
    /// allocated since entry cannot be one of those operands. At the refcount
    /// opcode the interpreter supplies *this* call's complete operand stack.
    /// Release small, recent containers here so a Cut followed by refcount()
    /// can observe the removal before the next tick. Older IDs stay pending.
    fn collect_query_lists(&self, f: &Frame, stack: &[Val], aug: Val, target: Val) {
        if self.exec.current_frame.get() != f as *const Frame as usize { return; }
        // A nested builtin can retain a guard across DM re-entry. Check that
        // each store this path will edit is writable before scanning it.
        if !self.lists().can_mutate_storage()
            || self.contents.try_borrow().is_err() || self.vars_proxies.try_borrow().is_err()
        { return; }
        let end = self.dmlists.borrow().len() as u32;
        let first = self.exec.first_frame_list.get().max(end.saturating_sub(256));
        if first >= end { return; }
        let mut ids = Vec::new();
        {
            let mut counts = self.world.ref_counts.borrow_mut();
            if counts.query_checks_left == 0 { return; }
            let pending = counts.large.as_ref().unwrap();
            let lists = self.dmlists.borrow();
            let assoc = self.assoc.borrow();
            for id in (first..end).rev() {
                if pending.contains_list(id) && counts.list(id) == 0
                    && lists.get(id as usize).is_some_and(|items| items.len() <= 128 && items.contains(&target))
                    && assoc.get(id as usize).is_none_or(|a| a.len() <= 128)
                { ids.push(id); }
                if ids.len() >= counts.query_checks_left { break; }
            }
            counts.query_checks_left -= ids.len();
        }
        if ids.is_empty() { return; }
        let Some(roots) = self.frame_inventory(f, stack, aug, target) else { return };
        for id in ids {
            let v = Val { tag: 0x28, data: id };
            if !roots.contains(&key(v)) && self.stored_zero(v) && self.ordinary_list(id) {
                self.lists().kill(id);
            }
        }
    }

    pub(crate) fn collect_tick(&self) {
        let now = self.now.get();
        {
            let mut counts = self.world.ref_counts.borrow_mut();
            // Consume the opportunity even on an empty or deferred pass. The
            // host also pumps inside login processing, with detached results.
            if now == 0 || counts.collected_tick == Some(now) { return; }
            counts.collected_tick = Some(now);
            counts.query_checks_left = 256;
        }
        if !self.uses_tick_collector() { return; }
        let parent_requests = self.world.ref_counts.borrow().parent_deletes.len();
        if parent_requests == 0 && self.world.ref_counts.borrow().large.as_ref().is_none_or(|p| p.len == 0) { return; }
        let start = std::time::Instant::now();
        let Some(mut roots) = self.tick_roots() else { return };
        let mut retry = Vec::new();
        let mut frame = None;
        for i in 0..131072 {
            if i != 0 && i % 128 == 0 && start.elapsed() >= std::time::Duration::from_millis(7) { break; }
            if i < parent_requests {
                let id = self.world.ref_counts.borrow_mut().parent_deletes.pop_front().unwrap();
                let Some(class) = self.heap().class_of(id) else { continue };
                if roots.contains(&key(Val::object(id))) || !self.datum_can_finalize(id, class)
                    || self.vars_view_holds(id, &roots) {
                    self.world.ref_counts.borrow_mut().parent_deletes.push_back(id);
                } else {
                    // The native parent, like del(x), explicitly invalidates
                    // stored aliases. No active or parked user of src remains.
                    self.world.ref_counts.borrow_mut().finalizing.remove(&id);
                    self.forget_object(id);
                    self.heap().tombstone(id);
                }
                continue;
            }
            // Lists carry the outgoing references. Give them most of a slice
            // while allowing standalone datums to make progress every tick.
            let Some(v) = self.world.ref_counts.borrow_mut().large.as_mut().and_then(|p| p.pop(i % 16 == 0)) else { break };
            if !self.stored_zero(v) { continue; }
            if roots.contains(&key(v)) {
                retry.push(v);
                continue;
            }
            let id = v.data;
            if v.tag == 0x28 {
                if self.ordinary_list(id) {
                    self.lists().kill(id);
                } else {
                    let proxy = self.vars_proxies.borrow().get(&id).copied();
                    if let Some(VarProxy::Obj(owner)) = proxy
                        && !self.heap().exists(owner) && !self.world.ref_counts.borrow().is_pinned(id)
                    {
                        // The owner memo has been cleared. An external stored
                        // or transient alias was already ruled out above.
                        self.vars_proxies.borrow_mut().remove(&id);
                        let mut counts = self.world.ref_counts.borrow_mut();
                        counts.proxy_owners.remove(&owner);
                        counts.ambiguous_proxy_owners.remove(&owner);
                        drop(counts);
                        self.lists().kill(id);
                    }
                }
                continue;
            }
            let Some(class) = self.heap().class_of(id) else {
                self.world.ref_counts.borrow_mut().finalizing.remove(&id);
                continue;
            };
            // Atom, image, client and built-in handles have additional native
            // lifetime rules. Only ordinary DM datums use this disposal path.
            if !self.datum_can_finalize(id, class) { continue; }
            if self.vars_view_holds(id, &roots) { retry.push(v); continue; }
            if !self.world.ref_counts.borrow().finalizing.contains(&id)
                && let Some(proc) = self.class_method(class as usize, "Del")
            {
                self.begin_soft_del(id, proc);
                let f = frame.get_or_insert_with(|| self.standalone_frame(WORLD, 0));
                let suspended = self.exec.suspended.replace(false);
                let _ = self.call_frame(proc, Vec::new(), 0, v, f);
                self.exec.suspended.set(suspended);
                // The callback can acquire any other pending value, even in an
                // uncounted native slot, or park another continuation.
                let Some(fresh) = self.tick_roots() else { retry.push(v); break };
                roots = fresh;
                if !self.heap().exists(id) {
                    self.world.ref_counts.borrow_mut().finalizing.remove(&id);
                    continue;
                }
                if !self.stored_zero(v) || self.has_gc_tag(id) || roots.contains(&key(v))
                    || self.vars_view_holds(id, &roots) {
                    retry.push(v);
                    continue;
                }
            }
            if self.world.ref_counts.borrow().soft_dels.contains_key(&id) { continue; }
            self.world.ref_counts.borrow_mut().finalizing.remove(&id);
            self.forget_object(id);
            self.heap().tombstone(id);
        }
        let mut counts = self.world.ref_counts.borrow_mut();
        let pending = counts.large.as_mut().unwrap();
        for v in retry { pending.insert(v.tag, v.data); }
    }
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

    fn mob_has_key(&self, id: u32) -> bool {
        self.key_ids.iter().chain(self.ckey_ids.iter())
            .any(|&field| self.heap().own(id, field).is_some_and(|value| value.truthy()))
    }

    /// World vars, client config sets, active frames and sleeping tasks.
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
        for &value in self.world.initial_fields.values() {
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
        for id in self.world.ref_counts.borrow().keyed_mobs() {
            if self.heap().kind_of(id) == 0x08 && self.mob_has_key(id) {
                visit(Val::object(id));
            }
        }
        with_frames(&self.exec, |frames| {
            for frame in frames { for_each_frame_value(frame, &mut visit); }
        });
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
            seen_objects: vec![false; self.heap().arena_len() as usize],
            seen_lists: vec![false; self.dmlists.borrow().len()],
            work: Vec::new(),
        };
        // The map keeps its turfs and areas, and through their contents everything
        // placed on it; connected clients keep their mobs.
        self.heap().for_each(&mut |id, class| {
            let kind = self.class_tags_rc.get(class as usize);
            if is_tile(id) {
                if self.world.tiles.as_ref().is_some_and(|tiles| tiles.has_own(id))
                    || self.world.ref_counts.borrow().vars_memo(id).is_some()
                    || !self.contents.borrow().get(id).is_empty() { walk.work.push(Val::object(id)); }
            } else if matches!(kind, Some(0x0a | 0x0b)) || (kind == Some(&0x08) && self.mob_has_key(id)) || self.has_gc_tag(id) {
                walk.reach(Val::object(id));
            }
        });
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
        let mut count = u32::from(target.tag == 0x29 && self.has_gc_tag(target.data));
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

    /// Print every stored reference to `target`, with the holder's own table
    /// count. Diagnostic only (`RUSTYOND_REFCOUNT_HOLDERS=<id>`).
    fn debug_holders(&self, target: Val) {
        let heap = self.heap();
        let mut fields = Vec::new();
        let lists = self.dmlists.borrow();
        let assoc = self.assoc.borrow();
        let counts = self.world.ref_counts.borrow();
        heap.for_each(&mut |id, class| {
            heap.own_fields(id, &mut fields);
            for &(field, value) in &fields {
                if value.tag == target.tag && value.data == target.data {
                    let class = self.class_paths.get(class as usize).map_or("?", String::as_str);
                    let root = self.root_source(Val::object(id)).unwrap_or_else(|| "-".into());
                    eprintln!(
                        "[refcount-holder] object id={id} class={class} count={} field={} root={root}",
                        counts.object(id),
                        self.string_of(field)
                    );
                }
            }
        });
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
        if include_frame {
            for_each_frame_native_value(f, &mut visit);
        }
        with_frames(&self.exec, |frames| {
            for frame in frames {
                for_each_frame_native_value(frame, &mut visit);
            }
        });
        {
            for task in self.pending.borrow().iter() {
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
        self.regex_store.try_for_each_value(&mut visit)?;
        // Interned appearance values and animation snapshots are already in the
        // maintained table: appearance interning calls `track_add`, and an
        // animation step calls it when pushed and `track_remove` when released.
        // Their pinned overlay lists never enter the candidate queue.
        self.client_images.try_borrow().ok()?.for_each_value(&mut visit);
        self.lifecycle.try_hook_roots(&mut visit)?;
        super::animate::try_owner_roots(&mut visit)?;
        super::byondapi::try_native_roots(&mut visit)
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
            with_frames(&self.exec, |frames| {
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
        if let Some(set) = candidates {
            let native_start = stats.then(std::time::Instant::now);
            let complete = self.for_each_native_root_value(f, frame_roots, |value| {
                if set.contains(&key(value)) {
                    root_hits.insert(key(value));
                }
            });
            if complete.is_none() {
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
        // A nested caller can own operands which are not in its Frame.
        if self.uses_tick_collector() {
            if count_target {
                self.collect_query_lists(f, stack, aug, target);
                let (d, o, _) = self.scan_query_roots(f, stack, aug, target, None, frame_roots, extra_roots, true);
                *direct = d;
                *outer = o;
            } else {
                *direct = 0;
                *outer = 0;
            }
            report("awaiting tick");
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
            if origin != f as *const Frame as usize && frame_is_active(&self.exec, origin) {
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
                let Some(class) = self.heap().class_of(id) else { continue };
                let kind = self.class_tags_rc.get(class as usize).copied().unwrap_or(0x20);
                if self.world.ref_counts.borrow().is_collapsing(id)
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
        let (d, o, mut root_hits) =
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
                with_frames(&self.exec, |frames| {
                    for frame in frames {
                        if std::ptr::eq(*frame, f) {
                            continue;
                        }
                        for_each_frame_value_inner(frame, false, |value| walk.reach(value));
                    }
                });
            }
            self.for_each_root_value(|value| walk.reach(value));
            let _ = self.for_each_native_root_value(f, frame_roots, |value| walk.reach(value));
            // walk() already seeded every interned appearance.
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
            if !self.stored_zero(target) || (tag == 0x29 && self.has_gc_tag(id)) {
                continue;
            }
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
                let Some(class) = self.heap().class_of(id) else { continue };
                let kind = self.class_tags_rc.get(class as usize).copied().unwrap_or(0x20);
                if self.world.ref_counts.borrow().is_collapsing(id)
                    || kind == 0x0A
                    || kind == 0x0B
                    || self.class_is_client(class)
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
                    self.world.ref_counts.borrow_mut().finalizing.insert(id);
                    let suspended = self.exec.suspended.replace(false);
                    let result = self.call_frame(proc, Vec::new(), 0, Val::object(id), f);
                    self.exec.suspended.set(suspended);
                    let _ = result;
                    root_hits = self.scan_query_roots(f, stack, aug, target, Some(&candidate_keys),
                        frame_roots, extra_roots, false).2;
                }
                self.world.ref_counts.borrow_mut().end_collapse(id);
                if !self.heap().exists(id) {
                    self.world.ref_counts.borrow_mut().finalizing.remove(&id);
                    continue;
                }
                if !self.stored_zero(Val::object(id)) || self.has_gc_tag(id) || root_hits.contains(&key(Val::object(id))) {
                    counted::candidate(&self.world.ref_counts, Val::object(id));
                    continue;
                }
                self.world.ref_counts.borrow_mut().finalizing.remove(&id);
                self.forget_object(id);
                if stats {
                    SETTLE_KILLED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                self.heap().tombstone(id);
            }
        }
        report("done");
    }

    /// `refcount(target)` evaluated in frame `f` with operand stack `stack` (the
    /// argument already popped) and `aug` the frame's last augmented operand.
    pub(crate) fn refcount(&self, f: &Frame, stack: &[Val], aug: Val, target: Val) -> u32 {
        let counted = match target.tag {
            0x28 => target.data != u32::MAX,
            0x29 => !matches!(self.heap().kind_of(target.data), 0 | 0x0A),
            _ => false,
        };
        if !counted {
            return 0;
        }
        if target.tag == 0x29 && self.world.ref_counts.borrow().soft_dels.contains_key(&target.data) {
            return 0x7000_0000;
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
        let implicit = if target.tag == 0x29 {
            u32::from(self.has_gc_tag(target.data)) + self.vars_owner_refcount(f, stack, aug, target.data)
        } else { 0 };
        let total = local + outer + heap + implicit;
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
                        let class = self.heap().class_of(target.data)
                            .and_then(|class| self.class_paths.get(class as usize))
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
        if self.uses_tick_collector() {
            self.run_released_finalizers(f, returned);
            return;
        }
        self.world.ref_counts.borrow_mut().promote_deferred(f as *const Frame as usize);
        // Small worlds keep immediate proc-exit semantics.
        let threshold = exit_settle_threshold();
        if threshold == 0 {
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
    fn large_work_survives_deduplication_migration_and_a_partial_drain() {
        let mut counts = RefCounts::default();
        counts.add(Val::object(7));
        for id in 0..10_000 { counts.queue(0x28, id, 0); }
        counts.deferred.push((0x28, 10_001, 42));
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
