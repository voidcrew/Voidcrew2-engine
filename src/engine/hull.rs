//! The synchronous physical part of Voidcrew's v1 shuttle contract. Every row
//! finishes before a callback can observe the next row. The VM still owns
//! ChangeTurf, gas mixtures, signals, custom movement and post-move hooks.
mod air;
mod timing;
mod turf;

use super::bridge::{BridgeCx, BridgeEntry, BridgeOut, BridgeResult};
use crate::runtime::refcount::HostRoots;
use crate::runtime::{CallArgs, Frame, Val, Var, Vm, atom_coords, object_loc, set_loc};
use std::cell::RefCell;
use std::collections::HashMap;

const TURF: u8 = 1;
const AREA: u8 = 2;
const CONTENTS: u8 = 4;
const ON_MOVE: &str = "onShuttleMove";

pub(super) fn entries() -> &'static [BridgeEntry] {
    &[
        BridgeEntry {
            name: "rd_hull_transfer",
            system: "hull_transfer",
            min_args: 8,
            max_args: 8,
            call: transfer,
        },
        BridgeEntry {
            name: "rd_hull_prune_air",
            system: "hull_transfer",
            min_args: 3,
            max_args: 3,
            call: air::prune,
        },
    ]
}

struct Row {
    from: Val,
    to: Val,
    flags: u8,
}

fn transfer(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    // Slow-tick record: the whole move, and below the DM callbacks it makes; the difference is native work.
    let _span = crate::slow_tick::span("hull_transfer");
    let [
        sources,
        destinations,
        moved,
        ship,
        force,
        direction,
        dock,
        fallback,
    ] = args
    else {
        unreachable!()
    };
    let f = cx.frame;
    let lists = f.lists();
    let ordinary = |v: Val| {
        v.tag == 0x28
            && lists.is_live(v.data)
            && !lists.is_alist(v.data)
            && v != crate::runtime::WORLD_CONTENTS
            && f.world.contents.borrow().atom_of_view(v.data).is_none()
            && !f.world.vars_proxies.borrow().contains_key(&v.data)
    };
    if ![*sources, *destinations, *moved].into_iter().all(ordinary)
        || moved == sources
        || moved == destinations
        || lists.len(moved.data) != 0
    {
        return Err("expected two ordered lists and a distinct empty moved_atoms list".into());
    }
    let kind = |v: Val| {
        if v.tag == 0x29 {
            f.heap().kind_of(v.data)
        } else {
            0
        }
    };
    if kind(*ship) != 0x09 || kind(*fallback) != 0x0b {
        return Err("expected the mobile port and a live fallback area".into());
    }
    let from = f.list_keys(sources.data);
    let to = f.list_keys(destinations.data);
    if from.len() != to.len() {
        return Err("different coordinate list lengths".into());
    }
    let mut rows = Vec::with_capacity(from.len());
    for (from, to) in from.into_iter().zip(to) {
        if kind(from) != 0x0a || kind(to) != 0x0a {
            return Err("expected live turf endpoints".into());
        }
        let flags = lists.get(sources.data, from).unwrap_or_else(Val::null);
        let n = flags.as_f32();
        if flags.tag != 0x2a || n.fract() != 0. || !(0.0..=7.0).contains(&n) {
            return Err("expected per-source MOVE_TURF, MOVE_AREA and MOVE_CONTENTS bits".into());
        }
        rows.push(Row {
            from,
            to,
            flags: n as u8,
        });
    }

    let roots = HostRoots::enter(&cx.vm.exec);
    for &arg in args {
        roots.add(arg);
    }
    let mut frame = cx.vm.standalone_frame(*ship, cx.depth);
    frame.usr = f.usr;
    let vm = cx.vm;
    // Public global.vars can omit engine-facing globals. Use the compiled
    // global slot, as the game's GLOB operand does.
    let globals = vm
        .var_names
        .iter()
        .enumerate()
        .find_map(|(slot, &id)| {
            if vm.strings.get(id as usize)?.as_str() != "GLOB" {
                return None;
            }
            vm.world
                .globals
                .borrow()
                .get(slot)
                .copied()
                .filter(|v| v.tag == 0x29)
        })
        .unwrap_or_else(Val::null);
    let controller = vm.text_to_path("/datum/controller/global_vars");
    let class = vm.dispatch_classes(controller).or_else(|| vm.dispatch_classes(globals));
    // A capture-only run can time the same course again without the per-call clocks.
    let timings = match std::env::var("RUSTYOND_HULL_TIMING").as_deref() {
        Ok("capture") if crate::profiler::active() => Some(timing::Timings::default()),
        Ok("1") => Some(timing::Timings::default()),
        _ => None,
    };
    let mut run = Transfer {
        timings: timings.as_ref(),
        methods: RefCell::new(HashMap::new()),
        vm,
        caller: f,
        depth: cx.depth + 1,
        frame,
        ship: *ship,
        initial_force: *force,
        direction: *direction,
        dock: *dock,
        fallback: *fallback,
        moved: *moved,
        open: vm.text_to_path("/turf/open"),
        skip: vm.text_to_path("/turf/baseturf_skipover/shuttle"),
        globals,
        blacklist_slot: class.and_then(|c| vm.class_static_slot(c, "blacklisted_automated_baseturfs")),
        ruin_holds_slot: class.and_then(|c| vm.class_static_slot(c, "rd_ruin_holds_by_z")),
        clients_slot: class.and_then(|c| vm.class_static_slot(c, "clients")),
        floor: vm.text_to_path("/turf/open/floor"),
        wall: vm.text_to_path("/turf/closed/wall"),
        wet_floor: vm.text_to_path("/datum/component/wet_floor"),
    };
    #[cfg(feature = "vm-counters")]
    let _scope = crate::vm_counters::scopes::native("native physical loop");
    for row in rows {
        if row.flags & TURF != 0 {
            let _time = timings.as_ref().map(|t| t.start("phase/turf"));
            run.turf(&row)?;
        }
        if row.flags & AREA != 0 {
            let _time = timings.as_ref().map(|t| t.start("phase/area"));
            run.area(&row)?;
        }
        if row.flags & CONTENTS != 0 {
            let _time = timings.as_ref().map(|t| t.start("phase/contents"));
            run.occupants(&row)?;
        }
    }
    if let Some(timings) = timings {
        timings.report(vm.now.get());
    }
    Ok(BridgeOut::Value(*moved))
}

struct Transfer<'v, 'a> {
    timings: Option<&'v timing::Timings>,
    methods: RefCell<HashMap<(usize, &'static str), Option<usize>>>,
    vm: &'v Vm<'a>,
    caller: &'v Frame,
    depth: usize,
    frame: Frame,
    ship: Val,
    initial_force: Val,
    direction: Val,
    dock: Val,
    fallback: Val,
    moved: Val,
    open: Val,
    skip: Val,
    globals: Val,
    blacklist_slot: Option<usize>,
    ruin_holds_slot: Option<usize>,
    clients_slot: Option<usize>,
    floor: Val,
    wall: Val,
    wet_floor: Val,
}

impl Transfer<'_, '_> {
    fn read(&self, object: Val, field: &str) -> Val {
        self.vm
            .field_by_name(object, field)
            .unwrap_or_else(Val::null)
    }

    /// Whether `atom` is some client's mob or eye (`client.eye || client.mob`), or holds
    /// one somewhere up its loc chain: the movers rd_ruin_blocks_move() looks at. Read
    /// at the moment of each move, as the DM check does. Unknown shapes answer true.
    fn carries_client(&self, atom: Val) -> bool {
        let clients = self.controller_member(self.clients_slot, "clients");
        if clients.tag != 0x28 {
            return true;
        }
        for client in self.caller.lists().items(clients.data) {
            let body = self.read(client, "mob");
            let eye = self.read(client, "eye");
            let eye = if self.vm.truthy(&eye) { eye } else { body };
            for watched in [body, eye] {
                let mut at = watched;
                let mut steps = 0;
                while at.tag == 0x29 {
                    if at == atom {
                        return true;
                    }
                    steps += 1;
                    if steps > 64 {
                        return true;
                    }
                    at = self.loc(at);
                }
            }
        }
        false
    }

    fn controller_member(&self, slot: Option<usize>, field: &str) -> Val {
        match slot {
            Some(slot) => self.vm.world.globals.borrow().get(slot).copied().unwrap_or_else(Val::null),
            None => self.read(self.globals, field),
        }
    }

    fn force(&self) -> Val {
        self.vm
            .field_by_name(self.ship, "movement_force")
            .unwrap_or(self.initial_force)
    }

    fn write(&mut self, object: Val, field: &str, value: Val) -> Result<(), String> {
        self.frame.set_cache(object);
        let id = self.vm.alloc_name(field);
        self.vm
            .assign_var(&mut self.frame, Var::Field(id), value, self.depth)
    }

    fn loc(&self, v: Val) -> Val {
        object_loc(self.caller, v.data).map_or_else(Val::null, Val::object)
    }

    fn method(&self, obj: Val, name: &'static str) -> Option<usize> {
        let class = self.vm.dispatch_classes(obj)?;
        *self.methods.borrow_mut().entry((class, name))
            .or_insert_with(|| self.vm.class_method(class, name))
    }

    fn is_base(&self, obj: Val, name: &'static str, path: &str) -> bool {
        let base = self.method(obj, name).is_some_and(|idx| {
            self.vm.proc_paths[idx] == path && self.vm.previous_proc[idx].is_none()
        });
        if !base && let Some(class) = self.vm.dispatch_classes(obj) {
            let key = (class as u64) << 32 | u64::from(crc32fast::hash(name.as_bytes()));
            super::report::fallback(self.vm, "hull_transfer", key, || {
                format!("{} does not use {path}", self.vm.class_paths.get(class).map_or("?", String::as_str))
            });
        }
        base
    }

    fn call(&self, obj: Val, name: &'static str, args: &[Val]) -> Result<Val, String> {
        let idx = self
            .method(obj, name)
            .ok_or_else(|| format!("missing hull callback {name}"))?;
        self.invoke(idx, obj, name, args)
    }

    fn invoke(&self, idx: usize, obj: Val, name: &str, args: &[Val]) -> Result<Val, String> {
        let _time = self.timings.map(|timings| timings.start(name));
        let _dm = crate::slow_tick::span("hull_transfer_dm_callbacks");
        let result = self
            .vm
            .call_frame_args(idx, CallArgs::from_slice(args), self.depth, obj, self.caller)?;
        if self.vm.exec.suspended.replace(false) {
            return Err(format!("{name} yielded during synchronous hull transfer"));
        }
        Ok(result)
    }

    fn signal(&self, target: Val, name: &str, args: &[Val]) -> Result<(), String> {
        let listeners = self.read(target, "_listen_lookup");
        if listeners.tag == 0x28 {
            let signal = Val {
                tag: 6,
                data: self.vm.alloc_name(name),
            };
            if self
                .caller
                .lists()
                .get(listeners.data, signal)
                .is_some_and(|v| self.vm.truthy(&v))
            {
                let mut values = Vec::with_capacity(args.len() + 1);
                values.push(target);
                values.extend_from_slice(args);
                let list = Val {
                    tag: 0x28,
                    data: self.caller.lists().create(values, false),
                };
                self.call(target, "_SendSignal", &[signal, list])?;
            }
        }
        Ok(())
    }

    fn turf(&mut self, r: &Row) -> Result<(), String> {
        #[cfg(feature = "vm-counters")]
        let _scope = crate::vm_counters::scopes::native("turf onShuttleMove");
        if !self.is_base(r.from, ON_MOVE, "/turf/proc/onShuttleMove") || self.skip.tag != 0x0a {
            self.call(
                r.from,
                ON_MOVE,
                &[
                    r.to,
                    self.force(),
                    self.direction,
                    Val::num((r.flags & AREA) as f32),
                ],
            )?;
            return Ok(());
        }
        if r.to == r.from {
            return Ok(());
        }
        let depth = self.call(r.from, "depth_to_find_baseturf", &[self.skip])?;
        if !self.vm.truthy(&depth) {
            return Err("shuttle turf lacks its baseturf skipover".into());
        }
        let yes = Val::num(1.);
        let flags = Val::num(if r.flags & AREA != 0 { 256. } else { 0. });
        self.copy_on_top(r, depth, flags)?;
        self.write(r.to, "blocks_air", yes)?;
        self.update_blocked_air(r.to, Val::num(0.))?;
        self.write(r.from, "blocks_air", yes)?;
        self.update_blocked_air(r.from, yes)?;
        if self.vm.istype_value(self.caller, r.to, self.open) {
            if self.is_base(
                r.to,
                "copy_air_with_tile",
                "/turf/open/proc/copy_air_with_tile",
            ) {
                if self.vm.istype_value(self.caller, r.from, self.open) {
                    let mix = self.call(r.to, "materialize_planet_air", &[])?;
                    self.call(mix, "copy_from", &[self.read(r.from, "air")])?;
                }
            } else {
                self.call(r.to, "copy_air_with_tile", &[r.from])?;
            }
        }
        self.signal(r.from, "turf_on_shuttle_move", &[r.to])
    }

    fn change_area(&mut self, turf: Val, old: Val, new: Val) -> Result<(), String> {
        let z = atom_coords(self.caller, turf.data).map(|(_, _, z)| Val::num(z as f32));
        let bucket = |area: Val, field| {
            let levels = self.read(area, field);
            if levels.tag != 0x28 {
                return None;
            }
            Some(self.caller.lists().index_get(levels.data, z?))
        };
        // Cold z buckets need the game's LISTASSERTLEN initialization. All
        // special turf implementations also keep their original method body.
        let ready = |area, field| bucket(area, field).filter(|v| v.tag == 0x28);
        let pair = ready(old, "turfs_to_uncontain_by_zlevel").zip(ready(new, "turfs_by_zlevel"));
        if let Some((leaving, arriving)) = pair
            && self.is_base(turf, "change_area", "/turf/proc/change_area")
        {
            if old == new {
                return Ok(());
            }
            self.caller.lists().append(leaving.data, &[turf], &[]);
            self.caller.lists().append(arriving.data, &[turf], &[]);
            set_loc(self.caller, turf.data, new);
            self.signal(turf, "turf_area_changed", &[old])?;
            self.signal(new, "area_turf_added", &[turf, old])?;
            self.signal(old, "area_turf_removed", &[turf, new])?;
            self.call(turf, "on_change_area", &[old, new])?;
        } else {
            self.call(turf, "change_area", &[old, new])?;
        }
        Ok(())
    }

    fn area(&mut self, r: &Row) -> Result<(), String> {
        #[cfg(feature = "vm-counters")]
        let _scope = crate::vm_counters::scopes::native("area onShuttleMove");
        let area = self.loc(r.from);
        let lookup = self.read(self.ship, "underlying_areas_by_turf");
        if !self.is_base(area, ON_MOVE, "/area/proc/onShuttleMove") || lookup.tag != 0x28 {
            self.call(area, ON_MOVE, &[r.from, r.to, self.ship, self.fallback])?;
            return Ok(());
        }
        if r.from == r.to {
            return Ok(());
        }
        let under = self
            .caller
            .lists()
            .get(lookup.data, r.from)
            .filter(|v| self.vm.truthy(v))
            .unwrap_or(self.fallback);
        let roots = HostRoots::enter(&self.vm.exec);
        roots.add(area);
        roots.add(under);
        self.change_area(r.from, area, under)?;
        let lookup = self.read(self.ship, "underlying_areas_by_turf");
        self.vm.dm_sub_inplace(self.caller, lookup, r.from);
        let old_dest = self.loc(r.to);
        roots.add(old_dest);
        self.write(
            area,
            "parallax_movedir",
            self.read(old_dest, "parallax_movedir"),
        )?;
        self.change_area(r.to, old_dest, area)?;
        let lookup = self.read(self.ship, "underlying_areas_by_turf");
        if lookup.tag != 0x28 {
            return Err("underlying area list disappeared during callback".into());
        }
        self.caller.lists().set(lookup.data, r.to, old_dest);
        Ok(())
    }

    fn occupants(&mut self, r: &Row) -> Result<(), String> {
        let atoms = self.caller.contained_atoms(r.from.data);
        let roots = HostRoots::enter(&self.vm.exec);
        for &atom in &atoms {
            roots.add(atom);
        }
        for atom in atoms {
            if self.loc(atom) != r.from {
                continue;
            }
            #[cfg(feature = "vm-counters")]
            let _scope = crate::vm_counters::scopes::native("movable onShuttleMove");
            if !self.is_base(atom, ON_MOVE, "/atom/movable/proc/onShuttleMove") {
                self.call(
                    atom,
                    ON_MOVE,
                    &[
                        r.to,
                        r.from,
                        self.force(),
                        self.direction,
                        self.dock,
                        self.ship,
                    ],
                )?;
            } else if r.from != r.to {
                let holds = self.controller_member(self.ruin_holds_slot, "rd_ruin_holds_by_z");
                // rd_ruin_blocks_move() can only refuse a mover that is, or holds, a client's
                // mob or eye; for every other mover the base abstract_move goes straight on.
                if holds.tag == 0x28
                    && (self.caller.lists().len(holds.data) == 0 || !self.carries_client(atom))
                    && !self.vm.truthy(&self.read(atom, "active_movement"))
                    && self.is_base(atom, "abstract_move", "/atom/movable/proc/abstract_move")
                    // abstract_move binds momentum_change by name after virtual
                    // dispatch. Keep its runtime behavior for unusual overrides.
                    && let Some(moved) = self.method(atom, "Moved")
                    && self.vm.named_arg_slot(moved, "momentum_change") == Some(4)
                {
                    #[cfg(feature = "vm-counters")]
                    let _scope = crate::vm_counters::scopes::native("native abstract_move");
                    let dir = Val::num(self.vm.dir_between(self.caller, r.from, r.to));
                    set_loc(self.caller, atom.data, r.to);
                    self.invoke(
                        moved,
                        atom,
                        "Moved",
                        &[r.from, dir, Val::num(1.), Val::null(), Val::num(0.)],
                    )?;
                } else {
                    self.call(atom, "abstract_move", &[r.to])?;
                }
            }
            // Includes intentional refusals (e.g. stationary ports), just as
            // the DM loop records the visited atom regardless of return value.
            self.caller.lists().set(self.moved.data, atom, r.from);
        }
        Ok(())
    }
}

/// Boot rows for `engine::report`: the base procs hull transfer replaces natively.
pub(crate) fn boot_rows(vm: &Vm, off: Option<String>) -> Vec<(String, super::report::State, String)> {
    use super::report::{all, row, standard};
    vec![row(vm, "hull_transfer", "hull_transfer", off, || {
        all([
            standard(vm, "/turf", ON_MOVE, "/turf/proc/onShuttleMove"),
            standard(vm, "/area", ON_MOVE, "/area/proc/onShuttleMove"),
            standard(vm, "/atom/movable", ON_MOVE, "/atom/movable/proc/onShuttleMove"),
            standard(vm, "/atom/movable", "abstract_move", "/atom/movable/proc/abstract_move"),
            standard(vm, "/turf", "change_area", "/turf/proc/change_area"),
            standard(vm, "/turf", "CopyOnTop", "/turf/proc/CopyOnTop"),
            standard(vm, "/turf", "copyTurf", "/turf/proc/copyTurf"),
            standard(vm, "/turf", "air_update_turf", "/turf/air_update_turf"),
            standard(vm, "/turf", "immediate_calculate_adjacent_turfs", "/turf/proc/immediate_calculate_adjacent_turfs"),
            standard(vm, "/turf/open", "copy_air_with_tile", "/turf/open/proc/copy_air_with_tile"),
            standard(vm, "/turf/open", "can_atmos_pass", "/turf/open/can_atmos_pass"),
        ])
    })]
}

#[cfg(test)]
mod tests {
    use crate::engine::lighting::{test_light_call, with_lighting_fixture};
    use crate::engine::tiles::tile_id;
    use crate::runtime::{Val, WORLD, object_loc};

    #[test]
    fn validates_the_last_row_before_moving_the_first_occupant() {
        with_lighting_fixture(0, |vm, proto| {
            let make = |values| Val {
                tag: 0x28,
                data: vm.lists().create(values, false),
            };
            let a = Val::object(tile_id(1, 1, 1));
            let b = Val::object(tile_id(2, 1, 1));
            let sources = make(vec![a, b]);
            vm.lists().set(sources.data, a, Val::num(4.));
            vm.lists().set(sources.data, b, Val::num(8.));
            let destinations = make(vec![b, a]);
            let moved = make(vec![]);
            let ship = Val::object(vm.heap().alloc(3, &[]));
            let f = vm.standalone_frame(WORLD, 0);
            crate::runtime::set_loc(&f, ship.data, a);
            let args = [
                sources,
                destinations,
                moved,
                ship,
                Val::null(),
                Val::num(2.),
                Val::null(),
                Val::object(proto.area),
            ];
            let call = || test_light_call(vm, "rd_hull_transfer", &args);
            assert!(call().unwrap_err().contains("per-source"));
            assert_eq!(object_loc(&f, ship.data), Some(a.data));
            assert_eq!(vm.lists().len(moved.data), 0);
            for turf in [a, b] {
                vm.lists().set(sources.data, turf, Val::num(0.));
            }
            assert_eq!(call().unwrap(), moved);
            assert_eq!(object_loc(&f, ship.data), Some(a.data));
        });
    }
}
