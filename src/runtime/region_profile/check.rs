//! A VM-thread lower bound on complete, level-owned awake work units. Raw IDs
//! are diagnostic labels only. No GC roots or worker permissions are created.
use super::{Frame, Kind, Val, Var};
use crate::bytecode::*;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};

type Reason = &'static str;
const UNKNOWN_OP: Reason = "unreviewed_opcode_or_native_effect";
const ESCAPED: Reason = "escaped_or_preexisting_list";
const CHANGED: Reason = "ownership_generation_changed_in_phase";

#[derive(Default)]
struct Unit {
    phase_start: Option<Phase>,
    level: Option<i32>,
    reasons: HashSet<Reason>,
    // An append-only list ID is private only inside the allocating unit and
    // until any instruction capable of retaining it outside that unit.
    private_lists: HashSet<u32>,
}

#[cfg(test)]
mod tests {
    use super::super::{RegionProfile, Vm};
    use super::*;
    use std::rc::Rc;

    fn install(vm: &mut Vm, check: Checker) {
        let world = Rc::get_mut(&mut vm.world).unwrap();
        world.region_profile = Some(Box::new(RegionProfile {
            enabled: Cell::new(true),
            checker: Some(check),
            trace: false,
            all_writes: false,
            next_phase: Cell::new(1),
            global_names: Default::default(),
            kinds: vec![Kind::Fire, Kind::Object],
            rects: Default::default(),
            owners: Default::default(),
            sites: Default::default(),
            out: RefCell::new(std::io::BufWriter::new(Box::new(std::io::sink()))),
            tick: Default::default(),
            busy: Default::default(),
        }));
    }

    #[test]
    fn dispatch_counts_only_complete_checked_units() {
        crate::runtime::with_test_vm(|vm| {
            let check = Checker::new(vm.class_paths, vm.strings);
            install(vm, check);
            let _binding = vm.exec.bind_world(&vm.world);
            let tile = vm.heap().alloc(vm.world.default_turf, &[]);
            vm.world.grid.borrow_mut().positions.insert(tile, (1, 1, 2));
            let actor = vm
                .heap()
                .alloc(4, &[(vm.world.loc_id_spatial, Val::object(tile))]);
            let mut f = vm.standalone_frame(Val::object(actor), 1);
            f.proc_index = 1;
            f.locals.resize(1, Val::null());
            let p = vm.world.region_profile.as_ref().unwrap();
            let check = p.checker.as_ref().unwrap();
            check.begin();
            let _phase = p.enter(vm, &f, 0);
            vm.exec.cur_proc.set(1);
            let mut stack = Vec::new();
            vm.exec(&[0x50, 2, 0x50, 3, 0x3e, 0x12], &mut f, 0, &mut stack, 0)
                .unwrap();
            vm.exec(&[0x33, AM_GLOBAL, 0, 0x12], &mut f, 0, &mut stack, 0)
                .unwrap();
            vm.exec(
                &[
                    0x19, 0x34, AM_LOCAL, 0, 0x33, AM_LOCAL, 0, 0x34, AM_GLOBAL, 1, 0x00,
                ],
                &mut f,
                0,
                &mut stack,
                0,
            )
            .unwrap();
            let counts = check.counts.borrow();
            assert_eq!(counts.units, 3);
            assert_eq!(counts.accepted_units, 1);
            assert!(counts.reasons.contains_key("global_world_or_proxy"));
            assert!(counts.events.contains_key("level_private_list_allocated"));
            assert_eq!(counts.events["list_escape"], 1);
            assert!(counts.reasons.contains_key(ESCAPED));
            assert_eq!(check.private_count.get(), 0);
        });
    }

    #[test]
    fn phase_checks_identity_binding_container_and_registration_generations() {
        crate::runtime::with_test_vm(|vm| {
            // Reuse existing fixture slots as a checked datum family and its
            // reviewed owner field. All subsequent writes use the real heap.
            let mut classes = vm.class_paths.to_vec();
            classes[0] = "/datum/ai_controller".into();
            let mut strings = vm.strings.to_vec();
            strings[vm.name_id as usize] = "pawn".into();
            let flags = vm.density_id;
            strings[flags as usize] = "datum_flags".into();
            let check = Checker::new(&classes, &strings);
            install(vm, check);
            let _binding = vm.exec.bind_world(&vm.world);
            let heap = vm.heap();
            let loc = vm.world.loc_id_spatial;
            let turf = heap.alloc(vm.world.default_turf, &[]);
            vm.world.grid.borrow_mut().positions.insert(turf, (1, 2, 3));
            let container = heap.alloc(4, &[(loc, Val::object(turf))]);
            let actor = heap.alloc(4, &[(loc, Val::object(container))]);
            let bound = heap.alloc(0, &[(vm.name_id, Val::object(actor))]);
            let f = vm.standalone_frame(Val::object(bound), 1);
            let check = vm
                .world
                .region_profile
                .as_ref()
                .unwrap()
                .checker
                .as_ref()
                .unwrap();
            check.begin();
            let phase = || Phase {
                epoch: check.generation.get(),
                next_creation: f.world.next_object_creation.get(),
                registration_epoch: check.registration_epoch.get(),
            };
            let first = phase();
            assert_eq!(check.owner(&f, bound, first), Ok(3));
            heap.set(container, loc, Val::null());
            heap.set(container, loc, Val::object(turf));
            assert_eq!(check.owner(&f, bound, first), Err(CHANGED));
            let second = phase();
            heap.set(bound, vm.name_id, Val::object(turf));
            assert_eq!(check.owner(&f, bound, second), Err(CHANGED));
            let third = phase();
            heap.set(bound, flags, Val::num(4.0));
            assert_eq!(check.owner(&f, bound, third), Err(CHANGED));
            let fourth = phase();
            heap.replace(turf, vm.world.default_turf, &[]);
            assert_eq!(check.owner(&f, bound, fourth), Err(CHANGED));
            let fresh = phase();
            assert_eq!(check.owner(&f, bound, fresh), Ok(3));
            heap.tombstone(turf);
            assert_eq!(check.owner(&f, bound, fresh), Err(CHANGED));
            assert_eq!(check.counts.borrow().events["processing_registration"], 1);
        });
    }
}

#[derive(Clone, Copy)]
struct Phase {
    epoch: u64,
    next_creation: u32,
    registration_epoch: u64,
}

#[derive(Default)]
struct Counts {
    busy: u128,
    checked: u128,
    accepted: u128,
    observed_home: u128,
    phase_home: u128,
    units: u64,
    accepted_units: u64,
    by_level: BTreeMap<i32, u128>,
    reasons: BTreeMap<Reason, u128>,
    events: BTreeMap<Reason, u64>,
}

pub(crate) struct Checker {
    active: Cell<bool>,
    generation: Cell<u64>,
    registration_epoch: Cell<u64>,
    changed: RefCell<HashMap<u32, u64>>,
    bindings: Vec<Option<usize>>,
    owner_fields: [Vec<u32>; 4],
    subsystems: Vec<bool>,
    membership_fields: HashSet<u32>,
    flags: Vec<u32>,
    membership_lists: RefCell<HashSet<u32>>,
    units: RefCell<Vec<Unit>>,
    private_count: Cell<usize>,
    literal: Cell<bool>,
    counts: RefCell<Counts>,
}

impl Checker {
    pub(super) fn new(classes: &[String], strings: &[String]) -> Self {
        let keys = |name: &str| {
            strings
                .iter()
                .enumerate()
                .filter(|(_, s)| *s == name)
                .map(|(i, _)| i as u32)
                .collect::<Vec<_>>()
        };
        let under = |path: &str, base: &str| {
            path == base
                || path
                    .strip_prefix(base)
                    .is_some_and(|suffix| suffix.starts_with('/'))
        };
        let families = [
            ("/datum/ai_controller", "pawn"),
            ("/datum/move_loop", "moving"),
            ("/datum/thrownthing", "thrownthing"),
            ("/datum/pathfind", "start"),
        ];
        Self {
            bindings: classes
                .iter()
                .map(|p| families.iter().position(|(base, _)| under(p, base)))
                .collect(),
            owner_fields: families.map(|(_, name)| keys(name)),
            subsystems: classes
                .iter()
                .map(|p| under(p, "/datum/controller/subsystem"))
                .collect(),
            membership_fields: ["processing", "active_pathing", "processing_controllers"]
                .into_iter()
                .flat_map(keys)
                .collect(),
            flags: keys("datum_flags"),
            active: Cell::new(false),
            generation: Default::default(),
            registration_epoch: Default::default(),
            changed: Default::default(),
            membership_lists: Default::default(),
            units: Default::default(),
            private_count: Default::default(),
            literal: Default::default(),
            counts: Default::default(),
        }
    }

    pub(super) fn begin(&self) {
        self.changed.borrow_mut().clear();
        *self.counts.borrow_mut() = Counts::default();
        self.active.set(true);
    }

    pub(crate) fn active(&self) -> bool {
        self.active.get()
    }

    pub(super) fn assert_idle(&self) {
        drop(self.changed.borrow_mut());
        drop(self.membership_lists.borrow_mut());
        drop(self.units.borrow_mut());
        drop(self.counts.borrow_mut());
    }

    fn event(&self, label: Reason) {
        *self.counts.borrow_mut().events.entry(label).or_default() += 1;
    }

    fn reject(&self, reason: Reason) {
        if let Some(unit) = self.units.borrow_mut().last_mut() {
            unit.reasons.insert(reason);
        }
    }

    pub(crate) fn changed(&self, id: u32, why: Reason) {
        if !self.active.get() {
            return;
        }
        let epoch = self
            .generation
            .get()
            .checked_add(1)
            .expect("ownership epoch exhausted");
        self.generation.set(epoch);
        self.changed.borrow_mut().insert(id, epoch);
        self.event(why);
        self.reject(why);
    }

    /// Runs before/after an individual heap store while its arena may already
    /// be borrowed. Reading the live heap from this hook would be reentrant.
    pub(crate) fn store(&self, id: u32, class: u32, field: u32, value: Val, old: Option<Val>, loc: u32) {
        let queue = value.tag == 0x28
            && self.membership_fields.contains(&field)
            && self.subsystems.get(class as usize) == Some(&true);
        if queue {
            self.membership_lists.borrow_mut().insert(value.data);
        }
        if !self.active.get() {
            return;
        }
        self.escape(value);
        if old == Some(value) {
            return;
        }
        if field == loc {
            self.changed(id, "location_changed");
        } else if self
            .bindings
            .get(class as usize)
            .copied()
            .flatten()
            .is_some_and(|family| self.owner_fields[family].contains(&field))
        {
            self.changed(id, "datum_binding_changed");
        } else if self.flags.contains(&field) {
            // START_PROCESSING/STOP_PROCESSING write DF_ISPROCESSING.
            let mask = |v: Val| (v.as_f32() as i32) & 4;
            if old.map_or(0, mask) != mask(value) {
                self.changed(id, "processing_registration");
            }
        }
        if queue {
            self.registration_epoch.set(
                self.registration_epoch
                    .get()
                    .checked_add(1)
                    .expect("processing epoch exhausted"),
            );
            self.changed(id, "processing_queue_replaced");
        }
    }

    fn owner(&self, f: &Frame, mut id: u32, phase: Phase) -> Result<i32, Reason> {
        let heap = f.heap();
        let changes = self.changed.borrow();
        if phase.registration_epoch != self.registration_epoch.get() {
            return Err("processing_membership_changed_in_phase");
        }
        // A late lookup equals a phase-entry lookup only when every ancestor
        // and the reviewed datum binding survived unchanged. A move away and
        // back in one phase is still stale. Excessive nesting fails closed.
        for depth in 0..64 {
            if changes.get(&id).is_some_and(|epoch| *epoch > phase.epoch) {
                return Err(CHANGED);
            }
            let class = heap.class_of(id).ok_or("dead_or_unallocated_identity")?;
            let stamp = heap.created_seq(id);
            if stamp == 0 || stamp >= phase.next_creation {
                return Err("new_or_unstamped_identity");
            }
            match f.world.class_tags.get(class as usize) {
                Some(0x0a) => {
                    return f
                        .world
                        .grid
                        .borrow()
                        .positions
                        .coords(id)
                        .map(|(_, _, z)| z)
                        .filter(|z| *z > 0)
                        .ok_or("unlocated_atom");
                }
                Some(0x08 | 0x09) => id = heap.loc_of(id).ok_or("unlocated_atom")?,
                Some(0x0b) => return Err("area_may_span_levels"),
                // Only the original subject may use a datum binding. Resolve
                // its target on the next iteration so retirement/replacement
                // is attributed to the generation that invalidated the phase.
                _ if depth != 0 => return Err("nonspatial_owner_target"),
                _ => {
                    let family = self
                        .bindings
                        .get(class as usize)
                        .copied()
                        .flatten()
                        .ok_or("unbound_datum")?;
                    let mut values = self.owner_fields[family]
                        .iter()
                        .filter_map(|&field| heap.get(id, field));
                    let atom = values.next().filter(|v| v.tag == 0x29).ok_or("unbound_datum")?;
                    if values.any(|value| value != atom) {
                        return Err("ambiguous_datum_binding");
                    }
                    id = atom.data;
                }
            }
        }
        Err("containment_depth_or_cycle")
    }

    pub(super) fn push(&self, f: &Frame, kind: Kind) {
        let mut units = self.units.borrow_mut();
        let phase = if kind == Kind::Fire {
            Some(Phase {
                epoch: self.generation.get(),
                next_creation: f.world.next_object_creation.get(),
                registration_epoch: self.registration_epoch.get(),
            })
        } else {
            units.last().and_then(|u| u.phase_start)
        };
        let mut unit = Unit {
            phase_start: phase,
            ..Unit::default()
        };
        match (phase, kind, f.src.tag) {
            (Some(start), Kind::Object | Kind::Subject(_), 0x29) => match self.owner(f, f.src.data, start) {
                Ok(z) => {
                    unit.level = Some(z);
                    self.event(if matches!(f.heap().kind_of(f.src.data), 0x08..=0x0a) {
                        "atom_phase_home"
                    } else {
                        "bound_datum_phase_home"
                    });
                }
                Err(reason) => {
                    unit.reasons.insert(reason);
                }
            },
            (None, _, _) => {
                unit.reasons.insert("outside_subsystem_phase");
            }
            _ => {
                unit.reasons.insert("no_single_owned_subject");
            }
        }
        units.push(unit);
        self.literal.set(false);
    }

    pub(super) fn pop(&self, ns: u128, observed_home: bool, include: bool) {
        let Some(unit) = self.units.borrow_mut().pop() else {
            return;
        };
        self.private_count
            .set(self.private_count.get() - unit.private_lists.len());
        self.literal.set(false);
        if !include {
            return;
        }
        let mut counts = self.counts.borrow_mut();
        counts.units += 1;
        counts.checked += ns;
        if observed_home {
            counts.observed_home += ns;
        }
        if unit.level.is_some() {
            counts.phase_home += ns;
        }
        if let Some(z) = unit.level
            && unit.reasons.is_empty()
        {
            counts.accepted += ns;
            counts.accepted_units += 1;
            *counts.by_level.entry(z).or_default() += ns;
        }
        for why in unit.reasons {
            *counts.reasons.entry(why).or_default() += ns;
        }
    }

    pub(super) fn busy(&self, ns: u128) {
        self.counts.borrow_mut().busy += ns;
    }

    pub(super) fn end(&self) {
        self.active.set(false);
        let c = self.counts.borrow();
        println!(
            "LEVEL_CHECK {}",
            serde_json::json!({
                "busy_ns": c.busy, "closed_unit_ns": c.checked, "unattributed_ns": c.busy.saturating_sub(c.checked),
                "observed_single_home_ns": c.observed_home, "phase_entry_subject_ns": c.phase_home,
                "proved_level_owned_ns": c.accepted,
                "units": c.units, "proved_units": c.accepted_units, "proved_ns_by_level": c.by_level,
                "unknown_ns_overlapping": c.reasons, "events": c.events
            })
        );
    }

    pub(crate) fn resume_or_error(&self, why: Reason) {
        if self.active.get() {
            self.reject(why);
        }
    }

    fn check_receiver(&self, f: &Frame, receiver: Val) {
        let mut units = self.units.borrow_mut();
        let Some(unit) = units.last_mut() else { return };
        let Some(phase) = unit.phase_start else { return };
        if receiver.tag != 0x29 {
            unit.reasons.insert("global_world_or_proxy");
            return;
        }
        match self.owner(f, receiver.data, phase) {
            Ok(z) if unit.level == Some(z) => {}
            Ok(_) => {
                unit.reasons.insert("foreign_level");
            }
            Err(why) => {
                unit.reasons.insert(why);
            }
        }
    }

    pub(super) fn variable(&self, f: &Frame, var: &Var, value: Val, write: bool) {
        if !self.active.get() {
            return;
        }
        match *var {
            Var::Field(_) => {
                self.check_receiver(
                    f,
                    if f.cache.get().tag == 0 {
                        f.src
                    } else {
                        f.cache.get()
                    },
                );
                if write {
                    self.escape(value);
                }
            }
            Var::Global(_) | Var::World => {
                self.reject("global_world_or_proxy");
                if write {
                    self.escape(value);
                }
            }
            Var::CacheIndex => {
                self.reject("aliased_index_or_proxy");
                if write {
                    self.escape(value);
                }
            }
            _ => {}
        }
    }

    pub(super) fn object(&self, f: &Frame, value: Val) {
        if self.active.get() && value.tag == 0x29 {
            self.check_receiver(f, value);
        }
    }

    fn escape(&self, v: Val) {
        if v.tag != 0x28 || self.private_count.get() == 0 {
            return;
        }
        for unit in &mut *self.units.borrow_mut() {
            if unit.private_lists.remove(&v.data) {
                self.private_count.set(self.private_count.get() - 1);
                unit.reasons.insert(ESCAPED);
                self.event("list_escape");
            }
        }
    }

    pub(crate) fn list_alloc(&self, id: u32) {
        if !self.active.get() {
            return;
        }
        self.event("list_allocation");
        self.reject("allocation_and_refcount_queue");
        if self.literal.replace(false)
            && let Some(unit) = self.units.borrow_mut().last_mut()
            && unit.level.is_some()
            && unit.private_lists.insert(id)
        {
            self.private_count.set(self.private_count.get() + 1);
            self.event("level_private_list_allocated");
        }
    }

    pub(super) fn list(&self, id: u32, write: bool) {
        if !self.active.get() {
            return;
        }
        if write && self.membership_lists.borrow().contains(&id) {
            self.registration_epoch.set(
                self.registration_epoch
                    .get()
                    .checked_add(1)
                    .expect("processing epoch exhausted"),
            );
            self.event("processing_queue_write_hook");
            self.reject("shared_processing_queue");
        }
        let mut units = self.units.borrow_mut();
        if let Some(unit) = units.last_mut()
            && !unit.private_lists.contains(&id)
        {
            unit.reasons.insert(ESCAPED);
        }
    }

    // Entered through the unfused dispatch path. Every opcode that might call
    // DM, retain a list, invoke a native helper or touch unknown state denies
    // the whole unit. New instructions default to that same denial.
    pub(crate) fn opcode(&self, f: &Frame, words: &[u32], pc: usize, stack: &[Val]) {
        if !self.active.get() {
            return;
        }
        let op = words[pc];
        self.literal.set(matches!(op, 0x19 | 0x1a | 0xc8));
        let scalar = |v: Val| matches!(v.tag, 0 | 0x2a);
        let top_scalar = || stack.last().copied().is_some_and(scalar);
        let reason = match op {
            0x00 if scalar(f.dot) => return,
            0x0d | 0x0e | 0x12 | 0xb2 | 0xb3 if top_scalar() => return,
            0x0f..=0x11 | 0x36 | 0x4f | 0x50 | 0x51 | 0x9c => return,
            0x84 | 0x85 if f.proc_ref.borrow().is_none() => return,
            0x37..=0x3c | 0x3e..=0x40
                if stack.len() >= 2 && stack[stack.len() - 2..].iter().all(|v| v.tag == 0x2a) =>
            {
                return;
            }
            0x60 if words.get(pc + 1).is_some_and(|v| matches!(v & 255, 0 | 0x2a)) => return,
            0x33 => {
                let token = words.get(pc + 1).copied().unwrap_or(AM_CALLER);
                let i = words.get(pc + 2).copied().unwrap_or(u32::MAX) as usize;
                match token {
                    AM_LOCAL if f.locals.get(i).copied().is_none_or(scalar) => return,
                    AM_LOCAL
                        if f.locals.get(i).is_some_and(|v| {
                            v.tag == 0x28
                                && self
                                    .units
                                    .borrow()
                                    .last()
                                    .is_some_and(|u| u.private_lists.contains(&v.data))
                        }) =>
                    {
                        self.reject("reference_liveness_read");
                        return;
                    }
                    AM_ARG if f.args_list.get().is_none() && f.args.get(i).copied().is_none_or(scalar) => {
                        return;
                    }
                    AM_GLOBAL | AM_WORLD => "global_world_or_proxy",
                    // Even an ordinary scalar read can initialize the global
                    // appearance/overlay name caches in the generic accessor.
                    // variable() still classifies the actual receiver's owner.
                    field if !is_access_modifier(field) => "unreviewed_field_or_reference",
                    _ => "unreviewed_operand_or_proxy",
                }
            }
            0x34 | 0x35 if words.get(pc + 1) == Some(&AM_LOCAL) => {
                // A frame-local assignment can touch the VM refcount queue,
                // but storing a literal here does not by itself publish it.
                self.reject("frame_assignment_refcounts");
                return;
            }
            0x34 | 0x35 => {
                if let Some(value) = stack.last() {
                    self.escape(*value);
                }
                "mutation_and_hidden_effects"
            }
            0x01 | 0x0c | 0x19 | 0x1a | 0xc8 | 0xcf => "allocation_and_refcount_queue",
            0x21..=0x23 | 0x57 | 0x5f | 0x79 | 0xb1 | 0xd2 | 0xda => "rng",
            0x24..=0x26 | 0xce | 0xf8..=0xfa => "suspend_spawn_or_slice",
            0x29..=0x30 | 0xb5 | 0xc9..=0xcd | 0x116 => "dispatch_or_native_callback",
            0x45..=0x4e | 0x62..=0x67 | 0x7c => "mutation_and_hidden_effects",
            0x1b..=0x20 | 0x59..=0x5b | 0x86..=0x97 | 0xe5..=0xe8 => "spatial_or_movement_builtin",
            _ => UNKNOWN_OP,
        };
        self.reject(reason);
        // Native calls, suspended frames, nested containers and mutations can
        // all retain an alias. Once uncertain the literal never qualifies again.
        if self.private_count.get() != 0 {
            for unit in &mut *self.units.borrow_mut() {
                if !unit.private_lists.is_empty() {
                    unit.private_lists.clear();
                    unit.reasons.insert(ESCAPED);
                }
            }
            self.private_count.set(0);
            self.event("list_alias_barrier");
        }
    }
}
