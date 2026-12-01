//! Runtime value, frame, object, and VM state types.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::bytecode::*;
use crate::format::MobVision;

#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) struct Val {
    pub(crate) tag: u8,
    pub(crate) data: u32,
}

pub(crate) use super::lists::Assoc;

pub(crate) const WORLD: Val = Val { tag: 0x0E, data: 0 };
pub(crate) const WORLD_CONTENTS: Val = Val { tag: 0x28, data: u32::MAX };
pub(crate) const CONSOLE_LOG: Val = Val { tag: 0x27, data: u32::MAX };
/// What dd.exe returns for a list-valued var read off a bare typepath: empty when
/// rendered, `length()` 0, but not null, not a list, and not a typepath. Indexing
/// and list procs on it are runtime errors. `data` is the DMB list-prototype id,
/// so two different list defaults compare unequal.
pub(crate) fn typepath_list_default(prototype: u32) -> Val {
    Val { tag: 0x3E, data: prototype }
}

pub(crate) fn is_typepath_list_default(v: Val) -> bool {
    v.tag == 0x3E
}

/// Debug switches read once at VM construction. Several of these used to be
/// checked with `std::env::var` from inside the bytecode loop, which is far too
/// expensive on Windows for a flag that almost never changes.
#[derive(Default)]
pub(crate) struct DebugFlags {
    pub(crate) mi: bool,
    pub(crate) new: bool,
    pub(crate) callext: bool,
    pub(crate) parent: bool,
    pub(crate) len: bool,
    pub(crate) stage: bool,
    pub(crate) isin: bool,
    pub(crate) assign: bool,
    pub(crate) dynamic: bool,
    pub(crate) sound: bool,
    pub(crate) mem_log: bool,
    pub(crate) profile: bool,
    pub(crate) profile_ops: bool,
}

impl DebugFlags {
    pub(crate) fn from_env() -> Self {
        let flag = |name: &str| std::env::var_os(name).is_some();
        let profile_procs = flag("RUSTYOND_PROFILE_PROCS");
        let profile = flag("RUSTYOND_PROFILE") || profile_procs;
        Self {
            mi: flag("DM_DEBUG_MI"),
            new: flag("DM_DEBUG_NEW"),
            callext: flag("DM_DEBUG_CALLEXT"),
            parent: flag("DM_DEBUG_PARENT"),
            len: flag("DM_DEBUG_LEN"),
            stage: flag("DM_DEBUG_STAGE"),
            isin: flag("DM_DEBUG_ISIN"),
            assign: flag("DM_DEBUG_ASSIGN"),
            dynamic: flag("DM_DEBUG_DYN"),
            sound: flag("DM_DEBUG_SOUND"),
            mem_log: flag("RUSTYOND_MEM_LOG"),
            profile,
            // `RUSTYOND_PROFILE_PROCS` measures proc inclusive/self and actions only;
            // the per-opcode timer is opt-in through RUSTYOND_PROFILE or explicitly.
            profile_ops: flag("RUSTYOND_PROFILE_OPS")
                || (flag("RUSTYOND_PROFILE") && !profile_procs),
        }
    }
}

/// A visual/map change the network scene must apply without rebuilding the
/// whole VM snapshot. Only high-level facts are recorded; appearance bodies and
/// client-specific deltas are built later on the single VM/net thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MapMutation {
    /// A potentially visible atom was instantiated.
    Created(u32),
    /// A potentially visible atom was destroyed.
    Deleted(u32),
    /// A movable changed container/turf. `from` is `None` for initial placement.
    Moved { id: u32, from: Option<u32>, to: Option<u32> },
    /// A visual var (icon, color, dir, ...) changed on an atom.
    Visual(u32),
    /// `world.maxx`/`maxy`/`maxz` changed.
    WorldResized,
}

/// Dedupe key for the map journal: the mutation kind and the atom it names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum MutationKey {
    Created(u32),
    Deleted(u32),
    Moved(u32),
    Visual(u32),
    WorldResized,
}

impl MutationKey {
    fn of(mutation: &MapMutation) -> Self {
        match *mutation {
            MapMutation::Created(id) => Self::Created(id),
            MapMutation::Deleted(id) => Self::Deleted(id),
            MapMutation::Moved { id, .. } => Self::Moved(id),
            MapMutation::Visual(id) => Self::Visual(id),
            MapMutation::WorldResized => Self::WorldResized,
        }
    }
}

/// Unique id for a world instance. Filter caches keyed by object/list id must be
/// dropped when a new world reuses those ids in the same process.
static NEXT_FILTER_EPOCH: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_filter_epoch() -> u64 {
    NEXT_FILTER_EPOCH.fetch_add(1, Ordering::Relaxed)
}

/// One monotonic order for VM effects that the network layer sends as separate
/// message types. `animate()` calls and `client.images` changes both take an id
/// here, so the net loop can put an old image's `0x00f0` before a new image's
/// `0x0033` even though they travel through different queues.
static NEXT_VM_ORDER: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_vm_order() -> u64 {
    let order = NEXT_VM_ORDER.fetch_add(1, Ordering::Relaxed);
    if order == 0 { NEXT_VM_ORDER.fetch_add(1, Ordering::Relaxed) } else { order }
}

/// BYOND treats ordinary timers more than half a second late as backlogged.
/// This is independent of `world.tick_usage`, which is instantaneous elapsed
/// time in the current tick and may legitimately exceed 100.
pub(crate) const TIMER_BACKLOG_LATENESS: Duration = Duration::from_millis(500);

pub(crate) fn timer_backlogged(now: Instant, due: Instant) -> bool {
    now.saturating_duration_since(due) > TIMER_BACKLOG_LATENESS
}

pub(crate) struct WorldState {
    pub(crate) region_profile: Option<Box<super::region_profile::RegionProfile>>,
    pub(crate) grid: RefCell<MapGrid>,
    /// VM-owned journal drained by the net layer after each VM quiescence.
    pub(crate) mutations: RefCell<Vec<MapMutation>>,
    /// Journal position of each recorded (kind, atom), for O(1) dedupe.
    pub(crate) mutation_index: RefCell<HashMap<MutationKey, usize>>,
    /// Set by the serve loop; nothing is recorded until something drains it.
    pub(crate) journal_enabled: Cell<bool>,
    pub(crate) time: Cell<f64>,
    /// Native active clock is one saved tick ahead between main-tick passes.
    pub(crate) animation_clock_gap: Cell<f64>,
    pub(crate) tick_lag: Cell<f32>,
    /// Wall-clock start of the current tick. `world.tick_usage` is elapsed time
    /// from here, as in dd.exe; it is not the backlog gate used by `sleep(-1)`.
    pub(crate) tick_started: Cell<Instant>,
    /// When the current server tick was due. dd.exe's `TimeLib::Backlogged` is a
    /// fresh timer-lateness probe: ordinary timers more than 500 ms overdue make
    /// `sleep(-1)` park. Rustyond has no global timer list, so the tick deadline
    /// is the representative timer. Kept separate from `tick_usage`.
    pub(crate) tick_deadline: Cell<Instant>,
    pub(crate) log: Cell<Val>,
    pub(crate) fields: HashMap<u32, Val>,
    pub(crate) dynamic_fields: RefCell<HashMap<u32, Val>>,
    pub(crate) time_id: u32,
    pub(crate) timeofday_id: u32,
    pub(crate) realtime_id: u32,
    pub(crate) tick_lag_id: u32,
    pub(crate) tick_usage_id: u32,
    pub(crate) fps_id: u32,
    pub(crate) log_id: u32,
    pub(crate) maxx_id: u32,
    pub(crate) maxy_id: u32,
    pub(crate) maxz_id: u32,
    pub(crate) default_turf: u32,
    pub(crate) default_area: u32,
    /// World defaults read from the DMB tail. These drive `0x00c8` and the
    /// camera projection in `0x0007`/`0x0008`.
    pub(crate) tile_w: u16,
    pub(crate) tile_h: u16,
    pub(crate) map_format: u16,
    /// Next creation sequence number for freshly instantiated atoms. DMB map
    /// cells consume the first numbers during load; replacing a turf with
    /// `new /turf/...` allocates a new number even though it reuses the slot.
    /// The wire layer needs this order to match stock appearance ids.
    pub(crate) next_object_creation: Cell<u32>,
    /// Distinguishes worlds that reuse object and list ids in one process.
    pub(crate) filter_epoch: Cell<u64>,
    /// dd.exe's per-object "dir set" appearance bit (runtime/appearance.rs).
    pub(crate) dir_set: super::appearance::DirSet,
    /// Lists killed with their owner (`runtime/lists.rs`).
    pub(crate) dead_lists: RefCell<Vec<u64>>,
    /// `/list`s whose vector is exactly their assoc keys in insertion order, so a
    /// new assoc key cannot already be an item and needs no linear membership scan.
    pub(crate) assoc_only: RefCell<std::collections::HashSet<u32>>,
    /// Datum ids lent to icons for their refs (`runtime/textref.rs`).
    pub(crate) lent_ids: super::textref::LentIds,
    /// Every DMB string id spelling `tag`, filled on the first tag lookup so a
    /// `tag` write can invalidate the cache without another string-table scan.
    pub(crate) tag_ids: std::cell::OnceCell<Vec<u32>>,
    /// Tag text -> object id, filled by `locate_by_tag`. Entries are validated
    /// on every hit, and tag writes remove the old and new tag keys, so
    /// duplicate tags fall back to the same ordered scan as before.
    pub(crate) tag_cache: RefCell<HashMap<String, u32>>,
    /// Maintained DM reference counts for objects and lists.
    pub(crate) ref_counts: RefCell<super::refcount::RefCounts>,
    /// Loop budget and `world.cpu`/`map_cpu` (`runtime/ticker.rs`).
    pub(crate) ticker: TickerWorld,
}

/// The tick loop's world state. `Default` is a world with dd.exe's loop
/// checks on and no `cpu`/`map_cpu` var ids.
pub(crate) struct TickerWorld {
    /// Back-jumps a non-background frame may take before dd.exe's "Infinite
    /// loop suspected" switch: `LOOP_BUDGET`, or `u32::MAX` when the DMB was
    /// compiled with `loop_checks = 0` (world header flag bit 1).
    pub(crate) loop_budget: u32,
    /// `world.cpu` and `world.map_cpu`, measured by the serve loop over the
    /// last tick period.
    pub(crate) cpu: Cell<f32>,
    pub(crate) map_cpu: Cell<f32>,
    pub(crate) cpu_id: u32,
    pub(crate) map_cpu_id: u32,
}

impl Default for TickerWorld {
    fn default() -> Self {
        Self {
            loop_budget: LOOP_BUDGET,
            cpu: Cell::new(0.0),
            map_cpu: Cell::new(0.0),
            cpu_id: u32::MAX,
            map_cpu_id: u32::MAX,
        }
    }
}

/// dd.exe's per-frame loop budget: 0x100000 back-jumps (measured: a spinning
/// `for` loop parks after 1048575 increments).
pub(crate) const LOOP_BUDGET: u32 = 0x10_0000;

/// A frame's loop slice. A background frame gets 10 back-jumps at a time and
/// keeps refilling them until 50 ms of wall time have passed, then parks.
/// `Default` is a fresh foreground frame under dd.exe's default budget.
#[derive(Clone, Copy)]
pub(crate) struct LoopSlice {
    pub(crate) left: u32,
    pub(crate) background: bool,
    pub(crate) deadline: Option<Instant>,
    /// The tick in which this frame last parked on its loop budget. A frame
    /// parks for the same tick once; a second park in that tick waits for
    /// the next one, so a never-ending background loop cannot hold the tick.
    pub(crate) parked_tick: Option<u64>,
}

impl Default for LoopSlice {
    fn default() -> Self {
        Self::new(false, LOOP_BUDGET)
    }
}

impl LoopSlice {
    pub(crate) const BACKGROUND_SLICE: u32 = 10;
    pub(crate) const BACKGROUND_TIME: std::time::Duration = std::time::Duration::from_millis(50);

    pub(crate) fn new(background: bool, budget: u32) -> Self {
        if background {
            Self::background_now()
        } else {
            Self { left: budget, background: false, deadline: None, parked_tick: None }
        }
    }

    /// A fresh background slice, as when a background frame starts.
    pub(crate) fn background_now() -> Self {
        Self {
            left: Self::BACKGROUND_SLICE,
            background: true,
            deadline: Some(Instant::now() + Self::BACKGROUND_TIME),
            parked_tick: None,
        }
    }

    /// A background frame resuming: a fresh slice and deadline, keeping the
    /// tick it last parked in.
    pub(crate) fn resumed(self) -> Self {
        Self { parked_tick: self.parked_tick, ..Self::background_now() }
    }
}

pub(crate) struct MapGrid {
    pub(crate) dimensions: (i32, i32, i32),
    pub(crate) turfs: Vec<u32>,
    pub(crate) positions: HashMap<u32, (i32, i32, i32)>,
}

impl WorldState {
    pub(crate) fn note_mutation(&self, mutation: MapMutation) {
        // Only the serve loop drains the journal. A headless boot or round has no
        // consumer, and recording there would grow without bound.
        if !self.journal_enabled.get() {
            return;
        }
        let mut mutations = self.mutations.borrow_mut();
        let mut index = self.mutation_index.borrow_mut();
        if mutation == MapMutation::WorldResized {
            // The consumer reads final VM coordinates. Rebase its scene before
            // any cell is addressed, keeping the other events in their order.
            // One resize covers even several dimension changes in this window.
            if mutations.first() != Some(&MapMutation::WorldResized) {
                mutations.insert(0, mutation);
            }
            // A later change must get a new slot on this side of the resize.
            index.clear();
            return;
        }
        // The net layer took the journal since the last event: the index is stale.
        if mutations.is_empty() {
            index.clear();
        }
        // A tick can touch the same atom many times while a proc initialises it.
        // One entry per (kind, atom) is enough, since spatial state is read live
        // when the net layer drains the journal, and duplicate bodies would
        // desync ids. Moves coalesce to the first origin and the latest
        // destination, so `A->B, B->A, A->B` drains as `A->B`, not as a move
        // back to A.
        let key = MutationKey::of(&mutation);
        if let Some(&slot) = index.get(&key) {
            if let (
                Some(MapMutation::Moved { to: old_to, .. }),
                MapMutation::Moved { to, .. },
            ) = (mutations.get_mut(slot), mutation)
            {
                *old_to = to;
            }
            return;
        }
        index.insert(key, mutations.len());
        mutations.push(mutation);
    }

    /// Start recording map mutations for the net layer, discarding anything
    /// noted before (the caller's snapshot already reflects it).
    pub(crate) fn enable_journal(&self) {
        self.journal_enabled.set(true);
        self.mutations.borrow_mut().clear();
        self.mutation_index.borrow_mut().clear();
    }

    /// BYOND's `world.timeofday`: deciseconds since 00:00 GMT, with decisecond
    /// resolution (dd.exe: its hour is the GMT hour, tests/probes_diff/builtinwrites
    /// T16/T19). TG uses it for `REALTIMEOFDAY` (ban caches, cooldowns), so a
    /// constant zero makes those wait loops never expire.
    fn realtimeofday() -> f32 {
        let millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            % 86_400_000;
        (millis / 100) as f32
    }

    /// BYOND's `world.realtime`: deciseconds since 00:00:00 GMT, 2000-01-01 (the
    /// BYOND era). As in dd.exe it is a float, so it is only accurate to a few
    /// seconds.
    fn realtime() -> f32 {
        const BYOND_EPOCH_UNIX: u64 = 946_684_800;
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64()
            - BYOND_EPOCH_UNIX as f64;
        (secs * 10.0) as f32
    }

    /// The serve loop advances the tick deadline each tick; headless modes get
    /// one from `advance_tick`. A future or mildly overdue deadline is not a
    /// backlog, even when `world.tick_usage` has passed 100.
    pub(crate) fn set_tick_deadline(&self, deadline: Instant) {
        self.tick_deadline.set(deadline);
    }

    pub(crate) fn backlogged(&self) -> bool {
        timer_backlogged(Instant::now(), self.tick_deadline.get())
    }

    pub(crate) fn get(&self, id: u32) -> Val {
        match id {
            id if id == self.realtime_id => Val::num(Self::realtime()),
            id if id == self.time_id => Val::num(self.time.get() as f32),
            id if id == self.timeofday_id => Val::num(Self::realtimeofday()),
            id if id == self.tick_lag_id => Val::num(self.tick_lag.get()),
            id if id == self.tick_usage_id => {
                // BYOND reports the fraction of this tick already spent as a
                // percentage. `Master.current_ticklimit` is compared against it
                // by TICK_CHECK/CHECK_TICK; a constant zero keeps long DM init
                // loops from ever sleeping, so ticks never advance.
                let lag_ms = (self.tick_lag.get() as f64 * 100.0).max(1.0);
                let elapsed = self.tick_started.get().elapsed().as_secs_f64() * 1000.0;
                // BYOND lets this exceed 100 when a tick overruns. TG's MC
                // doubles its limit during init (~196%), so clamping here would
                // make every TICK_CHECK in subsystem init never sleep.
                Val::num((elapsed / lag_ms * 100.0) as f32)
            }
            id if id == self.fps_id => Val::num(10.0 / self.tick_lag.get()),
            id if id == self.ticker.cpu_id => Val::num(self.ticker.cpu.get()),
            id if id == self.ticker.map_cpu_id => Val::num(self.ticker.map_cpu.get()),
            id if id == self.log_id => self.log.get(),
            id if id == self.maxz_id => Val::num(self.grid.borrow().dimensions.2 as f32),
            _ => self
                .dynamic_fields
                .borrow()
                .get(&id)
                .copied()
                .or_else(|| self.fields.get(&id).copied())
                .unwrap_or_else(Val::null),
        }
    }

    pub(crate) fn set(&self, id: u32, val: Val) {
        if id == self.log_id {
            self.log.set(if val.tag == 0x27 { val } else { CONSOLE_LOG });
        } else if (id == self.tick_lag_id || id == self.fps_id) && val.as_f32() == 0.0 {
            // Zero means the default rate (dd.exe: `tick_lag = 0` reads back 1).
            self.tick_lag.set(1.0);
        } else if val.as_f32().is_finite() && val.as_f32() > 0.0 {
            if id == self.tick_lag_id {
                self.tick_lag.set(val.as_f32());
            } else if id == self.fps_id {
                self.tick_lag.set(10.0 / val.as_f32());
            }
        }
        // Most world vars are ordinary fields. Keeping writes here makes
        // runtime expansion of `world.maxx/maxy` visible to snapshots and to
        // DM reads through `world`, `.vars`, etc. Special vars above override
        // their stored value in `get`.
        self.dynamic_fields.borrow_mut().insert(id, val);
    }
}

impl Val {
    pub(crate) fn null() -> Self {
        Val { tag: 0, data: 0 }
    }
    pub(crate) fn object(id: u32) -> Self {
        Val { tag: 0x29, data: id }
    }
    pub(crate) fn num(v: f32) -> Self {
        Val { tag: 0x2A, data: v.to_bits() }
    }
    pub(crate) fn as_f32(&self) -> f32 {
        if self.tag == 0x2A {
            f32::from_bits(self.data)
        } else {
            0.0
        }
    }
    pub(crate) fn truthy(&self) -> bool {
        match self.tag {
            0x00 => false,
            0x2A => {
                let v = self.as_f32();
                !(v == 0.0) // NaN is true
            }
            _ => true,
        }
    }
}

#[derive(Clone)]
pub(crate) enum Var {
    Arg(usize),
    Args,
    Local(usize),
    Src,
    Usr,
    Caller,
    Callee,
    Dot,
    Cache,
    CacheKey,
    CacheIndex,
    World,
    Null,
    Field(u32),
    StaticProc(u32),
    DynamicProc(u32),
    Initial(Box<Var>),
    IsSaved(Box<Var>),
    Global(usize),
    SetCache(Box<Var>, Box<Var>),
    Other,
}

#[derive(Clone)]
pub(crate) struct IterState {
    pub(crate) items: Vec<Val>,
    pub(crate) index: usize,
    pub(crate) kind: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum VarProxy {
    Global,
    World,
    Obj(u32),
}

pub(crate) const VEC_TAG: u8 = 0x2b;
/// A compiled prototype reference, distinct from the VM's live object handles.
pub(crate) const PROTOTYPE_TAG: u8 = 0x73;
/// The typepath values dm.exe pushes for `/list`, `/alist` and `/vector`.
pub(crate) const LIST_TYPE: Val = Val { tag: 0x28, data: 0 };
pub(crate) const ALIST_TYPE: Val = Val { tag: 0x59, data: 10 };
pub(crate) const VECTOR_TYPE: Val = Val { tag: 0x59, data: 12 };

pub(crate) struct GlobalVars {
    pub(crate) entries: Vec<(u32, usize, u32)>,
    pub(crate) list: Cell<Option<u32>>,
}

#[derive(Clone, Copy)]
pub(crate) struct Vector {
    pub(crate) dim: u8,
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) z: f32,
}

#[derive(Clone)]
pub(crate) struct Frame {
    pub(crate) detached_spawn: bool,
    pub(crate) proc_index: usize,
    pub(crate) proc_ref: RefCell<Option<Rc<super::proc_refs::ProcRef>>>,
    pub(crate) world: Rc<WorldState>,
    pub(crate) args: Vec<Val>,
    pub(crate) args_list: Cell<Option<u32>>,
    pub(crate) locals: Vec<Val>,
    pub(crate) src: Val,
    pub(crate) usr: Val,
    pub(crate) dot: Val,
    pub(crate) cache: Cell<Val>,
    pub(crate) cache_key: Cell<Val>,
    pub(crate) contents: Rc<RefCell<ContentsIndex>>,
    pub(crate) flag: bool,
    pub(crate) globals: Rc<RefCell<Vec<Val>>>,
    pub(crate) global_vars: Rc<GlobalVars>,
    pub(crate) objects: Rc<RefCell<Vec<ObjSlot>>>,
    pub(crate) dmlists: Rc<RefCell<Vec<Vec<Val>>>>,
    pub(crate) assoc: Rc<RefCell<Vec<Assoc>>>,
    pub(crate) class_defaults: Rc<Vec<Vec<(u32, Val)>>>,
    /// Field ids whose class default is a DMB list (tag 0x3E). A bare typepath
    /// read must return a non-list sentinel, not the first element.
    pub(crate) class_list_defaults: Rc<Vec<Vec<(u32, u32)>>>,
    pub(crate) strings: Rc<Vec<String>>,
    pub(crate) dyn_strings: Rc<RefCell<Vec<String>>>,
    pub(crate) intern: Rc<RefCell<HashMap<String, u32>>>,
    pub(crate) key_ids: Rc<Vec<u32>>,
    pub(crate) ckey_ids: Rc<Vec<u32>>,
    pub(crate) iters: Vec<IterState>,
    pub(crate) saved_iters: Vec<IterState>,
    /// Interned string id of `len`, the only built-in var a list carries.
    pub(crate) len_id: u32,
    pub(crate) parents: Rc<Vec<u32>>,
    pub(crate) class_tags: Rc<Vec<u8>>,
    pub(crate) parent_type_id: u32,
    pub(crate) contents_id: u32,
    pub(crate) x_id: u32,
    pub(crate) y_id: u32,
    pub(crate) z_id: u32,
    pub(crate) size_id: u32,
    pub(crate) vectors: Rc<RefCell<Vec<Vector>>>,
    pub(crate) loc_id_spatial: u32,
    pub(crate) vars_id: u32,
    pub(crate) class_var_order: Rc<Vec<Vec<u32>>>,
    pub(crate) builtin_var_ids: Rc<HashMap<u8, Vec<u32>>>,
    pub(crate) world_var_ids: Rc<Vec<u32>>,
    pub(crate) vars_proxies: Rc<RefCell<HashMap<u32, VarProxy>>>,
    pub(crate) alist_ids: Rc<RefCell<std::collections::HashSet<u32>>>,
    /// Open `try` blocks in this frame, innermost last.
    pub(crate) tries: Vec<TryFrame>,
    /// Last `DbgFile` string id executed (`errors::NO_FILE` before any) and `DbgLine`.
    pub(crate) dbg_file: u32,
    pub(crate) dbg_line: u32,
    /// Loop budget (`set background`, `world.loop_checks`).
    pub(crate) loop_slice: LoopSlice,
}

/// One open `try`: `Try` sits at `start`, its catch block begins at `catch_pc`, and a
/// throw truncates the operand stack back to `depth` before pushing the caught value.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TryFrame {
    pub(crate) start: usize,
    pub(crate) catch_pc: usize,
    pub(crate) depth: usize,
}

pub(crate) fn decode_var(words: &[u32], i: &mut usize) -> Var {
    let w = *words.get(*i).unwrap_or(&0);
    if !is_access_modifier(w) {
        *i += 1;
        return Var::Field(w & !0x1000_0000);
    }
    *i += 1;
    match w {
        AM_ARG => {
            let n = *words.get(*i).unwrap_or(&0) as usize;
            *i += 1;
            Var::Arg(n)
        }
        AM_LOCAL => {
            let n = *words.get(*i).unwrap_or(&0) as usize;
            *i += 1;
            Var::Local(n)
        }
        AM_GLOBAL => {
            let id = *words.get(*i).unwrap_or(&0) as usize;
            *i += 1;
            Var::Global(id)
        }
        AM_SRC => Var::Src,
        AM_ARGS => Var::Args,
        AM_USR => Var::Usr,
        AM_CALLER => Var::Caller,
        AM_CALLEE => Var::Callee,
        AM_DOT => Var::Dot,
        AM_CACHE => Var::Cache,
        AM_CACHE_KEY => Var::CacheKey,
        AM_CACHE_INDEX => Var::CacheIndex,
        AM_WORLD => Var::World,
        AM_NULL => Var::Null,
        AM_SET_CACHE => {
            let a = decode_var(words, i);
            let b = decode_var(words, i);
            Var::SetCache(Box::new(a), Box::new(b))
        }
        AM_INITIAL => {
            let inner = decode_var(words, i);
            Var::Initial(Box::new(inner))
        }
        AM_IS_SAVED => Var::IsSaved(Box::new(decode_var(words, i))),
        AM_PTR_REF | AM_PTR_DEREF => {
            let _inner = decode_var(words, i);
            Var::Other
        }
        AM_STATIC_PROC | AM_STATIC_VERB => {
            let id = *words.get(*i).unwrap_or(&0);
            *i += 1;
            Var::StaticProc(id)
        }
        AM_DYNAMIC_PROC | AM_DYNAMIC_VERB => {
            let id = *words.get(*i).unwrap_or(&0);
            *i += 1;
            Var::DynamicProc(id)
        }
        _ => Var::Other,
    }
}

pub(crate) fn field_target(f: &Frame) -> Option<usize> {
    if f.cache.get().tag == 0x29 {
        Some(f.cache.get().data as usize)
    } else if f.src.tag == 0x29 {
        Some(f.src.data as usize)
    } else {
        None
    }
}


pub(crate) fn object_loc(f: &Frame, id: u32) -> Option<u32> {
    let objects = f.objects.borrow();
    let loc = objects.get(id as usize)?.fields.get(&f.loc_id_spatial)?;
    (loc.tag == 0x29).then_some(loc.data)
}

/// Record a runtime `dir` write for dd.exe's "dir set" appearance bit.
pub(crate) fn note_dir_write(f: &Frame, object: u32, old: Option<Val>, new: Val) {
    let Some(class_id) = f.objects.borrow().get(object as usize).map(|slot| slot.class_id) else { return };
    let tag = f.class_tags.get(class_id as usize).copied().unwrap_or(0);
    f.world.dir_set.note_write(object, class_id, tag, old, new);
}

pub(crate) fn object_tag(f: &Frame, id: u32) -> u8 {
    let objects = f.objects.borrow();
    objects
        .get(id as usize)
        .and_then(|slot| f.class_tags.get(slot.class_id as usize))
        .copied()
        .unwrap_or(0)
}

/// A class default, with the raw DMB type tag resolved to the runtime atom tag.
/// `class_defaults` rows are built sorted by field id, so this is O(log n).
pub(crate) fn class_default_value(
    defaults: &[Vec<(u32, Val)>],
    class_tags: &[u8],
    class_id: u32,
    field: u32,
) -> Option<Val> {
    let row = defaults.get(class_id as usize)?;
    let index = row.binary_search_by_key(&field, |(id, _)| *id).ok()?;
    let mut out = row[index].1;
    if out.tag == 0x3E {
        if let Some(&tag) = class_tags.get(out.data as usize) {
            out.tag = tag;
        }
    }
    Some(out)
}

/// True when a class default was a DMB list (tag 0x3E). Instances get the real
/// list from their initializer; bare typepaths and `initial()` do not.
pub(crate) fn class_list_default(f: &Frame, class_id: u32, field: u32) -> Option<Val> {
    let fields = f.class_list_defaults.get(class_id as usize)?;
    let index = fields.binary_search_by_key(&field, |(id, _)| *id).ok()?;
    Some(typepath_list_default(fields[index].1))
}

/// Own field first, then inherited class default. A null own field is returned
/// as-is: BYOND treats an explicit null as a value, not as "unset".
pub(crate) fn object_field_from(
    slot: &ObjSlot,
    field: u32,
    defaults: &[Vec<(u32, Val)>],
    class_tags: &[u8],
) -> Option<Val> {
    slot.fields.get(&field).copied()
        .or_else(|| class_default_value(defaults, class_tags, slot.class_id, field))
}

pub(crate) fn object_field(f: &Frame, slot: &ObjSlot, field: u32) -> Option<Val> {
    object_field_from(slot, field, f.class_defaults.as_slice(), f.class_tags.as_slice())
}

fn frame_string(f: &Frame, id: u32) -> String {
    if let Some(text) = f.strings.get(id as usize) {
        return text.clone();
    }
    let base = f.strings.len() as u32;
    if id >= base
        && let Some(text) = f.dyn_strings.borrow().get((id - base) as usize)
    {
        return text.clone();
    }
    String::new()
}

fn cell_rank(dimensions: (i32, i32, i32), coords: (i32, i32, i32)) -> usize {
    let (w, h, _) = dimensions;
    if w <= 0 || h <= 0 { return usize::MAX; }
    let (x, y, z) = (coords.0 - 1, coords.1 - 1, coords.2 - 1);
    if x < 0 || y < 0 || z < 0 { return usize::MAX; }
    (z as usize * h as usize + y as usize) * w as usize + x as usize
}

pub(crate) fn set_loc(f: &Frame, id: u32, loc: Val) {
    let loc = if loc.tag == 0x29 && matches!(object_tag(f, loc.data), 0x08..=0x0b) {
        loc
    } else {
        Val::null()
    };
    if loc.tag == 0x29 {
        let mut ancestor = Some(loc.data);
        while let Some(next) = ancestor {
            if next == id {
                return;
            }
            if !matches!(object_tag(f, next), 0x08 | 0x09) {
                break;
            }
            ancestor = object_loc(f, next);
        }
    }
    let previous = object_loc(f, id);
    if let Some(p) = &f.world.region_profile {
        p.object(f, Val::object(id), true, "move");
        if let Some(old) = previous { p.object(f, Val::object(old), true, "move-from"); }
        p.object(f, loc, true, "move-to");
    }
    let previous_data = previous;
    let next_data = (loc.tag == 0x29).then_some(loc.data);
    let is_turf = matches!(object_tag(f, id), 0x0A);
    let previous_area = previous.filter(|&id| matches!(object_tag(f, id), 0x0B));
    let next_area = (loc.tag == 0x29 && matches!(object_tag(f, loc.data), 0x0B))
        .then_some(loc.data);
    {
        let mut objects = f.objects.borrow_mut();
        if let Some(slot) = objects.get_mut(id as usize) {
            if is_turf {
                slot.fields.insert_untracked(f.loc_id_spatial, loc);
            } else {
                slot.fields.insert(f.loc_id_spatial, loc);
            }
            let mut contents = f.contents.borrow_mut();
            if let Some(previous) = previous {
                contents.remove(previous, id);
            }
            if let Some(next) = next_data {
                contents.insert(next, id);
            }
            if previous_data != next_data {
                if previous_data.is_some() {
                    super::refcount::track_remove(Val::object(id));
                }
                if next_data.is_some() {
                    super::refcount::track_add(Val::object(id));
                }
            }
        }
    }
    if is_turf && previous_data != next_data {
        f.world.note_mutation(MapMutation::Visual(id));
        let coords = f.world.grid.borrow().positions.get(&id).copied();
        if let Some(coords) = coords {
            let mut grid = f.world.grid.borrow_mut();
            // A turf leaving an area invalidates that area's cached first turf;
            // the next x/y/z read recomputes it from the grid. A turf joining
            // an area becomes its first turf if it is earlier in cell order.
            if let Some(area) = previous_area {
                if grid.positions.get(&area) == Some(&coords) {
                    grid.positions.remove(&area);
                }
            }
            if let Some(area) = next_area {
                let replace = grid.positions.get(&area).copied().is_none_or(|old| {
                    cell_rank(grid.dimensions, coords) < cell_rank(grid.dimensions, old)
                });
                if replace {
                    grid.positions.insert(area, coords);
                }
            }
        }
    }
    if previous_data != next_data && matches!(object_tag(f, id), 0x08 | 0x09) {
        f.world.note_mutation(MapMutation::Moved {
            id,
            from: previous_data,
            to: next_data,
        });
    }
}

/// Whether this class is `/client` or a subtype, including the invented class used
/// when a DMB never declares `/client`.
fn frame_class_is_client(f: &Frame, cid: usize) -> bool {
    cid == BUILTIN_CLIENT_CLASS as usize || f.world.dir_set.is_client_class(cid as u32)
}

/// The `builtin_var_ids` key for this class. Clients need their own entry even
/// though their object tag is the generic datum tag.
fn builtin_var_tag(f: &Frame, cid: usize) -> u8 {
    if frame_class_is_client(f, cid) {
        CLIENT_BUILTIN_VARS_TAG
    } else {
        f.class_tags.get(cid).copied().unwrap_or(0x20)
    }
}

/// BYOND `.vars` returns a *live* associative list of the object's variables:
/// declared vars in declaration order, then the built-in vars for the class's
/// object-tree type. Reads/writes through the list alias the object's vars.
pub(crate) fn make_global_vars(f: &Frame) -> Val {
    let id = f.global_vars.list.get().unwrap_or_else(|| {
        let keys = f.global_vars.entries.iter().map(|&(name, _, _)| Val { tag: 0x06, data: name }).collect();
        let id = f.push_list(keys);
        f.vars_proxies.borrow_mut().insert(id, VarProxy::Global);
        f.global_vars.list.set(Some(id));
        // `global.vars` is an engine-owned view with no DM slot to take its
        // last reference away.
        super::refcount::pin_list(id);
        id
    });
    Val { tag: 0x28, data: id }
}

pub(crate) fn make_vars_list(f: &Frame) -> Val {
    make_vars_list_with(f, &[], true)
}

/// `make_vars_list` with `prefix` listed first (a built-in datum's own vars) and,
/// when `class_vars` is false, without the class's declared vars (/savefile).
pub(crate) fn make_vars_list_with(f: &Frame, prefix: &[u32], class_vars: bool) -> Val {
    let cache = f.cache.get();
    // A typepath has no vars list (dd.exe: `P.vars.len` is "Cannot read null.len").
    if matches!(cache.tag, 0x08 | 0x09 | 0x0A | 0x0B | 0x20) {
        return Val::null();
    }
    let (proxy, cid) = if cache == WORLD || (cache.tag != 0x29 && f.src == WORLD) {
        (VarProxy::World, None)
    } else {
        let oid = if cache.tag == 0x29 {
            cache.data
        } else if f.src.tag == 0x29 {
            f.src.data
        } else {
            return Val::null();
        };
        let cid = match f.objects.borrow().get(oid as usize) {
            Some(slot) => slot.class_id as usize,
            None => return Val::null(),
        };
        (VarProxy::Obj(oid), Some(cid))
    };
    // Every read hands out the same list (`D.vars["vars"] == D.vars`, OpenDream
    // List/vars_list). The proxy id is kept in the owner's own `vars` slot.
    let memo = match proxy {
        VarProxy::Global => return make_global_vars(f),
        VarProxy::World => f.world.dynamic_fields.borrow().get(&f.vars_id).copied(),
        VarProxy::Obj(oid) => f.objects.borrow().get(oid as usize).and_then(|slot| slot.fields.get(&f.vars_id).copied()),
    };
    if let Some(memo) = memo.filter(|v| v.tag == 0x28)
        && f.vars_proxies.borrow().get(&memo.data) == Some(&proxy)
    {
        return memo;
    }
    let mut keys: Vec<Val> = Vec::new();
    let mut seen: std::collections::HashSet<u32> = std::collections::HashSet::new();
    match proxy {
        VarProxy::Global => unreachable!(),
        VarProxy::World => {
            for id in f.world_var_ids.iter() {
                if seen.insert(*id) {
                    keys.push(Val { tag: 0x06, data: *id });
                }
            }
        }
        VarProxy::Obj(_) => {
            let cid = cid.unwrap_or(0);
            for id in prefix {
                if seen.insert(*id) {
                    keys.push(Val { tag: 0x06, data: *id });
                }
            }
            if let Some(order) = f.class_var_order.get(cid).filter(|_| class_vars) {
                for id in order {
                    if seen.insert(*id) {
                        keys.push(Val { tag: 0x06, data: *id });
                    }
                }
            }
            let tag = builtin_var_tag(f, cid);
            if let Some(list) = f.builtin_var_ids.get(&tag) {
                for id in list {
                    if seen.insert(*id) {
                        keys.push(Val { tag: 0x06, data: *id });
                    }
                }
            }
        }
    }
    let id = {
        let mut lists = f.dmlists.borrow_mut();
        let id = lists.len() as u32;
        lists.push(keys);
        id
    };
    super::refcount::candidate(Val { tag: 0x28, data: id });
    {
        let mut assoc = f.assoc.borrow_mut();
        while assoc.len() <= id as usize {
            assoc.push(Assoc::default());
        }
    }
    f.vars_proxies.borrow_mut().insert(id, proxy);
    let list = Val { tag: 0x28, data: id };
    match proxy {
        VarProxy::Global => unreachable!(),
        VarProxy::World => {
            f.world.dynamic_fields.borrow_mut().insert(f.vars_id, list);
        }
        VarProxy::Obj(oid) => {
            if let Some(slot) = f.objects.borrow_mut().get_mut(oid as usize) {
                slot.fields.insert(f.vars_id, list);
            }
        }
    }
    list
}

pub(crate) fn vars_known(f: &Frame, cid: usize, id: u32) -> bool {
    if id == f.vars_id {
        return true;
    }
    if let Some(order) = f.class_var_order.get(cid) {
        if order.contains(&id) {
            return true;
        }
    }
    if let Some(defaults) = f.class_defaults.get(cid) {
        if defaults.iter().any(|(k, _)| *k == id) {
            return true;
        }
    }
    let tag = builtin_var_tag(f, cid);
    if let Some(list) = f.builtin_var_ids.get(&tag) {
        if list.contains(&id) {
            return true;
        }
    }
    // An area inherits the atom's spatial vars, but dd.exe does not list them in
    // an area's `.vars`. They are still readable (loc null; x/y/z from its turfs),
    // so accept them here without changing the vars list.
    if tag == 0x0B && (id == f.loc_id_spatial || id == f.x_id || id == f.y_id || id == f.z_id) {
        return true;
    }
    false
}

pub(crate) fn vars_value(f: &Frame, proxy: VarProxy, name: u32) -> Val {
    let value = vars_value_inner(f, proxy, name);
    if let Some(p) = &f.world.region_profile { p.proxy(f, proxy, name, value, false); }
    value
}

fn vars_value_inner(f: &Frame, proxy: VarProxy, name: u32) -> Val {
    match proxy {
        VarProxy::Global => {
            let value = f.global_vars.entries.binary_search_by_key(&name, |&(name, _, _)| name).ok()
                .and_then(|i| f.globals.borrow().get(f.global_vars.entries[i].1).copied()).unwrap_or_else(Val::null);
            if value.tag == 0x52 { make_global_vars(f) } else { value }
        }
        VarProxy::World => f.world.get(name),
        VarProxy::Obj(oid) => {
            let cid = match f.objects.borrow().get(oid as usize) {
                Some(slot) => slot.class_id as usize,
                None => return Val::null(),
            };
            if name == f.vars_id {
                let old = f.cache.get();
                f.set_cache(Val::object(oid));
                let v = make_vars_list(f);
                f.set_cache(old);
                return v;
            }
            // A built-in datum (/sound, /matrix, ...) keeps its own vars on the slot.
            let stored = f.objects.borrow().get(oid as usize).is_some_and(|slot| slot.fields.get(&name).is_some());
            if !stored && !vars_known(f, cid, name) {
                return Val::null();
            }
            let old = f.cache.get();
            f.set_cache(Val::object(oid));
            let v = get_var(f, &Var::Field(name));
            f.set_cache(old);
            v
        }
    }
}

pub(crate) fn vars_set(f: &mut Frame, proxy: VarProxy, name: u32, val: Val) {
    match proxy {
        VarProxy::Global => {
            if let Ok(i) = f.global_vars.entries.binary_search_by_key(&name, |&(name, _, _)| name) {
                let (_, slot, flags) = f.global_vars.entries[i];
                if flags & 2 == 0 {
                    let mut globals = f.globals.borrow_mut();
                    super::refcount::track_replace(Some(globals[slot]), Some(val));
                    globals[slot] = val;
                }
            }
        }
        VarProxy::World => f.world.set(name, val),
        VarProxy::Obj(oid) => {
            let cid = match f.objects.borrow().get(oid as usize) {
                Some(slot) => slot.class_id as usize,
                None => return,
            };
            let stored = f.objects.borrow().get(oid as usize).is_some_and(|slot| slot.fields.get(&name).is_some());
            if name == f.vars_id || (!stored && !vars_known(f, cid, name)) {
                return;
            }
            let old = f.cache.get();
            f.set_cache(Val::object(oid));
            set_var(f, Var::Field(name), val);
            f.set_cache(old);
        }
    }
}

/// Returns the containing turf through any movable containers.
pub(crate) fn atom_turf(f: &Frame, id: u32) -> Option<u32> {
    let mut cur = id;
    for _ in 0..f.objects.borrow().len() {
        match object_tag(f, cur) {
            0x0A => return Some(cur),
            0x08 | 0x09 => cur = object_loc(f, cur)?,
            _ => break,
        }
    }
    None
}

/// Coordinates exposed by atom.x/y/z. Nested movables read zero in these fields.
pub(crate) fn atom_coords(f: &Frame, id: u32) -> Option<(i32, i32, i32)> {
    let tag = object_tag(f, id);
    if tag == 0x0B {
        let mut grid = f.world.grid.borrow_mut();
        if let Some(coords) = grid.positions.get(&id).copied() {
            return Some(coords);
        }
        // byond-re reads area x/y/z from the first turf bound to the area
        // (`Area_ComputeLoc`, 101f5760). A dynamically created area has no
        // cached position until its first turf is assigned, which TG does
        // during map loading after the compiled map has already been read.
        let (w, h) = (grid.dimensions.0 as usize, grid.dimensions.1 as usize);
        if w == 0 || h == 0 {
            return None;
        }
        let objects = f.objects.borrow();
        let cell = grid.turfs.iter().position(|&turf| {
            turf != u32::MAX
                && objects.get(turf as usize)
                    .and_then(|slot| slot.fields.get(&f.loc_id_spatial))
                    .is_some_and(|loc| loc.tag == 0x29 && loc.data == id)
        })?;
        let coords = (
            (cell % w) as i32 + 1,
            ((cell / w) % h) as i32 + 1,
            (cell / (w * h)) as i32 + 1,
        );
        grid.positions.insert(id, coords);
        return Some(coords);
    }
    let position_id = match tag {
        0x0A => id,
        0x08 | 0x09 => {
            let loc = object_loc(f, id)?;
            if object_tag(f, loc) != 0x0A {
                return None;
            }
            loc
        }
        _ => return None,
    };
    f.world.grid.borrow().positions.get(&position_id).copied()
}

/// Coordinate delta for a BYOND direction bitfield.
pub(crate) fn dir_delta(dir: i32) -> (i32, i32, i32) {
    let axis = |positive, negative| i32::from(dir & positive != 0) - i32::from(dir & negative != 0);
    let dx = axis(4, 8);
    let dy = axis(1, 2);
    let dz = axis(16, 32);
    (dx, dy, dz)
}

/// BYOND direction bits from a coordinate delta (horizontal only).
pub(crate) fn delta_dir(dx: i32, dy: i32) -> f32 {
    let mut d = 0i32;
    if dx > 0 {
        d |= 4;
    }
    if dx < 0 {
        d |= 8;
    }
    if dy > 0 {
        d |= 1;
    }
    if dy < 0 {
        d |= 2;
    }
    d as f32
}

impl Frame {
    pub(crate) fn argument(&self, index: usize) -> Val {
        let value = if let Some(id) = self.args_list.get() {
            self.dmlists.borrow().get(id as usize).and_then(|args| args.get(index)).copied()
        } else {
            self.args.get(index).copied()
        };
        value.unwrap_or_else(Val::null)
    }

    pub(crate) fn argument_list(&self) -> Val {
        let id = self.args_list.get().unwrap_or_else(|| {
            let id = self.push_list(self.args.clone());
            self.args_list.set(Some(id));
            id
        });
        Val { tag: 0x28, data: id }
    }

    pub(crate) fn forwarded_args(&self) -> Vec<Val> {
        self.args_list.get().map_or_else(|| self.args.clone(), |id| self.list_items(id))
    }

    /// Every atom in the world in dd.exe's `for(x in world)` order: mobs, objs, areas,
    /// then turfs, each in creation order.
    fn world_atoms<'b>(&'b self, objects: &'b [ObjSlot]) -> impl Iterator<Item = Val> + 'b {
        [0x08u8, 0x09, 0x0B, 0x0A].into_iter().flat_map(move |kind| {
            objects.iter().enumerate().filter_map(move |(id, object)| {
                (self.class_tags.get(object.class_id as usize) == Some(&kind)).then_some(Val::object(id as u32))
            })
        })
    }

    pub(crate) fn list_items(&self, id: u32) -> Vec<Val> {
        if id == WORLD_CONTENTS.data {
            return self.world_atoms(&self.objects.borrow()).collect();
        }
        let contents = self.contents.borrow();
        if let Some(area) = contents.area_of_view(id) {
            return contents.area_items(area).map(Val::object).collect();
        }
        self.dmlists.borrow().get(id as usize).cloned().unwrap_or_default()
    }

    /// What `for (x in L)` visits: the vector of a `/list` (every key is in it), an
    /// alist's keys in tree order, or a world/area contents view.
    pub(crate) fn list_keys(&self, id: u32) -> Vec<Val> {
        if self.alist_ids.borrow().contains(&id) {
            return self.lists().items(id);
        }
        self.list_items(id)
    }

    pub(crate) fn contained_atoms(&self, id: u32) -> Vec<Val> {
        let contents = self.contents.borrow();
        if object_tag(self, id) == 0x0b {
            return contents.area_items(id).map(Val::object).collect();
        }
        contents.get(id).iter().copied().map(Val::object).collect()
    }

    pub(crate) fn area_contents_len(&self, list: u32) -> Option<usize> {
        let contents = self.contents.borrow();
        let area = contents.area_of_view(list)?;
        Some(contents.area_items(area).count())
    }

    pub(crate) fn area_contents_index(&self, list: u32, key: Val) -> Option<Val> {
        let contents = self.contents.borrow();
        let area = contents.area_of_view(list)?;
        let index = key.as_f32() as usize;
        Some(index.checked_sub(1).and_then(|index| contents.area_items(area).nth(index))
            .map_or_else(Val::null, Val::object))
    }

    pub(crate) fn world_contents_len(&self) -> usize {
        self.world_atoms(&self.objects.borrow()).count()
    }

    pub(crate) fn world_contents_index(&self, key: Val) -> Val {
        let index = key.as_f32();
        if index >= 1.0 && index.fract() == 0.0 {
            return self.world_atoms(&self.objects.borrow()).nth(index as usize - 1)
                .unwrap_or_else(Val::null);
        }
        Val::null()
    }
}

pub(crate) fn get_var(f: &Frame, v: &Var) -> Val {
    let value = get_var_inner(f, v);
    if let Some(p) = &f.world.region_profile { p.var(f, v, value, false); }
    value
}

fn get_var_inner(f: &Frame, v: &Var) -> Val {
    match v {
        Var::Arg(n) => f.argument(*n),
        Var::Args => f.argument_list(),
        Var::Local(n) => f.locals.get(*n).copied().unwrap_or(Val::null()),
        Var::Src => f.src,
        Var::Usr => f.usr,
        Var::Dot => f.dot,
        Var::Cache => f.cache.get(),
        Var::CacheKey => f.cache_key.get(),
        Var::CacheIndex => {
            let lst = f.cache.get();
            let key = f.cache_key.get();
            if lst == WORLD_CONTENTS {
                return f.world_contents_index(key);
            }
            if lst.tag == 0x28 {
                if let Some(value) = f.area_contents_index(lst.data, key) {
                    return value;
                }
                let proxy_opt = f.vars_proxies.borrow().get(&lst.data).copied();
                if let Some(proxy) = proxy_opt {
                    if key.tag == 0x06 {
                        return vars_value(f, proxy, key.data);
                    }
                    return Val::null();
                }
                return f.lists().index_get(lst.data, key);
            }
            Val::null()
        }
        Var::StaticProc(_) | Var::DynamicProc(_) => Val::null(),
        Var::Initial(inner) => {
            if let Var::Field(id) = &**inner {
                let subject = f.cache.get();
                let class_id = if subject.tag == 0x29 {
                    let objs = f.objects.borrow();
                    objs.get(subject.data as usize).map(|o| o.class_id as usize)
                } else if matches!(subject.tag, 0x08 | 0x09 | 0x0A | 0x0B | 0x20) {
                    Some(subject.data as usize)
                } else {
                    None
                };
                if let Some(cid) = class_id {
                    if let Some(defs) = f.class_defaults.get(cid) {
                        for (k, v) in defs {
                            if k == id {
                                if let Some(sentinel) = class_list_default(f, cid as u32, *id) {
                                    return sentinel;
                                }
                                let mut out = *v;
                                if out.tag == 0x3E {
                                    if let Some(&tag) = f.class_tags.get(out.data as usize) {
                                        out.tag = tag;
                                    }
                                }
                                return out;
                            }
                        }
                    }
                }
            }
            Val::null()
        }
        Var::World => WORLD,
        Var::Null => Val::null(),
        Var::Field(id) => {
            let receiver = f.cache.get();
            // A verb/type path value is its own `type`, just like an object's.
            if receiver.tag == 0x26
                && f.strings.get(*id as usize).is_some_and(|s| s == "type")
            {
                return receiver;
            }
            if receiver.tag == VEC_TAG {
                let vecs = f.vectors.borrow();
                if let Some(vec) = vecs.get(receiver.data as usize) {
                    if *id == f.x_id {
                        return Val::num(vec.x);
                    }
                    if *id == f.y_id {
                        return Val::num(vec.y);
                    }
                    if *id == f.z_id {
                        return Val::num(vec.z);
                    }
                    // `len` is the vector's dimension (2 or 3; tests/probes_diff/generator T7).
                    if *id == f.len_id {
                        return Val::num(f32::from(vec.dim));
                    }
                    if *id == f.size_id {
                        let z = if vec.dim >= 3 { vec.z } else { 0.0 };
                        return Val::num((vec.x * vec.x + vec.y * vec.y + z * z).sqrt());
                    }
                    // `V.len` is the dimension, 2 or 3 (dd.exe, builtinwrites T13).
                    if *id == f.len_id {
                        return Val::num(f32::from(vec.dim));
                    }
                    if f.strings.get(*id as usize).is_some_and(|s| s == "type") {
                        return VECTOR_TYPE;
                    }
                }
                return Val::null();
            }
            // `L.type` is /list, or /alist for an alist (OpenDream Stdlib/List/type).
            if receiver.tag == 0x28
                && *id != f.len_id
                && f.strings.get(*id as usize).is_some_and(|s| s == "type")
            {
                return if f.alist_ids.borrow().contains(&receiver.data) { ALIST_TYPE } else { LIST_TYPE };
            }
            if *id == f.vars_id {
                return make_vars_list(f);
            }
            if f.cache.get() == WORLD {
                if *id == f.contents_id {
                    return WORLD_CONTENTS;
                }
                return f.world.get(*id);
            }
            if *id == f.contents_id && let Some(receiver) = field_target(f)
                && object_tag(f, receiver as u32) == 0x0b
            {
                let area = receiver as u32;
                let list = f.contents.borrow().area_views.get(&area).copied();
                let id = list.unwrap_or_else(|| {
                    let id = f.push_list(Vec::new());
                    let mut contents = f.contents.borrow_mut();
                    contents.area_views.insert(area, id);
                    contents.view_areas.insert(id, area);
                    // The view lives in the contents index, not in a DM slot;
                    // without a pin its creation candidate would collapse it.
                    super::refcount::pin_list(id);
                    id
                });
                return Val { tag: 0x28, data: id };
            }
            // A turf, obj or mob's contents are what the contents index holds (dd.exe:
            // `new /obj(T)` shows up in T.contents). Returned as a snapshot list, so
            // adding to or removing from it does not move anything yet.
            if *id == f.contents_id && let Some(receiver) = field_target(f)
                && matches!(object_tag(f, receiver as u32), 0x08 | 0x09 | 0x0A)
            {
                let items: Vec<Val> = f.contents.borrow().get(receiver as u32).iter().copied().map(Val::object).collect();
                return Val { tag: 0x28, data: f.push_list(items) };
            }
            // `.len` is the built-in length var of a list (real BYOND: 516 accepts
            // `L.len` reads and `L.len = n` resizes the list).
            if *id == f.parent_type_id {
                let cache = f.cache.get();
                let cid = if cache.tag == 0x29 {
                    f.objects
                        .borrow()
                        .get(cache.data as usize)
                        .map(|o| o.class_id as usize)
                } else if matches!(cache.tag, 0x08 | 0x09 | 0x0A | 0x0B | 0x20) {
                    Some(cache.data as usize)
                } else {
                    None
                };
                if let Some(cid) = cid {
                    let par = *f.parents.get(cid).unwrap_or(&0xFFFF);
                    if par != 0xFFFF && par != 0 {
                        let tag = *f.class_tags.get(par as usize).unwrap_or(&0x20);
                        return Val {
                            tag,
                            data: par,
                        };
                    }
                }
                return Val::null();
            }
            if *id == f.x_id || *id == f.y_id || *id == f.z_id {
                let cache = f.cache.get();
                let is_atom = cache.tag == 0x29 && {
                    let objs = f.objects.borrow();
                    objs.get(cache.data as usize)
                        .map(|o| {
                            matches!(
                                *f.class_tags.get(o.class_id as usize).unwrap_or(&0x20),
                                0x08 | 0x09 | 0x0A | 0x0B
                            )
                        })
                        .unwrap_or(false)
                };
                if is_atom {
                    if let Some((x, y, z)) = atom_coords(f, cache.data) {
                        return Val::num(if *id == f.x_id {
                            x as f32
                        } else if *id == f.y_id {
                            y as f32
                        } else {
                            z as f32
                        });
                    }
                    return Val::num(0.0);
                }
            }
            if *id == f.len_id {
                let subject = if f.cache.get().tag == 0x28 {
                    Some(f.cache.get())
                } else if f.src.tag == 0x28 {
                    Some(f.src)
                } else {
                    None
                };
                if let Some(lst) = subject {
                    if lst == WORLD_CONTENTS {
                        return Val::num(f.world_contents_len() as f32);
                    }
                    if let Some(count) = f.area_contents_len(lst.data) {
                        return Val::num(count as f32);
                    }
                    return Val::num(f.lists().len(lst.data) as f32);
                }
            }
            // `T.var` on a type path (and on a map atom encoded by class id rather
            // than by an object slot) reads the class default in dd.exe. Without
            // this, field_target() falls back to `src`, so TG's `mask.icon_state`
            // loop silently reads the hairstyle datum's state instead of the
            // /datum/hair_mask path's state.
            if matches!(receiver.tag, 0x08 | 0x09 | 0x0A | 0x0B | 0x20) {
                if f.strings.get(*id as usize).is_some_and(|s| s == "type") {
                    return receiver;
                }
                if let Some(sentinel) = class_list_default(f, receiver.data, *id) {
                    return sentinel;
                }
                if let Some(value) = class_default_value(
                    f.class_defaults.as_slice(),
                    f.class_tags.as_slice(),
                    receiver.data,
                    *id,
                ) {
                    return value;
                }
                // Never src's value: a typepath's x/y/z are 0 and anything else
                // without a class default (vars, loc, ...) is null (dd.exe,
                // tests/probes_diff/typepathbuiltin).
                if *id == f.x_id || *id == f.y_id || *id == f.z_id {
                    return Val::num(0.0);
                }
                return Val::null();
            }
            if let Some(o) = field_target(f) {
                let objs = f.objects.borrow();
                if let Some(slot) = objs.get(o) {
                    // Class defaults are consulted on read, so an instance does
                    // not have to materialise every inherited default. Without
                    // this, a TG world keeps ~174 field entries per object
                    // (14.4M across 83k objects); with it, `slot.fields` holds
                    // only what this instance actually changed.
                    if let Some(v) = object_field(f, slot, *id) {
                        return v;
                    }
                }
            }
            Val::null()
        }
        Var::Global(n) => {
            let value = f.globals.borrow().get(*n).copied().unwrap_or(Val::null());
            if value.tag == 0x52 { make_global_vars(f) } else { value }
        }
        Var::SetCache(lhs, rhs) => {
            let target = get_var(f, lhs);
            f.set_cache(target);
            get_var(f, rhs)
        }
        Var::Caller | Var::Callee | Var::IsSaved(_) | Var::Other => Val::null(),
    }
}

pub(crate) fn intern_text(f: &Frame, text: String) -> u32 {
    let mut map = f.intern.borrow_mut();
    if map.is_empty() {
        for (i, known) in f.strings.iter().enumerate() {
            map.entry(known.clone()).or_insert(i as u32);
        }
    }
    if let Some(&id) = map.get(&text) {
        return id;
    }
    let base = f.strings.len() as u32;
    let mut dynamic = f.dyn_strings.borrow_mut();
    dynamic.push(text.clone());
    let id = base + dynamic.len() as u32 - 1;
    drop(dynamic);
    map.insert(text, id);
    id
}

/// The two values stored by BYOND's linked `mob.key`/`mob.ckey` vars. Both
/// assignments take the same path: the original text becomes `key`, its
/// canonical `ckey()` form becomes `ckey`. Non-text and empty values clear both.
pub(crate) fn identity_values(f: &Frame, val: Val) -> (Val, Val) {
    if val.tag != 0x06 {
        return (Val::null(), Val::null());
    }
    let text = if let Some(text) = f.strings.get(val.data as usize) {
        text.clone()
    } else {
        val.data
            .checked_sub(f.strings.len() as u32)
            .and_then(|i| f.dyn_strings.borrow().get(i as usize).cloned())
            .unwrap_or_default()
    };
    if text.is_empty() {
        return (Val::null(), Val::null());
    }
    let ckey = intern_text(f, super::text::ckey(&text));
    (val, Val { tag: 0x06, data: ckey })
}

fn is_mob_object(f: &Frame, oid: usize) -> bool {
    f.objects.borrow().get(oid).is_some_and(|slot| {
        matches!(f.class_tags.get(slot.class_id as usize), Some(&0x08))
    })
}

/// Apply a key/ckey write to one mob, including BYOND's uniqueness rule:
/// another mob holding the same canonical key loses it.
pub(crate) fn set_mob_identity(
    objects: &RefCell<Vec<ObjSlot>>,
    class_tags: &[u8],
    key_ids: &[u32],
    ckey_ids: &[u32],
    mob_id: u32,
    key: Val,
    ckey: Val,
) {
    let duplicates: Vec<u32> = if ckey.tag == 0x06 {
        let objs = objects.borrow();
        objs.iter()
            .enumerate()
            .filter_map(|(i, slot)| {
                let i = i as u32;
                if i == mob_id || class_tags.get(slot.class_id as usize) != Some(&0x08) {
                    return None;
                }
                ckey_ids
                    .iter()
                    .any(|id| {
                        slot.fields
                            .get(id)
                            .is_some_and(|v| v.tag == 0x06 && v.data == ckey.data)
                    })
                    .then_some(i)
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut objs = objects.borrow_mut();
    for duplicate in duplicates {
        if let Some(slot) = objs.get_mut(duplicate as usize) {
            for id in key_ids {
                slot.fields.insert(*id, Val::null());
            }
            for id in ckey_ids {
                slot.fields.insert(*id, Val::null());
            }
        }
        super::refcount::set_keyed_mob(duplicate, false);
    }
    if let Some(slot) = objs.get_mut(mob_id as usize) {
        for id in key_ids {
            slot.fields.insert(*id, key);
        }
        for id in ckey_ids {
            slot.fields.insert(*id, ckey);
        }
    }
    super::refcount::set_keyed_mob(mob_id, key.truthy());
}

/// The runtime error for a DM write to a read-only built-in var, if `name` is
/// one on `owner` (dd.exe, tests/probes_diff/builtinwrites T1-T3; the client list
/// is from Client_WriteVar). `owner` is WORLD or an object; `is_client` says the
/// object is a client.
pub(crate) fn readonly_write_error(f: &Frame, owner: Val, name: &str, is_client: bool) -> Option<String> {
    if owner == WORLD {
        return match name {
            "contents" | "domain" | "cpu" | "turf" | "area" | "realtime" | "loop_checks" | "port"
            | "executor" | "byond_version" | "system_type" | "timeofday" | "internet_address"
            | "host" | "icon_size" | "map_format" | "reachable" | "byond_build" | "timezone"
            | "movement_mode" => Some(format!("Cannot write to world.{name}.")),
            "tick_usage" | "map_cpu" => Some(format!("undefined variable world/var/{name}")),
            _ => None,
        };
    }
    if owner.tag != 0x29 {
        return None;
    }
    if is_client {
        return matches!(
            name,
            "type" | "verbs" | "address" | "gender" | "vars" | "script" | "inactivity"
                | "authenticate" | "parent_type" | "virtual_eye" | "computer_id" | "connection"
                | "timezone" | "byond_version" | "byond_build"
        )
        .then(|| format!("Cannot write to client.{name}."));
    }
    if matches!(name, "vars" | "parent_type") {
        return Some(format!("Cannot write to datum.{name}."));
    }
    let tag = object_tag(f, owner.data);
    let atom = match (tag, name) {
        (0x08..=0x0B, "type" | "verbs") => true,
        (0x0A | 0x0B, "loc" | "x" | "y" | "z" | "screen_loc") => true,
        (0x08 | 0x09, "locs") => true,
        _ => false,
    };
    if atom {
        return Some(format!("Cannot write to atom.{name}."));
    }
    (tag == 0x08 && name == "group").then(|| "Cannot write to mob.group.".to_owned())
}

/// What an atom's built-in var stores for a written value (dd.exe,
/// tests/probes_diff/builtinwrites T8/T10): the flag vars keep one bit, and the
/// text vars keep only text.
fn coerce_atom_var(f: &Frame, owner: usize, id: u32, val: Val) -> Val {
    let Some(name) = f.strings.get(id as usize).map(String::as_str) else { return val };
    let is_atom = f.objects.borrow().get(owner)
        .is_some_and(|slot| matches!(f.class_tags.get(slot.class_id as usize), Some(0x08..=0x0B)));
    if !is_atom {
        return val;
    }
    // Numeric appearance vars are converted to their stored width before they are
    // read back. Non-numbers store 0; NaN stores 0 for the integer fields. `dir` is
    // handled by set_var because obj/mob zero/unchanged writes are skipped.
    let number = || -> f32 {
        if val.tag == 0x2A {
            let x = val.as_f32();
            if x.is_nan() { 0.0 } else { x.trunc() }
        } else {
            0.0
        }
    };
    match name {
        "alpha" => return Val::num(number().clamp(0.0, 255.0)),
        "pixel_x" | "pixel_y" | "pixel_z" | "pixel_w"
        | "maptext_x" | "maptext_y" => return Val::num(number().clamp(-32767.0, 32767.0)),
        "maptext_width" | "maptext_height" => {
            let n = number();
            return Val::num(if n <= 0.0 { 32.0 } else { n.min(65535.0) });
        }
        "invisibility" | "infra_luminosity" | "luminosity" => {
            return Val::num(number().clamp(-127.0, 127.0));
        }
        "dir" => return val,
        _ => {}
    }
    let is_flag = matches!(name, "density" | "opacity" | "override" | "mouse_drop_zone");
    let is_text = matches!(name, "name" | "desc" | "suffix" | "text" | "icon_state" | "maptext");
    if !is_flag && !is_text {
        return val;
    }
    if is_text {
        return if val.tag == 0x06 { val } else { Val::null() };
    }
    Val::num(if val.truthy() { 1.0 } else { 0.0 })
}

/// Var ids that can change an atom's `0x0026` appearance or its map placement.
fn is_visual_field(f: &Frame, id: u32) -> bool {
    let Some(name) = f.strings.get(id as usize).map(String::as_str) else {
        return false;
    };
    // Every appearance field the wire encodes (MakeProtoObjAppearance/SetAnimVar).
    matches!(
        name,
        "name" | "icon" | "icon_state" | "dir" | "layer" | "color" | "alpha"
            | "invisibility" | "pixel_x" | "pixel_y" | "pixel_w" | "pixel_z"
            | "glide_size" | "plane" | "blend_mode" | "render_source" | "render_target"
            | "appearance_flags" | "verbs" | "transform" | "opacity" | "density"
            | "mouse_opacity" | "animate_movement" | "maptext" | "maptext_width" | "maptext_height" | "maptext_x"
            | "maptext_y" | "suffix" | "text" | "luminosity" | "mouse_over_pointer"
            | "mouse_drag_pointer" | "mouse_drop_pointer" | "icon_w" | "icon_z" | "vis_flags"
            | "infra_luminosity" | "screen_loc" | "filters" | "overlays" | "underlays"
    )
}

pub(crate) fn set_var(f: &mut Frame, v: Var, val: Val) {
    if let Some(p) = &f.world.region_profile { p.var(f, &v, val, true); }
    match v {
        Var::SetCache(lhs, rhs) => {
            let target = get_var(f, &lhs);
            super::refcount::candidate(f.cache.get());
            f.set_cache(target);
            set_var(f, *rhs, val);
        }
        Var::Arg(n) => {
            if let Some(id) = f.args_list.get() {
                f.lists().dirty(id);
                let old = f.dmlists.borrow().get(id as usize).and_then(|args| args.get(n)).copied();
                super::refcount::track_replace(old, Some(val));
                let mut lists = f.dmlists.borrow_mut();
                let args = &mut lists[id as usize];
                if n >= args.len() {
                    args.resize(n + 1, Val::null());
                }
                args[n] = val;
            } else if n < f.args.len() {
                let old = f.args[n];
                super::refcount::candidate(old);
                f.args[n] = val;
            }
        }
        Var::Local(n) => {
            if n < f.locals.len() {
                let old = f.locals[n];
                super::refcount::candidate(old);
                f.locals[n] = val;
            }
        }
        Var::Dot => {
            super::refcount::candidate(f.dot);
            f.dot = val;
        }
        Var::Src => {
            super::refcount::candidate(f.src);
            f.src = val;
            if let Some(reference) = f.proc_ref.borrow().as_ref() { reference.src.set(val); }
        }
        Var::Usr => {
            super::refcount::candidate(f.usr);
            f.usr = val;
            if let Some(reference) = f.proc_ref.borrow().as_ref() { reference.usr.set(val); }
        }
        Var::Cache => {
            super::refcount::candidate(f.cache.get());
            f.set_cache(val);
        }
        Var::CacheKey => {
            super::refcount::candidate(f.cache_key.get());
            f.cache_key.set(val);
        }
        Var::CacheIndex => {
            let lst = f.cache.get();
            let key = f.cache_key.get();
            if lst.tag != 0x28 || lst == WORLD_CONTENTS {
                return;
            }
            let proxy_opt = f.vars_proxies.borrow().get(&lst.data).copied();
            if let Some(proxy) = proxy_opt {
                if key.tag == 0x06 {
                    vars_set(f, proxy, key.data, val);
                }
                return;
            }
            f.lists().index_set(lst.data, key, val);
        }
        Var::Field(id) => {
            let receiver = f.cache.get();
            if receiver.tag == VEC_TAG {
                let mut vecs = f.vectors.borrow_mut();
                if let Some(vec) = vecs.get_mut(receiver.data as usize) {
                    if id == f.x_id {
                        vec.x = val.as_f32();
                    } else if id == f.y_id {
                        vec.y = val.as_f32();
                    } else if id == f.z_id {
                        vec.z = val.as_f32();
                    } else if id == f.len_id {
                        // `assign` has already refused anything but 2 or 3.
                        vec.dim = val.as_f32() as u8;
                        if vec.dim < 3 {
                            vec.z = 0.0;
                        }
                    } else if id == f.size_id {
                        // Rescale to the new length; a zero vector stays zero.
                        let z = if vec.dim >= 3 { vec.z } else { 0.0 };
                        let old = (vec.x * vec.x + vec.y * vec.y + z * z).sqrt();
                        if old != 0.0 {
                            let k = val.as_f32() / old;
                            vec.x *= k;
                            vec.y *= k;
                            vec.z *= k;
                        }
                    }
                }
                return;
            }
            if f.cache.get() == WORLD {
                f.world.set(id, val);
                return;
            }
            if id == f.len_id && f.cache.get().tag == 0x28 {
                let lid = f.cache.get().data;
                f.lists().resize(lid, val.as_f32().max(0.0) as usize);
                return;
            }
            if let Some(o) = field_target(f) {
                if id == f.loc_id_spatial && matches!(object_tag(f, o as u32), 0x08 | 0x09) {
                    set_loc(f, o as u32, val);
                    return;
                }
                if (f.key_ids.contains(&id) || f.ckey_ids.contains(&id)) && is_mob_object(f, o) {
                    let (key, ckey) = identity_values(f, val);
                    set_mob_identity(
                        f.objects.as_ref(),
                        f.class_tags.as_slice(),
                        f.key_ids.as_slice(),
                        f.ckey_ids.as_slice(),
                        o as u32,
                        key,
                        ckey,
                    );
                    return;
                }
                let old = f.objects.borrow().get(o).and_then(|slot| object_field(f, slot, id));
                let mut val = val;
                // `dir` on an obj/mob ignores a zero/unchanged byte for ordinary
                // writes; animate()'s appearance-setter path (two or more vars, or
                // RELATIVE) uses the signed byte and clears the dir-valid bit on zero.
                let is_dir_atom = f.world.dir_set.is_dir(id)
                    && matches!(object_tag(f, o as u32), 0x08 | 0x09);
                if is_dir_atom {
                    let raw = if val.tag == 0x2A {
                        let x = val.as_f32();
                        if x.is_nan() { 0.0 } else { x.trunc() }
                    } else {
                        0.0
                    };
                    if super::animate::in_appearance_write() {
                        let byte = raw.clamp(-127.0, 127.0);
                        if byte == 0.0 {
                            f.world.dir_set.set_dir_valid(o as u32, false);
                            if f.world.journal_enabled.get() {
                                f.world.note_mutation(MapMutation::Visual(o as u32));
                            }
                            return;
                        }
                        f.world.dir_set.set_dir_valid(o as u32, true);
                        val = Val::num(byte);
                    } else {
                        let byte = raw.clamp(0.0, 255.0);
                        if byte == 0.0 || old == Some(Val::num(byte)) {
                            return;
                        }
                        val = Val::num(byte);
                    }
                }
                let val = coerce_atom_var(f, o, id, val);
                if f.world.tag_ids.get().is_some_and(|ids| ids.contains(&id)) {
                    // BYOND's tag registry removes only the written object's old
                    // mapping. TG's base Destroy() writes `tag = null` on every
                    // qdel, including untagged datums; clearing the whole cache
                    // for those no-op writes made the weakref cache useless.
                    let old_tag = old.filter(|v| v.tag == 0x06).map(|v| frame_string(f, v.data));
                    let new_tag = (val.tag == 0x06).then(|| frame_string(f, val.data));
                    let mut cache = f.world.tag_cache.borrow_mut();
                    if let Some(old) = old_tag {
                        cache.remove(&old);
                    }
                    if let Some(new) = new_tag {
                        cache.remove(&new);
                    }
                }
                let mut objs = f.objects.borrow_mut();
                if let Some(slot) = objs.get_mut(o) {
                    slot.fields.insert(id, val);
                }
                drop(objs);
                if f.world.dir_set.is_dir(id) {
                    note_dir_write(f, o as u32, old, val);
                }
                if f.world.journal_enabled.get()
                    && old != Some(val)
                    && is_visual_field(f, id)
                    && matches!(object_tag(f, o as u32), 0x08 | 0x09 | 0x0a | 0x0b)
                {
                    f.world.note_mutation(MapMutation::Visual(o as u32));
                }
                super::filters::after_var_write(f, o as u32, id, old != Some(val));
            }
        }
        Var::Global(n) => {
            let mut g = f.globals.borrow_mut();
            if n < g.len() {
                super::refcount::track_replace(Some(g[n]), Some(val));
                g[n] = val;
            }
        }
        _ => {}
    }
}

/// A static DMB value with tag 0x08 (mob type) holds an index into the mob-type
/// table, not a class id. Everything at runtime expects the class id, so values read
/// from the var table, class overrides and switch constants go through this, as
/// bytecode pushes (0x60) and map instances already do.
pub(crate) fn remap_mob_type(v: Val, mob_classes: &[u32]) -> Val {
    match (v.tag, mob_classes.get(v.data as usize)) {
        (0x29, _) => Val { tag: PROTOTYPE_TAG, data: v.data },
        (0x08, Some(&class)) => Val { tag: 0x08, data: class },
        _ => v,
    }
}

pub(crate) fn decode_value_val(words: &[u32], i: &mut usize) -> Val {
    let tag_word = *words.get(*i).unwrap_or(&0);
    let data_word = *words.get(*i + 1).unwrap_or(&0);
    *i += 2;
    let tag = (tag_word & 0xFF) as u8;
    let data = ((tag_word & 0xFF00) << 8) | data_word;
    if tag == 0x2A {
        let lower = *words.get(*i).unwrap_or(&0);
        *i += 1;
        Val { tag: 0x2A, data: (data << 16) | lower }
    } else {
        Val { tag, data }
    }
}

/// Object fields are usually a handful of associative writes, so a hash table
/// costs more in allocation and hashing than a sorted vector does. Keep the
/// common small case inline; spill to a sorted vector for larger objects.
const INLINE_FIELDS: usize = 4;

#[derive(Clone, Debug)]
pub(crate) enum Fields {
    Inline {
        /// Owning object id, or `u32::MAX` for a detached snapshot/template.
        owner: u32,
        ids: [u32; INLINE_FIELDS],
        values: [Val; INLINE_FIELDS],
        len: u8,
    },
    Dense {
        owner: u32,
        entries: Vec<(u32, Val)>,
    },
}

pub(crate) struct FieldEntries<'a> {
    fields: &'a Fields,
    index: usize,
}

impl Iterator for FieldEntries<'_> {
    type Item = (u32, Val);

    fn next(&mut self) -> Option<Self::Item> {
        let item = match self.fields {
            Fields::Inline { ids, values, len, .. } if self.index < *len as usize =>
                Some((ids[self.index], values[self.index])),
            Fields::Inline { .. } => None,
            Fields::Dense { entries, .. } => entries.get(self.index).copied(),
        };
        self.index += usize::from(item.is_some());
        item
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.fields.len() - self.index;
        (remaining, Some(remaining))
    }
}

impl ExactSizeIterator for FieldEntries<'_> {}
impl std::iter::FusedIterator for FieldEntries<'_> {}

impl Default for Fields {
    fn default() -> Self {
        Fields::Inline {
            owner: u32::MAX,
            ids: [0; INLINE_FIELDS],
            values: [Val::null(); INLINE_FIELDS],
            len: 0,
        }
    }
}

impl Fields {
    fn inline_pos(ids: &[u32], len: usize, id: u32) -> Result<usize, usize> {
        ids[..len].binary_search(&id)
    }

    /// `(field id, value)` pairs in id order.
    pub(crate) fn entries(&self) -> FieldEntries<'_> {
        FieldEntries { fields: self, index: 0 }
    }

    pub(crate) fn get(&self, id: &u32) -> Option<&Val> {
        match self {
            Fields::Inline { ids, values, len, .. } => {
                Self::inline_pos(ids, *len as usize, *id).ok().map(|i| &values[i])
            }
            Fields::Dense { entries, .. } => {
                entries.binary_search_by_key(id, |(key, _)| *key).ok().map(|i| &entries[i].1)
            }
        }
    }

    pub(crate) fn owner(&self) -> u32 {
        match self {
            Fields::Inline { owner, .. } | Fields::Dense { owner, .. } => *owner,
        }
    }

    pub(crate) fn set_owner(&mut self, owner: u32) {
        let previous = self.owner();
        let values: Vec<Val> = self.entries().map(|(_, value)| value).collect();
        match self {
            Fields::Inline { owner: current, .. } | Fields::Dense { owner: current, .. } => {
                *current = owner;
            }
        }
        if previous == u32::MAX && owner != u32::MAX {
            for value in values {
                super::refcount::track_add(value);
            }
        }
    }

    pub(crate) fn insert(&mut self, id: u32, value: Val) -> Option<Val> {
        let owner = self.owner();
        let old = self.insert_inner(id, value);
        if owner != u32::MAX {
            super::refcount::track_replace(old, Some(value));
        }
        old
    }

    /// Set a field without changing the maintained counter. Turf `loc` is the
    /// special case: it is the map's area link, not a DM reference to the area.
    pub(crate) fn insert_untracked(&mut self, id: u32, value: Val) -> Option<Val> {
        self.insert_inner(id, value)
    }

    fn insert_inner(&mut self, id: u32, value: Val) -> Option<Val> {
        match self {
            Fields::Inline { ids, values, len, .. } => {
                if let Ok(i) = Self::inline_pos(ids, *len as usize, id) {
                    return Some(std::mem::replace(&mut values[i], value));
                }
                let used = *len as usize;
                let at = Self::inline_pos(ids, used, id).unwrap_err();
                if used < INLINE_FIELDS {
                    for i in (at..used).rev() {
                        ids[i + 1] = ids[i];
                        values[i + 1] = values[i];
                    }
                    ids[at] = id;
                    values[at] = value;
                    *len = (used + 1) as u8;
                    return None;
                }
            }
            Fields::Dense { entries, .. } => {
                return match entries.binary_search_by_key(&id, |(key, _)| *key) {
                    Ok(i) => Some(std::mem::replace(&mut entries[i].1, value)),
                    Err(i) => {
                        entries.insert(i, (id, value));
                        None
                    }
                };
            }
        }
        let Fields::Inline { owner, ids, values, len } = self else { unreachable!() };
        let mut entries: Vec<(u32, Val)> = (0..*len as usize).map(|i| (ids[i], values[i])).collect();
        let at = entries.binary_search_by_key(&id, |(key, _)| *key).unwrap_err();
        entries.insert(at, (id, value));
        *self = Fields::Dense { owner: *owner, entries };
        None
    }

    pub(crate) fn clear(&mut self) {
        let owner = self.owner();
        if owner != u32::MAX {
            let values: Vec<Val> = self.entries().map(|(_, value)| value).collect();
            for value in values {
                super::refcount::track_remove(value);
            }
        }
        match self {
            Fields::Inline { len, .. } => *len = 0,
            Fields::Dense { entries, .. } => entries.clear(),
        }
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            Fields::Inline { len, .. } => *len as usize,
            Fields::Dense { entries, .. } => entries.len(),
        }
    }
}

impl Fields {
    fn from_entries(mut entries: Vec<(u32, Val)>) -> Self {
        entries.sort_unstable_by_key(|(id, _)| *id);
        if entries.len() > INLINE_FIELDS {
            return Fields::Dense { owner: u32::MAX, entries };
        }
        let len = entries.len();
        let mut ids = [0u32; INLINE_FIELDS];
        let mut values = [Val::null(); INLINE_FIELDS];
        for (i, (id, value)) in entries.into_iter().enumerate() {
            ids[i] = id;
            values[i] = value;
        }
        Fields::Inline { owner: u32::MAX, ids, values, len: len as u8 }
    }
}

impl From<Vec<(u32, Val)>> for Fields {
    fn from(entries: Vec<(u32, Val)>) -> Self {
        Self::from_entries(entries)
    }
}

impl From<HashMap<u32, Val>> for Fields {
    fn from(map: HashMap<u32, Val>) -> Self {
        Self::from_entries(map.into_iter().collect())
    }
}

#[derive(Clone, Default)]
pub(crate) struct ObjSlot {
    pub(crate) class_id: u32,
    pub(crate) fields: Fields,
    /// Monotonic creation order. Object ids stay stable when a turf is
    /// replaced, so they cannot recover the order stock DD uses to allocate
    /// appearance ids.
    pub(crate) created: u32,
}

/// Allocate the next creation sequence number for a runtime object.
pub(crate) fn alloc_creation_seq(world: &WorldState) -> u32 {
    let seq = world.next_object_creation.get();
    world.next_object_creation.set(seq.saturating_add(1));
    seq
}

pub(crate) const DELETED_CLASS: u32 = u32::MAX;

/// Class id of a `/client` in a world whose DMB never declares `/client` (no
/// procs or vars on it). BYOND still gives every connection a client object;
/// this id sits outside the class table like `DELETED_CLASS`, so lookups find
/// no DM procs or defaults and fall through to the built-in client behaviour.
pub(crate) const BUILTIN_CLIENT_CLASS: u32 = u32::MAX - 2;

/// Key in `builtin_var_ids` for a client's built-in vars. A `/client` carries the
/// generic datum tag (0x20), so this list is selected by class identity instead.
pub(crate) const CLIENT_BUILTIN_VARS_TAG: u8 = 0x3b;

/// The identity of an object that came from a BYOND built-in type rather than a
/// DMB class. Those types are compiled as a type-path value, so they have no
/// class id; `tag` is the value tag (`0x24`) and `path` the type path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BuiltinType {
    pub(crate) tag: u8,
    pub(crate) path: String,
}

/// Direct contents of turfs, areas and movable containers in insertion order.
#[derive(Default)]
pub(crate) struct ContentsIndex {
    members: HashMap<u32, Vec<u32>>,
    area_views: HashMap<u32, u32>,
    view_areas: HashMap<u32, u32>,
    /// `vis_contents` / `vis_locs` relations (`super::vis`).
    pub(crate) vis: super::vis::VisIndex,
}

impl ContentsIndex {
    pub(crate) fn from_objects(objects: &[ObjSlot], loc_field: u32) -> Self {
        let mut index = Self::default();
        for (id, slot) in objects.iter().enumerate() {
            if let Some(loc) = slot.fields.get(&loc_field).filter(|loc| loc.tag == 0x29) {
                index.insert(loc.data, id as u32);
            }
        }
        index
    }

    pub(crate) fn entry_count(&self) -> usize {
        self.members.values().map(Vec::len).sum()
    }

    pub(crate) fn members_iter(&self) -> impl Iterator<Item = (&u32, &Vec<u32>)> {
        self.members.iter()
    }

    /// One contents entry is one stored reference to the member.
    pub(crate) fn track_all(&self) {
        for ids in self.members.values() {
            for &id in ids {
                super::refcount::track_add(Val::object(id));
            }
        }
    }

    pub(crate) fn get(&self, loc: u32) -> &[u32] {
        self.members.get(&loc).map_or(&[], Vec::as_slice)
    }

    pub(crate) fn area_of_view(&self, list: u32) -> Option<u32> {
        self.view_areas.get(&list).copied()
    }

    pub(crate) fn area_items(&self, area: u32) -> impl Iterator<Item = u32> + '_ {
        self.get(area).iter().copied()
            .flat_map(|turf| std::iter::once(turf).chain(self.get(turf).iter().copied()))
    }

    fn insert(&mut self, loc: u32, id: u32) {
        self.members.entry(loc).or_default().push(id);
    }

    fn remove(&mut self, loc: u32, id: u32) {
        if let std::collections::hash_map::Entry::Occupied(mut entry) = self.members.entry(loc) {
            let ids = entry.get_mut();
            if let Some(pos) = ids.iter().position(|&item| item == id) {
                ids.remove(pos);
            }
            if ids.is_empty() {
                entry.remove();
            }
        }
    }
}

pub(crate) struct ProcInfo {
    pub(crate) code: usize,
    pub(crate) locals: usize,
    pub(crate) args: usize,
    pub(crate) waitfor: bool,
    /// DMB proc metadata used by `/procpath` field reads (`name`, `desc`, `category`).
    pub(crate) name: u32,
    pub(crate) desc: u32,
    pub(crate) verb_cat: u32,
    /// Verbatim proc-header fields copied into the client's `0x0011` verb frame.
    pub(crate) head: u8,
    pub(crate) src: u8,
    pub(crate) flags: u8,
    pub(crate) flags_ext: u32,
    pub(crate) ext_byte: u8,
}

/// Bits of a proc's settings word: the header flags byte, or the extended word
/// when that byte has 0x80 (pinned with dm.exe 516 output, see
/// `runtime/ticker.rs`).
#[allow(dead_code)] // the full bit set documents the DMB encoding
pub(crate) mod proc_flags {
    pub(crate) const HIDDEN: u32 = 0x01;
    /// `set src = List` rather than `set src in List`.
    pub(crate) const SRC_EQUALS: u32 = 0x02;
    pub(crate) const WAITFOR: u32 = 0x04;
    pub(crate) const BACKGROUND: u32 = 0x100;
    pub(crate) const INSTANT: u32 = 0x200;
}

impl ProcInfo {
    /// The proc's settings word (`proc_flags`).
    pub(crate) fn settings(&self) -> u32 {
        Self::settings_of(self.flags, self.flags_ext)
    }

    pub(crate) fn settings_of(flags: u8, flags_ext: u32) -> u32 {
        if flags & 0x80 != 0 { flags_ext } else { u32::from(flags) }
    }

    pub(crate) fn is_instant(&self) -> bool {
        self.settings() & proc_flags::INSTANT != 0
    }

    pub(crate) fn is_background(&self) -> bool {
        self.settings() & proc_flags::BACKGROUND != 0
    }
}

/// Post-call behaviour of a suspended frame when the callee's value is delivered.
/// Sleep suspends the *whole* call chain; each enclosing frame stores the continuation
/// of the call site (pc after the call, stack before the result push) plus the action
/// that the call site would have performed with the callee's value.
#[derive(Clone, Copy)]
pub(crate) enum ResumeAction {
    /// Continue without consuming a value (statement-position call, spawn, ...).
    None,
    /// Push the callee's return value.
    Push,
    /// Discard the callee's return value.
    Discard,
    /// Store truthiness in `f.flag` and push the value (`..()` in a condition, 0x2c).
    PushSetFlag,
    /// Push a fixed value instead of the callee's (`new()` ignores `New`'s result).
    PushConst(Val),
}

/// One suspended frame of a call chain. `frames[0]` is the innermost (deepest) frame.
#[derive(Clone)]
pub(crate) struct Cont {
    pub(crate) words: Vec<u32>,
    pub(crate) pc: usize,
    pub(crate) stack: Vec<Val>,
    pub(crate) f: Frame,
    pub(crate) proc: usize,
    pub(crate) action: ResumeAction,
    /// Set on the outermost frame of an engine call that slept
    /// (`runtime/lifecycle.rs`): its return value is reported under this id.
    pub(crate) hook: Option<u32>,
    /// On the outermost frame of a sleeping `client/Stat` call: the client whose
    /// stat cycle ends when this chain returns (DD's Stat completion callback).
    pub(crate) stat_cycle: Option<u32>,
}

/// The DM value an `input()`/`alert()` answer resolves to. Wire kinds 2/1/0
/// map to Text/Num/Null; an in-list choice echoes a server-registered
/// `(kind, value)` pair, which the net loop resolves to its list index.
#[derive(Clone, Debug)]
pub(crate) enum PromptValue {
    Text(String),
    Num(f32),
    Null,
    ListIndex(usize),
}

/// Parked prompt state. `choices` is the `in <list>` snapshot in wire order so
/// a resolved `(kind, value)` can be turned back into the original DM value.
#[derive(Clone)]
pub(crate) struct PromptWait {
    pub(crate) id: u32,
    pub(crate) choices: Vec<Val>,
}

#[derive(Clone)]
pub(crate) struct TaskState {
    pub(crate) frames: Vec<Cont>,
    pub(crate) wake: u64,
    /// Set while the task is parked on a `winget` reply (0x10d): the request id
    /// whose answer resumes it. `wake` is u64::MAX so the tick drain skips it.
    pub(crate) winget: Option<u32>,
    /// Set while the task is parked on an `input()`/`alert()`/`MeasureText()`
    /// reply: `wake` is u64::MAX so the tick drain skips it.
    pub(crate) prompt: Option<PromptWait>,
}

/// One VM-issued client message, queued for the net loop to deliver. Clients are
/// VM object ids of `/client` instances; an empty vec means every connected client
/// (a `world` target).
#[derive(Clone, Debug)]
pub(crate) enum Outbound {
    /// `target << text` (0x03/0x04) aimed at a client.
    Output { clients: Vec<u32>, text: String, control: Option<String> },
    /// `target << output(text, control)` (WinOutput, 0x10b).
    WinOutput { clients: Vec<u32>, text: String, control: String },
    /// `target << browse(body[, options])` (0xaa/0xab). `close` marks a null
    /// body (0x0084 flag 1).
    Browse { clients: Vec<u32>, body: String, options: String, close: bool },
    /// `target << browse_rsc(file, name)` (0x27). The net loop stamps the bytes
    /// into its resource manifest; the client pulls them by the cache name.
    BrowseRsc { clients: Vec<u32>, data: Vec<u8>, name: String },
    /// `winset(player, control, params)` (0x10c).
    WinSet { clients: Vec<u32>, control: String, params: String },
    /// `winget(player, control, params)` (0x10d) / `winexists` (0x118): query
    /// only. The client's reply resumes the parked proc through `Vm::resolve_winget`.
    /// `flag` is 0 for winget, 1 for winexists.
    WinGet { client: u32, control: String, prop: String, req: u32, flag: u8 },
    /// `client.MeasureText(text, style, width)` (0x00fc): the client measures
    /// maptext and its answer resumes the parked proc through `Vm::resolve_prompt`.
    MeasureText { client: u32, text: String, style: String, width: u16, req: u32 },
    /// A DM `/client` object was destroyed (setting the attached mob's key
    /// empty); the net loop closes the matching connection.
    Disconnect { client: u32 },
    /// `input(...)` (0x0c1/0x0c6): the client's answer resumes the parked proc
    /// through `Vm::resolve_prompt`. `choices` carries `(display, kind, value,
    /// DM value)` for `in <list>` prompts; the net loop answers 0x0064/0x0063
    /// from it and maps the echoed `(kind, value)` back to the DM value.
    InputPrompt {
        client: u32,
        id: u32,
        title: String,
        default: String,
        message: String,
        mask: u32,
        filter: u8,
        filter_kind: u8,
        choices: Vec<(String, u8, u32, Val)>,
    },
    /// `alert(...)` (0x018): the client's button answer resumes the parked proc.
    AlertRequest { client: u32, id: u32, message: String, title: String, buttons: Vec<String> },
    /// `target << sound(...)`: the client plays (or updates) a sound channel.
    /// `resource_id` is the CRC of the sound file in the resource manifest.
    Sound { clients: Vec<u32>, sound: SoundPlay },
    /// `flick(icon, object)` (0x05c): temporarily play `state` on `object`.
    /// `kind` is the wire atom kind of `object`; `clients` uses the same
    /// broadcast/`/client` conventions as the other outbound actions.
    Flick { clients: Vec<u32>, object: u32, kind: u8, state: String },
    /// The `0x006a` frame at the end of a client's stat cycle.
    StatPanel { client: u32, frame: super::statpanel::StatFrame },
    /// An already-encoded client frame (`link()` 0x0079, `winclone` 0x00b1,
    /// `winshow` 0x00b2): sent unchanged to every target.
    Frame { clients: Vec<u32>, typ: u16, body: Vec<u8> },
    /// A whole-file push (`ftp()`, `run()`, `target << file`): a 0x009f
    /// offer carrying `params` (`##action=...`), then the bytes as the
    /// client pulls them.
    FileSend { clients: Vec<u32>, res_id: u32, file_type: u8, name: String, params: String, data: Vec<u8> },
}

/// The fields `0x006d` carries. Mirrors Fugue's decoder:
/// `[resID u32][repeat u8][wait u8][channel u8][volume u16]` then an optional
/// marker block.
pub(crate) use super::super::net::messages::SoundFields as SoundPlay;

pub(crate) enum Outcome {
    Done(Val),
    Yielded,
}

pub(crate) struct Vm<'a> {
    pub(crate) engine: crate::engine::Engine, // vc: bridge
    pub(crate) regex_store: super::regex::RegexStore,
    pub(crate) database_store: super::database::DatabaseStore,
    pub(crate) boot_progress: Option<&'a super::progress::BootProgress>,
    pub(crate) icon_store: super::icons::IconStore<'a>,
    pub(crate) icon_field: u32,
    pub(crate) name_id: u32,
    pub(crate) boot_audit: Option<RefCell<super::scheduler::BootAudit>>,
    pub(crate) var_names: &'a [u32],
    pub(crate) world: Rc<WorldState>,
    /// DMB id width. Small-ID worlds reserve `0x86` atom bits on the wire;
    /// large-ID worlds reserve `0x200` instead.
    pub(crate) large_ids: bool,
    pub(crate) mob_classes: &'a [u32],
    pub(crate) instance_prototypes: Vec<(Val, u32)>,
    pub(crate) mob_vision: Rc<Vec<Option<MobVision>>>,
    pub(crate) lists: &'a [Vec<u32>],
    pub(crate) procs: &'a [ProcInfo],
    /// DMB verb-argument proc ids, indexed by a c2s 0x003f / 0x0039 `Filter`.
    pub(crate) argprocs: &'a [u32],
    pub(crate) proc_refs: RefCell<Vec<std::rc::Weak<super::proc_refs::ProcRef>>>,
    /// Interned string id of `len` (built-in list length var).
    pub(crate) len_id: u32,
    pub(crate) globals: Rc<RefCell<Vec<Val>>>,
    pub(crate) global_vars: Rc<GlobalVars>,
    pub(crate) objects: Rc<RefCell<Vec<ObjSlot>>>,
    pub(crate) dmlists: Rc<RefCell<Vec<Vec<Val>>>>,
    pub(crate) assoc: Rc<RefCell<Vec<Assoc>>>,
    pub(crate) strings: &'a [String],
    pub(crate) strings_rc: Rc<Vec<String>>,
    pub(crate) key_ids: Rc<Vec<u32>>,
    pub(crate) ckey_ids: Rc<Vec<u32>>,
    pub(crate) string_raw: &'a [Vec<u8>],
    pub(crate) class_paths: &'a [String],
    /// DMB class-record initial object names, by class id.
    pub(crate) class_obj_names: &'a [String],
    /// Built lazily by `text2path`. The old linear scan cost ~40 ms per tick
    /// while TG built map-model caches, because the DM calls it thousands of times.
    pub(crate) class_index: RefCell<HashMap<String, usize>>,
    pub(crate) class_parents: &'a [u32],
    pub(crate) proc_class: &'a [u32],
    pub(crate) proc_suffix: &'a [String],
    pub(crate) proc_index: &'a HashMap<String, usize>,
    pub(crate) method_index: std::cell::OnceCell<HashMap<&'a str, HashMap<&'a str, usize>>>,
    pub(crate) previous_proc: &'a [Option<usize>],
    pub(crate) type_order: &'a [usize],
    /// Class ids under each queried type root, in `type_order`. DMB classes are
    /// immutable after load, so this only removes the repeated hierarchy scan
    /// that `typesof()`/`typecacheof()` perform; a fresh DM list is still
    /// returned on every call.
    pub(crate) type_descendants: RefCell<HashMap<u32, Rc<Vec<usize>>>>,
    pub(crate) proc_paths: &'a [String],
    pub(crate) class_defaults: Rc<Vec<Vec<(u32, Val)>>>,
    pub(crate) class_list_defaults: Rc<Vec<Vec<(u32, u32)>>>,
    pub(crate) dmb_defaults: Rc<Vec<Vec<(u32, Val)>>>,
    pub(crate) pending: RefCell<super::task_queue::TaskQueue>,
    /// Cached name → interned-id sets for the wire's structural field reads. The
    /// DMB has ~386k strings and HUD generation asks for the same ~20 names for
    /// every screen atom, so rescanning the table per read dominates refreshes.
    pub(crate) wire_field_ids: RefCell<HashMap<String, Vec<u32>>>,
    /// Client-bound output/browse/winset/winget messages waiting for the net loop.
    pub(crate) outbound: RefCell<Vec<Outbound>>,
    /// Per-client legacy stat panels (`stat()`/`statpanel()`, `client/Stat`).
    pub(crate) stat: RefCell<super::statpanel::StatLinks>,
    /// Object ids whose `verbs` list was mutated and whose appearance therefore
    /// needs to be refreshed on the wire.
    pub(crate) verb_updates: RefCell<Vec<u32>>,
    /// Map from a DM list id to the object whose `verbs` field holds it. Populated
    /// when clients are created so `list.Add`/`Remove` can flag appearance changes.
    pub(crate) verb_list_owners: RefCell<HashMap<u32, u32>>,
    /// Each client's `images` list and the changes waiting for the net layer
    /// (client_images.rs).
    pub(crate) client_images: RefCell<super::client_images::ClientImages>,
    /// Last winget request id handed out (monotonic, never 0).
    pub(crate) winget_next: Cell<u32>,
    /// Interned string id of the `client` field, for mob → client routing.
    pub(crate) client_field: u32,
    /// Interned string ids of the `mob` field, for client → mob assignment.
    pub(crate) mob_ids: Rc<Vec<u32>>,
    /// VM ids of live `/client` objects, newest last.
    pub(crate) vm_clients: RefCell<Vec<u32>>,
    pub(crate) now: Cell<u64>,
    /// dd.exe's generator (Mersenne Twister, seeded by `rand_seed`).
    pub(crate) rng: RefCell<super::pure::MtRand>,
    pub(crate) dyn_strings: Rc<RefCell<Vec<String>>>,
    pub(crate) intern: Rc<RefCell<HashMap<String, u32>>>,
    /// Every DMB string-table id spelling each name (the table has duplicates),
    /// built on first use so name lookups don't scan the whole table.
    pub(crate) static_string_ids: std::cell::OnceCell<HashMap<String, Vec<u32>>>,
    pub(crate) tag_class_defaults: std::cell::OnceCell<(usize, Vec<Option<Val>>)>,
    /// Stable reference-counted views of interned strings. Hot builtins such as
    /// `/regex/proc/Find` used to clone the entire subject on every call; TG's
    /// map parser calls it hundreds of times per tick with the same 190 KiB text.
    pub(crate) string_cache: RefCell<HashMap<u32, Rc<String>>>,
    pub(crate) base_dir: String,
    pub(crate) cur_proc: Cell<usize>,
    pub(crate) call_stack: RefCell<Vec<usize>>,
    pub(crate) debug: DebugFlags,
    pub(crate) lenient: bool,
    pub(crate) serve: bool,
    pub(crate) gv_newop_seen: Cell<u32>,
    /// Set when a synchronous callee suspended (sleep); the enclosing exec frame must
    /// store its continuation and unwind instead of continuing with a null result.
    pub(crate) suspended: Cell<bool>,
    pub(crate) sleep_seen: Cell<u32>,
    pub(crate) crash_seen: Cell<u32>,
    /// Open `try` blocks across every frame on the native call stack, plus the suspended
    /// outer frames of a resumed chain. While non-zero, a runtime error unwinds to the
    /// nearest one instead of being reported.
    pub(crate) open_tries: Cell<usize>,
    /// The value of the `throw` that produced the current error, if any.
    pub(crate) pending_throw: Cell<Option<Val>>,
    /// Guards against a failing `/world/Error` recursively invoking itself.
    pub(crate) in_error_handler: Cell<bool>,
    /// The atom whose `Cross` failed inside the most recent built-in `Enter`; the
    /// built-in `Move` bumps it.
    pub(crate) move_obstacle: Cell<Option<Val>>,
    /// Active calls with their src/args/current line, parallel to `call_stack`.
    pub(crate) trace: RefCell<Vec<super::errors::TraceFrame>>,
    /// Where the error currently unwinding started.
    pub(crate) error_origin: RefCell<Option<super::errors::ErrorOrigin>>,
    /// Uncaught errors grouped by (message, file, line).
    pub(crate) error_sites: RefCell<super::errors::ErrorSites>,
    /// `--error-sites`: print the grouped summary when the run ends.
    pub(crate) error_sites_enabled: bool,
    /// Interned immutable appearances (`appearance::APPEARANCE` values).
    pub(crate) appearances: RefCell<super::appearance::AppearanceStore>,
    /// String id of the `appearance` var, resolved on first use.
    pub(crate) appearance_var: Cell<u32>,
    /// String ids of `overlays`, `underlays` and `verbs`, resolved on first use.
    pub(crate) overlay_vars: Cell<Option<[u32; 8]>>,
    pub(crate) copy_seen: Cell<u32>,
    pub(crate) tag3e_seen: Cell<u32>,
    pub(crate) master_completed: Cell<Option<u64>>,
    pub(crate) proc_calls: Cell<u32>,
    pub(crate) type_field: u32,
    /// Objects built from a BYOND built-in type (`/sound`, `/savefile`,
    /// `/generator`, ...) rather than a DMB class. They have no class id, so the
    /// tag and type path for `istype`, `"[x]"` and `x.type` live here.
    pub(crate) builtin_types: RefCell<HashMap<u32, BuiltinType>>,
    /// Native generator values (tag 0x45) by id, made by MakeGenerator. Like lists
    /// and objects they are never freed.
    pub(crate) generators: RefCell<Vec<super::generator::Generator>>,
    /// The single default identity matrix shared by atom `transform` values.
    /// Matrix procs mutate in place, so this object must be copied before any
    /// write or one atom's `transform.Scale()` would change every atom.
    pub(crate) shared_transform: Cell<u32>,
    /// End of the shared class matrices: object ids `shared_transform..end` are the
    /// identity and each class's compiled `transform`, all copied before a write.
    pub(crate) shared_transform_end: u32,
    /// Interned string id of the atom `transform` var, whose value is copied on
    /// read like BYOND's built-in matrix-valued vars.
    pub(crate) transform_id: u32,
    /// Open `/savefile` handles and their trees (`savefile_vm.rs`).
    pub(crate) savefiles: RefCell<super::savefile_vm::SavefileStore>,
    /// Per class: the declared vars a savefile's default `Write()` stores, in
    /// declaration order (no tmp, global, static or const vars).
    pub(crate) class_saved_vars: Rc<Vec<Vec<u32>>>,
    /// The most recent savefile `Index`, as `(object, key, frame address, stack
    /// position of the pushed value)`. `Index` produces a plain value, so the
    /// `<<`/`>>` that consumes that exact stack slot reads the binding from here.
    pub(crate) last_savefile_slot: RefCell<Option<(u32, String, usize, usize)>>,
    /// `world.SetConfig` storage: config set -> parameter -> value.
    pub(crate) config_sets: RefCell<HashMap<String, HashMap<String, Val>>>,
    /// Pending world shutdown (`runtime/lifecycle.rs`).
    pub(crate) lifecycle: super::lifecycle::WorldLifecycle,
    pub(crate) class_inits: Vec<u32>,
    pub(crate) class_init_overrides: Vec<Vec<u32>>,
    pub(crate) class_init_programs: RefCell<HashMap<u32, Option<Rc<super::initializers::Initializer>>>>,
    pub(crate) parents_rc: Rc<Vec<u32>>,
    /// Compiled appearance words from the DMB class table, for wire generation.
    pub(crate) class_flags_rc: Rc<Vec<u32>>,
    pub(crate) class_tags_rc: Rc<Vec<u8>>,
    pub(crate) parent_type_id: u32,
    pub(crate) contents_id: u32,
    pub(crate) x_id: u32,
    pub(crate) y_id: u32,
    pub(crate) z_id: u32,
    pub(crate) size_id: u32,
    pub(crate) vectors: Rc<RefCell<Vec<Vector>>>,
    pub(crate) genesis_seen: Cell<bool>,
    pub(crate) loc_id_spatial: u32,
    pub(crate) vars_id: u32,
    pub(crate) class_var_order: Rc<Vec<Vec<u32>>>,
    /// Declared field ids that have no special read/write behaviour, per class.
    /// Built lazily from `class_var_order` and `class_defaults`.
    pub(crate) plain_class_fields: std::cell::OnceCell<Vec<std::collections::HashSet<u32>>>,
    pub(crate) builtin_var_ids: Rc<HashMap<u8, Vec<u32>>>,
    pub(crate) world_var_ids: Rc<Vec<u32>>,
    pub(crate) vars_proxies: Rc<RefCell<HashMap<u32, VarProxy>>>,
    pub(crate) alist_ids: Rc<RefCell<std::collections::HashSet<u32>>>,
    pub(crate) density_id: u32,
    pub(crate) contents: Rc<RefCell<ContentsIndex>>,
    pub(crate) opacity_id: u32,
    pub(crate) view_size: (i32, i32),
    pub(crate) created_cfg: Cell<u32>,
    pub(crate) typekey_sets: Cell<u32>,
    pub(crate) err_log: RefCell<Vec<String>>,
}

/// The type path a `0x24` built-in type id names.
///
/// `dm.exe` emits these as a small integer instead of a string; a savefile is
/// id 0 (verified by disassembling `new /savefile()`). The generator, regex,
/// matrix and database datums are compiled as real DMB classes, so only ids seen
/// in practice are mapped. An unknown id stays unmapped rather than guessing.
pub(crate) fn builtin_type_path(id: u32) -> Option<&'static str> {
    match id {
        0 => Some("/savefile"),
        _ => None,
    }
}
pub(crate) fn class_type_tag(path: &str) -> u8 {
    // A whole path segment: `/mobile` is a datum, not a mob (dd.exe, builtinwrites T15).
    let under = |root: &str| {
        path.strip_prefix(root).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    };
    if under("/mob") {
        0x08
    } else if under("/obj") || under("/atom/movable") {
        // dd.exe: an /atom/movable/x instance is an obj (isobj, obj ref, loc set by new).
        0x09
    } else if under("/turf") {
        0x0A
    } else if under("/area") {
        0x0B
    } else {
        0x20
    }
}

pub(crate) fn val_eq(a: &Val, b: &Val) -> bool {
    if a.tag == 0x00 || b.tag == 0x00 {
        return a.tag == 0x00 && b.tag == 0x00;
    }
    if a.tag == 0x2A && b.tag == 0x2A {
        return a.as_f32() == b.as_f32();
    }
    a.tag == b.tag && a.data == b.data
}

/// `list.Find` on a modern (>512) DMB compares with dd.exe's ValuesEquiv: null is
/// the number 0, then the type byte and the raw 32-bit data word must match. This
/// differs from `val_eq`: null == 0, equal-bit NaN == NaN, and 0.0 != -0.0.
pub(crate) fn find_eq(a: &Val, b: &Val) -> bool {
    fn normalized(v: &Val) -> (u8, u32) {
        if v.tag == 0x00 { (0x2A, 0) } else { (v.tag, v.data) }
    }
    normalized(a) == normalized(b)
}

/// Flush a run of literal pattern bytes as text. DMB patterns are UTF-8, so
/// decoding byte-by-byte would turn `•` (e2 80 a2) into `â\u{80}¢`.
fn flush_literal(literal: &mut Vec<u8>, out: &mut String) {
    if !literal.is_empty() {
        out.push_str(&String::from_utf8_lossy(literal));
        literal.clear();
    }
}

pub(crate) fn dm_format_str(
    pat: &[u8],
    args: &[Val],
    render: impl Fn(Val, u8, u8) -> String,
    render_ref: impl Fn(Val) -> String,
) -> String {
    let mut out = String::new();
    let mut literal = Vec::new();
    let mut ai = 0usize;
    let mut i = 0usize;
    let mut article = 0;
    // The last value inserted, for `\s`.
    let mut last: Option<Val> = None;
    while i < pat.len() {
        let b = pat[i];
        if b == 0xFF {
            flush_literal(&mut literal, &mut out);
            i += 1;
            if i >= pat.len() {
                break;
            }
            let code = pat[i];
            i += 1;
            match code {
                1..=4 => {
                    if let Some(v) = args.get(ai) {
                        ai += 1;
                        out.push_str(&render(*v, code, article));
                        article = 0;
                        last = Some(*v);
                    }
                }
                // `[n]\th`: the value itself, as an integer, plus its ordinal
                // suffix; a non-number counts as 0 (OpenDream StringInterpolation5).
                5 => {
                    if let Some(v) = args.get(ai) {
                        ai += 1;
                        let n = if v.tag == 0x2A { v.as_f32() as i64 } else { 0 };
                        out.push_str(&ordinal(n));
                        last = Some(*v);
                    }
                }
                6..=9 => article = code,
                // `\s`: "s" unless the last value was the number 1.
                0x14 => {
                    if !last.is_some_and(|v| v.tag == 0x2A && v.as_f32() == 1.0) {
                        out.push('s');
                    }
                }
                // `\ref[x]`: the same text as `ref(x)`. TG's GET_TYPEID and
                // IS_NORMAL_LIST macros read the emitted type id directly.
                0x2a => {
                    if let Some(v) = args.get(ai) {
                        ai += 1;
                        out.push_str(&render_ref(*v));
                        last = Some(*v);
                    }
                }
                // `\roman[n]` / `\Roman[n]`: truncated; a non-number is "", NaN "-".
                0x2c | 0x2d => {
                    if let Some(v) = args.get(ai) {
                        ai += 1;
                        let text = match v.tag {
                            0x2A if v.as_f32().is_nan() => "-".to_owned(),
                            0x2A => roman(v.as_f32() as i32),
                            _ => String::new(),
                        };
                        out.push_str(&if code == 0x2d { text.to_uppercase() } else { text });
                        last = Some(*v);
                    }
                }
                _ => {}
            }
            continue;
        }
        if b < 32 && b != 9 && b != 10 && b != 13 {
            i += 1;
            continue;
        }
        literal.push(b);
        i += 1;
    }
    flush_literal(&mut literal, &mut out);
    out
}

/// `n` followed by its English ordinal suffix (`\th`).
fn ordinal(n: i64) -> String {
    let suffix = match (n % 100, n % 10) {
        _ if n < 0 => "th",
        (11..=13, _) => "th",
        (_, 1) => "st",
        (_, 2) => "nd",
        (_, 3) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

/// Lower-case Roman numeral (`\roman`): 0 is "", a negative gets "-", and
/// thousands repeat "m" without limit.
fn roman(n: i32) -> String {
    const DIGITS: [(u32, &str); 13] = [
        (1000, "m"), (900, "cm"), (500, "d"), (400, "cd"), (100, "c"), (90, "xc"),
        (50, "l"), (40, "xl"), (10, "x"), (9, "ix"), (5, "v"), (4, "iv"), (1, "i"),
    ];
    let mut out = String::new();
    if n < 0 {
        out.push('-');
    }
    let mut rest = n.unsigned_abs();
    for (value, digits) in DIGITS {
        while rest >= value {
            out.push_str(digits);
            rest -= value;
        }
    }
    out
}

/// Drop BYOND text-macro markers where dd.exe consumes them: file/debug-style
/// text rendering, `json_encode`, and `url_encode`. The compiler stores
/// `\improper`, `\proper`, `\red`, ... as 0xFF plus a code byte (0x01..=0x2D);
/// rustyond holds that 0xFF as U+FFFD. Leaving the pair in file/console text
/// would print the replacement symbol followed by an invisible control byte,
/// and leaving it in tgui's `url_encode(json_encode(payload))` puts U+FFFD in
/// the window title. Client wire messages are different: dd.exe sends the raw
/// pair, so they must use `text_macro_bytes` instead.
pub(crate) fn strip_text_markers(text: &str) -> Cow<'_, str> {
    let mut chars = text.chars().peekable();
    let mut out = String::with_capacity(text.len());
    let mut stripped = false;
    while let Some(c) = chars.next() {
        if c == '\u{fffd}' && chars.peek().is_some_and(|&n| ('\u{1}'..='\u{2d}').contains(&n)) {
            chars.next(); // the marker code byte
            stripped = true;
            continue;
        }
        out.push(c);
    }
    if stripped { Cow::Owned(out) } else { Cow::Borrowed(text) }
}

/// Compiled control bytes and their internal text representation denote one string.
pub(crate) fn text_bytes_match(raw: &[u8], text: &str) -> bool {
    raw == text.as_bytes()
        || text.contains('\u{fffd}') && raw == text_macro_bytes(text)
}

/// Turn rustyond's internal U+FFFD marker form back into the raw bytes dd.exe
/// puts on the client wire. This is the inverse of `String::from_utf8_lossy`
/// for BYOND's 0xFF + code text macros; it is used by appearance names and
/// client text messages, which dd.exe sends verbatim (`FText` preserves
/// `FF 15`/`FF 16`, `NetMsg::PutStr` copies bytes unchanged). A real U+FFFD
/// character, or a lone 0xFF with no code byte, is left as UTF-8.
pub(crate) fn text_macro_bytes(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{fffd}' && chars.peek().is_some_and(|&n| ('\u{1}'..='\u{2d}').contains(&n)) {
            out.push(0xFF);
            continue; // the code byte is encoded on the next pass
        }
        let mut buf = [0; 4];
        out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
    }
    out
}

pub(crate) fn format_val(v: &Val, strings: &[String]) -> String {
    match v.tag {
        _ if is_typepath_list_default(*v) => String::new(),
        0x00 => String::new(),
        0x2A => {
            let f = v.as_f32();
            // Integers print in full up to 2^24; past that it is `%g` (1e+08).
            if f.fract() == 0.0 && f.abs() <= 16_777_216.0 {
                format!("{}", f as i64)
            } else {
                super::execute::format_sigfigs(f, 6.0)
            }
        }
        0x06 => strings
            .get(v.data as usize)
            .cloned()
            .unwrap_or_else(|| format!("str#{}", v.data)),
        _ => format!("type{}", v.tag),
    }
}

impl Frame {
    /// The compiler cache is a live temporary until it is overwritten. Queue
    /// the value it held so a zero-count candidate can be checked at the next
    /// safe point once the cache stops pointing at it.
    pub(crate) fn set_cache(&self, value: Val) {
        super::refcount::candidate(self.cache.get());
        self.cache.set(value);
    }

    pub(crate) fn push_list(&self, items: Vec<Val>) -> u32 {
        let assoc_only = items.is_empty();
        let id = {
            let mut ls = self.dmlists.borrow_mut();
            for &item in &items {
                super::refcount::track_add(item);
            }
            ls.push(items);
            (ls.len() - 1) as u32
        };
        super::refcount::candidate(Val { tag: 0x28, data: id });
        let mut a = self.assoc.borrow_mut();
        if a.len() <= id as usize {
            a.resize(id as usize + 1, Assoc::default());
        }
        drop(a);
        if assoc_only {
            self.world.assoc_only.borrow_mut().insert(id);
        }
        id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_macro_markers_are_stripped_but_real_replacement_chars_are_not() {
        assert_eq!(strip_text_markers("\u{fffd}\u{16}AI Upload Area").as_ref(), "AI Upload Area");
        assert_eq!(strip_text_markers("x\u{fffd}\u{15}y\u{fffd}\u{2d}z").as_ref(), "xyz");
        assert_eq!(strip_text_markers("x\u{fffd}A").as_ref(), "x\u{fffd}A");
        assert_eq!(strip_text_markers("plain").as_ref(), "plain");
    }

    #[test]
    fn control_text_identity_does_not_fold_unrelated_invalid_utf8() {
        assert!(text_bytes_match(b"\xff\x15thing", "\u{fffd}\u{15}thing"));
        assert!(text_bytes_match(b"\xff\x16thing", "\u{fffd}\u{16}thing"));
        assert!(!text_bytes_match(b"\xffname", "\u{fffd}name"));
        assert!(!text_bytes_match(b"\xfe", "\u{fffd}"));
        assert!(text_bytes_match("real \u{fffd}".as_bytes(), "real \u{fffd}"));
    }

    #[test]
    fn text_macro_bytes_reconstruct_only_marker_pairs() {
        assert_eq!(text_macro_bytes("\u{fffd}\u{16}AI Upload Area"), b"\xff\x16AI Upload Area");
        assert_eq!(text_macro_bytes("x\u{fffd}\u{15}y\u{fffd}\u{2d}z"), b"x\xff\x15y\xff\x2dz");
        assert_eq!(text_macro_bytes("x\u{fffd}A"), "x\u{fffd}A".as_bytes());
        assert_eq!(text_macro_bytes("plain"), b"plain");
    }

    #[test]
    fn field_entries_preserve_sorted_order_and_exhaustion() {
        for count in 0..10 {
            let mut fields = Fields::default();
            for id in (0..count).rev() {
                fields.insert(id, Val::num(id as f32));
            }
            let mut entries = fields.entries();
            for id in 0..count {
                assert_eq!(entries.len(), (count - id) as usize);
                let (key, value) = entries.next().unwrap();
                assert_eq!(key, id);
                assert_eq!(value.as_f32(), id as f32);
            }
            assert_eq!(entries.len(), 0);
            assert!(entries.next().is_none());
            assert!(entries.next().is_none());
            fields.clear();
            assert!(fields.entries().next().is_none());
        }
    }

    #[test]
    fn timer_backlog_requires_more_than_500ms_late() {
        let due = Instant::now();
        assert!(!timer_backlogged(due, due));
        assert!(!timer_backlogged(due + Duration::from_millis(500), due));
        assert!(timer_backlogged(due + Duration::from_millis(501), due));
        assert!(!timer_backlogged(due, due + Duration::from_millis(1)));
    }

    #[test]
    fn world_timeofday_is_deciseconds_since_midnight() {
        let value = WorldState::realtimeofday();
        assert!((0.0..864_000.0).contains(&value), "timeofday={value}");
        assert_eq!(value.fract(), 0.0);
    }

    #[test]
    fn roman_numerals() {
        assert_eq!(roman(0), "");
        assert_eq!(roman(4), "iv");
        assert_eq!(roman(1994), "mcmxciv");
        assert_eq!(roman(-9), "-ix");
        assert_eq!(roman(5000), "mmmmm");
    }

    #[test]
    fn ordinal_suffixes() {
        let th = ordinal;
        assert_eq!([th(0), th(1), th(2), th(3), th(4), th(11), th(12), th(13), th(21), th(-1)],
            ["0th", "1st", "2nd", "3rd", "4th", "11th", "12th", "13th", "21st", "-1th"]);
    }
}

