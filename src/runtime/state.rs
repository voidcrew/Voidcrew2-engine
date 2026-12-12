//! Runtime value, frame, object, and VM state types.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::bytecode::*;
pub(crate) use crate::engine::phase::WorldOwner;
use crate::engine::phase::PhaseCell;
use crate::format::MobVision;
use super::refcount::counted;
use crate::engine::tiles::{TileMap, is_tile, tile_xyz};

#[path = "heap.rs"]
pub(crate) mod heap;
pub(crate) use heap::{ObjectArena, ObjectFields as Fields, ObjSlot};

#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) struct Val {
    pub(crate) tag: u8,
    pub(crate) data: u32,
}

pub(crate) use super::lists::{Assoc, ListRows};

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

impl WorldState {
    pub(crate) fn vector_type(&self) -> Val {
        Val { tag: 0x59, data: self.vector_class.unwrap_or(12) }
    }

    pub(crate) fn alist_type(&self) -> Val {
        Val { tag: 0x59, data: self.alist_class.unwrap_or(10) }
    }

    pub(crate) fn callee_type(&self) -> Val {
        Val { tag: 0x59, data: self.callee_class.unwrap_or(15) }
    }

    pub(crate) fn pixloc_type(&self) -> Val {
        Val { tag: 0x59, data: self.pixloc_class.unwrap_or(11) }
    }

    pub(crate) fn turf_at(&self, x: i32, y: i32, z: i32) -> Option<u32> {
        let grid = self.grid.borrow();
        let (w, h, d) = grid.dimensions;
        if x < 1 || y < 1 || z < 1 || x > w || y > h || z > d {
            return None;
        }
        if let Some(tiles) = &self.tiles {
            let id = crate::engine::tiles::tile_id(x as u16, y as u16, z as u16);
            return tiles.class_of(id).map(|_| id);
        }
        let idx =
            ((z - 1) as usize * h as usize + (y - 1) as usize) * w as usize + (x - 1) as usize;
        grid.turfs
            .get(idx)
            .copied()
            .filter(|&id| id != u32::MAX)
    }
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
    TilesReplaced { z: u16, x: u16, y: u16, w: u16, h: u16 },
    /// `world.maxx`/`maxy`/`maxz` changed.
    WorldResized,
}

/// Dedupe key for the map journal: the mutation kind and the atom it names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum MutationKey {
    TilesReplaced(u16,u16,u16,u16,u16),
    Created(u32),
    Deleted(u32),
    Moved(u32),
    Visual(u32),
    WorldResized,
}

impl MutationKey {
    fn of(mutation: &MapMutation) -> Self {
        match *mutation {
            MapMutation::TilesReplaced{z,x,y,w,h} => Self::TilesReplaced(z,x,y,w,h),
            MapMutation::Created(id) => Self::Created(id),
            MapMutation::Deleted(id) => Self::Deleted(id),
            MapMutation::Moved { id, .. } => Self::Moved(id),
            MapMutation::Visual(id) => Self::Visual(id),
            MapMutation::WorldResized => Self::WorldResized,
        }
    }
}

/// Unique id for a world instance, used by per-thread diagnostic throttles
/// such as `scheduler::log_memory`.
static NEXT_FILTER_EPOCH: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_filter_epoch() -> u64 {
    NEXT_FILTER_EPOCH.fetch_add(1, Ordering::Relaxed)
}

/// BYOND treats ordinary timers more than half a second late as backlogged.
/// This is independent of `world.tick_usage`, which is instantaneous elapsed
/// time in the current tick and may legitimately exceed 100.
pub(crate) const TIMER_BACKLOG_LATENESS: Duration = Duration::from_millis(500);

pub(crate) fn timer_backlogged(now: Instant, due: Instant) -> bool {
    now.saturating_duration_since(due) > TIMER_BACKLOG_LATENESS
}

pub(crate) struct WorldState {
    pub(crate) dm_profile: super::world_profile::WorldProfile,
    pub(crate) contents: PhaseCell<ContentsIndex>,
    pub(crate) globals: PhaseCell<Vec<Val>>,
    pub(crate) global_vars: GlobalVars,
    pub(crate) objects: PhaseCell<ObjectArena>,
    pub(crate) dmlists: PhaseCell<ListRows<super::lists::Positions>>,
    pub(crate) assoc: PhaseCell<ListRows<Assoc>>,
    pub(crate) control_freak: u16,
    pub(crate) show_verb_panel: bool,
    pub(crate) preload_rsc: u8,
    pub(crate) class_defaults: Vec<Vec<(u32, Val)>>,
    /// Compiled values that `settle_class_defaults` replaced in `class_defaults`,
    /// sorted by field. `initial()` and a read through a type path use them.
    pub(crate) class_initials: Vec<Vec<(u32, Val)>>,
    pub(crate) mob_default_keys: Vec<Option<(Val, Val)>>,
    pub(crate) multitile_classes: Vec<bool>,
    pub(crate) bound_x_id: u32,
    pub(crate) bound_y_id: u32,
    pub(crate) bound_width_id: u32,
    pub(crate) bound_height_id: u32,
    pub(crate) step_x_id: u32,
    pub(crate) step_y_id: u32,
    /// Field ids whose class default is a DMB list (tag 0x3E). A bare typepath
    /// read must return a non-list sentinel, not the first element.
    pub(crate) class_list_defaults: Vec<Vec<(u32, u32)>>,
    pub(crate) strings: Rc<Vec<String>>,
    pub(crate) atom_fields: std::cell::OnceCell<Box<[AtomField]>>,
    /// Every static spelling of `color`, for the alpha write of a matrix-coloured atom.
    pub(crate) color_fields: std::cell::OnceCell<Box<[u32]>>,
    /// Every static spelling of `alpha`, for color writes that carry alpha.
    pub(crate) alpha_fields: std::cell::OnceCell<Box<[u32]>>,
    /// Movables whose `particles` var was last assigned an object. The net layer
    /// reads each one's current value, so a stale id only costs one lookup.
    pub(crate) particle_holders: RefCell<std::collections::BTreeSet<u32>>,
    /// Counts writes that can change what a client is shown for `atom.particles`:
    /// the var itself and any var of a `/particles` datum.
    pub(crate) particles_epoch: Cell<u64>,
    /// Per class: is it `/particles` or a subtype. Filled by the net layer the
    /// first time it publishes particles; until then every datum write counts.
    pub(crate) particle_classes: std::cell::OnceCell<Box<[bool]>>,
    /// Clients whose `dir` or `color` changed since the last network pass
    /// (`Vm::queue_client_draws`): the client draws both, so it must be told.
    pub(crate) client_draws: RefCell<Vec<(u32, ClientDraw)>>,
    pub(crate) dyn_strings: PhaseCell<super::strings::StringPool>,
    pub(crate) tick_number: Rc<Cell<u64>>,
    pub(crate) client_input_ticks: RefCell<HashMap<u32, u64>>,
    /// Connected `/client` objects currently running `/client/New` before
    /// built-in `..()` has bound their mob. Stock DreamDaemon answers `winget`
    /// and `winexists` with `""` synchronously (no `0x00a9`, no proc park)
    /// until `..()` binds the mob (and allows them inside `mob/Login()` and
    /// after `..()`).
    pub(crate) clients_in_new_pre_parent: RefCell<std::collections::HashSet<u32>>,
    /// Current screen list ID to its first connected owner. Rebuilt after a
    /// client joins, leaves, or writes a screen field (including through vars).
    pub(crate) screen_owners: RefCell<Option<HashMap<u32, u32>>>,
    pub(crate) inactivity_id: u32,
    pub(crate) key_ids: Vec<u32>,
    pub(crate) ckey_ids: Vec<u32>,
    /// Interned string id of `len`, the only built-in var a list carries.
    pub(crate) len_id: u32,
    pub(crate) class_parents: Vec<u32>,
    pub(crate) class_tags: Vec<u8>,
    pub(crate) parent_type_id: u32,
    pub(crate) contents_id: u32,
    pub(crate) x_id: u32,
    pub(crate) y_id: u32,
    pub(crate) z_id: u32,
    pub(crate) size_id: u32,
    pub(crate) vectors: PhaseCell<Vec<Vector>>,
    pub(crate) pixlocs: PhaseCell<Vec<Pixloc>>,
    pub(crate) pixloc_id: u32,
    /// `(library, function)` pairs registered by `load_ext()`.
    pub(crate) loaded_ext: RefCell<Vec<(String, String)>>,
    pub(crate) loc_id_spatial: u32,
    pub(crate) density_id: u32,
    pub(crate) vars_id: u32,
    pub(crate) class_var_order: Vec<Vec<u32>>,
    /// Direct declaration table for each class. Static declarations point at live global slots.
    pub(crate) class_var_lists: Vec<u32>,
    pub(crate) builtin_var_ids: HashMap<u8, Vec<u32>>,
    pub(crate) world_var_ids: Vec<u32>,
    pub(crate) vars_proxies: PhaseCell<HashMap<u32, VarProxy>>,
    /// The collector keeps a weak handle to identify alist references in diagnostics.
    pub(crate) alist_ids: Rc<PhaseCell<std::collections::HashSet<u32>>>,
    pub(crate) bindings: Rc<crate::engine::vars::Bindings>,
    pub(crate) tiles: Option<Rc<TileMap>>,
    pub(crate) region_profile: Option<Box<super::region_profile::RegionProfile>>,
    pub(crate) grid: PhaseCell<MapGrid>,
    /// VM-owned journal drained by the net layer after each VM quiescence.
    pub(crate) mutations: RefCell<Vec<MapMutation>>,
    /// Journal position of each recorded (kind, atom), for O(1) dedupe.
    pub(crate) mutation_index: RefCell<HashMap<MutationKey, usize>>,
    pub(crate) lighting: crate::engine::lighting::Registry,
    pub(crate) liquids: crate::engine::liquids::Registry,
    /// A game that has never installed a holder needs no DM observation checks.
    pub(crate) has_planned_light_holders: Cell<bool>,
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
    pub(crate) initial_fields: HashMap<u32, Val>,
    pub(crate) dynamic_fields: PhaseCell<HashMap<u32, Val>>,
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
    pub(crate) next_object_creation: Rc<Cell<u32>>,
    /// Distinguishes worlds for per-thread diagnostic throttles (`scheduler::log_memory`).
    pub(crate) filter_epoch: Cell<u64>,
    /// Per-world filter owners, detached proxies, interned ids and list caches (`runtime/filters.rs`).
    pub(crate) filters: super::filters::FilterState,
    /// Movables examined by the last DM spatial query, before display filtering.
    pub(crate) range_members: RefCell<Vec<u32>>,
    /// Per-world `animate()` step lists and remembered target (`runtime/animate.rs`).
    pub(crate) animations: super::animate::AnimRegistry,
    /// Per-world Byondapi reference tables, awaits and cross-thread queue (`runtime/byondapi.rs`).
    pub(crate) byondapi: super::byondapi::ByondApiState,
    /// One monotonic order per world for `animate()` and `client.images` effects so
    /// the net loop can interleave messages from separate queues.
    pub(crate) next_vm_order: Cell<u64>,
    /// dd.exe's per-object "dir set" appearance bit (runtime/appearance.rs).
    pub(crate) alist_class: Option<u32>,
    pub(crate) vector_class: Option<u32>,
    pub(crate) callee_class: Option<u32>,
    pub(crate) pixloc_class: Option<u32>,
    pub(crate) client_class: Option<u32>,
    pub(crate) dir_set: super::appearance::DirSet,
    /// Lists killed with their owner (`runtime/lists.rs`).
    pub(crate) dead_lists: PhaseCell<super::id_pages::IdBits>,
    /// `/list`s whose vector is exactly their assoc keys in insertion order, so a
    /// new assoc key cannot already be an item and needs no linear membership scan.
    pub(crate) assoc_only: PhaseCell<super::id_pages::IdBits>,
    /// Native horizontal `atmos_adjacent_turfs` lists created by bulk terrain install.
    /// Any DM mutation clears the bit and taints the list's Z level so vertical
    /// `boundary_air` scans cannot skip mutated neighbor levels.
    pub(crate) native_adj: PhaseCell<super::id_pages::IdBits>,
    pub(crate) native_adj_tainted_z: PhaseCell<super::id_pages::IdBits>,
    pub(crate) native_adj_tainted_tiles: PhaseCell<HashMap<u16, std::collections::HashSet<u32>>>,
    pub(crate) native_adj_all_tainted: Cell<bool>,
    /// Lazy multiplicity index for large non-`assoc_only` lists so associative writes
    /// and membership queries stay O(1) even after mixed writes or hard-delete scrubs.
    pub(crate) pos_index: PhaseCell<HashMap<u32, super::PosIndex>>,
    /// Lists created by realizing a frame's `args` special list.
    pub(crate) args_lists: PhaseCell<super::id_pages::IdBits>,
    /// Live `.verbs` special lists (newest-first unique procpath sets).
    pub(crate) verb_lists: PhaseCell<super::id_pages::IdBits>,
    /// Datum ids lent to icons for their refs (`runtime/textref.rs`).
    pub(crate) lent_ids: super::textref::LentIds,
    pub(crate) tag_ids: std::cell::OnceCell<Vec<u32>>,
    pub(crate) tag_index: RefCell<HashMap<String, std::collections::BTreeSet<u32>>>,
    pub(crate) tagged_tiles: RefCell<std::collections::BTreeSet<u32>>,
    pub(crate) tag_defaults: std::cell::OnceCell<(usize, Vec<Option<Val>>)>,
    /// Maintained DM reference counts for objects and lists.
    pub(crate) ref_counts: Rc<RefCell<super::refcount::RefCounts>>,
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
    /// Work the serve loop did in that period. Zero until it has run a tick.
    pub(crate) busy: Cell<std::time::Duration>,
    pub(crate) cpu_id: u32,
    pub(crate) map_cpu_id: u32,
}

impl Default for TickerWorld {
    fn default() -> Self {
        Self {
            loop_budget: LOOP_BUDGET,
            cpu: Cell::new(0.0),
            map_cpu: Cell::new(0.0),
            busy: Cell::new(std::time::Duration::ZERO),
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

    /// A suspended frame gets its full budget again on return. A background
    /// frame also starts a new deadline and remembers its last budget park.
    pub(crate) fn resumed(self, budget: u32) -> Self {
        Self { parked_tick: self.parked_tick, ..Self::new(self.background, budget) }
    }
}

pub(crate) struct MapGrid {
    pub(crate) dimensions: (i32, i32, i32),
    pub(crate) turfs: Vec<u32>,
    pub(crate) positions: MapPositions,
}

pub(crate) type Coords = (i32, i32, i32);

pub(crate) struct MapPositions {
    pub(crate) arena: HashMap<u32, Coords>,
    pub(crate) tiles: Option<Rc<TileMap>>,
}

// Older movement and wire callers borrow tuples. Only these callers need a
// stable address. VM spatial reads use coords() and allocate nothing.
impl MapPositions {
    pub(crate) fn coords(&self, id: u32) -> Option<Coords> {
        if !is_tile(id) { return self.arena.get(&id).copied(); }
        self.tiles.as_ref()?.class_of(id)?;
        let (x,y,z) = tile_xyz(id);
        Some((x.into(), y.into(), z.into()))
    }
    pub(crate) fn get(&self, id: &u32) -> Option<&Coords> {
        if !is_tile(*id) { return self.arena.get(id); }
        self.tiles.as_ref()?.borrowed_coords(*id)
    }
    pub(crate) fn contains_key(&self, id: &u32) -> bool {
        self.coords(*id).is_some()
    }
}
impl std::ops::Deref for MapPositions {
    type Target = HashMap<u32, Coords>;
    fn deref(&self) -> &Self::Target { &self.arena }
}
impl std::ops::DerefMut for MapPositions {
    fn deref_mut(&mut self) -> &mut Self::Target { &mut self.arena }
}

impl WorldState {
    pub(crate) fn note_mutation(&self, mutation: MapMutation) {
        if mutation == MapMutation::WorldResized {
            if let Some(lights) = self.lighting.get() {
                lights.borrow_mut().resize(self);
            }
            if let Some(liquids) = self.liquids.get() {
                let (w, h, d) = self.grid.borrow().dimensions;
                liquids.borrow_mut().resize(w as u16, h as u16, d as u16);
            }
        }
        if let MapMutation::Visual(id) = mutation && is_tile(id) && let Some(tiles) = &self.tiles {
            tiles.band_watch.write(id);
            tiles.invalidate_look(id);
        }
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

    /// Next non-zero monotonic effect order for this world (`animate()` and `client.images`).
    pub(crate) fn next_vm_order(&self) -> u64 {
        let order = self.next_vm_order.get();
        let next = order.wrapping_add(1);
        self.next_vm_order.set(if next == 0 { 1 } else { next });
        if order == 0 { self.next_vm_order() } else { order }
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
                .or_else(|| self.initial_fields.get(&id).copied())
                .unwrap_or_else(Val::null),
        }
    }

    pub(crate) fn set(&self, id: u32, val: Val) {
        let val = match self.strings.get(id as usize).map(String::as_str) {
            Some("status" | "hub") if val.tag != 6 => Val::null(),
            Some("game_state") => Val::num(if val.tag == 0x2a {
                ((val.as_f32().clamp(-32767., 32767.) as i32) & 1) as f32
            } else { 0. }),
            _ => val,
        };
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
/// Runtime handle returned by `load_ext(library, function)` and consumed by `call_ext(handle)`.
pub(crate) const EXT_FN_TAG: u8 = 0x5B;
/// Runtime value tag for `/pixloc` (index into `WorldState::pixlocs`).
pub(crate) const PIXLOC_TAG: u8 = 0x5C;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Pixloc {
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) z: i32,
}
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

/// Temporary call operands. Most DM calls fit without allocating an argument vector.
pub(crate) enum CallArgs {
    Inline { len: u8, values: [Val; 4] },
    Owned(Vec<Val>),
}

impl std::ops::Deref for CallArgs {
    type Target = [Val];
    fn deref(&self) -> &[Val] {
        match self {
            Self::Inline { len, values } => &values[..usize::from(*len)],
            Self::Owned(values) => values,
        }
    }
}

impl From<Vec<Val>> for CallArgs {
    fn from(values: Vec<Val>) -> Self { Self::Owned(values) }
}

impl CallArgs {
    pub(crate) fn from_slice(args: &[Val]) -> Self {
        if args.len() > 4 { return Self::Owned(args.to_vec()); }
        let mut values = [Val::null(); 4];
        values[..args.len()].copy_from_slice(args);
        Self::Inline { len: args.len() as u8, values }
    }
}

/// Only empty, uniquely owned argument buffers go back in the execution context.
#[derive(Default)]
pub(super) struct CallBuffers {
    pub(super) args: Rc<Vec<Val>>,
    pub(super) locals: Vec<Val>,
    pub(super) stack: Vec<Val>,
}

impl CallBuffers {
    pub(super) fn prepare(&mut self, args: CallArgs, nargs: usize, nlocals: usize) {
        let dest = Rc::get_mut(&mut self.args).expect("pooled args have no other owners");
        match args {
            CallArgs::Owned(values) if values.capacity() >= nargs && !values.is_empty() => *dest = values,
            values => dest.extend_from_slice(&values),
        }
        dest.resize(dest.len().max(nargs), Val::null());
        self.locals.resize(nlocals, Val::null());
    }
}

pub(crate) fn frame_args(args: Vec<Val>) -> Rc<Vec<Val>> {
    thread_local! { static EMPTY: Rc<Vec<Val>> = Rc::default(); }
    if args.is_empty() { EMPTY.with(Rc::clone) } else { Rc::new(args) }
}

#[derive(Clone)]
pub(crate) struct Frame {
    pub(crate) profile_wall: Cell<Option<Instant>>,
    pub(crate) profile_fresh: Cell<bool>,
    pub(crate) detached_spawn: bool,
    pub(crate) proc_index: usize,
    pub(crate) proc_ref: RefCell<Option<Rc<super::proc_refs::ProcRef>>>,
    pub(crate) world: Rc<WorldOwner>,
    pub(crate) args: Rc<Vec<Val>>,
    pub(crate) args_list: Cell<Option<u32>>,
    pub(crate) locals: Vec<Val>,
    pub(crate) src: Val,
    pub(crate) usr: Val,
    pub(crate) dot: Val,
    /// The running slice retains its augmented operand until replacement, indexed access or yield.
    pub(crate) aug_rhs: Val,
    pub(crate) cache: Cell<Val>,
    pub(crate) cache_key: Cell<Val>,
    pub(crate) flag: bool,
    pub(crate) iters: Vec<IterState>,
    pub(crate) saved_iters: Vec<IterState>,
    /// Open `try` blocks in this frame, innermost last.
    pub(crate) tries: Vec<TryFrame>,
    /// Uncaught error in this frame has already dispatched `world/Error`.
    pub(crate) error_reported: bool,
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
    let cache = f.cache.get();
    if cache.tag == 0x29 {
        Some(cache.data as usize)
    } else if cache.tag == super::appearance::APPEARANCE {
        None
    } else if f.src.tag == 0x29 {
        Some(f.src.data as usize)
    } else {
        None
    }
}


pub(crate) fn object_loc(f: &Frame, id: u32) -> Option<u32> {
    f.heap().loc_of(id)
}

/// Record a runtime `dir` write for dd.exe's "dir set" appearance bit.
pub(crate) fn note_dir_write(f: &Frame, object: u32, old: Option<Val>, new: Val) {
    let Some(class) = f.heap().class_of(object) else { return };
    let tag = f.world.class_tags.get(class as usize).copied().unwrap_or(0);
    f.world.dir_set.note_write(object, class, tag, old, new);
}

pub(crate) fn object_tag(f: &Frame, id: u32) -> u8 {
    f.heap().kind_of(id)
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
    let fields = f.world.class_list_defaults.get(class_id as usize)?;
    let index = fields.binary_search_by_key(&field, |(id, _)| *id).ok()?;
    Some(typepath_list_default(fields[index].1))
}


fn cell_rank(dimensions: (i32, i32, i32), coords: (i32, i32, i32)) -> usize {
    let (w, h, _) = dimensions;
    if w <= 0 || h <= 0 { return usize::MAX; }
    let (x, y, z) = (coords.0 - 1, coords.1 - 1, coords.2 - 1);
    if x < 0 || y < 0 || z < 0 { return usize::MAX; }
    (z as usize * h as usize + y as usize) * w as usize + x as usize
}

/// A movable entering a mapped area lands on its first usable turf in map order.
/// A dense mover skips dense turfs and turfs occupied by another dense atom.
/// An area without a usable turf is itself a valid off-map room.
fn area_destination(f: &Frame, mover: u32, area: u32) -> Option<u32> {
    let heap = f.heap();
    let dense = |id| heap.get(id, f.world.density_id).is_some_and(|v| v.truthy());
    let mover_dense = dense(mover);
    let contents = f.world.contents.borrow();
    let fits = |turf| !mover_dense || (!dense(turf)
        && !contents.get(turf).iter().any(|&id| id != mover && dense(id)));

    if let Some(tiles) = &f.world.tiles {
        let first = tiles.first_in_area(area)?;
        if fits(first) { return Some(first); }
        let mut row = Vec::new();
        for z in tile_xyz(first).2..=tiles.dims().2 {
            tiles.area_tiles(area, z, &mut row);
            if let Some(turf) = row.iter().copied().find(|&turf| fits(turf)) {
                return Some(turf);
            }
        }
        return None;
    }

    let grid = f.world.grid.borrow();
    contents.get(area).iter().copied()
        .filter_map(|turf| {
            if heap.kind_of(turf) != 0x0a { return None; }
            let (x, y, z) = grid.positions.coords(turf)?;
            fits(turf).then_some(((z, y, x), turf))
        })
        .min_by_key(|&(position, _)| position)
        .map(|(_, turf)| turf)
}

pub(crate) fn sync_extra_locs(f: &Frame, id: u32) {
    let loc = object_loc(f, id);
    let anchor = loc.filter(|&l| object_tag(f, l) == 0x0a);
    let Some(anchor) = anchor else {
        if !f.world.contents.borrow().extra_locs.is_empty() {
            f.world.contents.borrow_mut().clear_extra_locs(id);
        }
        return;
    };
    let heap = f.heap();
    let Some(class) = heap.class_of(id) else { return };
    let w = &f.world;
    let is_mt_class = w.multitile_classes.get(class as usize).copied().unwrap_or(false);
    let has_existing = f.world.contents.borrow().has_extra_locs(id);
    if !is_mt_class
        && !has_existing
        && (w.bound_width_id == 0xFFFF || heap.own(id, w.bound_width_id).is_none())
        && (w.bound_height_id == 0xFFFF || heap.own(id, w.bound_height_id).is_none())
        && (w.bound_x_id == 0xFFFF || heap.own(id, w.bound_x_id).is_none())
        && (w.bound_y_id == 0xFFFF || heap.own(id, w.bound_y_id).is_none())
        && (w.step_x_id == 0xFFFF || heap.own(id, w.step_x_id).is_none())
        && (w.step_y_id == 0xFFFF || heap.own(id, w.step_y_id).is_none())
    {
        return;
    }
    let Some(pos) = w.grid.borrow().positions.coords(anchor) else { return };
    let dims = w.grid.borrow().dimensions;
    let num = |name: &str, default: f32| {
        let fid = match name {
            "bound_x" => w.bound_x_id,
            "bound_y" => w.bound_y_id,
            "bound_width" => w.bound_width_id,
            "bound_height" => w.bound_height_id,
            "step_x" => w.step_x_id,
            "step_y" => w.step_y_id,
            _ => 0xFFFF,
        };
        if fid == 0xFFFF {
            return default;
        }
        heap.get(id, fid)
            .filter(|v| v.tag == 0x2A)
            .map_or(default, |v| v.as_f32())
    };
    let size = (w.tile_w, w.tile_h);
    let mut extra = Vec::new();
    for (x, y, z) in super::appearance::bound_cells(pos, size, dims, num) {
        if let Some(turf) = w.turf_at(x, y, z)
            && turf != anchor
        {
            extra.push(turf);
        }
    }
    f.world.contents.borrow_mut().set_extra_locs(id, extra);
}

pub(crate) fn set_loc(f: &Frame, id: u32, loc: Val) {
    #[cfg(feature = "vm-counters")]
    let _scope = crate::vm_counters::scopes::native("set_loc");
    let next_kind = if loc.tag == 0x29 { object_tag(f, loc.data) } else { 0 };
    let loc = if matches!(next_kind, 0x08..=0x0b) { loc } else { Val::null() };
    let loc = if next_kind == 0x0b && matches!(object_tag(f, id), 0x08 | 0x09) {
        area_destination(f, id, loc.data).map_or(loc, Val::object)
    } else {
        loc
    };
    if loc.tag == 0x29 && loc.data == id { return; }
    if matches!(next_kind, 0x08 | 0x09) {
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
    let class = f.heap().class_of(id);
    let kind = class.map(|c| f.world.class_tags.get(c as usize).copied().unwrap_or(0x20));
    let is_turf = kind == Some(0x0a);
    if class.is_some() {
        if is_turf {
            f.heap().set_untracked(id, f.world.loc_id_spatial, loc);
        } else {
            f.heap().set(id, f.world.loc_id_spatial, loc);
        }
        if !is_tile(id) {
            #[cfg(feature = "vm-counters")]
            let _scope = crate::vm_counters::scopes::native("contents index");
            let mut contents = f.world.contents.borrow_mut();
            if let Some(previous) = previous { contents.remove(previous, id); }
            if let Some(next) = next_data { contents.insert(next, id); }
            if previous_data != next_data {
                for owner in previous_data.into_iter().chain(next_data) {
                    super::refcount::RefCounts::guard_dirty(&f.world.ref_counts, true, owner);
                }
                if previous_data.is_some() { counted::track_remove(&f.world.ref_counts, Val::object(id)); }
                if next_data.is_some() { counted::track_add(&f.world.ref_counts, Val::object(id)); }
            }
        }
    }
    if matches!(kind, Some(0x08 | 0x09)) {
        sync_extra_locs(f, id);
    }
    if is_turf && previous_data != next_data {
        if let Some(reg) = f.world.lighting.get() {
            reg.borrow_mut().area_changed(&f.world, id);
        }
        f.world.note_mutation(MapMutation::Visual(id));
        if is_tile(id) { return; } // TileMap maintains the area coordinate on every area write.
        let coords = f.world.grid.borrow().positions.coords(id);
        if let Some(coords) = coords {
            let mut grid = f.world.grid.borrow_mut();
            // A turf leaving an area invalidates that area's cached first turf;
            // the next x/y/z read recomputes it from the grid. A turf joining
            // an area becomes its first turf if it is earlier in cell order.
            if let Some(area) = previous.filter(|&id| object_tag(f, id) == 0x0b) {
                if grid.positions.get(&area) == Some(&coords) {
                    grid.positions.remove(&area);
                }
            }
            if let Some(area) = next_data.filter(|_| next_kind == 0x0b) {
                let replace = grid.positions.get(&area).copied().is_none_or(|old| {
                    cell_rank(grid.dimensions, coords) < cell_rank(grid.dimensions, old)
                });
                if replace {
                    grid.positions.insert(area, coords);
                }
            }
        }
    }
    if previous_data != next_data && matches!(kind, Some(0x08 | 0x09)) {
        if let Some(tiles) = &f.world.tiles {
            if let Some(loc) = previous_data.filter(|id| is_tile(*id)) { tiles.move_member(loc, false); }
            if let Some(loc) = next_data.filter(|id| is_tile(*id)) { tiles.move_member(loc, true); }
        }
        f.world.light_moved(id, previous_data, next_data);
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
        f.world.class_path_tag(cid)
    }
}

/// BYOND `.vars` returns a *live* associative list of the object's variables:
/// declared vars in declaration order, then the built-in vars for the class's
/// object-tree type. Reads/writes through the list alias the object's vars.
pub(crate) fn make_global_vars(f: &Frame) -> Val {
    let id = f.world.global_vars.list.get().unwrap_or_else(|| {
        let keys = f.world.global_vars.entries.iter().map(|&(name, _, _)| Val { tag: 0x06, data: name }).collect();
        let id = f.push_list(keys);
        f.world.vars_proxies.borrow_mut().insert(id, VarProxy::Global);
        f.world.global_vars.list.set(Some(id));
        // `global.vars` is an engine-owned view with no DM slot to take its
        // last reference away.
        f.world.ref_counts.borrow_mut().pin_list(id);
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
    if matches!(cache.tag, 0x08 | 0x09 | 0x0A | 0x0B | 0x20 | IMAGE_PATH) {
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
        let cid = match f.heap().class_of(oid) {
            Some(class) => class as usize,
            None => return Val::null(),
        };
        (VarProxy::Obj(oid), Some(cid))
    };
    // Every read hands out the same list (`D.vars["vars"] == D.vars`, OpenDream
    // List/vars_list). Object views have a native owner memo, including its GC edge.
    let memo = match proxy {
        VarProxy::Global => return make_global_vars(f),
        VarProxy::World => f.world.dynamic_fields.borrow().get(&f.world.vars_id).copied(),
        VarProxy::Obj(oid) => f.world.ref_counts.borrow().vars_memo(oid),
    };
    if let Some(memo) = memo.filter(|v| v.tag == 0x28)
        && f.world.vars_proxies.borrow().get(&memo.data) == Some(&proxy)
    {
        return memo;
    }
    let mut keys: Vec<Val> = Vec::new();
    let mut seen: std::collections::HashSet<u32> = std::collections::HashSet::new();
    match proxy {
        VarProxy::Global => unreachable!(),
        VarProxy::World => {
            for id in f.world.world_var_ids.iter() {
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
            if let Some(order) = f.world.class_var_order.get(cid).filter(|_| class_vars) {
                for id in order {
                    if seen.insert(*id) {
                        keys.push(Val { tag: 0x06, data: *id });
                    }
                }
            }
            let tag = builtin_var_tag(f, cid);
            if let Some(list) = f.world.builtin_var_ids.get(&tag) {
                for id in list {
                    if seen.insert(*id) {
                        keys.push(Val { tag: 0x06, data: *id });
                    }
                }
            }
        }
    }
    let id = f.push_list(keys);
    f.world.vars_proxies.borrow_mut().insert(id, proxy);
    let list = Val { tag: 0x28, data: id };
    match proxy {
        VarProxy::Global => unreachable!(),
        VarProxy::World => {
            f.world.dynamic_fields.borrow_mut().insert(f.world.vars_id, list);
        }
        VarProxy::Obj(oid) => {
            f.world.ref_counts.borrow_mut().register_vars_view(oid, list);
        }
    }
    list
}

pub(crate) fn vars_known(f: &Frame, cid: usize, id: u32) -> bool {
    if id == f.world.vars_id {
        return true;
    }
    if let Some(order) = f.world.class_var_order.get(cid) {
        if order.contains(&id) {
            return true;
        }
    }
    if let Some(defaults) = f.world.class_defaults.get(cid) {
        if defaults.iter().any(|(k, _)| *k == id) {
            return true;
        }
    }
    let tag = builtin_var_tag(f, cid);
    if let Some(list) = f.world.builtin_var_ids.get(&tag) {
        if list.contains(&id) {
            return true;
        }
    }
    if f.world.bindings.find(cid as u32, id).is_some() {
        return true;
    }
    // An area inherits the atom's spatial vars, but dd.exe does not list them in
    // an area's `.vars`. They are still readable (loc null; x/y/z from its turfs),
    // so accept them here without changing the vars list.
    if tag == 0x0B && (id == f.world.loc_id_spatial || id == f.world.x_id || id == f.world.y_id || id == f.world.z_id) {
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
            let value = f.world.global_vars.entries.binary_search_by_key(&name, |&(name, _, _)| name).ok()
                .and_then(|i| f.world.globals.borrow().get(f.world.global_vars.entries[i].1).copied()).unwrap_or_else(Val::null);
            if value.tag == 0x52 { make_global_vars(f) } else { value }
        }
        VarProxy::World => {
            if name == f.world.contents_id {
                WORLD_CONTENTS
            } else {
                f.world.get(name)
            }
        }
        VarProxy::Obj(oid) => {
            let cid = match f.heap().class_of(oid) {
                Some(class) => class as usize,
                None => return Val::null(),
            };
            if name == f.world.vars_id {
                let old = f.cache.get();
                f.set_cache(Val::object(oid));
                let v = make_vars_list(f);
                f.set_cache(old);
                return v;
            }
            // A built-in datum (/sound, /matrix, ...) keeps its own vars on the slot.
            let stored = f.heap().own(oid, name).is_some();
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
            if let Ok(i) = f.world.global_vars.entries.binary_search_by_key(&name, |&(name, _, _)| name) {
                let (_, slot, flags) = f.world.global_vars.entries[i];
                if flags & 2 == 0 {
                    let mut globals = f.world.globals.borrow_mut();
                    counted::track_replace(&f.world.ref_counts, Some(globals[slot]), Some(val));
                    super::refcount::RefCounts::guard_dirty_global(&f.world.ref_counts, slot);
                    globals[slot] = val;
                }
            }
        }
        VarProxy::World => set_dm_world_field(f, name, val),
        VarProxy::Obj(oid) => {
            let cid = match f.heap().class_of(oid) {
                Some(class) => class as usize,
                None => return,
            };
            let stored = f.heap().own(oid, name).is_some();
            if name == f.world.vars_id || (!stored && !vars_known(f, cid, name)) {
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
    for _ in 0..f.heap().arena_len() {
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
    atom_coords_for_kind(f, id, object_tag(f, id))
}

pub(super) fn atom_coords_for_kind(f: &Frame, id: u32, tag: u8) -> Option<(i32, i32, i32)> {
    if tag == 0x0B {
        if let Some(tiles) = &f.world.tiles {
            let (x,y,z) = tile_xyz(tiles.first_in_area(id)?);
            return Some((x.into(), y.into(), z.into()));
        }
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
        let cell = grid.turfs.iter().position(|&turf| f.heap().loc_of(turf) == Some(id))?;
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
    f.world.grid.borrow().positions.coords(position_id)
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
    /// Sleep and other waits save the DM frame. The interpreter's augmented
    /// assignment scratch belongs to the active slice and is released on yield.
    pub(crate) fn parked(&self) -> Self {
        let mut saved = self.clone();
        vm_count!(parked_frames);
        saved.aug_rhs = Val::null();
        self.world.dm_profile.copy_active_wall(&saved);
        saved
    }

    pub(crate) fn argument(&self, index: usize) -> Val {
        let value = if let Some(id) = self.args_list.get() {
            self.lists().with_positions(id, |args| args.get(index).copied())
        } else {
            self.args.get(index).copied()
        };
        value.unwrap_or_else(Val::null)
    }

    pub(crate) fn argument_list(&self) -> Val {
        let id = self.args_list.get().unwrap_or_else(|| {
            let id = self.push_list(self.args.as_ref().clone());
            self.world.args_lists.borrow_mut().insert(id);
            self.args_list.set(Some(id));
            id
        });
        Val { tag: 0x28, data: id }
    }

    pub(crate) fn forwarded_args(&self) -> CallArgs {
        self.args_list.get().map_or_else(|| CallArgs::from_slice(&self.args), |id| self.list_items(id).into())
    }

    /// Every atom in the world in dd.exe's `for(x in world)` order: mobs, objs, areas,
    /// then turfs, each in creation order.
    fn world_atoms(&self) -> impl Iterator<Item = Val> + '_ {
        let heap = self.heap();
        let end = heap.arena_len();
        [0x08u8, 0x09, 0x0B, 0x0A].into_iter().flat_map(move |kind| {
            (0..end).filter(move |&id| heap.kind_of(id) == kind).map(Val::object)
        }).chain(self.world.tiles.iter().flat_map(|tiles| tiles.ids().filter(|&id| tiles.class_of(id).is_some()).map(Val::object)))
    }

    pub(crate) fn list_items(&self, id: u32) -> Vec<Val> {
        if id == WORLD_CONTENTS.data {
            return self.world_atoms().collect();
        }
        let contents = self.world.contents.borrow();
        if let Some((owner, kind)) = contents.atom_of_view(id) {
            return if kind == 0x0b {
                contents.area_items(self, owner).map(Val::object).collect()
            } else {
                contents.atom_items(owner).map(Val::object).collect()
            };
        }
        self.lists().positional_items(id)
    }

    /// Inspect the positional sequence without cloning ordinary list storage.
    /// World and atom contents views have no backing vector.
    pub(crate) fn with_list_positions<R>(&self, id: u32, visit: impl FnOnce(&[Val]) -> R) -> R {
        if id == WORLD_CONTENTS.data || self.world.contents.borrow().atom_of_view(id).is_some() {
            visit(&self.list_items(id))
        } else {
            self.lists().with_positions(id, visit)
        }
    }

    /// What `for (x in L)` visits: the vector of a `/list` (every key is in it), an
    /// alist's keys in tree order, or a world/area contents view.
    pub(crate) fn list_keys(&self, id: u32) -> Vec<Val> {
        if self.world.alist_ids.borrow().contains(&id) {
            return self.lists().items(id);
        }
        self.list_items(id)
    }

    pub(crate) fn contained_atoms(&self, id: u32) -> Vec<Val> {
        let contents = self.world.contents.borrow();
        if object_tag(self, id) == 0x0b {
            return contents.area_items(self, id).map(Val::object).collect();
        }
        contents.atom_items(id).map(Val::object).collect()
    }

    pub(crate) fn atom_contents_len(&self, list: u32) -> Option<usize> {
        let contents = self.world.contents.borrow();
        let (owner, kind) = contents.atom_of_view(list)?;
        Some(if kind == 0x0b {
            contents.area_items(self, owner).count()
        } else {
            contents.atom_items_len(owner)
        })
    }

    pub(crate) fn atom_contents_index(&self, list: u32, key: Val) -> Option<Val> {
        let contents = self.world.contents.borrow();
        let (owner, kind) = contents.atom_of_view(list)?;
        let index = key.as_f32() as usize;
        let found = index.checked_sub(1).and_then(|i| {
            if kind == 0x0b {
                contents.area_items(self, owner).nth(i)
            } else {
                contents.atom_items(owner).nth(i)
            }
        });
        Some(found.map_or_else(Val::null, Val::object))
    }

    pub(crate) fn world_contents_len(&self) -> usize {
        self.heap().live_atom_count()
    }

    pub(crate) fn world_contents_index(&self, key: Val) -> Val {
        let index = key.as_f32();
        if index >= 1.0 && index.fract() == 0.0 {
            return self.world_atoms().nth(index as usize - 1)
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

/// Every atom has one live contents view, created lazily on first read and
/// expired when the atom is deleted.
pub(super) fn atom_contents(f: &Frame, object: u32, kind: u8) -> Val {
    let existing = f.world.contents.borrow().atom_views.get(&object).copied();
    let id = existing.unwrap_or_else(|| {
        let id = f.push_list(Vec::new());
        {
            let mut contents = f.world.contents.borrow_mut();
            contents.atom_views.insert(object, id);
            contents.view_atoms.insert(id, (object, kind));
        }
        counted::track_add(&f.world.ref_counts, Val { tag: 0x28, data: id });
        super::refcount::RefCounts::guard_dirty(&f.world.ref_counts, true, object);
        id
    });
    Val { tag: 0x28, data: id }
}

/// The built-in vars of an image or mutable appearance that are computed rather than
/// stored (dd.exe, tests/probes_diff/imagetypes T35, T41, T45): x, y and z of the turf
/// it is on (zero anywhere else), `pixel_step_size`, which is `glide_size`,
/// `visibility` and an empty `contents`.
fn image_only_field(f: &Frame, object: u32, id: u32) -> Option<Val> {
    let w = &f.world;
    // Every field read of an object comes here: the flag rules nearly all of them out.
    if !w.atom_field(id)?.has(AtomField::IMAGE_COMPUTED) { return None; }
    let heap = f.heap();
    if !heap.class_of(object).is_some_and(|class| w.dir_set.is_image_class(class)) { return None; }
    if let Some(axis) = [w.x_id, w.y_id, w.z_id].iter().position(|&axis| axis == id) {
        let turf = heap.get(object, w.loc_id_spatial)
            .filter(|loc| loc.tag == 0x29 && object_tag(f, loc.data) == 0x0A);
        let coords = turf.and_then(|turf| atom_coords(f, turf.data)).unwrap_or((0, 0, 0));
        return Some(Val::num([coords.0, coords.1, coords.2][axis] as f32));
    }
    Some(match w.strings.get(id as usize)?.as_str() {
        "pixel_step_size" => {
            let glide = w.strings.iter().position(|s| s == "glide_size")?;
            heap.get(object, glide as u32).unwrap_or_else(|| Val::num(0.0))
        }
        "visibility" => Val::num(0.0),
        _ => Val { tag: 0x28, data: f.lists().create(Vec::new(), false) },
    })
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
                if let Some(value) = f.atom_contents_index(lst.data, key) {
                    return value;
                }
                let proxy_opt = f.world.vars_proxies.borrow().get(&lst.data).copied();
                if let Some(proxy) = proxy_opt {
                    if key.tag == 0x06 {
                        return vars_value(f, proxy, key.data);
                    }
                    if key.tag == 0x2a {
                        return f.lists().index_get(lst.data, key);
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
                    f.heap().class_of(subject.data).map(|class| class as usize)
                } else if matches!(subject.tag, 0x08 | 0x09 | 0x0A | 0x0B | 0x20 | IMAGE_PATH) {
                    Some(subject.data as usize)
                } else if subject.tag == CLIENT_BUILTIN_VARS_TAG {
                    f.world.client_class.map(|class| class as usize)
                } else {
                    None
                };
                if let Some(cid) = class_id {
                    // The DMB stores these startup settings in the world header,
                    // outside the per-class defaults consulted by DM initial().
                    if frame_class_is_client(f, cid)
                        && matches!(f.world.strings.get(*id as usize).map(String::as_str),
                            Some("control_freak" | "preload_rsc" | "show_verb_panel"))
                    {
                        return Val::null();
                    }
                    if let Some(compiled) = f.world.class_initial_value(cid as u32, *id) {
                        return compiled;
                    }
                    if let Some(defs) = f.world.class_defaults.get(cid) {
                        for (k, v) in defs {
                            if k == id {
                                if let Some(sentinel) = class_list_default(f, cid as u32, *id) {
                                    return sentinel;
                                }
                                let mut out = *v;
                                if out.tag == 0x3E {
                                    if let Some(&tag) = f.world.class_tags.get(out.data as usize) {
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
            if *id == f.world.inactivity_id && receiver.tag == 0x29
                && let Some(&since) = f.world.client_input_ticks.borrow().get(&receiver.data)
            {
                return Val::num(f.world.tick_number.get().saturating_sub(since) as f32 * f.world.tick_lag.get());
            }
            if receiver.tag == PIXLOC_TAG {
                let pix = f.world.pixlocs.borrow();
                if let Some(&p) = pix.get(receiver.data as usize) {
                    let tw = f32::from(f.world.tile_w).max(1.0);
                    let th = f32::from(f.world.tile_h).max(1.0);
                    if *id == f.world.x_id { return Val::num(p.x); }
                    if *id == f.world.y_id { return Val::num(p.y); }
                    if *id == f.world.z_id { return Val::num(p.z as f32); }
                    if *id == f.world.step_x_id { return Val::num((p.x - 1.0).rem_euclid(tw)); }
                    if *id == f.world.step_y_id { return Val::num((p.y - 1.0).rem_euclid(th)); }
                    if *id == f.world.loc_id_spatial {
                        let tx = (p.x - 1.0).div_euclid(tw) as i32 + 1;
                        let ty = (p.y - 1.0).div_euclid(th) as i32 + 1;
                        return f.world.turf_at(tx, ty, p.z).map_or_else(Val::null, Val::object);
                    }
                    if f.world.strings.get(*id as usize).is_some_and(|s| s == "type") {
                        return f.world.pixloc_type();
                    }
                }
                return Val::null();
            }
            if *id == f.world.pixloc_id && receiver.tag == 0x29 {
                let kind = f.heap().kind_of(receiver.data);
                if matches!(kind, 0x08..=0x0A) {
                    if let Some(turf) = atom_turf(f, receiver.data)
                        && let Some((tx, ty, tz)) = f.world.grid.borrow().positions.coords(turf)
                    {
                        let tw = f32::from(f.world.tile_w).max(1.0);
                        let th = f32::from(f.world.tile_h).max(1.0);
                        let (sx, sy) = if matches!(kind, 0x08 | 0x09) {
                            let sx = if f.world.step_x_id != 0xFFFF {
                                f.heap().get(receiver.data, f.world.step_x_id).filter(|v| v.tag == 0x2A).map_or(0.0, |v| v.as_f32())
                            } else { 0.0 };
                            let sy = if f.world.step_y_id != 0xFFFF {
                                f.heap().get(receiver.data, f.world.step_y_id).filter(|v| v.tag == 0x2A).map_or(0.0, |v| v.as_f32())
                            } else { 0.0 };
                            (sx, sy)
                        } else { (0.0, 0.0) };
                        let p = Pixloc {
                            x: (tx - 1) as f32 * tw + 1.0 + sx,
                            y: (ty - 1) as f32 * th + 1.0 + sy,
                            z: tz,
                        };
                        let mut pix = f.world.pixlocs.borrow_mut();
                        let idx = pix.len() as u32;
                        pix.push(p);
                        return Val { tag: PIXLOC_TAG, data: idx };
                    }
                    return Val::null();
                }
            }
            if receiver.tag == VEC_TAG {
                let vecs = f.world.vectors.borrow();
                if let Some(vec) = vecs.get(receiver.data as usize) {
                    if *id == f.world.x_id {
                        return Val::num(vec.x);
                    }
                    if *id == f.world.y_id {
                        return Val::num(vec.y);
                    }
                    if *id == f.world.z_id {
                        return Val::num(vec.z);
                    }
                    // `len` is the vector's dimension (2 or 3; tests/probes_diff/generator T7).
                    if *id == f.world.len_id {
                        return Val::num(f32::from(vec.dim));
                    }
                    if *id == f.world.size_id {
                        let z = if vec.dim >= 3 { vec.z } else { 0.0 };
                        return Val::num((vec.x * vec.x + vec.y * vec.y + z * z).sqrt());
                    }
                    // `V.len` is the dimension, 2 or 3 (dd.exe, builtinwrites T13).
                    if *id == f.world.len_id {
                        return Val::num(f32::from(vec.dim));
                    }
                    if f.world.strings.get(*id as usize).is_some_and(|s| s == "type") {
                        return f.world.vector_type();
                    }
                }
                return Val::null();
            }
            // `L.type` is /list, or /alist for an alist (OpenDream Stdlib/List/type).
            if receiver.tag == 0x28
                && *id != f.world.len_id
                && f.world.strings.get(*id as usize).is_some_and(|s| s == "type")
            {
                return if f.world.alist_ids.borrow().contains(&receiver.data) {
                    f.world.alist_type()
                } else {
                    LIST_TYPE
                };
            }
            if *id == f.world.vars_id {
                return make_vars_list(f);
            }
            if f.cache.get() == WORLD {
                if *id == f.world.contents_id {
                    return WORLD_CONTENTS;
                }
                return f.world.get(*id);
            }
            if *id == f.world.contents_id && let Some(object) = field_target(f) {
                let kind = object_tag(f, object as u32);
                if matches!(kind, 0x08..=0x0b) { return atom_contents(f, object as u32, kind); }
            }
            // `.len` is the built-in length var of a list (real BYOND: 516 accepts
            // `L.len` reads and `L.len = n` resizes the list).
            if *id == f.world.parent_type_id {
                let cache = f.cache.get();
                let cid = if cache.tag == 0x29 {
                    f.heap().class_of(cache.data).map(|class| class as usize)
                } else if matches!(cache.tag, 0x08 | 0x09 | 0x0A | 0x0B | 0x20 | IMAGE_PATH) {
                    Some(cache.data as usize)
                } else {
                    None
                };
                if let Some(cid) = cid {
                    let par = *f.world.class_parents.get(cid).unwrap_or(&0xFFFF);
                    if par != 0xFFFF && (par as usize) < f.world.class_tags.len() {
                        return Val {
                            tag: f.world.class_path_tag(par as usize),
                            data: par,
                        };
                    }
                }
                return Val::null();
            }
            if *id == f.world.x_id || *id == f.world.y_id || *id == f.world.z_id {
                let cache = f.cache.get();
                let is_atom = cache.tag == 0x29 && matches!(f.heap().kind_of(cache.data), 0x08..=0x0B);
                if is_atom {
                    if let Some((x, y, z)) = atom_coords(f, cache.data) {
                        return Val::num(if *id == f.world.x_id {
                            x as f32
                        } else if *id == f.world.y_id {
                            y as f32
                        } else {
                            z as f32
                        });
                    }
                    return Val::num(0.0);
                }
            }
            if receiver.tag == 0x29
                && let Some(value) = image_only_field(f, receiver.data, *id)
            {
                return value;
            }
            if *id == f.world.len_id {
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
                    if let Some(count) = f.atom_contents_len(lst.data) {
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
            if matches!(receiver.tag, 0x08 | 0x09 | 0x0A | 0x0B | 0x20 | IMAGE_PATH | CLIENT_BUILTIN_VARS_TAG) {
                let cid = if receiver.tag == CLIENT_BUILTIN_VARS_TAG {
                    let Some(c) = f.world.client_class else { return Val::null() };
                    c
                } else {
                    receiver.data
                };
                if f.world.strings.get(*id as usize).is_some_and(|s| s == "type") {
                    return receiver;
                }
                if let Some(sentinel) = class_list_default(f, cid, *id) {
                    return sentinel;
                }
                if let Some(compiled) = f.world.class_initial_value(cid, *id) {
                    return compiled;
                }
                if let Some(value) = class_default_value(
                    f.world.class_defaults.as_slice(),
                    f.world.class_tags.as_slice(),
                    cid,
                    *id,
                ) {
                    return value;
                }
                // Never src's value: a typepath's x/y/z are 0 and anything else
                // without a class default (vars, loc, ...) is null (dd.exe,
                // tests/probes_diff/typepathbuiltin).
                if *id == f.world.x_id || *id == f.world.y_id || *id == f.world.z_id {
                    return Val::num(0.0);
                }
                return Val::null();
            }
            field_target(f).and_then(|object| f.heap().get(object as u32, *id)).unwrap_or_else(Val::null)
        }
        Var::Global(n) => {
            let value = f.world.globals.borrow().get(*n).copied().unwrap_or(Val::null());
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
    f.world.dyn_strings.borrow_mut().intern(&f.world.strings, text, || f.proc_index, |_, _| true)
}

/// Local world metadata. The compiled default's public digest is installed at boot.
fn set_dm_world_field(f: &Frame, id: u32, mut value: Val) {
    if f.world.strings.get(id as usize).is_some_and(|name| name == "hub_password") {
        let digest = if value.tag != 6 {
            Vm::md5_text(b"")
        } else if let Some(s) = f.world.strings.get(value.data as usize) {
            Vm::md5_text(s.as_bytes())
        } else {
            let strings = f.world.dyn_strings.borrow();
            let text = strings.get(value.data as usize - f.world.strings.len());
            Vm::md5_text(text.as_deref().unwrap_or_default().as_bytes())
        };
        value = Val { tag: 6, data: intern_text(f, digest) };
    }
    f.world.set(id, value);
}

/// The two values stored by BYOND's linked `mob.key`/`mob.ckey` vars. Both
/// assignments take the same path: the original text becomes `key`, its
/// canonical `ckey()` form becomes `ckey`. Non-text and empty values clear both.
pub(crate) fn identity_values(f: &Frame, val: Val) -> (Val, Val) {
    if val.tag != 0x06 {
        return (Val::null(), Val::null());
    }
    let text = if let Some(text) = f.world.strings.get(val.data as usize) {
        text.clone()
    } else {
        val.data
            .checked_sub(f.world.strings.len() as u32)
            .and_then(|i| f.world.dyn_strings.borrow().get(i as usize).map(Cow::into_owned))
            .unwrap_or_default()
    };
    if text.is_empty() {
        return (Val::null(), Val::null());
    }
    let ckey = intern_text(f, super::text::ckey(&text));
    (val, Val { tag: 0x06, data: ckey })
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
            "tick_usage" | "map_cpu" | "view" | "cache_lifespan" => Some(format!("undefined variable world/var/{name}")),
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
    if name == "type" {
        return Some("Cannot write to datum.type.".to_owned());
    }
    (tag == 0x08 && name == "group").then(|| "Cannot write to mob.group.".to_owned())
}

#[derive(Clone, Copy, Default)]
enum AtomCoercion {
    #[default]
    None,
    Alpha,
    Plane,
    Offset,
    MapSize,
    SignedByte,
    Flag,
    Text,
    Color,
    ScreenLoc,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct AtomField {
    coercion: AtomCoercion,
    effects: u8,
}

impl AtomField {
    const VISUAL: u8 = 1;
    const LIGHT_INPUT: u8 = 2;
    pub(super) const HOLDER: u8 = 4;
    const PARTICLES: u8 = 8;
    /// Computed on an image (`image_only_field`).
    const IMAGE_COMPUTED: u8 = 16;

    pub(super) fn new(name: &str) -> Self {
        use AtomCoercion::*;
        let coercion = match name {
            "alpha" => Alpha,
            "plane" => Plane,
            "pixel_x" | "pixel_y" | "pixel_z" | "pixel_w" | "maptext_x" | "maptext_y" => Offset,
            "maptext_width" | "maptext_height" => MapSize,
            "invisibility" | "infra_luminosity" | "luminosity" => SignedByte,
            "density" | "opacity" | "override" | "mouse_drop_zone" => Flag,
            "name" | "desc" | "suffix" | "text" | "icon_state" | "maptext" | "render_source"
            | "render_target" => Text,
            "color" => Color,
            "screen_loc" => ScreenLoc,
            _ => None,
        };
        // Appearance fields plus placement offsets used by the draw index.
        let visual = matches!(
            name,
            "name" | "icon" | "icon_state" | "dir" | "layer" | "color" | "alpha"
                | "invisibility" | "pixel_x" | "pixel_y" | "pixel_w" | "pixel_z"
                | "bound_x" | "bound_y" | "step_x" | "step_y"
                | "glide_size" | "plane" | "blend_mode" | "render_source" | "render_target"
                | "appearance_flags" | "verbs" | "transform" | "opacity" | "density"
                | "mouse_opacity" | "mouse_drop_zone" | "animate_movement"
                | "maptext" | "maptext_width" | "maptext_height" | "maptext_x"
                | "maptext_y" | "suffix" | "text" | "luminosity" | "mouse_over_pointer"
                | "mouse_drag_pointer" | "mouse_drop_pointer" | "icon_w" | "icon_z" | "vis_flags"
                | "infra_luminosity" | "screen_loc" | "filters" | "overlays" | "underlays"
        );
        let input = crate::engine::lighting::names::is_light_input(name);
        let holder = crate::engine::lighting::names::is_holder_read(name);
        let effects = (u8::from(visual) * Self::VISUAL)
            | (u8::from(input) * Self::LIGHT_INPUT)
            | (u8::from(holder) * Self::HOLDER)
            | (u8::from(name == "particles") * Self::PARTICLES)
            | (u8::from(matches!(name, "x" | "y" | "z" | "pixel_step_size" | "visibility" | "contents")) * Self::IMAGE_COMPUTED);
        Self { coercion, effects }
    }

    pub(super) fn has(self, effect: u8) -> bool { self.effects & effect != 0 }

    fn is_alpha(self) -> bool { matches!(self.coercion, AtomCoercion::Alpha) }

    fn is_color(self) -> bool { matches!(self.coercion, AtomCoercion::Color) }

    pub(super) fn coerce(self, value: Val) -> Val {
        self.coerce_inner(value, false, false)
    }

    fn coerce_inner(self, value: Val, is_mutable: bool, empty_text: bool) -> Val {
        use AtomCoercion::*;
        let number = || {
            let x = value.as_f32();
            if x.is_nan() { 0. } else { x.trunc() }
        };
        match self.coercion {
            None | Color => value,
            Alpha => Val::num(number().clamp(0., 255.)),
            Plane => {
                let x = value.as_f32();
                Val::num(if !x.is_finite() { 0. } else { (x.trunc() as i64 as i16) as f32 })
            }
            Offset => Val::num(number().clamp(-32767., 32767.)),
            MapSize => {
                let n = number();
                let floor = if is_mutable { 0. } else { 32. };
                Val::num(if n <= 0. { floor } else { n.min(65535.) })
            }
            SignedByte => Val::num(number().clamp(-127., 127.)),
            Flag => Val::num(u8::from(value.truthy()) as f32),
            Text => if matches!(value.tag, 0x06 | 0x0d) { value } else { Val::null() },
            ScreenLoc => if matches!(value.tag, 0x06 | 0x0d) && (is_mutable || !empty_text) {
                value
            } else {
                Val::null()
            },
        }
    }
}

impl WorldState {
    /// Static field names and their engine-side effects are shared by every
    /// turf generation. Dynamic ids retain the generic observer path.
    pub(super) fn atom_field(&self, id: u32) -> Option<AtomField> {
        let fields = self.atom_fields.get_or_init(|| self.strings.iter().map(|s| AtomField::new(s)).collect());
        if let Some(&field) = fields.get(id as usize) {
            return Some(field);
        }
        let dyn_idx = id.checked_sub(self.strings.len() as u32)? as usize;
        let pool = self.dyn_strings.borrow();
        let name = pool.get(dyn_idx)?;
        Some(AtomField::new(name.as_ref()))
    }

    fn color_fields(&self) -> &[u32] {
        self.color_fields.get_or_init(|| self.strings.iter().enumerate()
            .filter(|(_, name)| *name == "color").map(|(id, _)| id as u32).collect())
    }

    fn alpha_fields(&self) -> &[u32] {
        self.alpha_fields.get_or_init(|| self.strings.iter().enumerate()
            .filter(|(_, name)| *name == "alpha").map(|(id, _)| id as u32).collect())
    }

    /// The compiled value of a type var whose live default differs from it.
    pub(crate) fn class_initial_value(&self, class: u32, field: u32) -> Option<Val> {
        let row = self.class_initials.get(class as usize)?;
        let at = row.binary_search_by_key(&field, |&(id, _)| id).ok()?;
        Some(row[at].1)
    }

    /// Give atoms and images their type defaults in the form a run-time write would
    /// store: dd.exe builds an instance's appearance from them, so `color = "#FF0000"`
    /// in a type reads back as `#ff0000` and `plane = 40000` as -25536, while
    /// `initial()` still gives the compiled value (overlayplanes_long T43). The alpha
    /// of a `#rrggbbaa` colour becomes an atom's alpha unless that type or a subtype
    /// sets `alpha` itself; an image drops it. An image type with a compiled colour
    /// matrix takes its alpha from the matrix (`matrix_alphas`, by class), whatever
    /// `alpha` says.
    ///
    /// A new `/mutable_appearance` starts blank whatever its type sets, so for those
    /// types the live defaults are the blank look and only `initial()`, the bare type
    /// and the type used as a look keep the compiled values (tests/probes_diff/imagetypes).
    pub(crate) fn settle_class_defaults(&mut self, matrix_alphas: &HashMap<u32, u8>) {
        use AtomCoercion::{Alpha, Color, Offset, Plane, SignedByte};
        let classes = self.class_defaults.len();
        let visual: Vec<bool> = (0..classes).map(|c| {
            matches!(self.class_tags.get(c), Some(0x08..=0x0b))
                || (self.dir_set.is_image_class(c as u32) && !self.dir_set.is_mutable_class(c as u32))
        }).collect();
        let colors = self.color_fields().to_vec();
        let alphas = self.alpha_fields().to_vec();
        let parent_of = |world: &Self, class: usize| world.class_parents.get(class).copied()
            .filter(|&p| p != 0xFFFF).map_or(usize::MAX, |p| p as usize);
        let raw = |world: &Self, class: usize, fields: &[u32]| {
            let row = world.class_defaults.get(class)?;
            fields.iter().find_map(|f| row.binary_search_by_key(f, |&(id, _)| id).ok()).map(|at| row[at].1)
        };
        let text_alpha = |world: &Self, v: Option<Val>| v.filter(|v| v.tag == 0x06)
            .and_then(|v| super::colors::parse(world.strings.get(v.data as usize)?)?.1);
        // What each type itself says about alpha: `Some(None)` sets `alpha`,
        // `Some(Some(a))` only names a colour that carries one.
        let own_alpha: Vec<Option<Option<u8>>> = (0..classes).map(|class| {
            if !matches!(self.class_tags.get(class), Some(0x08..=0x0b)) { return None; }
            let parent = parent_of(self, class);
            if raw(self, class, &alphas) != raw(self, parent, &alphas) {
                return Some(None);
            }
            let own = raw(self, class, &colors);
            if own == raw(self, parent, &colors) { return None; }
            text_alpha(self, own).map(Some)
        }).collect();
        let mut initials = vec![Vec::new(); classes];
        for class in (0..classes).filter(|&class| visual[class]) {
            let mut changes: Vec<(u32, Val)> = Vec::new();
            for &(id, value) in &self.class_defaults[class] {
                let Some(field) = self.atom_field(id) else { continue };
                let settled = match (field.coercion, value.tag) {
                    (Alpha | Plane | Offset | SignedByte, 0x2a) => field.coerce(value),
                    (Color, 0x06) => self.settled_color(value),
                    _ => continue,
                };
                if settled != value { changes.push((id, settled)); }
            }
            let mut at = class;
            let inherited = matrix_alphas.get(&(class as u32)).copied().or_else(|| (0..64).find_map(|_| {
                let found = own_alpha.get(at).copied().flatten();
                at = parent_of(self, at);
                found
            }).flatten());
            if let Some(byte) = inherited {
                let value = Val::num(f32::from(byte));
                if raw(self, class, &alphas) != Some(value) {
                    changes.retain(|(id, _)| !alphas.contains(id));
                    changes.extend(alphas.iter().map(|&id| (id, value)));
                }
            }
            changes.sort_unstable_by_key(|&(id, _)| id);
            let row = &mut self.class_defaults[class];
            for (id, value) in changes {
                let compiled = match row.binary_search_by_key(&id, |&(id, _)| id) {
                    Ok(at) => std::mem::replace(&mut row[at].1, value),
                    // Only an inherited alpha adds a row, and its compiled value is 255.
                    Err(at) => { row.insert(at, (id, value)); Val::num(255.0) }
                };
                initials[class].push((id, compiled));
            }
        }
        let neuter = self.strings.iter().position(|s| s == "neuter")
            .map_or_else(Val::null, |id| Val { tag: 0x06, data: id as u32 });
        let mutable = |world: &Self, class: usize| world.dir_set.is_mutable_class(class as u32);
        // The root type holds the shared identity matrix.
        let identity = (0..classes).find(|&class| mutable(self, class) && !mutable(self, parent_of(self, class)))
            .and_then(|class| self.class_defaults[class].iter()
                .find(|(id, _)| self.strings.get(*id as usize).is_some_and(|s| s == "transform")))
            .map_or_else(Val::null, |&(_, value)| value);
        for class in (0..classes).filter(|&class| self.dir_set.is_mutable_class(class as u32)) {
            for at in 0..self.class_defaults[class].len() {
                let (id, compiled) = self.class_defaults[class][at];
                let blank = match self.strings.get(id as usize).map(String::as_str) {
                    Some("gender") => neuter,
                    Some("transform") => identity,
                    Some(name) => match super::appearance::blank_look(name) {
                        Some(value) => value,
                        None => continue,
                    },
                    None => continue,
                };
                if compiled != blank {
                    self.class_defaults[class][at].1 = blank;
                    initials[class].push((id, compiled));
                }
            }
        }
        self.class_initials = initials;
    }

    /// `class` as a type-path value's tag: an image type is 0x3F, not a datum.
    pub(crate) fn class_path_tag(&self, class: usize) -> u8 {
        if self.dir_set.is_image_class(class as u32) { return IMAGE_PATH; }
        self.class_tags.get(class).copied().unwrap_or(0x20)
    }

    /// A compiled type value of an appearance var in the form an instance would hold it.
    pub(super) fn settled_value(&self, id: u32, value: Val) -> Val {
        match (self.atom_field(id), value.tag) {
            (Some(field), 0x2a) => field.coerce(value),
            (Some(field), 0x06) if field.is_color() => self.settled_color(value),
            _ => value,
        }
    }

    /// A compiled colour string as an atom stores it: lowercase `#rrggbb`, or null for white.
    fn settled_color(&self, value: Val) -> Val {
        let Some(text) = self.strings.get(value.data as usize) else { return value };
        let Some((rgb, _)) = super::colors::parse(text).filter(|&(rgb, _)| rgb != 0xffffff) else { return Val::null() };
        let hex = format!("#{rgb:06x}");
        if *text == hex { return value; }
        Val { tag: 0x06, data: self.dyn_strings.borrow_mut().intern(&self.strings, hex, || usize::MAX, |_, _| true) }
    }

    /// Whether a var write on an object of `class` may be a `/particles` edit.
    /// Unknown until the net layer has filled the class table.
    fn is_particles_class(&self, class: u32) -> bool {
        self.particle_classes.get()
            .is_none_or(|classes| classes.get(class as usize).copied().unwrap_or(false))
    }

    fn note_particles_write(&self) {
        self.particles_epoch.set(self.particles_epoch.get().wrapping_add(1));
    }

    /// `/client`, a subtype, or the built-in client of a DMB that defines none.
    fn is_client_class(&self, class: u32) -> bool {
        class == BUILTIN_CLIENT_CLASS || self.dir_set.is_client_class(class)
    }

    /// A var of a client changed value. `dir` and `color` go through
    /// `set_object_field`; `mouse_pointer_icon` and `verbs` queue ordered
    /// `Outbound` actions directly.
    fn note_client_write(&self, client: u32, id: u32, is_dir: bool) {
        let draw = if is_dir {
            ClientDraw::Dir
        } else if self.strings.get(id as usize).is_some_and(|name| name == "color") {
            ClientDraw::Color
        } else {
            return;
        };
        self.note_client_draw(client, draw);
    }

    pub(crate) fn note_client_draw(&self, client: u32, draw: ClientDraw) {
        let mut draws = self.client_draws.borrow_mut();
        if !draws.contains(&(client, draw)) {
            draws.push((client, draw));
        }
    }
}

/// A client var the client itself draws with (via `set_object_field`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClientDraw {
    /// `client.dir`: which way the map is turned.
    Dir,
    /// `client.color`: the colour or matrix over the whole map.
    Color,
}

/// The bytecode field cache and dynamic writes share coercion, observers and barriers.
pub(super) fn set_object_field(f: &mut Frame, object: u32, class: u32, id: u32, val: Val,
    site: Option<crate::engine::vars::FieldSlot<'_>>) {
    let heap = f.heap();
    let kind = f.world.class_tags.get(class as usize).copied().unwrap_or(0x20);
    if id == f.world.loc_id_spatial && matches!(kind, 0x08 | 0x09) {
        set_loc(f, object, val);
        return;
    }
    if kind == 0x08 && (f.world.key_ids.contains(&id) || f.world.ckey_ids.contains(&id)) {
        let (key, ckey) = identity_values(f, val);
        heap.set_mob_identity(&f.world.key_ids, &f.world.ckey_ids, object, key, ckey);
        return;
    }
    let mut val = val;
    // `dir` on an obj/mob ignores a zero/unchanged byte for ordinary
    // writes; animate()'s appearance-setter path (two or more vars, or
    // RELATIVE) uses the signed byte and clears the dir-valid bit on zero.
    let is_dir = f.world.dir_set.is_dir(id);
    if is_dir && f.world.is_client_class(class)
        && (val.tag != 0x2a || ![1., 2., 4., 8.].contains(&val.as_f32())) {
        return;
    }
    if is_dir && matches!(kind, 0x08 | 0x09) {
        let raw = if val.tag == 0x2A {
            let x = val.as_f32();
            if x.is_nan() { 0.0 } else { x.trunc() }
        } else {
            0.0
        };
        if super::animate::in_appearance_write() {
            let byte = raw.clamp(-127.0, 127.0);
            if byte == 0.0 {
                f.world.dir_set.set_dir_valid(object, false);
                if f.world.journal_enabled.get() {
                    f.world.note_mutation(MapMutation::Visual(object));
                }
                return;
            }
            f.world.dir_set.set_dir_valid(object, true);
            val = Val::num(byte);
        } else {
            let byte = raw.clamp(0.0, 255.0);
            if byte == 0.0 || heap.get(object, id) == Some(Val::num(byte)) {
                return;
            }
            val = Val::num(byte);
        }
    }
    let is_atom = matches!(kind, 0x08..=0x0b);
    let is_image_family = !is_atom && f.world.dir_set.is_image_class(class);
    let is_mutable = is_image_family && f.world.dir_set.is_mutable_class(class);
    let field = if is_atom || is_image_family { f.world.atom_field(id) } else { None };
    let mut color_alpha_update: Option<u8> = None;
    let val = if let Some(field) = field {
        if field.is_color() {
            let (norm, alpha_opt) = normalize_color_write(f, object, is_mutable, val);
            color_alpha_update = alpha_opt;
            norm
        } else {
            let empty_text = matches!(field.coercion, AtomCoercion::ScreenLoc)
                && matches!(val.tag, 0x06 | 0x0d)
                && with_text(f, val.data, str::is_empty);
            field.coerce_inner(val, is_mutable, empty_text)
        }
    } else {
        val
    };
    // Insertion already found the previous own value. Only an absent
    // entry needs the class row to recover the old effective value.
    let old = match site {
        Some(slot) => heap.set_with_slot(object, id, val, Some(slot)).or(slot.default),
        None => heap.set(object, id, val).or_else(||
            class_default_value(&f.world.class_defaults, &f.world.class_tags, class, id)),
    };
    if let Some(new_alpha) = color_alpha_update {
        let alpha_val = Val::num(f32::from(new_alpha));
        let mut alpha_changed = false;
        let alpha_ids = f.world.alpha_fields();
        if alpha_ids.is_empty() {
            let alpha_id = {
                let mut pool = f.world.dyn_strings.borrow_mut();
                let aid = pool.intern(&f.world.strings, "alpha".to_owned(), || f.proc_index, |_, _| true);
                if pool.reclaiming() { pool.pin(&f.world.strings, aid); }
                aid
            };
            let prev = heap.set(object, alpha_id, alpha_val).or_else(||
                class_default_value(&f.world.class_defaults, &f.world.class_tags, class, alpha_id));
            alpha_changed = prev != Some(alpha_val);
        } else {
            for &alpha_id in alpha_ids {
                let prev = heap.set(object, alpha_id, alpha_val).or_else(||
                    class_default_value(&f.world.class_defaults, &f.world.class_tags, class, alpha_id));
                if prev != Some(alpha_val) {
                    alpha_changed = true;
                }
            }
        }
        if is_atom && alpha_changed
            && (f.world.journal_enabled.get()
                || (is_tile(object) && f.world.tiles.as_ref().is_some_and(|tiles| tiles.has_installed_looks())))
        {
            f.world.note_mutation(MapMutation::Visual(object));
        }
    }
    if is_dir {
        f.world.dir_set.note_write(object, class, kind, old, val);
    }
    if matches!(kind, 0x08 | 0x09) && field.is_some_and(|f| f.has(AtomField::PARTICLES)) {
        if val.tag == 0x29 {
            f.world.particle_holders.borrow_mut().insert(object);
        } else {
            f.world.particle_holders.borrow_mut().remove(&object);
        }
        f.world.note_particles_write();
    } else if !is_atom && f.world.is_particles_class(class) {
        f.world.note_particles_write();
    }
    if is_atom && old != Some(val) && field.is_some_and(|f| f.has(AtomField::VISUAL))
        && (f.world.journal_enabled.get()
            || (is_tile(object) && f.world.tiles.as_ref().is_some_and(|tiles| tiles.has_installed_looks())))
    {
        f.world.note_mutation(MapMutation::Visual(object));
    }
    if is_atom && old != Some(val) && field.is_none_or(|f| f.has(AtomField::LIGHT_INPUT)) {
        f.world.light_field_changed(object, kind, id);
    }
    if !is_atom {
        super::filters::after_var_write(f, object, class, id, old != Some(val));
        if old != Some(val) && f.world.is_client_class(class) {
            f.world.note_client_write(object, id, is_dir);
        }
    }
    if (is_atom || is_image_family) && field.is_some_and(AtomField::is_alpha) {
        if !is_mutable {
            if let Some((color_id, matrix)) = alpha_in_color_matrix(f, object, val) {
                let prev = heap.set(object, color_id, matrix).or_else(||
                    class_default_value(&f.world.class_defaults, &f.world.class_tags, class, color_id));
                if is_atom && prev != Some(matrix)
                    && (f.world.journal_enabled.get()
                        || (is_tile(object) && f.world.tiles.as_ref().is_some_and(|tiles| tiles.has_installed_looks())))
                {
                    f.world.note_mutation(MapMutation::Visual(object));
                }
            }
        } else {
            // dd.exe clears a /mutable_appearance's colour-matrix list when `alpha`
            // is written afterward, while leaving a plain string colour intact.
            for &color_id in f.world.color_fields() {
                if heap.get(object, color_id).is_some_and(|v| v.tag == 0x28) {
                    heap.set(object, color_id, Val::null());
                }
            }
        }
    }
}

/// Read a text value in place; an unknown id reads as empty text.
pub(super) fn with_text<R>(f: &Frame, id: u32, read: impl FnOnce(&str) -> R) -> R {
    if let Some(text) = f.world.strings.get(id as usize) { return read(text); }
    let pool = f.world.dyn_strings.borrow();
    let text = id.checked_sub(f.world.strings.len() as u32).and_then(|i| pool.get(i as usize));
    read(text.as_deref().unwrap_or_default())
}

/// Whether a colour string is already in the form dd.exe stores: lowercase `#rrggbb`,
/// with white stored as null instead.
pub(super) fn is_stored_color(text: &str) -> bool {
    text.len() == 7 && text.starts_with('#') && text != "#ffffff"
        && text.as_bytes()[1..].iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn stored_color(f: &Frame, rgb: u32) -> Val {
    if rgb == 0xffffff { return Val::null(); }
    Val { tag: 0x06, data: intern_text(f, format!("#{rgb:06x}")) }
}

/// The entries of a colour list, for the wire module's matrix rules.
pub(super) fn color_matrix_entries(f: &Frame, list: u32) -> Vec<crate::net::appearance::MatrixEntry> {
    use crate::net::appearance::MatrixEntry;
    f.list_items(list).iter().map(|item| match item.tag {
        0x2a => MatrixEntry::Num(item.as_f32()),
        0x06 | 0x0d => MatrixEntry::Color(with_text(f, item.data, super::colors::parse).map(|(rgb, alpha)| {
            let [_, r, g, b] = rgb.to_be_bytes();
            ([r, g, b], alpha)
        })),
        0x28 => MatrixEntry::Row(f.list_items(item.data).iter()
            .map(|v| if v.tag == 0x2a { v.as_f32() } else { 0.0 }).collect()),
        _ => MatrixEntry::Other,
    }).collect()
}

/// Parse a `color` write on an atom, `/image` or `/mutable_appearance` into the
/// canonical value stored on the object, plus an `alpha` update when the colour
/// carries one (dd.exe: lowercase `#rrggbb`, white/invalid -> `null`, `#rrggbbaa`
/// splits alpha; atoms and `/image` also canonicalize/reduce colour-matrix lists
/// eagerly, while `/mutable_appearance` keeps its raw list until interning).
fn normalize_color_write(f: &Frame, object: u32, is_mutable: bool, val: Val) -> (Val, Option<u8>) {
    use crate::net::appearance::{color_matrix, ColorValue};
    match val.tag {
        0x00 => (Val::null(), None),
        0x06 | 0x0d => {
            if with_text(f, val.data, is_stored_color) {
                return (Val { tag: 0x06, data: val.data }, None);
            }
            match with_text(f, val.data, super::colors::parse) {
                Some((rgb, alpha)) => (stored_color(f, rgb), alpha),
                None => (Val::null(), None),
            }
        }
        0x28 if is_mutable => (val, None),
        0x28 => {
            let heap = f.heap();
            let current_alpha = f.world.alpha_fields().iter()
                .find_map(|&aid| heap.get(object, aid).filter(|v| v.tag == 0x2a))
                .map_or(255u8, |v| {
                    let x = v.as_f32();
                    if x.is_nan() { 0 } else { x.trunc().clamp(0.0, 255.0) as u8 }
                });
            let entries = color_matrix_entries(f, val.data);
            match color_matrix(&entries, [255, 255, 255, current_alpha]) {
                Some(ColorValue::Plain([r, g, b, a])) => {
                    let rgb = (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b);
                    (stored_color(f, rgb), Some(a))
                }
                Some(ColorValue::Matrix(mut m)) => {
                    for slot in &mut m {
                        if *slot == 0.0 { *slot = 0.0; }
                    }
                    let a = (m[15] * 255.0 + 1e-4).clamp(0.0, 255.0) as u8;
                    let items = m.iter().map(|&v| Val::num(v)).collect();
                    (Val { tag: 0x28, data: f.lists().create(items, false) }, Some(a))
                }
                None => (Val::null(), None),
            }
        }
        _ => (Val::null(), None),
    }
}

/// dd.exe keeps the alpha of an atom or image whose `color` is a matrix in the matrix's
/// alpha term: `alpha = N` stores N/255 there, and a client draws such an appearance from
/// its matrix (516.1689 served to the load client: `docs/NETWORK-PROTOCOL.md`, "Alpha of a
/// colour matrix").
/// Returns the colour field and the matrix it must now hold, when that differs.
///
/// [rustyond] `alpha` itself still holds the last value written. dd.exe reads it back from
/// the matrix and leaves the colour word as it was before the matrix was assigned, so the
/// word's alpha byte differs where dd.exe's is stale. A `/mutable_appearance` is left
/// alone: dd.exe drops its matrix in some orders and keeps it in others.
fn alpha_in_color_matrix(f: &Frame, object: u32, alpha: Val) -> Option<(u32, Val)> {
    use crate::net::appearance::{color_matrix, ColorValue, MatrixEntry};
    if alpha.tag != 0x2a {
        return None;
    }
    let heap = f.heap();
    let (field, list) = f.world.color_fields().iter()
        .find_map(|&id| heap.get(object, id).filter(|v| v.tag == 0x28).map(|v| (id, v)))?;
    let text = |id: u32| match f.world.strings.get(id as usize) {
        Some(text) => text.clone(),
        None => id.checked_sub(f.world.strings.len() as u32)
            .and_then(|i| f.world.dyn_strings.borrow().get(i as usize).map(Cow::into_owned))
            .unwrap_or_default(),
    };
    let entries: Vec<_> = f.list_items(list.data).into_iter().map(|item| match item.tag {
        0x2a => MatrixEntry::Num(item.as_f32()),
        0x06 => MatrixEntry::Color(super::colors::parse(&text(item.data)).map(|(rgb, alpha)| {
            let [_, r, g, b] = rgb.to_be_bytes();
            ([r, g, b], alpha)
        })),
        0x28 => MatrixEntry::Row(f.list_items(item.data).iter()
            .map(|v| if v.tag == 0x2a { v.as_f32() } else { 0.0 }).collect()),
        _ => MatrixEntry::Other,
    }).collect();
    let mut matrix = match color_matrix(&entries, [255; 4])? {
        ColorValue::Matrix(matrix) => matrix,
        ColorValue::Plain(rgba) => {
            let mut matrix = [0.0; 20];
            for (i, channel) in rgba.into_iter().enumerate() {
                matrix[i * 5] = f32::from(channel) / 255.0;
            }
            matrix
        }
    };
    let term = alpha.as_f32().trunc().clamp(0.0, 255.0) / 255.0;
    if matrix[15] == term {
        return None;
    }
    matrix[15] = term;
    let items = matrix.iter().map(|v| Val::num(*v)).collect();
    Some((field, Val { tag: 0x28, data: f.lists().create(items, false) }))
}

pub(crate) fn set_var(f: &mut Frame, v: Var, val: Val) {
    if let Some(p) = &f.world.region_profile { p.var(f, &v, val, true); }
    match v {
        Var::SetCache(lhs, rhs) => {
            let target = get_var(f, &lhs);
            f.set_cache(target);
            set_var(f, *rhs, val);
        }
        Var::Arg(n) => {
            if let Some(id) = f.args_list.get() {
                f.lists().set_argument(id, n, val);
            } else if n < f.args.len() {
                let old = f.args[n];
                counted::candidate(&f.world.ref_counts, old);
                Rc::make_mut(&mut f.args)[n] = val;
            }
        }
        Var::Local(n) => {
            if n < f.locals.len() {
                let old = f.locals[n];
                super::refcount::dropped_local(f, old);
                f.locals[n] = val;
            }
        }
        Var::Dot => {
            counted::candidate(&f.world.ref_counts, f.dot);
            f.dot = val;
        }
        Var::Src => {
            counted::candidate(&f.world.ref_counts, f.src);
            f.src = val;
            if let Some(reference) = f.proc_ref.borrow().as_ref() { reference.src.set(val); }
        }
        Var::Usr => {
            counted::candidate(&f.world.ref_counts, f.usr);
            f.usr = val;
            if let Some(reference) = f.proc_ref.borrow().as_ref() { reference.usr.set(val); }
        }
        Var::Cache => f.set_cache(val),
        Var::CacheKey => {
            counted::candidate(&f.world.ref_counts, f.cache_key.get());
            f.cache_key.set(val);
        }
        Var::CacheIndex => {
            let lst = f.cache.get();
            let key = f.cache_key.get();
            if lst.tag != 0x28 || lst == WORLD_CONTENTS {
                return;
            }
            let proxy_opt = f.world.vars_proxies.borrow().get(&lst.data).copied();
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
                let mut vecs = f.world.vectors.borrow_mut();
                if let Some(vec) = vecs.get_mut(receiver.data as usize) {
                    if id == f.world.x_id {
                        vec.x = val.as_f32();
                    } else if id == f.world.y_id {
                        vec.y = val.as_f32();
                    } else if id == f.world.z_id {
                        vec.z = val.as_f32();
                    } else if id == f.world.len_id {
                        // `assign` has already refused anything but 2 or 3.
                        vec.dim = val.as_f32() as u8;
                        if vec.dim < 3 {
                            vec.z = 0.0;
                        }
                    } else if id == f.world.size_id {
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
                set_dm_world_field(f, id, val);
                return;
            }
            if id == f.world.len_id && f.cache.get().tag == 0x28 {
                let lid = f.cache.get().data;
                f.lists().resize(lid, val.as_f32().max(0.0) as usize);
                return;
            }
            if let Some(o) = field_target(f) {
                let object = o as u32;
                let heap = f.heap();
                let Some(class) = heap.class_of(object) else { return };
                set_object_field(f, object, class, id, val, None);
            }
        }
        Var::Global(n) => {
            let mut g = f.world.globals.borrow_mut();
            if n < g.len() {
                counted::track_replace(&f.world.ref_counts, Some(g[n]), Some(val));
                super::refcount::RefCounts::guard_dirty_global(&f.world.ref_counts, n);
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
    pub(crate) tiles: Option<Rc<TileMap>>,
    members: HashMap<u32, Vec<u32>>,
    /// Multi-tile movables overhanging non-anchor turfs (never refcount-tracked).
    extra_locs: HashMap<u32, Vec<u32>>,
    extra_members: HashMap<u32, Vec<u32>>,
    atom_views: HashMap<u32, u32>,
    view_atoms: HashMap<u32, (u32, u8)>,
    pub(super) expired_views: std::collections::HashSet<u32>,
    /// `vis_contents` / `vis_locs` relations (`super::vis`).
    pub(crate) vis: super::vis::VisIndex,
}

impl ContentsIndex {
    pub(crate) fn entry_count(&self) -> usize {
        self.members.values().map(Vec::len).sum()
    }

    pub(crate) fn membership(&self) -> &HashMap<u32, Vec<u32>> { &self.members }

    pub(crate) fn atom_views_by_list(&self) -> &HashMap<u32, (u32, u8)> { &self.view_atoms }

    pub(crate) fn members_iter(&self) -> impl Iterator<Item = (&u32, &Vec<u32>)> {
        self.members.iter()
    }

    /// One contents entry is one stored reference to the member.
    pub(crate) fn track_all(&self, counts: &RefCell<super::refcount::RefCounts>) {
        for ids in self.members.values() {
            for &id in ids {
                counted::track_add(counts, Val::object(id));
            }
        }
    }

    pub(crate) fn get(&self, loc: u32) -> &[u32] {
        self.members.get(&loc).map_or(&[], Vec::as_slice)
    }

    pub(crate) fn extra_get(&self, loc: u32) -> &[u32] {
        if self.extra_members.is_empty() {
            return &[];
        }
        self.extra_members.get(&loc).map_or(&[], Vec::as_slice)
    }

    pub(crate) fn has_extra_locs(&self, movable: u32) -> bool {
        !self.extra_locs.is_empty() && self.extra_locs.contains_key(&movable)
    }

    pub(crate) fn set_extra_locs(&mut self, movable: u32, extra: Vec<u32>) {
        if extra.is_empty() && !self.extra_locs.contains_key(&movable) {
            return;
        }
        if let Some(old) = self.extra_locs.remove(&movable) {
            for turf in old {
                if let std::collections::hash_map::Entry::Occupied(mut entry) = self.extra_members.entry(turf) {
                    let ids = entry.get_mut();
                    if let Some(pos) = ids.iter().position(|&item| item == movable) {
                        ids.remove(pos);
                    }
                    if ids.is_empty() {
                        entry.remove();
                    }
                }
            }
        }
        if !extra.is_empty() {
            for &turf in &extra {
                self.extra_members.entry(turf).or_default().push(movable);
            }
            self.extra_locs.insert(movable, extra);
        }
    }

    pub(crate) fn clear_extra_locs(&mut self, movable: u32) {
        self.set_extra_locs(movable, Vec::new());
    }

    pub(crate) fn atom_items(&self, owner: u32) -> impl Iterator<Item = u32> + '_ {
        self.get(owner).iter().copied().chain(self.extra_get(owner).iter().copied())
    }

    pub(crate) fn atom_items_len(&self, owner: u32) -> usize {
        self.get(owner).len() + self.extra_get(owner).len()
    }

    pub(crate) fn atom_of_view(&self, list: u32) -> Option<(u32, u8)> {
        self.view_atoms.get(&list).copied()
    }

    pub(crate) fn area_of_view(&self, list: u32) -> Option<u32> {
        self.view_atoms.get(&list).and_then(|&(owner, kind)| (kind == 0x0b).then_some(owner))
    }

    pub(crate) fn contents_view(&self, owner: u32) -> Option<u32> {
        self.atom_views.get(&owner).copied()
    }

    pub(crate) fn atom_view_owners(&self) -> impl Iterator<Item = u32> + '_ {
        self.atom_views.keys().copied()
    }

    pub(crate) fn is_live_view(&self, list: u32) -> bool {
        self.vis.view(list).is_some() || self.view_atoms.contains_key(&list)
    }

    pub(crate) fn is_expired_view(&self, list: u32) -> bool {
        self.vis.expired.contains(&list) || self.expired_views.contains(&list)
    }

    pub(crate) fn clear_expired_view(&mut self, list: u32) {
        self.vis.expired.remove(&list);
        self.expired_views.remove(&list);
    }

    pub(crate) fn forget_view(&mut self, owner: u32) -> Option<u32> {
        let list = self.atom_views.remove(&owner)?;
        self.view_atoms.remove(&list);
        self.expired_views.insert(list);
        Some(list)
    }

    pub(crate) fn area_items<'a>(&'a self, f: &'a Frame, area: u32) -> impl Iterator<Item = u32> + 'a {
        let mapped = self.tiles.as_ref().map(|tiles| tiles.area_members(area));
        // A movable placed into an empty area can have that area as its loc,
        // but area.contents enumerates only turfs and the atoms on those turfs.
        let turfs = self.get(area).iter().copied().filter(|&id| object_tag(f, id) == 0x0a);
        turfs.chain(mapped.into_iter().flatten())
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
    pub(crate) boot: super::progress::BootProc,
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

/// The DMB's code lists are immutable for the life of a VM. Only synthesized
/// programs need their words retained when execution outlives the caller.
#[derive(Clone)]
pub(crate) enum CodeRef {
    List(usize),
    Owned(Rc<[u32]>),
}

impl CodeRef {
    pub(crate) fn capture(vm: &Vm<'_>, proc_index: usize, words: &[u32]) -> Self {
        if let Some(proc) = vm.procs.get(proc_index)
            && let Some(code) = vm.lists.get(proc.code)
            && std::ptr::eq(code.as_slice(), words)
        {
            return Self::List(proc.code);
        }
        Self::Owned(Rc::from(words))
    }

    pub(crate) fn words<'a>(&'a self, vm: &'a Vm<'_>) -> &'a [u32] {
        match self {
            Self::List(index) => &vm.lists[*index],
            Self::Owned(words) => words,
        }
    }
}

/// One suspended frame of a call chain. `frames[0]` is the innermost (deepest) frame.
#[derive(Clone)]
pub(crate) struct Cont {
    pub(crate) code: CodeRef,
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
    SoundList(Val),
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
    /// `client.mouse_pointer_icon` changed: rebind the client appearance at
    /// this point in DM execution order with the verbs snapshot from the write.
    MousePointer { client: u32, verbs: Vec<u32>, value: Val },
    /// `client.verbs` mutated: define any unseen verbs and rebind the client
    /// appearance at this point in DM execution order.
    ClientVerbs { client: u32, verbs: Vec<u32>, cursor: Val },
    /// `client.color` changed: the client's own appearance carries it.
    ClientColor { client: u32, verbs: Vec<u32>, cursor: Val },
    PopupMenus { client: u32, enabled: bool },
    VerbPanel { client: u32, enabled: bool },
    Perspective { client: u32, eye: bool },
    ProfileRunning { running: bool },
    ControlFreak { client: u32, value: u16 },
    /// `winget(player, control, params)` (0x10d) / `winexists` (0x118): query
    /// only. The client's reply resumes the parked proc through `Vm::resolve_winget`.
    /// `flag` is 0 for winget, 1 for winexists.
    WinGet { client: u32, control: String, prop: String, req: u32, flag: u8 },
    /// `client.MeasureText(text, style, width)` (0x00fc): the client measures
    /// maptext and its answer resumes the parked proc through `Vm::resolve_prompt`.
    MeasureText { client: u32, text: String, style: String, width: u16, req: u32 },
    SoundQuery { client: u32, req: u32 },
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
    Flick { clients: Vec<u32>, object: u32, kind: u8, effect: crate::net::messages::FlickIcon },
    /// The `0x006a` frame at the end of a client's stat cycle.
    StatPanel { client: u32, frame: super::statpanel::StatFrame },
    /// Sync `0x000a` `usr.contents` inventory deltas at the end of a stat cycle.
    ClientContents { client: u32 },
    /// An already-encoded client frame (`link()` 0x0079, `winclone` 0x00b1,
    /// `winshow` 0x00b2): sent unchanged to every target.
    Frame { clients: Vec<u32>, typ: u16, body: Vec<u8> },
    /// A whole-file push (`ftp()`, `run()`, `target << file`): a 0x009f
    /// offer carrying `params` (`##action=...`), then the bytes as the
    /// client pulls them.
    FileSend { clients: Vec<u32>, completion: Option<u32>, res_id: u32, file_type: u8, name: String, params: String, data: Vec<u8> },
    /// Built-in `/client/New` bound `mob` and is about to call `mob/Login()`.
    /// Emits `0x0071` (`S2C_SELFREF`) at this point in the login stream.
    ClientSelfRef { client: u32, mob: u32 },
    /// Built-in `/client/New` returned from `mob/Login()`. Emits `0x0009`
    /// (`S2C_REFBIND`) and `0x0038` (`S2C_CLIENTBIND`) before post-`..()` code.
    ClientBind { client: u32, mob: u32 },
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
    pub(crate) world: Rc<WorldOwner>,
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
    pub(crate) strings: &'a [String],
    pub(crate) string_raw: &'a [Vec<u8>],
    pub(crate) class_paths: &'a [String],
    /// DMB class-record initial object names, by class id.
    pub(crate) class_obj_names: &'a [String],
    /// Built lazily by `text2path`. The old linear scan cost ~40 ms per tick
    /// while TG built map-model caches, because the DM calls it thousands of times.
    pub(crate) class_index: std::cell::OnceCell<HashMap<&'a str, usize>>,
    pub(crate) proc_class: &'a [u32],
    pub(crate) proc_suffix: &'a [String],
    pub(crate) proc_index: &'a HashMap<String, usize>,
    pub(crate) method_index: std::cell::OnceCell<super::dispatch::MethodIndex<'a>>,
    /// Includes misses so native movement hooks also skip the class walk on reuse.
    pub(crate) movement_hooks: RefCell<HashMap<(u32, &'static str), Option<usize>>>,
    pub(crate) previous_proc: &'a [Option<usize>],
    pub(crate) type_order: &'a [usize],
    /// Class ids under each queried type root, in `type_order`. DMB classes are
    /// immutable after load, so this only removes the repeated hierarchy scan
    /// that `typesof()`/`typecacheof()` perform; a fresh DM list is still
    /// returned on every call.
    pub(crate) type_descendants: RefCell<HashMap<u32, Rc<Vec<usize>>>>,
    pub(crate) proc_paths: &'a [String],
    pub(crate) native_sample_proc: Option<usize>,
    pub(crate) predecode: super::predecode::Predecode,
    pub(crate) dmb_defaults: Rc<Vec<Vec<(u32, Val)>>>,
    pub(crate) pending: RefCell<super::task_queue::TaskQueue>,
    /// Cached name → interned-id sets for the wire's structural field reads. The
    /// DMB has ~386k strings and HUD generation asks for the same ~20 names for
    /// every screen atom, so rescanning the table per read dominates refreshes.
    pub(crate) wire_field_ids: RefCell<HashMap<String, Rc<[u32]>>>,
    pub(crate) wire_resource_ordinals: Option<crate::net::wire::StaticResourceOrdinals>,
    pub(crate) wire_appearance_fields: std::cell::OnceCell<crate::net::wire::AppearanceFieldSchema>,
    /// Immutable class-chain results keyed by class, first alias id and lookup policy.
    pub(crate) wire_defaults: RefCell<HashMap<(u32, u32, bool, bool), Option<Val>>>,
    /// Client-bound output/browse/winset/winget messages waiting for the net loop.
    pub(crate) outbound: RefCell<Vec<Outbound>>,
    /// Per-client legacy stat panels (`stat()`/`statpanel()`, `client/Stat`).
    pub(crate) stat: RefCell<super::statpanel::StatLinks>,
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
    pub(crate) now: Rc<Cell<u64>>,
    /// dd.exe's generator (Mersenne Twister, seeded by `rand_seed`).
    pub(crate) rng: RefCell<super::pure::MtRand>,
    /// Every DMB string-table id spelling each name (the table has duplicates),
    /// built on first use so name lookups don't scan the whole table.
    pub(crate) static_string_ids: std::cell::OnceCell<super::strings::StaticNames>,
    /// Stable reference-counted views of interned strings. Hot builtins such as
    /// `/regex/proc/Find` used to clone the entire subject on every call; TG's
    /// map parser calls it hundreds of times per tick with the same 190 KiB text.
    pub(crate) string_cache: RefCell<Option<(u32, Rc<String>)>>,
    pub(crate) base_dir: String,
    pub(crate) exec: Rc<super::exec_ctx::ExecCtx>,
    pub(crate) debug: DebugFlags,
    pub(crate) round_profile: Option<Box<super::round_profile::RoundProfile>>,
    pub(crate) signal_dispatch: Option<super::signal_dispatch::SignalDispatch>,
    pub(crate) signal_registration: Option<super::signal_dispatch::SignalRegistration>,
    pub(crate) lenient: bool,
    pub(crate) serve: bool,
    pub(crate) gv_newop_seen: Cell<u32>,
    pub(crate) sleep_seen: Cell<u32>,
    pub(crate) crash_seen: Cell<u32>,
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
    /// State of the report-only value scan (`RUSTYOND_VALUE_GC`).
    pub(crate) value_scan: RefCell<super::reclaim::ScanState>,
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
    /// Interned ids of the `/matrix` vars a..f, resolved once (`matrix_field_ids`).
    pub(crate) matrix_field_ids: std::cell::OnceCell<[u32; 6]>,
    /// Open `/savefile` handles and their trees (`savefile_vm.rs`).
    pub(crate) savefiles: RefCell<super::savefile_vm::SavefileStore>,
    /// Per class: the declared vars a savefile's default `Write()` stores, in
    /// declaration order (no tmp, global, static or const vars).
    pub(crate) class_saved_vars: Rc<Vec<Vec<u32>>>,
    /// `world.SetConfig` storage: config set -> parameter -> value.
    pub(crate) config_sets: RefCell<HashMap<String, HashMap<String, Val>>>,
    /// Pending world shutdown (`runtime/lifecycle.rs`).
    pub(crate) lifecycle: super::lifecycle::WorldLifecycle,
    pub(crate) class_inits: Vec<u32>,
    pub(crate) class_init_overrides: Vec<Vec<u32>>,
    pub(crate) class_init_programs: std::cell::OnceCell<Box<[std::cell::OnceCell<Option<Rc<super::initializers::Initializer>>>]>>,
    /// Per-DMB constructor resolution, including classes with no New proc.
    pub(crate) parent_methods: std::cell::OnceCell<Vec<std::cell::OnceCell<Option<usize>>>>,
    pub(crate) constructors: std::cell::OnceCell<Box<[std::cell::OnceCell<Option<usize>>]>>,
    /// Compiled appearance words from the DMB class table, for wire generation.
    pub(crate) class_flags_rc: Rc<Vec<u32>>,
    pub(crate) genesis_seen: Cell<bool>,
    /// Declared field ids that have no special read/write behaviour, per class.
    /// Built lazily from `class_var_order` and `class_defaults`.
    pub(crate) plain_class_fields: super::execute::PlainFieldCache,
    pub(crate) density_id: u32,
    pub(crate) opacity_id: u32,
    pub(crate) view_size: (i32, i32),
    pub(crate) created_cfg: Cell<Option<u32>>,
    pub(crate) typekey_sets: Cell<u32>,
    pub(crate) err_log: RefCell<Vec<String>>,
}

impl Drop for Vm<'_> {
    fn drop(&mut self) {
        if let Some(profile) = &self.round_profile { profile.finish(self); }
        self.world.byondapi.unbind_vm(self as *const Self);
    }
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
/// `/image`, `/mutable_appearance` or a subtype of one. Their type paths carry the
/// value tag 0x3F (`IMAGE_PATH`), while `class_tags` lists them as datums.
pub(crate) fn is_image_path(path: &str) -> bool {
    ["/image", "/mutable_appearance"].iter().any(|root| {
        path.strip_prefix(root).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

/// The value tag of an `/image` or `/mutable_appearance` type path, and the
/// `builtin_var_ids` key of their vars.
pub(crate) const IMAGE_PATH: u8 = 0x3F;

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

pub(crate) fn dm_format_str<T: AsRef<str>>(
    pat: &[u8],
    args: &[Val],
    render: impl Fn(Val, u8, u8) -> T,
    render_ref: impl Fn(Val) -> String,
    render_gender: impl Fn(Val) -> Option<u8>,
) -> String {
    const PRONOUNS: [[&str; 4]; 8] = [
        ["it", "he", "she", "they"],                 // 0x0a: \he, \she
        ["It", "He", "She", "They"],                 // 0x0b: \He, \She
        ["its", "his", "her", "their"],              // 0x0c: \his
        ["Its", "His", "Her", "Their"],              // 0x0d: \His
        ["its", "his", "hers", "theirs"],            // 0x0e: \hers
        ["Its", "His", "Hers", "Theirs"],            // 0x0f: \Hers
        ["it", "him", "her", "them"],                // 0x10: \him
        ["itself", "himself", "herself", "themselves"], // 0x11: \himself, \herself
    ];
    let mut out = String::new();
    let mut literal = Vec::new();
    let mut ai = 0usize;
    let mut i = 0usize;
    let mut article = 0;
    // The last value inserted, for `\s`.
    let mut last: Option<Val> = None;
    // Gender index (0=neuter, 1=male, 2=female, 3=plural) of the most recent
    // interpolated atom or client, for pronoun macros (`0x0a..=0x11`).
    let mut subject_gender: Option<u8> = None;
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
                        out.push_str(render(*v, code, article).as_ref());
                        article = 0;
                        last = Some(*v);
                        if v.tag == 0x29
                            && let Some(g) = render_gender(*v)
                        {
                            subject_gender = Some(g);
                        }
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
                0x0a..=0x11 => {
                    if let Some(g) = subject_gender {
                        out.push_str(PRONOUNS[(code - 0x0a) as usize][g as usize]);
                    }
                }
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
    /// Indexed reads and writes release the scratch reference from an augmented
    /// assignment, including when the indexed access raises an error.
    pub(crate) fn set_aug_operand(&mut self, value: Val) {
        if self.aug_rhs != value {
            counted::candidate(&self.world.ref_counts, self.aug_rhs);
            self.aug_rhs = value;
        }
    }

    /// The compiler cache is a live temporary until it is overwritten. Queue
    /// the value it held so a zero-count candidate can be checked at the next
    /// safe point once the cache stops pointing at it.
    pub(crate) fn set_cache(&self, value: Val) {
        let old = self.cache.replace(value);
        if old != value { counted::candidate(&self.world.ref_counts, old); }
    }

    pub(crate) fn push_list(&self, items: Vec<Val>) -> u32 {
        self.lists().create(items, false)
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

    #[test]
    fn world_state_is_never_declared_in_thread_locals_or_statics() {
        use fancy_regex::Regex;
        use std::path::Path;

        let moved_thread_locals = [
            "OWNERS",
            "DETACHED",
            "IDS",
            "FILTER_CLASS",
            "FILTER_LISTS",
            "NON_FILTER_LISTS",
            "EPOCH",
            "REGISTRY",
            "PERSISTENT",
            "TEMPORARY",
            "AWAITS",
            "NEXT_AWAIT",
            "VM",
            "LEGACY_WORLDS",
        ];
        let moved_statics = [
            "ENDED",
            "MAIN_THREAD",
            "DMB_VERSION",
            "JOBS",
            "NEXT_VM_ORDER",
        ];
        let tl_block = Regex::new(r"(?m)^[ \t]*(?:std::)?thread_local!\s*\{").unwrap();
        let static_decl = Regex::new(r"(?m)^[ \t]*(?:pub(?:\([^)]*\))?\s+)?static\s+([A-Za-z_]\w*)\s*:").unwrap();
        let token = Regex::new(r#"(?s)//[^\n]*|/\*.*?\*/|"(?:\\.|[^"\\])*"|[{}]|static\s+([A-Za-z_]\w*)\s*:"#).unwrap();

        let mut dirs = vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("src")];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let source = std::fs::read_to_string(&path).unwrap();
                    for block in tl_block.find_iter(&source) {
                        let mut depth = 1;
                        for item in token.captures_iter(&source[block.unwrap().end()..]) {
                            let item = item.unwrap();
                            match item.get(0).unwrap().as_str() {
                                "{" => depth += 1,
                                "}" if depth == 1 => break,
                                "}" => depth -= 1,
                                _ if depth == 1 => {
                                    if let Some(name) = item.get(1) {
                                        assert!(
                                            !moved_thread_locals.contains(&name.as_str()),
                                            "{} still declares world-state thread_local {}",
                                            path.display(),
                                            name.as_str()
                                        );
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    for cap in static_decl.captures_iter(&source) {
                        let name = cap.unwrap().get(1).unwrap().as_str();
                        assert!(
                            !moved_statics.contains(&name),
                            "{} still declares world-state static {}",
                            path.display(),
                            name
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
pub(super) mod multi_vm_tests {
    use super::*;
    use super::super::{animate, byondapi, exec_ctx::ExecCtx, icons::IconStore, pure::MtRand, regex::RegexStore, savefile_vm::SavefileStore};
    use std::sync::{Arc, Barrier};

    /// Borrow the same in-process VM fixture used by the world isolation tests.
    pub(crate) fn with_test_vm(test: impl FnOnce(&mut Vm<'_>)) {
        let fixture = TestFixture::new(&ProbeConfig {
            dmb_version: 516, tag: "collector fixture", ..Default::default()
        });
        test(&mut fixture.vm());
    }

    pub(crate) enum TestClassDefault<'a> {
        Text(&'a str),
        Num(f32),
        ClassPath(u8, &'a str),
    }

    /// Borrow an in-process VM fixture extended with extra DM class paths and default field values.
    pub(crate) fn with_custom_classes_vm(
        extra_classes: &[(&str, &str)],
        extra_defaults: &[(&str, &str, TestClassDefault<'_>)],
        test: impl FnOnce(&mut Vm<'_>),
    ) {
        with_custom_classes_and_procs_vm(extra_classes, extra_defaults, &[], test);
    }

    /// Like `with_custom_classes_vm`, also registering stub class methods in `proc_paths`.
    pub(crate) fn with_custom_classes_and_procs_vm(
        extra_classes: &[(&str, &str)],
        extra_defaults: &[(&str, &str, TestClassDefault<'_>)],
        extra_procs: &[(&str, &str)],
        test: impl FnOnce(&mut Vm<'_>),
    ) {
        let mut fixture = TestFixture::new(&ProbeConfig {
            dmb_version: 516,
            tag: "classic recipe fixture",
            ..Default::default()
        });
        for &(path, parent) in extra_classes {
            if fixture.class_paths.iter().any(|p| p == path) {
                continue;
            }
            let parent_id = fixture
                .class_paths
                .iter()
                .position(|p| p == parent)
                .unwrap_or_else(|| panic!("missing parent class {parent} for {path}"))
                as u32;
            let obj_name = path.rsplit('/').next().unwrap_or(path).to_owned();
            fixture.type_order.push(fixture.class_paths.len());
            fixture.class_paths.push(path.to_owned());
            fixture.class_obj_names.push(obj_name);
            fixture.class_parents.push(parent_id);
        }
        for &(class_path, proc_name) in extra_procs {
            let cid = fixture
                .class_paths
                .iter()
                .position(|p| p == class_path)
                .unwrap_or_else(|| panic!("missing class {class_path} for proc {proc_name}"))
                as u32;
            let full = format!("{class_path}/{proc_name}");
            let idx = fixture.procs.len();
            fixture.procs.push(ProcInfo {
                boot: Default::default(),
                code: 4,
                locals: 4,
                args: 4,
                waitfor: true,
                name: 0,
                desc: 0,
                verb_cat: 0,
                head: 0,
                src: 0,
                flags: 0,
                flags_ext: 0,
                ext_byte: 0,
            });
            fixture.proc_paths.push(full.clone());
            fixture.proc_class.push(cid);
            fixture.proc_suffix.push(proc_name.to_owned());
            fixture.proc_index.insert(full, idx);
            fixture.previous_proc.push(None);
        }
        let mut intern = |s: &str| -> u32 {
            if let Some(i) = fixture.strings.iter().position(|x| x == s) {
                return i as u32;
            }
            let id = fixture.strings.len() as u32;
            fixture.strings.push(s.to_owned());
            fixture.string_raw.push(s.as_bytes().to_vec());
            id
        };
        let mut prepared_defaults: Vec<(usize, u32, Val)> = Vec::new();
        for (class_path, field_name, val) in extra_defaults {
            let cid = fixture
                .class_paths
                .iter()
                .position(|p| p == class_path)
                .unwrap_or_else(|| panic!("missing class {class_path} for default {field_name}"));
            let fid = intern(field_name);
            let encoded = match val {
                TestClassDefault::Text(s) => Val {
                    tag: 6,
                    data: intern(s),
                },
                TestClassDefault::Num(n) => Val::num(*n),
                TestClassDefault::ClassPath(tag, target) => {
                    let tid = fixture
                        .class_paths
                        .iter()
                        .position(|p| p == target)
                        .unwrap_or_else(|| panic!("missing target class {target}"))
                        as u32;
                    Val {
                        tag: *tag,
                        data: tid,
                    }
                }
            };
            prepared_defaults.push((cid, fid, encoded));
        }
        let mut vm = fixture.vm_with_defaults(&prepared_defaults);
        test(&mut vm);
    }

    #[test]
    fn formatted_winset_owns_its_bytes_and_held_text_keeps_its_id() {
        let mut fixture = TestFixture::new(&ProbeConfig { dmb_version: 516, tag: "winset text", ..Default::default() });
        let pattern = fixture.string_raw.len() as u32;
        let raw = b"command=.update_ping+\xff\x01";
        fixture.strings.push(String::from_utf8_lossy(raw).into_owned());
        fixture.string_raw.push(raw.to_vec());
        let timestamp = 1234.0_f32 / 7.0;
        let number = super::super::execute::format_sigfigs(timestamp, 32.0);
        let command = format!("command=.update_ping+{number}");
        let mut reference_bytes = None;
        for (debug, small, materialize) in [(true, false, true), (false, true, true), (false, false, false)] {
            let mut vm = fixture.vm();
            // The ordinary debug path observes every text operation. The loaded
            // VM keeps its object releases on tick boundaries.
            vm.debug.len = debug;
            if !small { vm.exec.text_dispatch.set(super::super::refcount::TextDispatch::TickCollector); }
            let client = Val::object(vm.heap().alloc(BUILTIN_CLIENT_CLASS, &[]));
            let mut frame = vm.standalone_frame(Val::null(), 0);
            let mut stack = vec![client, Val::null(), Val::num(timestamp), Val::num(32.0)];
            let words = [0x56, 0x02, pattern, 1, 0x10c, 0x00];
            assert!(matches!(vm.exec(&words, &mut frame, 0, &mut stack, 0), Ok(Outcome::Done(_))));
            let output = std::mem::take(&mut *vm.outbound.borrow_mut());
            let [Outbound::WinSet { clients, control, params }] = &output[..] else { panic!("one WinSet"); };
            assert_eq!(clients, &[client.data]);
            assert!(control.is_empty());
            assert_eq!(params.as_bytes(), command.as_bytes());
            if materialize { reference_bytes = Some(params.as_bytes().to_vec()); }
            else { assert_eq!(Some(params.as_bytes()), reference_bytes.as_deref()); }
            for text in [&number, &command] {
                assert_eq!(vm.world.dyn_strings.borrow().find(vm.strings, text).is_some(), materialize);
            }
            // Returning the expression gives the caller an ordinary canonical
            // ID that can be held as a list key or reached through a public ref.
            let mut stack = vec![Val::num(timestamp), Val::num(32.0)];
            let Ok(Outcome::Done(held)) = vm.exec(&[0x56, 0x02, pattern, 1, 0x12], &mut frame, 0, &mut stack, 0)
                else { panic!("returned command"); };
            assert_eq!(vm.world.dyn_strings.borrow().find(vm.strings, &command), Some(held.data));
            let saved = vm.ref_text(held);
            let (ty, slot, _) = super::super::textref::parse_text_ref(&saved).unwrap();
            assert_eq!(vm.ref_target(ty, slot), held);
            assert_eq!(vm.string_of(held.data).as_bytes(), command.as_bytes());
            let mut stack = vec![Val::num(timestamp), Val::num(32.0)];
            let Ok(Outcome::Done(held_number)) = vm.exec(&[0x56, 0x12], &mut frame, 0, &mut stack, 0)
                else { panic!("returned number text"); };
            assert_eq!(vm.world.dyn_strings.borrow().find(vm.strings, &number), Some(held_number.data));
            assert_eq!(vm.ref_target(6, held_number.data), held_number);
        }

        // Native code can provide a raw control ID. If it names the row the
        // numeric conversion is about to allocate, keep the original sequence.
        let vm = fixture.vm();
        vm.exec.text_dispatch.set(super::super::refcount::TextDispatch::TickCollector);
        let next = (vm.strings.len() + vm.world.dyn_strings.borrow().len()) as u32;
        let mut stack = vec![WORLD, Val { tag: 6, data: next }, Val::num(timestamp), Val::num(32.0)];
        let mut frame = vm.standalone_frame(Val::null(), 0);
        assert!(matches!(vm.exec(&[0x56, 0x02, pattern, 1, 0x10c, 0x00], &mut frame, 0, &mut stack, 0), Ok(Outcome::Done(_))));
        let output = vm.outbound.borrow();
        let [Outbound::WinSet { control, params, .. }] = &output[..] else { panic!("raw-control WinSet"); };
        assert_eq!(control, &number);
        assert_eq!(params, &command);
    }

    /// Minimal VM fixture extended with `"verbs"`, `/mob`, `/client`, one verb
    /// taking `mob in world`, and one verb taking `mob in view()`.
    pub(crate) fn with_world_arg_test_vm(test: impl FnOnce(&mut Vm<'_>, usize, usize)) {
        let mut fixture = TestFixture::new(&ProbeConfig {
            dmb_version: 516,
            tag: "world arg fixture",
            ..Default::default()
        });
        fixture.strings.push("verbs".into());
        fixture.string_raw.push(b"verbs".to_vec());
        let client_class = fixture.class_paths.len() as u32;
        fixture.class_paths.push("/client".into());
        fixture.class_obj_names.push("client".into());
        fixture.class_parents.push(0);
        fixture.type_order.push(fixture.class_paths.len() - 1);

        let world_mob_args_idx = fixture.lists.len();
        fixture.lists.push(vec![0x01, 0x7f10, 0, 0]);
        let local_mob_args_idx = fixture.lists.len();
        fixture.lists.push(vec![0x01, 0x7d01, 0, 0]);

        let mk_verb = |args: usize| ProcInfo {
            boot: Default::default(),
            code: 4,
            locals: 4,
            args,
            waitfor: true,
            name: 0,
            desc: 0,
            verb_cat: 0,
            head: 0,
            src: 0,
            flags: 0,
            flags_ext: 0,
            ext_byte: 0,
        };
        let world_verb_id = fixture.procs.len();
        fixture.procs.push(mk_verb(world_mob_args_idx));
        fixture.proc_paths.push("/client/verb/jump_mob".into());
        fixture.proc_class.push(client_class);
        fixture.proc_suffix.push("jump_mob".into());
        fixture.proc_index.insert("/client/verb/jump_mob".into(), world_verb_id);
        fixture.previous_proc.push(None);

        let local_verb_id = fixture.procs.len();
        fixture.procs.push(mk_verb(local_mob_args_idx));
        fixture.proc_paths.push("/client/verb/inspect_local".into());
        fixture.proc_class.push(client_class);
        fixture.proc_suffix.push("inspect_local".into());
        fixture.proc_index.insert("/client/verb/inspect_local".into(), local_verb_id);
        fixture.previous_proc.push(None);

        let item_class = fixture.class_paths.iter().position(|p| p == "/obj/probe").unwrap() as u32;
        fixture.procs.push(mk_verb(world_mob_args_idx));
        fixture.proc_paths.push("/obj/probe/verb/locate_mob".into());
        fixture.proc_class.push(item_class);
        fixture.proc_suffix.push("locate_mob".into());
        fixture.previous_proc.push(None);

        test(&mut fixture.vm(), world_verb_id, local_verb_id);
    }

    #[derive(Default)]
    struct ProbeConfig {
        dmb_version: u32,
        tag: &'static str,
        initial_alpha: f32,
        target_alpha: f32,
        first_blur: f32,
        second_blur: f32,
        pixel_x: f32,
        pixel_y: f32,
        sleep_ticks: f32,
        await_return: f32,
    }

    struct TestFixture {
        strings: Vec<String>,
        string_raw: Vec<Vec<u8>>,
        class_paths: Vec<String>,
        class_obj_names: Vec<String>,
        class_parents: Vec<u32>,
        lists: Vec<Vec<u32>>,
        procs: Vec<ProcInfo>,
        proc_paths: Vec<String>,
        proc_class: Vec<u32>,
        proc_suffix: Vec<String>,
        proc_index: HashMap<String, usize>,
        previous_proc: Vec<Option<usize>>,
        type_order: Vec<usize>,
        dmb_bytes: Vec<u8>,
        var_names: Vec<u32>,
        mob_classes: Vec<u32>,
        argprocs: Vec<u32>,
        dmb_version: u32,
    }

    fn push_val(code: &mut Vec<u32>, tag: u8, data: u32) {
        code.push(0x60);
        if tag == 0x2A {
            code.push(0x2A);
            code.push(data >> 16);
            code.push(data & 0xFFFF);
        } else {
            code.push(u32::from(tag) | ((data >> 8) & 0xFF00));
            code.push(data & 0xFFFF);
        }
    }

    fn push_num(code: &mut Vec<u32>, n: f32) {
        push_val(code, 0x2A, n.to_bits());
    }

    fn push_str(code: &mut Vec<u32>, id: u32) {
        push_val(code, 0x06, id);
    }

    impl TestFixture {
        fn new(cfg: &ProbeConfig) -> Self {
            let strings: Vec<String> = [
                "", "name", "type", "loc", "contents", "x", "y", "z", "size", "len",
                "vars", "icon", "icon_state", "dir", "alpha", "pixel_x", "pixel_y",
                "filters", "client", "mob", "key", "ckey", "density", "opacity",
                "parent_type", "transform", "time", "timeofday", "realtime", "tick_lag",
                "tick_usage", "fps", "log", "maxx", "maxy", "maxz", "blur", "glow",
                cfg.tag, "second_glow", "inactivity", "control_freak", "preload_rsc", "show_verb_panel",
                "bound_x", "bound_y", "bound_width", "bound_height", "step_x", "step_y", "pixloc",
                "color", "hub", "status", "game_state",
            ]
            .into_iter()
            .map(String::from)
            .collect();
            let id_of = |name: &str| strings.iter().position(|s| s == name).unwrap() as u32;
            let string_raw = strings.iter().map(|s| s.as_bytes().to_vec()).collect();
            let class_paths: Vec<String> = [
                "/datum", "/atom", "/atom/movable", "/obj", "/obj/probe", "/turf", "/area",
                "/image", "/mutable_appearance", "/datum/lighting_object", "/mob", "/sound", "/icon",
            ]
            .into_iter()
            .map(String::from)
            .collect();
            let class_obj_names: Vec<String> = [
                "datum", "atom", "movable", "obj", "probe", "turf", "area",
                "image", "mutable_appearance", "lighting_object", "mob", "sound", "icon",
            ]
            .into_iter()
            .map(String::from)
            .collect();
            let class_parents = vec![0xFFFF, 0, 1, 2, 3, 1, 1, 0, 7, 0, 2, 0, 0];
            let obj_probe_class = 4u32;

            // Proc 0: `/proc/run_probe`
            // Creates /obj/probe, sets name/alpha, attaches then replaces a blur filter
            // (populating owners, detached, ids, filter_class, filter_lists), animates
            // alpha, sleeps, then returns A.alpha + second_blur.
            let mut probe_code = Vec::new();
            // local[0] = new /obj/probe()
            push_val(&mut probe_code, 0x09, obj_probe_class);
            probe_code.extend([0x01, 0, 0x34, AM_LOCAL, 0]);
            // global[0] = local[0]
            probe_code.extend([0x33, AM_LOCAL, 0, 0x34, AM_GLOBAL, 0]);
            // local[0].name = cfg.tag
            push_str(&mut probe_code, id_of(cfg.tag));
            probe_code.extend([0x34, AM_SET_CACHE, AM_LOCAL, 0, id_of("name")]);
            // local[0].alpha = cfg.initial_alpha
            push_num(&mut probe_code, cfg.initial_alpha);
            probe_code.extend([0x34, AM_SET_CACHE, AM_LOCAL, 0, id_of("alpha")]);
            // local[1] = filter(type = "blur", name = "glow", size = first_blur)
            push_str(&mut probe_code, id_of("type"));
            push_str(&mut probe_code, id_of("blur"));
            push_str(&mut probe_code, id_of("name"));
            push_str(&mut probe_code, id_of("glow"));
            push_str(&mut probe_code, id_of("size"));
            push_num(&mut probe_code, cfg.first_blur);
            probe_code.extend([0xc8, 3, 0x13b, 0x34, AM_LOCAL, 1]);
            // local[0].filters = local[1]
            probe_code.extend([0x33, AM_LOCAL, 1, 0x34, AM_SET_CACHE, AM_LOCAL, 0, id_of("filters")]);
            // local[2] = filter(type = "blur", name = "second_glow", size = second_blur)
            push_str(&mut probe_code, id_of("type"));
            push_str(&mut probe_code, id_of("blur"));
            push_str(&mut probe_code, id_of("name"));
            push_str(&mut probe_code, id_of("second_glow"));
            push_str(&mut probe_code, id_of("size"));
            push_num(&mut probe_code, cfg.second_blur);
            probe_code.extend([0xc8, 3, 0x13b, 0x34, AM_LOCAL, 2]);
            // local[0].filters = local[2]  (detaches the first attached copy)
            probe_code.extend([0x33, AM_LOCAL, 2, 0x34, AM_SET_CACHE, AM_LOCAL, 0, id_of("filters")]);
            // animate(local[0], alpha = target_alpha, time = 5)
            push_num(&mut probe_code, 1.0);
            probe_code.extend([0x33, AM_LOCAL, 0]);
            push_str(&mut probe_code, id_of("alpha"));
            push_num(&mut probe_code, cfg.target_alpha);
            push_str(&mut probe_code, id_of("time"));
            push_num(&mut probe_code, 5.0);
            probe_code.extend([0xc8, 3, 0x128]);
            // global[1] = 1 (mid-probe marker before sleep)
            push_num(&mut probe_code, 1.0);
            probe_code.extend([0x34, AM_GLOBAL, 1]);
            // sleep(cfg.sleep_ticks)
            push_num(&mut probe_code, cfg.sleep_ticks);
            probe_code.push(0x24);
            // global[1] = 2 (resumed marker)
            push_num(&mut probe_code, 2.0);
            probe_code.extend([0x34, AM_GLOBAL, 1]);
            // global[2] = local[0].alpha + cfg.second_blur
            probe_code.extend([0x33, AM_SET_CACHE, AM_LOCAL, 0, id_of("alpha")]);
            push_num(&mut probe_code, cfg.second_blur);
            probe_code.extend([0x3e, 0x35, AM_GLOBAL, 2, 0x12]);

            // Proc 1: `/proc/continue_x` -> `animate(pixel_x = cfg.pixel_x, time = 4)`
            let mut cont_x_code = Vec::new();
            push_str(&mut cont_x_code, id_of("pixel_x"));
            push_num(&mut cont_x_code, cfg.pixel_x);
            push_str(&mut cont_x_code, id_of("time"));
            push_num(&mut cont_x_code, 4.0);
            cont_x_code.extend([0xc8, 2, 0x128]);
            push_num(&mut cont_x_code, cfg.pixel_x);
            cont_x_code.push(0x12);

            // Proc 2: `/proc/continue_y` -> `animate(pixel_y = cfg.pixel_y, time = 2)`
            let mut cont_y_code = Vec::new();
            push_str(&mut cont_y_code, id_of("pixel_y"));
            push_num(&mut cont_y_code, cfg.pixel_y);
            push_str(&mut cont_y_code, id_of("time"));
            push_num(&mut cont_y_code, 2.0);
            cont_y_code.extend([0xc8, 2, 0x128]);
            push_num(&mut cont_y_code, cfg.pixel_y);
            cont_y_code.push(0x12);

            // Proc 3: await resumption continuation -> stores popped value into global[3] and returns it
            let await_resume_code = vec![0x35, AM_GLOBAL, 3, 0x12];

            // List 4 = empty locals/args table; List 5 = 3 locals for proc 0.
            let lists = vec![
                probe_code,
                cont_x_code,
                cont_y_code,
                await_resume_code,
                Vec::new(),
                vec![0, 0, 0],
            ];
            let mk_proc = |code: usize, locals_list: usize| ProcInfo {
                boot: Default::default(),
                code,
                locals: locals_list,
                args: 4,
                waitfor: true,
                name: 0,
                desc: 0,
                verb_cat: 0,
                head: 0,
                src: 0,
                flags: 0,
                flags_ext: 0,
                ext_byte: 0,
            };
            let procs = vec![mk_proc(0, 5), mk_proc(1, 4), mk_proc(2, 4), mk_proc(3, 4)];
            let proc_paths: Vec<String> = [
                "/proc/run_probe",
                "/proc/continue_x",
                "/proc/continue_y",
                "/proc/await_resume",
            ]
            .into_iter()
            .map(String::from)
            .collect();
            let proc_class = vec![0xFFFF; procs.len()];
            let proc_suffix: Vec<String> = ["run_probe", "continue_x", "continue_y", "await_resume"]
                .into_iter()
                .map(String::from)
                .collect();
            let proc_index = proc_paths.iter().enumerate().map(|(i, p)| (p.clone(), i)).collect();
            let previous_proc = vec![None; procs.len()];
            let type_order = (0..class_paths.len()).collect();

            Self {
                strings,
                string_raw,
                class_paths,
                class_obj_names,
                class_parents,
                lists,
                procs,
                proc_paths,
                proc_class,
                proc_suffix,
                proc_index,
                previous_proc,
                type_order,
                dmb_bytes: Vec::new(),
                var_names: Vec::new(),
                mob_classes: Vec::new(),
                argprocs: Vec::new(),
                dmb_version: cfg.dmb_version,
            }
        }

        fn id_of(&self, name: &str) -> u32 {
            self.strings.iter().position(|s| s == name).unwrap() as u32
        }

        fn vm(&self) -> Vm<'_> {
            self.vm_with_defaults(&[])
        }

        fn vm_with_defaults(&self, extra_defaults: &[(usize, u32, Val)]) -> Vm<'_> {
            let id_of = |name: &str| self.id_of(name);
            let class_count = self.class_paths.len();
            let probe_vars = vec![
                id_of("name"),
                id_of("alpha"),
                id_of("pixel_x"),
                id_of("pixel_y"),
                id_of("filters"),
            ];
            let mut class_defaults = vec![Vec::new(); class_count];
            let mut probe_defaults = vec![
                (id_of("alpha"), Val::num(255.0)),
                (id_of("pixel_x"), Val::num(0.0)),
                (id_of("pixel_y"), Val::num(0.0)),
                (id_of("filters"), Val::null()),
            ];
            probe_defaults.sort_by_key(|(id, _)| *id);
            class_defaults[4] = probe_defaults.clone();
            for &(cid, fid, val) in extra_defaults {
                let row = &mut class_defaults[cid];
                if let Some(slot) = row.iter_mut().find(|(k, _)| *k == fid) {
                    slot.1 = val;
                } else {
                    row.push((fid, val));
                    row.sort_by_key(|(k, _)| *k);
                }
            }
            let mut class_var_order = vec![Vec::new(); class_count];
            class_var_order[4] = probe_vars;
            let class_tags: Vec<u8> = self.class_paths.iter().map(|p| class_type_tag(p)).collect();

            let epoch = next_filter_epoch();
            let mut world = WorldState {
                control_freak: 0,
                show_verb_panel: true,
                preload_rsc: 1,
                dm_profile: Default::default(),
                objects: Default::default(),
                dmlists: Default::default(),
                assoc: Default::default(),
                contents: Default::default(),
                globals: PhaseCell::new(vec![Val::null(); 4]),
                global_vars: GlobalVars { entries: Vec::new(), list: Cell::new(None) },
                class_defaults,
                class_initials: Vec::new(),
                mob_default_keys: Vec::new(),
                multitile_classes: Vec::new(),
                bound_x_id: id_of("bound_x"),
                bound_y_id: id_of("bound_y"),
                bound_width_id: id_of("bound_width"),
                bound_height_id: id_of("bound_height"),
                step_x_id: id_of("step_x"),
                step_y_id: id_of("step_y"),
                class_list_defaults: vec![Vec::new(); class_count],
                class_parents: self.class_parents.clone(),
                class_tags,
                class_var_order,
                class_var_lists: Vec::new(),
                builtin_var_ids: Default::default(),
                world_var_ids: Vec::new(),
                strings: Rc::new(self.strings.clone()),
                dyn_strings: Default::default(),
                tick_number: Default::default(),
                client_input_ticks: Default::default(),
                clients_in_new_pre_parent: Default::default(),
                screen_owners: Default::default(),
                inactivity_id: id_of("inactivity"),
                key_ids: vec![id_of("key")],
                ckey_ids: vec![id_of("ckey")],
                len_id: id_of("len"),
                parent_type_id: id_of("parent_type"),
                contents_id: id_of("contents"),
                x_id: id_of("x"),
                y_id: id_of("y"),
                z_id: id_of("z"),
                size_id: id_of("size"),
                vectors: Default::default(),
                pixlocs: Default::default(),
                pixloc_id: id_of("pixloc"),
                loaded_ext: Default::default(),
                loc_id_spatial: id_of("loc"),
                density_id: id_of("density"),
                vars_id: id_of("vars"),
                vars_proxies: Default::default(),
                alist_ids: Default::default(),
                bindings: Default::default(),
                tiles: None,
                region_profile: None,
                grid: PhaseCell::new(MapGrid {
                    dimensions: (1, 1, 1),
                    turfs: vec![u32::MAX],
                    positions: MapPositions { arena: HashMap::new(), tiles: None },
                }),
                mutations: RefCell::new(Vec::new()),
                mutation_index: RefCell::new(HashMap::new()),
                lighting: Default::default(),
                liquids: Default::default(),
                has_planned_light_holders: Cell::new(false),
                atom_fields: Default::default(),
                color_fields: Default::default(),
                alpha_fields: Default::default(),
                particle_holders: Default::default(),
                particles_epoch: Cell::new(0),
                particle_classes: Default::default(),
                client_draws: Default::default(),
                journal_enabled: Cell::new(false),
                time: Cell::new(0.0),
                animation_clock_gap: Cell::new(0.0),
                tick_lag: Cell::new(1.0),
                tick_started: Cell::new(Instant::now()),
                tick_deadline: Cell::new(Instant::now() + Duration::from_millis(100)),
                log: Cell::new(CONSOLE_LOG),
                initial_fields: HashMap::new(),
                dynamic_fields: Default::default(),
                time_id: id_of("time"),
                timeofday_id: id_of("timeofday"),
                realtime_id: id_of("realtime"),
                tick_lag_id: id_of("tick_lag"),
                tick_usage_id: id_of("tick_usage"),
                fps_id: id_of("fps"),
                log_id: id_of("log"),
                maxx_id: id_of("maxx"),
                maxy_id: id_of("maxy"),
                maxz_id: id_of("maxz"),
                default_turf: 5,
                default_area: 6,
                tile_w: 32,
                tile_h: 32,
                map_format: 0,
                next_object_creation: Rc::new(Cell::new(1)),
                filter_epoch: Cell::new(epoch),
                filters: Default::default(),
                range_members: Default::default(),
                animations: Default::default(),
                byondapi: byondapi::ByondApiState::new(self.dmb_version, epoch),
                next_vm_order: Cell::new(1),
                alist_class: self.class_paths.iter().position(|p| p == "/alist").map(|i| i as u32),
                vector_class: self.class_paths.iter().position(|p| p == "/vector").map(|i| i as u32),
                callee_class: self.class_paths.iter().position(|p| p == "/callee").map(|i| i as u32),
                pixloc_class: self.class_paths.iter().position(|p| p == "/pixloc").map(|i| i as u32),
                client_class: self.class_paths.iter().position(|p| p == "/client").map(|i| i as u32),
                dir_set: super::super::appearance::DirSet::new(
                    id_of("dir"),
                    &self.class_paths,
                    &self.class_parents,
                ),
                dead_lists: Default::default(),
                assoc_only: Default::default(),
                native_adj: Default::default(),
                native_adj_tainted_z: Default::default(),
                native_adj_tainted_tiles: Default::default(),
                native_adj_all_tainted: Cell::new(false),
                pos_index: Default::default(),
                args_lists: Default::default(),
                verb_lists: Default::default(),
                lent_ids: Default::default(),
                tag_ids: Default::default(),
                tag_index: Default::default(),
                tagged_tiles: Default::default(),
                tag_defaults: Default::default(),
                ref_counts: Rc::new(RefCell::new(Default::default())),
                ticker: TickerWorld::default(),
            };
            world.settle_class_defaults(&HashMap::new());
            let world = WorldOwner::new(world);

            Vm {
                engine: crate::engine::Engine::new(0),
                regex_store: RegexStore::new(&self.strings),
                database_store: Default::default(),
                boot_progress: None,
                icon_store: IconStore {
                    archive: std::path::PathBuf::new(),
                    dmb: &self.dmb_bytes,
                    large: false,
                    resources: Default::default(),
                    dynamic: Default::default(),
                    resource_meta: Default::default(),
                    icons: Default::default(),
                    decoded: Default::default(),
                    appearance: Default::default(),
                },
                icon_field: id_of("icon"),
                name_id: id_of("name"),
                boot_audit: None,
                var_names: &self.var_names,
                world: world.clone(),
                large_ids: false,
                instance_prototypes: Vec::new(),
                mob_classes: &self.mob_classes,
                mob_vision: Rc::new(vec![None; class_count]),
                lists: &self.lists,
                procs: &self.procs,
                argprocs: &self.argprocs,
                proc_refs: RefCell::new(Vec::new()),
                strings: &self.strings,
                string_raw: &self.string_raw,
                class_paths: &self.class_paths,
                class_obj_names: &self.class_obj_names,
                class_index: Default::default(),
                proc_class: &self.proc_class,
                proc_suffix: &self.proc_suffix,
                proc_index: &self.proc_index,
                method_index: std::cell::OnceCell::new(),
                movement_hooks: RefCell::new(HashMap::new()),
                previous_proc: &self.previous_proc,
                type_order: &self.type_order,
                type_descendants: RefCell::new(HashMap::new()),
                proc_paths: &self.proc_paths,
                native_sample_proc: None,
                dmb_defaults: Rc::new(vec![Vec::new(); class_count]),
                pending: RefCell::new(Default::default()),
                wire_field_ids: RefCell::new(HashMap::new()),
                wire_resource_ordinals: None,
                predecode: Default::default(),
                wire_appearance_fields: Default::default(),
                wire_defaults: RefCell::default(),
                outbound: RefCell::new(Vec::new()),
                stat: Default::default(),
                verb_list_owners: RefCell::new(HashMap::new()),
                client_images: RefCell::new(Default::default()),
                winget_next: Cell::new(0),
                client_field: id_of("client"),
                mob_ids: Rc::new(vec![id_of("mob")]),
                vm_clients: RefCell::new(Vec::new()),
                now: world.tick_number.clone(),
                rng: RefCell::new(MtRand::new(5489)),
                static_string_ids: std::cell::OnceCell::new(),
                    string_cache: Default::default(),
                base_dir: String::new(),
                exec: Rc::new(ExecCtx::new()),
                debug: DebugFlags::default(),
                round_profile: None,
                signal_dispatch: None,
                signal_registration: None,
                lenient: false,
                serve: false,
                gv_newop_seen: Cell::new(0),
                sleep_seen: Cell::new(0),
                crash_seen: Cell::new(0),
                error_sites: RefCell::new(Default::default()),
                error_sites_enabled: false,
                appearances: RefCell::new(Default::default()),
                appearance_var: Cell::new(u32::MAX),
                overlay_vars: Cell::new(None),
                copy_seen: Cell::new(0),
                tag3e_seen: Cell::new(0),
                master_completed: Cell::new(None),
                proc_calls: Cell::new(0),
                type_field: id_of("type"),
                builtin_types: RefCell::new(HashMap::new()),
                generators: RefCell::new(Vec::new()),
                value_scan: Default::default(),
                shared_transform: Cell::new(u32::MAX),
                shared_transform_end: 0,
                transform_id: id_of("transform"),
                matrix_field_ids: std::cell::OnceCell::new(),
                savefiles: RefCell::new(SavefileStore::new(1667)),
                class_saved_vars: Rc::new(vec![Vec::new(); class_count]),
                config_sets: RefCell::new(HashMap::new()),
                lifecycle: Default::default(),
                class_inits: vec![0xFFFF; class_count],
                class_init_overrides: vec![Vec::new(); class_count],
                class_init_programs: Default::default(),
                parent_methods: Default::default(),
                constructors: Default::default(),
                class_flags_rc: Rc::new(vec![0; class_count]),
                genesis_seen: Cell::new(false),
                plain_class_fields: Default::default(),
                density_id: id_of("density"),
                opacity_id: id_of("opacity"),
                view_size: (15, 15),
                created_cfg: Cell::new(None),
                typekey_sets: Cell::new(0),
                err_log: RefCell::new(Vec::new()),
            }
        }
    }

    #[test]
    fn class_static_slots_follow_the_nearest_declaration() {
        let mut fixture = TestFixture::new(&ProbeConfig { tag: "shared", ..Default::default() });
        let field = fixture.id_of("shared");
        fixture.var_names = vec![field; 3];
        let first = fixture.lists.len() as u32;
        fixture.lists.extend([vec![0, 1], vec![1, 1], vec![2, 0]]);
        let mut vm = fixture.vm();
        // /atom and /obj declare separate statics of the same name. /obj/probe
        // declares an instance member. /turf inherits the /atom static.
        Rc::get_mut(&mut vm.world).unwrap().class_var_lists =
            vec![0xffff, first, 0xffff, first + 1, first + 2, 0xffff, 0xffff];
        assert_eq!(vm.class_static_slot(5, "shared"), Some(0));
        assert_eq!(vm.class_static_slot(3, "shared"), Some(1));
        assert_eq!(vm.class_static_slot(4, "shared"), None);
        assert_eq!(vm.class_static_slot(0, "shared"), None);
        assert_eq!(vm.class_static_slot(3, "missing"), None);
    }

    #[test]
    fn watched_image_runs_del_when_its_last_dm_reference_goes() {
        for call_parent in [false, true] {
            let mut fixture = TestFixture::new(&ProbeConfig { tag: "image finalization", ..Default::default() });
            let class = fixture.class_paths.iter().position(|p| p == "/image").unwrap() as u32;
            fixture.proc_index.insert("/image/Del".into(), 1);
            fixture.proc_paths[1] = "/image/Del".into();
            fixture.proc_class[1] = class;
            fixture.proc_suffix[1] = "/Del".into();
            // The override records its call, then optionally calls the native Del.
            fixture.lists[1] = vec![0x50, 7, 0x34, AM_GLOBAL, 0];
            if call_parent { fixture.lists[1].push(0x2c); }
            fixture.lists[1].push(0);
            let vm = fixture.vm();
            let _binding = vm.exec.bind_world(&vm.world);
            vm.rebuild_ref_counts();
            let frame = vm.standalone_frame(WORLD, 0);
            let image = vm.new_image(&frame, &[], Val::null()).unwrap();
            vm.watch_wire_image(image.data);
            vm.settle_zero_queue_on_exit(&frame, Val::null());
            assert_eq!(vm.world.globals.borrow()[0], Val::num(7.0));
            assert_eq!(vm.heap().exists(image.data), !call_parent);
            assert_eq!(vm.take_deleted_wire_images(), if call_parent { vec![image.data] } else { vec![] });
        }
    }

    #[test]
    fn class_id_dispatch_preserves_inheritance_and_world_namespace() {
        let mut fixture = TestFixture::new(&ProbeConfig { tag: "methods", ..Default::default() });
        fixture.proc_index.extend([
            ("/atom/proc/ping".into(), 1),
            ("/obj/verb/ping".into(), 2),
            ("/world/proc/ping".into(), 3),
        ]);
        let vm = fixture.vm();
        assert_eq!(vm.class_method(4, "ping"), Some(2));
        assert_eq!(vm.class_method(5, "ping"), Some(1));
        assert_eq!(vm.class_method(0, "ping"), None);
        // The same static call site sees alternating overridden and inherited methods.
        for (class, expected) in [(4, Some(2)), (5, Some(1)), (0, None), (4, Some(2))] {
            assert_eq!(vm.static_method(1, class, "ping"), expected);
            assert_eq!(vm.dynamic_method(10, class, "ping"), expected);
            // A different interned name maps to the same bounded cache slot.
            assert_eq!(vm.dynamic_method(1034, class, "missing"), None);
            assert_eq!(vm.dynamic_method(10, class, "ping"), expected);
        }
        assert_eq!(vm.world_proc("ping"), Some(3));
    }

    #[test]
    fn builtins_resolve_first_class_or_preserve_builtin_type_on_fallback() {
        let mut fixture = TestFixture::new(&ProbeConfig { tag: "builtin class", ..Default::default() });
        fixture.class_paths[3] = "/matrix".into();
        fixture.class_paths[4] = "/matrix".into();
        let vm = fixture.vm();
        let mut fields = Vec::new();
        assert_eq!(vm.builtin_class("/matrix", &mut fields), 3);
        assert_eq!(fields.pop(), Some((vm.type_field, Val { tag: 0x20, data: 3 })));
        assert_eq!(vm.builtin_class("/savefile", &mut fields), 0);
        assert_eq!(fields.pop(), Some((vm.type_field, Val { tag: 0x24, data: 0 })));
        assert_eq!(vm.text_to_path("/matrix").data, 3);
    }

    #[test]
    fn parent_method_precedence_and_cached_misses() {
        let mut fixture = TestFixture::new(&ProbeConfig { tag: "parents", ..Default::default() });
        fixture.proc_class = vec![4; 4];
        fixture.proc_suffix = vec!["/Initialize".into(), "/Initialize".into(), "/Missing".into(), "/Other".into()];
        fixture.proc_index.insert("/atom/proc/Initialize".into(), 3);
        fixture.proc_index.insert("/obj/Initialize".into(), 2);
        fixture.previous_proc[0] = Some(1);
        let vm = fixture.vm();
        assert_eq!(vm.parent_proc(0, "Initialize"), Some(1));
        assert_eq!(vm.parent_proc(1, "Initialize"), Some(2));
        assert_eq!(vm.parent_proc(2, "Missing"), None);
        assert_eq!(vm.parent_methods.get().unwrap()[2].get(), Some(&None));
    }

    #[test]
    fn constructors_cache_inherited_overridden_and_absent_new() {
        let mut fixture = TestFixture::new(&ProbeConfig { tag: "constructors", ..Default::default() });
        fixture.proc_index.extend([
            ("/atom/movable/proc/New".into(), 1),
            ("/obj/New".into(), 2),
            ("/obj/proc/New".into(), 3),
        ]);
        let vm = fixture.vm();
        for _ in 0..2 {
            assert_eq!(vm.find_new_proc(2), Some(1));
            assert_eq!(vm.find_new_proc(3), Some(2));
            assert_eq!(vm.find_new_proc(4), Some(2));
            assert_eq!(vm.find_new_proc(6), None);
            assert_eq!(vm.find_new_proc(u32::MAX), None);
        }
        let cached = vm.constructors.get().unwrap().iter().filter(|slot| slot.get().is_some()).count();
        assert_eq!(cached, 4);
    }

    #[test]
    fn member_operands_preserve_live_overrides_across_sleep_and_report_the_resumed_line() {
        let mut fixture = TestFixture::new(&ProbeConfig { tag: "member.dm", ..Default::default() });
        let proc = 0;
        let field = fixture.strings.iter().position(|s| s == "alpha").unwrap() as u32;
        let file = fixture.strings.iter().position(|s| s == "member.dm").unwrap() as u32;
        let mut code = vec![0x84, file, 0x85, 10];
        // Set and read the same declared field through an argument and a local.
        code.extend([0x33, AM_ARG, 0, 0x34, AM_LOCAL, 0, 0x50, 41,
            0x34, AM_SET_CACHE, AM_LOCAL, 0, field, 0x33, AM_SET_CACHE, AM_ARG, 0, field,
            0x34, AM_GLOBAL, 1, 0x50, 1, 0x24]);
        code.extend([0x85, 71, 0x33, AM_SET_CACHE, AM_LOCAL, 0, field, 0x34, AM_GLOBAL, 2,
            0x85, 72, 0x33, AM_SET_CACHE, AM_ARG, 1, field, 0x12]);
        fixture.lists[fixture.procs[proc].code] = code;
        let vm = fixture.vm();
        let _bound = vm.exec.bind_world(&vm.world);
        let object = Val::object(vm.heap().alloc(4, &[]));
        vm.call(proc, vec![object, Val::null()], 0, object).unwrap();
        assert_eq!(vm.world.globals.borrow()[1], Val::num(41.0));
        assert_eq!(vm.pending.borrow().iter().count(), 1);
        vm.heap().set(object.data, field, Val::null());
        vm.world.globals.borrow_mut()[2] = Val::num(99.0);
        vm.now.set(1);
        vm.drain();
        assert_eq!(vm.world.globals.borrow()[2], Val::null());
        let sites = vm.error_sites.borrow();
        let site = &sites[&("Cannot read null.alpha".into(), "member.dm".into(), 72)];
        assert!(site.desc.contains("source file: member.dm,72"));
        assert!(site.desc.contains("run_probe("));
    }

    #[test]
    fn guarded_signal_prefixes_preserve_callbacks_and_deletion_gates() {
        use super::super::signal_dispatch::{SignalDispatch, SignalRegistration};
        let mut fixture = TestFixture::new(&ProbeConfig { tag: "signal.dm", ..Default::default() });
        let mut name = |s: &str| {
            let id = fixture.strings.len() as u32;
            fixture.strings.push(s.into());
            fixture.string_raw.push(s.as_bytes().into());
            id
        };
        let lookup = name("_listen_lookup");
        let handlers = name("_signal_procs");
        let deleted = name("gc_destroyed");
        let file = fixture.id_of("signal.dm");
        fixture.proc_paths[0] = "/datum/proc/_SendSignal".into();
        fixture.proc_paths[2] = "/datum/proc/RegisterSignal".into();
        fixture.lists[0] = vec![
            0x84,file,0x85,132,0x33,AM_SET_CACHE,AM_SRC,lookup,0x33,AM_ARG,0,0x7b,
            0x34,AM_LOCAL,0,0x85,133,0x33,AM_LOCAL,0,0x6d,0x0e,0x0d,0x11,0x3a,
            0x85,134,0x33,AM_LOCAL,0,0x34,AM_LOCAL,1,0x85,135,0x50,0,0x33,AM_LOCAL,1,
            0x33,AM_SET_CACHE,AM_LOCAL,1,handlers,0x33,AM_SRC,0x7b,0x33,AM_ARG,0,0x7b,
            0x33,AM_ARG,1,0xcc,0x7f,0x12,0x85,136,0x50,77,0x12,0,
        ];
        fixture.lists[1] = vec![0x50,1,0x24,0x33,AM_ARG,0,0x34,AM_GLOBAL,1,0x50,4,0x12];
        let mut reg = vec![
            0x84,file,0x85,17,0x33,AM_ARG,3,0x9e,0x0d,0x11,0x12,
            0x85,16,0x50,0,0x34,AM_ARG,3,0x85,17,0x33,AM_SRC,0x9e,0xb2,0x2a,
            0x33,AM_SET_CACHE,AM_SRC,deleted,0xb2,0x2a,0x33,AM_ARG,0,0x9e,0xb2,0x2a,
            0x33,AM_SET_CACHE,AM_ARG,0,deleted,0x0d,0x11,0x30,0x85,18,0,0x85,20,
            0x33,AM_ARG,1,0x147,0x0d,0x11,0xa4,0x50,42,0x12
        ];
        reg.resize(0xa4, 0);
        reg.extend([0x85,32,0x33,AM_ARG,3,0x12]);
        fixture.lists[2] = reg;
        fixture.lists[3] = vec![0x50,7,0x12];
        let mut changed = fixture.lists.clone();
        changed[0][0x1e] = 0x35; // a result-preserving store has a different operand stack
        changed[2][0x29] = handlers; // target deletion test reads a different field
        assert!(SignalDispatch::recognize(&fixture.proc_paths, &fixture.procs, &changed, &fixture.strings).is_none());
        assert!(SignalRegistration::recognize(&fixture.proc_paths, &fixture.procs, &changed, &fixture.strings).is_none());

        for fast in [false, true] {
            let mut vm = fixture.vm();
            let _bound = vm.exec.bind_world(&vm.world);
            if fast {
                vm.signal_dispatch = Some(SignalDispatch::recognize(vm.proc_paths, vm.procs, vm.lists, vm.strings).unwrap());
                vm.signal_registration = Some(SignalRegistration::recognize(vm.proc_paths, vm.procs, vm.lists, vm.strings).unwrap());
            }
            let signal = Val { tag: 0x06, data: file };
            let list = |items| Val { tag: 0x28, data: vm.lists().create(items, false) };
            let listeners = list(vec![]);
            let procs = list(vec![]);
            let by_signal = list(vec![]);
            let args = list(vec![Val::num(19.0)]);
            let source = Val::object(vm.heap().alloc(4, &[(lookup, listeners), (deleted, Val::null())]));
            let handler = Val::object(vm.heap().alloc(4, &[(handlers, procs), (deleted, Val::null())]));
            let roots = super::super::refcount::HostRoots::enter(&vm.exec);
            for retained in [args, source, handler] { roots.add(retained); }
            vm.lists().set(listeners.data, signal, handler);
            vm.lists().set(procs.data, source, by_signal);
            vm.lists().set(by_signal.data, signal, Val { tag: 0x26, data: 3 });
            let send = || vm.call(0, vec![signal, args], 0, source).unwrap();
            assert_eq!(send(), Val::num(7.0));
            vm.lists().set(by_signal.data, signal, Val { tag: 0x26, data: 1 });
            send();
            assert!(vm.exec.suspended.get());
            vm.now.set(1);
            vm.drain();
            assert_eq!(vm.world.globals.borrow()[1], Val::num(19.0));
            vm.lists().set(listeners.data, signal, list(vec![handler, source]));
            assert_eq!(send(), Val::num(77.0));
            assert_eq!(vm.signal_dispatch.as_ref().map_or(0, |s| s.count()), if fast { 2 } else { 0 });

            let register = |sig, value| vm.call(2, vec![handler, sig, Val::null(), value], 0, source).unwrap();
            assert_eq!(register(signal, Val::null()), Val::num(0.0));
            assert_eq!(register(signal, Val::num(1.0)), Val::num(1.0));
            assert_eq!(register(args, Val::num(1.0)), Val::num(42.0));
            vm.heap().set(handler.data, deleted, Val::num(1.0));
            assert_eq!(register(signal, Val::num(1.0)), Val::null());
            assert_eq!(vm.signal_registration.as_ref().map_or(0, |s| s.count()), if fast { 3 } else { 0 });
        }
    }

    #[test]
    fn static_statement_call_reuses_the_receiver_of_the_preceding_field_read() {
        let mut fixture = TestFixture::new(&ProbeConfig { tag: "lying_angle", ..Default::default() });
        let angle = fixture.id_of("lying_angle");
        let class = 10; // /mob
        for (idx, name) in ["set_pull_offsets", "set_lying_angle"].iter().enumerate() {
            fixture.proc_index.remove(&fixture.proc_paths[idx]);
            fixture.proc_paths[idx] = format!("/mob/proc/{name}");
            fixture.proc_index.insert(fixture.proc_paths[idx].clone(), idx);
            fixture.proc_class[idx] = class;
            fixture.proc_suffix[idx] = name.to_string();
        }
        // The WEST arm of set_pull_offsets, with relocated IDs and jump label.
        fixture.lists[0] = vec![
            0x33, AM_SET_CACHE, AM_ARG, 0, angle, // other.lying_angle
            0x50, 90, 0x37, 0x51, 0x11, 20,       // if equal to 90
            0x85, 506, 0x50, 270,                 // argument, no receiver reload
            0x2a, AM_STATIC_PROC, 1, 1, 0x51, 0,
        ];
        fixture.lists[1] = vec![0x33, AM_ARG, 0, 0x34, AM_SET_CACHE, AM_SRC, angle, 0];
        // Same operand at frame entry, before any receiver was loaded.
        fixture.lists[2] = vec![0x29, AM_STATIC_PROC, 1, 0, 0x12];
        let vm = fixture.vm();
        let _bound = vm.exec.bind_world(&vm.world);
        let holder = Val::object(vm.heap().alloc(class, &[(angle, Val::num(0.0))]));
        let victim = Val::object(vm.heap().alloc(class, &[(angle, Val::num(90.0))]));
        let roots = super::super::refcount::HostRoots::enter(&vm.exec);
        roots.add(holder);
        roots.add(victim);
        vm.call(0, vec![victim], 0, holder).unwrap();
        assert_eq!(vm.heap().get(holder.data, angle), Some(Val::num(0.0)));
        assert_eq!(vm.heap().get(victim.data, angle), Some(Val::num(270.0)));
        assert_eq!(vm.call(2, vec![], 0, holder), Err("Cannot execute null.set_lying_angle().".into()));
    }

    #[test]
    fn dynamic_callback_keeps_its_bound_argument_across_sleep_and_buffer_reuse() {
        let mut fixture = TestFixture::new(&ProbeConfig { tag: "callback.dm", ..Default::default() });
        let handler = fixture.id_of("callback.dm");
        let field = fixture.id_of("alpha");
        fixture.proc_index.insert("/obj/proc/callback.dm".into(), 1);
        // call(receiver, name)(arglist(list)) and save its return.
        fixture.lists[0] = vec![0x33, AM_ARG, 0, 0x33, AM_ARG, 1, 0x33, AM_ARG, 2, 0xcc,
            0x35, AM_GLOBAL, 1, 0x12];
        fixture.lists[1] = vec![0x50, 1, 0x24, 0x33, AM_ARG, 0, 0x34, AM_GLOBAL, 2,
            0x84, handler, 0x85, 27, 0x33, AM_SET_CACHE, AM_ARG, 1, field, 0x12];
        let vm = fixture.vm();
        let _bound = vm.exec.bind_world(&vm.world);
        let receiver = Val::object(vm.heap().alloc(4, &[]));
        let frame = vm.standalone_frame(receiver, 0);
        let args = Val { tag: 0x28, data: frame.push_list(vec![Val::num(41.0), Val::null()]) };
        let name = Val { tag: 0x06, data: handler };
        vm.call(0, vec![receiver, name, args], 0, receiver).unwrap();
        assert!(vm.exec.suspended.get());
        // The pending callee has its own argument snapshot. A later write to the
        // original list and a synchronous call may not change that snapshot.
        frame.lists().set_argument(args.data, 0, Val::num(99.0));
        vm.call_as_program(2, CallArgs::from_slice(&[Val::num(77.0)]), 0, WORLD, WORLD,
            None, Some(&[0x33, AM_ARG, 0, 0x12])).unwrap();
        vm.now.set(1);
        vm.drain();
        assert_eq!(vm.world.globals.borrow()[2], Val::num(41.0));
        let sites = vm.error_sites.borrow();
        assert!(sites.contains_key(&("Cannot read null.alpha".into(), "callback.dm".into(), 27)));
    }

    #[test]
    fn member_cache_checks_class_and_target_on_every_access() {
        let fixture = TestFixture::new(&ProbeConfig::default());
        let vm = fixture.vm();
        let _bound = vm.exec.bind_world(&vm.world);
        let common = vm.alloc_name("alpha");
        let declared = Val::object(vm.heap().alloc(4, &[]));
        let other = Val::object(vm.heap().alloc(0, &[]));
        let mut frame = vm.standalone_frame(declared, 0);
        for value in [Val::num(255.0), Val::null(), Val::num(42.0)] {
            if value != Val::num(255.0) { vm.heap().set(declared.data, common, value); }
            frame.src = declared;
            let read = [0x33, AM_SET_CACHE, AM_SRC, common, 0x12];
            let result = vm.exec(&read, &mut frame, 0, &mut Vec::new(), 0);
            assert!(matches!(result, Ok(Outcome::Done(v)) if v == value));
            frame.src = other;
            let err = vm.exec(&read, &mut frame, 0, &mut Vec::new(), 0);
            assert!(matches!(err, Err(ref message) if message.contains("undefined variable")));
        }
        frame.src = Val::null();
        let err = vm.exec(&[0x85, 83, 0x50, 9, 0x34, AM_SET_CACHE, AM_SRC, common],
            &mut frame, 0, &mut vec![], 0);
        assert!(matches!(err, Err(ref message) if message == "Cannot modify null.alpha."));
        assert_eq!(frame.dbg_line, 83);
    }

    #[test]
    fn type_defaults_are_settled_and_initial_keeps_the_compiled_value() {
        use TestClassDefault::{Num, Text};
        let classes = [("/obj/tint", "/obj"), ("/obj/tint/clear", "/obj/tint"), ("/obj/tint/plain", "/obj/tint")];
        let defaults = [
            ("/obj", "alpha", Num(255.0)),
            ("/obj/tint", "alpha", Num(255.0)),
            ("/obj/tint", "color", Text("#FF000080")),
            ("/obj/tint", "plane", Num(40000.0)),
            ("/obj/tint/clear", "alpha", Num(64.0)),
            ("/obj/tint/clear", "color", Text("#FF000080")),
            ("/obj/tint/plain", "alpha", Num(255.0)),
            ("/obj/tint/plain", "color", Text("white")),
        ];
        with_custom_classes_vm(&classes, &defaults, |vm| {
            let class = |path: &str| vm.class_paths.iter().position(|p| p == path).unwrap() as u32;
            let live = |path: &str, name: &str| class_default_value(
                &vm.world.class_defaults, &vm.world.class_tags, class(path), vm.alloc_name(name)).unwrap();
            let compiled = |path: &str, name: &str| vm.world.class_initial_value(class(path), vm.alloc_name(name));
            let text = |v: Val| { assert_eq!(v.tag, 0x06); vm.string_of(v.data) };

            assert_eq!(text(live("/obj/tint", "color")), "#ff0000");
            assert_eq!(text(compiled("/obj/tint", "color").unwrap()), "#FF000080");
            assert_eq!(live("/obj/tint", "plane"), Val::num(-25536.0));
            assert_eq!(compiled("/obj/tint", "plane"), Some(Val::num(40000.0)));
            // An instance takes the colour's alpha; initial() and the bare type do not.
            assert_eq!(live("/obj/tint", "alpha"), Val::num(128.0));
            assert_eq!(compiled("/obj/tint", "alpha"), Some(Val::num(255.0)));
            // A subtype's own alpha wins; a subtype's own colour without one does not reset it.
            assert_eq!(live("/obj/tint/clear", "alpha"), Val::num(64.0));
            assert_eq!(compiled("/obj/tint/clear", "alpha"), None);
            assert_eq!(live("/obj/tint/plain", "color"), Val::null());
            assert_eq!(live("/obj/tint/plain", "alpha"), Val::num(128.0));
            assert_eq!(live("/obj", "alpha"), Val::num(255.0));

            let frame = vm.standalone_frame(WORLD, 0);
            let object = Val::object(vm.heap().alloc(class("/obj/tint"), &[]));
            let copy = vm.heap().alloc(class("/obj"), &[]);
            let alpha = vm.alloc_name("alpha");
            assert_eq!(vm.appearance_field(vm.read_appearance(&frame, object), alpha), Val::num(128.0));
            // `x.appearance = /type` takes the bare type's look.
            vm.write_appearance(&frame, copy, Val { tag: 0x09, data: class("/obj/tint") });
            assert_eq!(vm.heap().get(copy, alpha), Some(Val::num(255.0)));
            assert_eq!(text(vm.heap().get(copy, vm.alloc_name("color")).unwrap()), "#ff0000");
        });
    }

    /// The cases of `docs/NETWORK-PROTOCOL.md`, "Alpha of a colour matrix".
    #[test]
    fn alpha_written_under_a_colour_matrix_goes_into_its_alpha_term() {
        let fixture = TestFixture::new(&ProbeConfig::default());
        let (alpha, color) = (fixture.id_of("alpha"), fixture.id_of("color"));
        let class = |path: &str| fixture.class_paths.iter().position(|p| p == path).unwrap() as u32;
        let (obj, image, mutable) = (class("/obj/probe"), class("/image"), class("/mutable_appearance"));
        let vm = fixture.vm();
        let _bound = vm.exec.bind_world(&vm.world);
        let mut frame = vm.standalone_frame(WORLD, 0);
        let list = |numbers: &[f32]| Val {
            tag: 0x28,
            data: vm.lists().create(numbers.iter().map(|n| Val::num(*n)).collect(), false),
        };
        let tint = |aa: f32| list(&[0.2, 0.1, 0.1, 0., 0.3, 0.3, 0.2, 0., 1., 0.4, 0.1, 0., 0., 0., 0., aa, 0., 0., 0., 0.]);
        let mut write = |object: u32, field: u32, value: Val| {
            frame.set_cache(Val::object(object));
            set_var(&mut frame, Var::Field(field), value);
        };
        let held = |object: u32| {
            let value = vm.heap().get(object, color).unwrap();
            assert_eq!(value.tag, 0x28);
            vm.lists().items(value.data).iter().map(Val::as_f32).collect::<Vec<_>>()
        };

        // A matrix, then alpha: the alpha term follows every write and the list given stays as it was.
        let object = vm.heap().alloc(obj, &[]);
        let given = tint(1.0);
        write(object, color, given);
        write(object, alpha, Val::num(128.0));
        assert_eq!(held(object)[15], 128.0 / 255.0);
        let untouched: Vec<f32> = vm.lists().items(given.data).iter().map(Val::as_f32).collect();
        assert_eq!(untouched[15], 1.0);
        assert_eq!(&held(object)[..15], &untouched[..15]);
        assert_eq!(vm.heap().get(object, alpha), Some(Val::num(128.0)));
        write(object, alpha, Val::num(0.0));
        assert_eq!(held(object)[15], 0.0);
        write(object, alpha, Val::num(300.0));
        assert_eq!(held(object)[15], 1.0);

        // Alpha, then a matrix: the matrix is copied (not aliased) and its alpha term takes over.
        let object = vm.heap().alloc(obj, &[]);
        write(object, alpha, Val::num(128.0));
        let given = tint(1.0);
        write(object, color, given);
        assert_ne!(vm.heap().get(object, color), Some(given));
        assert_eq!(held(object)[15], 1.0);
        assert_eq!(vm.heap().get(object, alpha), Some(Val::num(255.0)));
        // Writing alpha afterward updates the matrix's alpha term.
        write(object, alpha, Val::num(128.0));
        assert_eq!(held(object)[15], 128.0 / 255.0);

        // A matrix that already has the term written keeps its list.
        let object = vm.heap().alloc(obj, &[]);
        let given = tint(0.5);
        write(object, color, given);
        write(object, alpha, Val::num(255.0));
        assert_eq!(held(object)[15], 1.0);
        let now = vm.heap().get(object, color);
        write(object, alpha, Val::num(255.0));
        assert_eq!(vm.heap().get(object, color), now);

        // Twelve numbers become the full matrix with its constants in the fifth row.
        let object = vm.heap().alloc(obj, &[]);
        write(object, color, list(&[0.2, 0.1, 0.1, 0.3, 0.3, 0.2, 1., 0.4, 0.1, 0.1, 0., 0.]));
        write(object, alpha, Val::num(64.0));
        let matrix = held(object);
        assert_eq!(matrix.len(), 20);
        assert_eq!((matrix[4], matrix[15], matrix[16]), (0.3, 64.0 / 255.0, 0.1));

        // A plain colour is not touched.
        let object = vm.heap().alloc(obj, &[]);
        let red = Val { tag: 0x06, data: vm.alloc_string("#ff0000".into()) };
        write(object, color, red);
        write(object, alpha, Val::num(128.0));
        assert_eq!(vm.heap().get(object, color), Some(red));

        // An image follows the atom rule. A mutable appearance drops its matrix when alpha is written afterward.
        let object = vm.heap().alloc(image, &[]);
        write(object, color, tint(1.0));
        write(object, alpha, Val::num(128.0));
        assert_eq!(held(object)[15], 128.0 / 255.0);
        let object = vm.heap().alloc(mutable, &[]);
        let given = tint(1.0);
        write(object, color, given);
        write(object, alpha, Val::num(128.0));
        assert_eq!(vm.heap().get(object, color), Some(Val::null()));
    }

    #[test]
    fn host_ban_errors_preserve_dot_for_ordinary_and_sleeping_hooks() {
        let mut fixture = TestFixture::new(&ProbeConfig { tag: "hook", ..Default::default() });
        let mut code = Vec::new();
        push_num(&mut code, 37.0);
        code.extend([0x34, crate::bytecode::AM_DOT]); // . = 37
        push_str(&mut code, fixture.id_of("hook"));
        code.push(0x12d); // throw
        fixture.lists[1] = code.clone();
        let mut sleeping = Vec::new();
        push_num(&mut sleeping, 1.0);
        sleeping.push(0x24);
        sleeping.extend(code);
        fixture.lists[2] = sleeping;
        let mut vm = fixture.vm();
        vm.serve = true;
        let _bound = vm.exec.bind_world(&vm.world);
        assert_eq!(vm.call(1, vec![], 0, WORLD), Ok(Val::num(37.0)));
        assert_eq!(vm.call_isbanned_checked(1, vec![]), Err("hook".into()));
        vm.call_isbanned_checked(2, vec![]).unwrap();
        let id = vm.hook_suspended_call().unwrap();
        vm.now.set(1);
        vm.drain();
        assert_eq!(vm.pop_hook_result(), Some((id, Val::num(37.0), Some("hook".into()))));
        assert_eq!(vm.err_log.borrow().iter().filter(|e| *e == "hook").count(), 3);
    }

    #[test]
    fn sleeping_proc_keeps_dmb_code_and_synthesized_programs_survive_their_caller() {
        let program = |value| {
            let mut words = Vec::new();
            push_num(&mut words, 1.0);
            words.push(0x24); // sleep
            push_num(&mut words, value);
            words.extend([0x35, AM_GLOBAL, 3, 0x12]);
            words
        };
        let mut fixture = TestFixture::new(&ProbeConfig { tag: "resume", ..Default::default() });
        let proc = 3;
        let list = fixture.procs[proc].code;
        fixture.lists[list] = program(17.0);
        let mut vm = fixture.vm();
        vm.predecode.enable();
        for _ in 0..16 { vm.predecode.instructions(&vm, proc, &fixture.lists[list]); }
        assert!(vm.predecode.instructions(&vm, proc, &fixture.lists[list]).is_some());
        let _execution = vm.exec.bind_world(&vm.world);
        vm.call(proc, Vec::new(), 0, WORLD).unwrap();
        assert!(matches!(vm.pending.borrow().iter().next().unwrap().frames[0].code,
            CodeRef::List(index) if index == list));
        vm.now.set(1);
        vm.drain();
        assert_eq!(vm.world.globals.borrow()[3], Val::num(17.0));

        vm.call_as_program(proc, CallArgs::from_slice(&[]), 0, WORLD, WORLD, None, Some(&program(31.0))).unwrap();
        assert!(matches!(vm.pending.borrow().iter().next().unwrap().frames[0].code,
            CodeRef::Owned(_)));
        vm.now.set(2);
        vm.drain();
        assert_eq!(vm.world.globals.borrow()[3], Val::num(31.0));
    }

    #[test]
    fn two_vms_run_interleaved_on_two_threads() {
        let _serial = byondapi::test_hooks::FOREIGN_DISPATCH_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let barrier = Arc::new(Barrier::new(2));

        let run_one = |cfg: ProbeConfig, clear_last: bool, drop_first: bool, barrier: Arc<Barrier>| {
            let fixture = TestFixture::new(&cfg);
            let vm = fixture.vm();
            let _bound = vm.exec.bind_world(&vm.world);
            vm.world.byondapi.set_vm(&vm);
            vm.rebuild_ref_counts();

            // Phase 1: both VMs are bound simultaneously on two threads.
            barrier.wait();

            // Phase 2: execute the probe bytecode up to sleep().
            let res = vm.call(0, Vec::new(), 0, Val::null()).expect("probe call");
            assert_eq!(res, Val::null(), "probe should yield at sleep()");
            assert_eq!(vm.world.globals.borrow()[1], Val::num(1.0));
            let atom = vm.world.globals.borrow()[0];
            assert_eq!(atom, Val::object(0), "both VMs allocate the same arena id 0");
            let filter_list_mid = vm.field_by_name(atom, "filters").expect("filters list");
            assert_eq!(vm.known_filter_list_owner(filter_list_mid), Some(atom.data));
            let [owners_n, detached_n, filter_lists_n, _] = vm.world.filters.cache_sizes();
            assert_eq!((owners_n, detached_n), (1, 1));
            assert!(filter_lists_n >= 1);
            barrier.wait();

            // Phase 3: interleaved Byondapi C-ABI exports on both VM threads plus
            // concurrent foreign-thread Byond_Return awaits routed by await id.
            assert_eq!(byondapi::test_hooks::get_dmb_version(), cfg.dmb_version);
            let read_name = byondapi::test_hooks::read_var(&vm, atom, "name").expect("read name");
            assert_eq!(vm.string_of(read_name.data), cfg.tag);
            let read_alpha = byondapi::test_hooks::read_var(&vm, atom, "alpha").expect("read alpha");
            assert_eq!(read_alpha.as_f32(), cfg.target_alpha);

            byondapi::test_hooks::inc_ref(&vm, atom);
            byondapi::test_hooks::note_temp_ref(&vm, atom);
            assert_eq!(byondapi::test_hooks::persistent_count(&vm.world, atom), 1);
            assert_eq!(byondapi::test_hooks::temporary_count(&vm.world, atom), 1);
            assert!(byondapi::test_hooks::refcount(&vm, atom).unwrap() >= 3);

            let mut native_roots = Vec::new();
            vm.world.byondapi.try_native_roots(&vm.exec, |v| native_roots.push(v)).expect("native roots");
            assert!(native_roots.iter().filter(|&&v| v == atom).count() >= 2);

            byondapi::test_hooks::dec_temp_ref(&vm, atom);
            assert_eq!(byondapi::test_hooks::temporary_count(&vm.world, atom), 0);
            byondapi::test_hooks::note_temp_ref(&vm, atom);
            byondapi::end_tick(&vm);
            assert_eq!(byondapi::test_hooks::temporary_count(&vm.world, atom), 0);
            byondapi::test_hooks::dec_ref(&vm, atom);
            assert_eq!(byondapi::test_hooks::persistent_count(&vm.world, atom), 0);

            // Park a Byondapi await on each VM and resolve both concurrently from foreign threads.
            let frame = vm.standalone_frame(Val::null(), 0);
            let waiting = byondapi::test_hooks::start_await(&vm, &fixture.lists[3], 0, &frame);
            barrier.wait();
            let expected_ret = Val::num(cfg.await_return);
            let foreign = std::thread::spawn(move || byondapi::test_hooks::complete_await(waiting, expected_ret));
            let deadline = Instant::now() + Duration::from_secs(5);
            while vm.world.globals.borrow()[3] == Val::null() {
                assert!(Instant::now() < deadline, "timed out waiting for foreign Byond_Return");
                vm.byondapi_pump();
                std::thread::yield_now();
            }
            assert!(foreign.join().unwrap(), "foreign Byond_Return should succeed");
            assert_eq!(vm.world.globals.borrow()[3], expected_ret);
            barrier.wait();

            // Phase 4: interleaved animate() continuation and clear_last_target isolation.
            let cont_x = vm.call(1, Vec::new(), 0, Val::null()).expect("continue_x");
            assert_eq!(cont_x.as_f32(), cfg.pixel_x);
            let px = byondapi::test_hooks::read_var(&vm, atom, "pixel_x").expect("pixel_x");
            assert_eq!(px.as_f32(), cfg.pixel_x);

            let mut anim_owners = Vec::new();
            vm.world.animations.try_owner_roots(|v| anim_owners.push(v)).expect("anim roots");
            assert!(anim_owners.contains(&atom));
            barrier.wait();

            if clear_last {
                animate::clear_last_target(&vm.world);
            }
            barrier.wait();

            let cont_y = vm.call(2, Vec::new(), 0, Val::null());
            if clear_last {
                assert_eq!(cont_y.unwrap_err(), "nothing to animate");
            } else {
                assert_eq!(cont_y.expect("continue_y").as_f32(), cfg.pixel_y);
                let py = byondapi::test_hooks::read_var(&vm, atom, "pixel_y").expect("pixel_y");
                assert_eq!(py.as_f32(), cfg.pixel_y);
            }
            barrier.wait();

            // Phase 5: advance ticks interleaved until each probe wakes on its own schedule.
            for tick in 1..=4 {
                vm.advance_tick();
                vm.drain();
                if f32::from(tick as u16) < cfg.sleep_ticks {
                    assert_eq!(vm.world.globals.borrow()[1], Val::num(1.0));
                } else {
                    assert_eq!(vm.world.globals.borrow()[1], Val::num(2.0));
                }
                barrier.wait();
            }
            assert_eq!(
                vm.world.globals.borrow()[2].as_f32(),
                cfg.target_alpha + cfg.second_blur
            );

            // Verify per-world animation sequence, UIDs, and per-world monotonic call_id.
            let updates = vm.take_animations();
            assert_eq!(updates.len(), 1);
            assert_eq!(updates[0].object, atom.data);
            let expected_steps = if clear_last { 2 } else { 3 };
            assert_eq!(updates[0].steps.len(), expected_steps);
            assert_eq!(updates[0].steps[0].seq, 1);
            assert_eq!(updates[0].steps[0].uid, 1);
            assert_eq!(updates[0].steps[0].call_id, 1);
            assert_eq!(updates[0].steps[1].uid, 2);
            assert_eq!(updates[0].steps[1].call_id, 2);

            // Verify filter text and deletion cleanup stay isolated to this world.
            let filter_list = vm.field_by_name(atom, "filters").expect("filters list");
            let attached = vm.lists().items(filter_list.data);
            assert_eq!(attached.len(), 1);
            assert_eq!(vm.filter_text(attached[0]), format!("{}.filters[1]", cfg.tag));
            barrier.wait();

            // Phase 6: drop VM A while VM B continues running filters, Byondapi, and drain.
            if drop_first {
                drop(vm);
                drop(_bound);
                barrier.wait();
            } else {
                barrier.wait();
                assert_eq!(byondapi::test_hooks::get_dmb_version(), cfg.dmb_version);
                assert!(byondapi::test_hooks::write_var(&vm, atom, "alpha", Val::num(77.0)));
                assert_eq!(
                    byondapi::test_hooks::read_var(&vm, atom, "alpha").unwrap().as_f32(),
                    77.0
                );
                assert_eq!(vm.filter_text(attached[0]), format!("{}.filters[1]", cfg.tag));
                vm.lists().kill(filter_list.data);
                vm.forget_object(attached[0].data);
                assert_eq!(vm.world.filters.owner_of(attached[0].data), None);
                assert_eq!(vm.known_filter_list_owner(filter_list), None);
                assert_eq!(vm.world.filters.cache_sizes()[0], 0);
                vm.drain();
            }
        };

        let b1 = barrier.clone();
        let t1 = std::thread::Builder::new()
            .name("wp26-vm-a".into())
            .spawn(move || {
                run_one(
                    ProbeConfig {
                        dmb_version: 515,
                        tag: "alpha_probe",
                        initial_alpha: 100.0,
                        target_alpha: 111.0,
                        first_blur: 3.0,
                        second_blur: 5.0,
                        pixel_x: 11.0,
                        pixel_y: 44.0,
                        sleep_ticks: 2.0,
                        await_return: 101.0,
                    },
                    true,
                    true,
                    b1,
                );
            })
            .unwrap();

        let b2 = barrier;
        let t2 = std::thread::Builder::new()
            .name("wp26-vm-b".into())
            .spawn(move || {
                run_one(
                    ProbeConfig {
                        dmb_version: 516,
                        tag: "beta_probe",
                        initial_alpha: 200.0,
                        target_alpha: 222.0,
                        first_blur: 7.0,
                        second_blur: 9.0,
                        pixel_x: 22.0,
                        pixel_y: 33.0,
                        sleep_ticks: 3.0,
                        await_return: 202.0,
                    },
                    false,
                    false,
                    b2,
                );
            })
            .unwrap();

        t1.join().expect("VM A thread panicked");
        t2.join().expect("VM B thread panicked");
    }

    #[test]
    fn two_vms_interleaved_on_one_thread_keep_separate_world_state() {
        let cfg_a = ProbeConfig {
            dmb_version: 514,
            tag: "single_a",
            initial_alpha: 50.0,
            target_alpha: 60.0,
            first_blur: 2.0,
            second_blur: 4.0,
            pixel_x: 5.0,
            pixel_y: 6.0,
            sleep_ticks: 1.0,
            await_return: 10.0,
        };
        let cfg_b = ProbeConfig {
            dmb_version: 516,
            tag: "single_b",
            initial_alpha: 80.0,
            target_alpha: 90.0,
            first_blur: 8.0,
            second_blur: 10.0,
            pixel_x: 15.0,
            pixel_y: 16.0,
            sleep_ticks: 1.0,
            await_return: 20.0,
        };
        let fix_a = TestFixture::new(&cfg_a);
        let fix_b = TestFixture::new(&cfg_b);
        let vm_a = fix_a.vm();
        let vm_b = fix_b.vm();

        // Bind A, run probe up to sleep, add persistent ref.
        let _bind_a = vm_a.exec.bind_world(&vm_a.world);
        vm_a.world.byondapi.set_vm(&vm_a);
        vm_a.rebuild_ref_counts();
        vm_a.call(0, Vec::new(), 0, Val::null()).unwrap();
        let atom_a = vm_a.world.globals.borrow()[0];
        byondapi::test_hooks::inc_ref(&vm_a, atom_a);
        let filter_a = vm_a.lists().items(vm_a.field_by_name(atom_a, "filters").unwrap().data)[0];
        assert_eq!(byondapi::test_hooks::get_dmb_version(), 514);

        // Nest B on the same thread; B's caches, animate target, and Byondapi state must not touch A.
        {
            let _bind_b = vm_b.exec.bind_world(&vm_b.world);
            vm_b.world.byondapi.set_vm(&vm_b);
            vm_b.rebuild_ref_counts();
            vm_b.call(0, Vec::new(), 0, Val::null()).unwrap();
            let atom_b = vm_b.world.globals.borrow()[0];
            assert_eq!(atom_a, atom_b);
            assert_eq!(byondapi::test_hooks::get_dmb_version(), 516);
            assert_eq!(byondapi::test_hooks::persistent_count(&vm_b.world, atom_b), 0);
            let filter_b = vm_b.lists().items(vm_b.field_by_name(atom_b, "filters").unwrap().data)[0];
            assert_eq!(vm_b.filter_text(filter_b), "single_b.filters[1]");
            animate::clear_last_target(&vm_b.world);
            assert_eq!(vm_b.call(1, Vec::new(), 0, Val::null()).unwrap_err(), "nothing to animate");
        }

        // Back in A: A's filter cache was NOT wiped, A's animate target is still live, and A's
        // DMB version and persistent Byondapi ref are intact.
        assert_eq!(byondapi::test_hooks::get_dmb_version(), 514);
        assert_eq!(byondapi::test_hooks::persistent_count(&vm_a.world, atom_a), 1);
        assert_eq!(vm_a.filter_text(filter_a), "single_a.filters[1]");
        assert_eq!(vm_a.call(1, Vec::new(), 0, Val::null()).unwrap().as_f32(), 5.0);
        assert_eq!(
            vm_a.string_of(byondapi::test_hooks::read_var(&vm_a, atom_a, "name").unwrap().data),
            "single_a"
        );
    }

    #[test]
    fn byondapi_foreign_thread_wakes_on_drop_and_next_world_recovers() {
        let _serial = byondapi::test_hooks::FOREIGN_DISPATCH_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cfg = ProbeConfig {
            dmb_version: 516,
            tag: "restart_probe",
            initial_alpha: 10.0,
            target_alpha: 42.0,
            first_blur: 1.0,
            second_blur: 2.0,
            pixel_x: 1.0,
            pixel_y: 2.0,
            sleep_ticks: 1.0,
            await_return: 3.0,
        };

        // World 1 activates its queue, a foreign thread blocks on it, and dropping VM 1 wakes it.
        let fix1 = TestFixture::new(&cfg);
        let vm1 = fix1.vm();
        let bind1 = vm1.exec.bind_world(&vm1.world);
        vm1.world.byondapi.set_vm(&vm1);
        vm1.world.byondapi.activate();
        vm1.rebuild_ref_counts();
        vm1.call(0, Vec::new(), 0, Val::null()).unwrap();

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let blocked = std::thread::spawn(move || {
            entered_tx.send(()).unwrap();
            let res = byondapi::test_hooks::foreign_read_num_var(0x02, 0, "alpha");
            (res, byondapi::test_hooks::last_error())
        });
        entered_rx.recv().unwrap();
        // Wait briefly until the foreign thread queues its job, then drop VM 1 without pumping.
        let deadline = Instant::now() + Duration::from_secs(2);
        while vm1.world.byondapi.try_native_roots(&vm1.exec, |_| {}).is_some()
            && Instant::now() < deadline
        {
            std::thread::yield_now();
        }
        drop(vm1);
        drop(bind1);
        let (res, err) = blocked.join().unwrap();
        assert_eq!(res, None);
        assert!(
            err.contains("shut down") || err.contains("no world is running"),
            "unexpected error after drop: {err:?}"
        );

        // World 2 starts in the same process and serves foreign-thread calls normally.
        let fix2 = TestFixture::new(&cfg);
        let vm2 = fix2.vm();
        let _bind2 = vm2.exec.bind_world(&vm2.world);
        vm2.world.byondapi.set_vm(&vm2);
        vm2.world.byondapi.activate();
        vm2.rebuild_ref_counts();
        vm2.call(0, Vec::new(), 0, Val::null()).unwrap();

        let foreign = std::thread::spawn(|| byondapi::test_hooks::foreign_read_num_var(0x02, 0, "alpha"));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !foreign.is_finished() {
            assert!(Instant::now() < deadline, "world 2 failed to serve foreign Byondapi call");
            vm2.byondapi_pump();
            std::thread::yield_now();
        }
        assert_eq!(foreign.join().unwrap(), Some(42.0));
    }

    #[test]
    fn procpath_and_callee_null_sentinels_and_verb_list_prepend() {
        let mut fixture = TestFixture::new(&ProbeConfig {
            dmb_version: 516,
            tag: "verb settings fixture",
            ..Default::default()
        });
        let name_id = fixture.strings.len() as u32;
        fixture.strings.push("keyDown".into());
        fixture.string_raw.push(b"keyDown".to_vec());
        let verb_id = fixture.procs.len();
        fixture.procs.push(ProcInfo {
            boot: Default::default(),
            code: 4,
            locals: 4,
            args: 4,
            waitfor: true,
            name: name_id,
            desc: 0xFFFF,
            verb_cat: 0xFFFF,
            head: 0xff,
            src: 0,
            flags: 0x80,
            flags_ext: 0x285,
            ext_byte: 0xFF, // set invisibility = 0 -> -1 in dd.exe
        });
        fixture.proc_paths.push("/client/verb/keyDown".into());
        fixture.proc_class.push(0);
        fixture.proc_suffix.push("keyDown".into());
        fixture.proc_index.insert("/client/verb/keyDown".into(), verb_id);
        fixture.previous_proc.push(None);

        let vm = fixture.vm();
        let _binding = vm.exec.bind_world(&vm.world);
        let procpath = Val { tag: 0x26, data: verb_id as u32 };
        let mut f = vm.standalone_frame(Val::null(), 0);
        f.proc_index = verb_id;
        f.set_cache(procpath);

        let read = |field: &str| {
            let fid = vm.alloc_name(field);
            vm.read_var(&f, &Var::Field(fid)).unwrap()
        };
        assert_eq!(read("name"), Val { tag: 0x06, data: name_id });
        assert_eq!(read("desc"), Val::null());
        assert_eq!(read("category"), Val::null());
        assert_eq!(read("invisibility"), Val::num(-1.0));
        assert_eq!(read("hidden"), Val::null());
        let ty = read("type");
        assert_eq!(ty.tag, 0x06);
        assert_eq!(vm.string_of(ty.data), "/client/verb/keyDown");

        // Same metadata on `/callee`, with error on unknown fields.
        let cref = vm.active_proc_ref(&f, false);
        assert_eq!(vm.proc_ref_var(cref, vm.alloc_name("name")), Ok(Val { tag: 0x06, data: name_id }));
        assert_eq!(vm.proc_ref_var(cref, vm.alloc_name("desc")), Ok(Val::null()));
        assert_eq!(vm.proc_ref_var(cref, vm.alloc_name("category")), Ok(Val::null()));
        assert_eq!(vm.proc_ref_var(cref, vm.alloc_name("invisibility")), Ok(Val::num(-1.0)));
        assert_eq!(
            vm.proc_ref_var(cref, vm.alloc_name("hidden")).unwrap_err(),
            "undefined variable proc/var/hidden"
        );

        // `.verbs` special lists prepend uniquely in newest-first order.
        let p0 = Val { tag: 0x26, data: 0 };
        let p1 = Val { tag: 0x26, data: verb_id as u32 };
        let list = f.push_list(vec![p0]);
        f.world.verb_lists.borrow_mut().insert(list);
        let lv = Val { tag: 0x28, data: list };
        vm.dm_add_inplace(&f, lv, p1);
        assert_eq!(vm.lists().items(list), vec![p1, p0]);
        vm.dm_add_inplace(&f, lv, p0); // duplicate ignored
        assert_eq!(vm.lists().items(list), vec![p1, p0]);
    }

    #[test]
    fn text_conversion_matches_stock_for_datums_atoms_images_and_clients() {
        let mut fixture = TestFixture::new(&ProbeConfig {
            dmb_version: 516,
            tag: "textconv fixture",
            ..Default::default()
        });
        let add_class = |f: &mut TestFixture, path: &str, parent: u32| -> u32 {
            let id = f.class_paths.len() as u32;
            f.class_paths.push(path.into());
            f.class_obj_names.push(path.rsplit('/').next().unwrap_or("").into());
            f.class_parents.push(parent);
            f.type_order.push(id as usize);
            id
        };
        let datum_cls = add_class(&mut fixture, "/datum/verbs/menu/Preferences", 0);
        let client_cls = add_class(&mut fixture, "/client", 0);
        let image_cls = fixture.class_paths.iter().position(|p| p == "/image").unwrap() as u32;
        let obj_cls = fixture.class_paths.iter().position(|p| p == "/obj/probe").unwrap() as u32;

        let vm = fixture.vm();
        let alloc = |cls: u32| -> Val { Val::object(vm.heap().alloc(cls, &[])) };
        let s = |txt: &str| Val { tag: 0x06, data: vm.alloc_string(txt.into()) };

        // Plain datum: missing/null/numeric name -> type path; "" -> ""; text -> bare/articled.
        let d = alloc(datum_cls);
        assert_eq!(vm.render_interpolation(d, 1, 0), "/datum/verbs/menu/Preferences");
        assert_eq!(vm.render_interpolation(d, 1, 8), "/datum/verbs/menu/Preferences");
        vm.set_field_by_name(d, "name", Val::null());
        assert_eq!(vm.render_interpolation(d, 1, 0), "/datum/verbs/menu/Preferences");
        vm.set_field_by_name(d, "name", Val::num(42.0));
        assert_eq!(vm.render_interpolation(d, 1, 0), "/datum/verbs/menu/Preferences");
        vm.set_field_by_name(d, "name", s(""));
        assert_eq!(vm.render_interpolation(d, 1, 0), "");
        vm.set_field_by_name(d, "name", s("widget"));
        assert_eq!(vm.render_interpolation(d, 1, 0), "widget");
        assert_eq!(vm.render_interpolation(d, 1, 8), "the widget");

        // Atom: non-text/null name -> "".
        let o = alloc(obj_cls);
        vm.set_field_by_name(o, "name", Val::null());
        assert_eq!(vm.render_interpolation(o, 1, 0), "");
        vm.set_field_by_name(o, "name", Val::num(7.0));
        assert_eq!(vm.render_interpolation(o, 1, 0), "");
        vm.set_field_by_name(o, "name", s("crate"));
        assert_eq!(vm.render_interpolation(o, 1, 0), "the crate");

        // Image: unset/null/num name -> ""; text name -> bare/articled.
        let im = alloc(image_cls);
        assert_eq!(vm.render_interpolation(im, 1, 0), "");
        vm.set_field_by_name(im, "name", Val::num(7.0));
        assert_eq!(vm.render_interpolation(im, 1, 0), "");
        vm.set_field_by_name(im, "name", s("spark"));
        assert_eq!(vm.render_interpolation(im, 1, 0), "spark");
        assert_eq!(vm.render_interpolation(im, 1, 8), "the spark");

        // Client: always uses key even when `var/name` is set.
        let c = alloc(client_cls);
        vm.set_field_by_name(c, "key", s("Guest"));
        vm.set_field_by_name(c, "name", s("custom"));
        assert_eq!(vm.render_interpolation(c, 1, 0), "Guest");

        // `/list` typepath encodes as `"/list"` in json_encode, not `[]`.
        let _binding = vm.exec.bind_world(&vm.world);
        let f = vm.standalone_frame(Val::null(), 0);
        let _slot0 = f.push_list(Vec::new());
        let wrapped = Val { tag: 0x28, data: f.push_list(vec![LIST_TYPE]) };
        assert_eq!(vm.json_encode_val(&f, &LIST_TYPE), "\"/list\"");
        assert_eq!(vm.json_encode_val(&f, &wrapped), "[\"/list\"]");
    }
}

