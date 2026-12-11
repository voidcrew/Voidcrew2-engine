//! A plan is private to one live packed turf generation. The immutable mask is
//! already published on the turf. No DM callback runs between checking the
//! serial, allocating the two real datums and attaching the holder.
use super::holder_appearance::{Installed, Template};
use super::*;
use crate::engine::bridge::{self as api, BridgeCx, BridgeOut, BridgeResult};
use crate::engine::tiles::{tile_id, tile_xyz};
use crate::runtime::Val;
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Planned {
    birth: u32,
    class: u32,
    mask: Installed,
    template: Arc<Template>,
}

#[derive(Default)]
pub(super) struct Holders {
    planned: BTreeMap<u32, Planned>,
    // Gen stamps, never references. The turf's ordinary field owns the datum.
    observed: BTreeMap<u32, u32>,
    reviewed: Option<(u32, bool)>,
    pub(super) paint: std::sync::OnceLock<super::holder_appearance::PaintFields>,
    holder_fields: Vec<u32>,
    accepted: usize,
    legacy_installed: usize,
    materialized: usize,
    dropped: usize,
    replaced: usize,
    disabled: usize,
    unsupported_class: usize,
    unsupported_template: usize,
    callers: BTreeMap<usize, usize>,
    plan_time: Duration,
    caller_time: BTreeMap<usize, Duration>,
}

pub(crate) fn available(vm: &Vm) -> bool {
    vm.world.tiles.is_some()
        && std::env::var("RUSTYOND_RENDERER_OWNED_HOLDERS").as_deref() != Ok("0")
}

impl Holders {
    fn review(&mut self, vm: &Vm, class: u32) -> bool {
        if self.reviewed.is_none_or(|(c, _)| c != class) {
            self.reviewed = Some((class, super::holder_schema::reviewed(vm, class)));
            self.holder_fields = vm.string_ids(super::names::HOLDER);
        }
        self.reviewed == Some((class, true))
    }
    pub(super) fn reviewed_class(&self) -> Option<u32> {
        self.reviewed.and_then(|(class, valid)| valid.then_some(class))
    }

    pub(super) fn is_planned(&self, id: u32) -> bool {
        self.planned.contains_key(&id)
    }
    fn holder(&self, vm: &Vm, id: u32) -> Val {
        self.holder_fields
            .iter()
            .find_map(|&field| vm.heap().get(id, field).filter(|v| v.tag != 0))
            .unwrap_or_else(Val::null)
    }

    pub(super) fn forget_replaced(&mut self, turf: u32) -> bool {
        self.observed.remove(&turf);
        let removed = self.planned.remove(&turf).is_some();
        self.replaced += usize::from(removed);
        removed
    }

    pub(super) fn resize(&mut self, dims: Coords) {
        let inside = |id| {
            let (x, y, z) = tile_xyz(id);
            i32::from(x) <= dims.0 && i32::from(y) <= dims.1 && i32::from(z) <= dims.2
        };
        let old = self.planned.len();
        self.planned.retain(|&id, _| inside(id));
        self.observed.retain(|&id, _| inside(id));
        self.replaced += old - self.planned.len();
    }

    pub(super) fn release(&mut self, r: Rect) {
        if self.planned.is_empty() && self.observed.is_empty() {
            return;
        }
        let area = usize::from(r.w) * usize::from(r.h);
        if !self.planned.is_empty() {
            if self.planned.len() < area {
                let before = self.planned.len();
                self.planned.retain(|&id, _| !r.contains(id));
                self.dropped += before - self.planned.len();
            } else {
                for id in r.ids() {
                    self.dropped += usize::from(self.planned.remove(&id).is_some());
                }
            }
        }
        if !self.observed.is_empty() {
            if self.observed.len() < area {
                self.observed.retain(|&id, _| !r.contains(id));
            } else {
                for id in r.ids() {
                    self.observed.remove(&id);
                }
            }
        }
    }
}

pub(crate) fn materialize_holder(vm: &Vm, id: u32) {
    let Some(reg) = vm.world.lighting.get() else {
        return;
    };
    let planned = reg
        .borrow()
        .holders
        .planned
        .get(&id)
        .map(|p| (p.birth, p.class, p.mask));
    let Some((birth, class, mask)) = planned else {
        return;
    };
    if vm.heap().created_seq(id) != birth {
        reg.borrow_mut().holders.forget_replaced(id);
        return;
    }
    // These are heap operations only. Leaving the plan in place until both
    // allocations have succeeded keeps the renderer responsible on failure.
    let start = Instant::now();
    let mutable = mask.materialize_mask(vm, id);
    vm.allocate_lighting_holder(class, id, mutable);
    let holders = &mut reg.borrow_mut().holders;
    holders.planned.remove(&id);
    holders.observed.insert(id, birth);
    holders.materialized += 1;
    let proc = vm.exec.current_proc();
    *holders.callers.entry(proc).or_default() += 1;
    *holders.caller_time.entry(proc).or_default() += start.elapsed();
}

/// Releases on older band APIs also honor a holder observed after the game's
/// last teardown check. A user write detaching the real datum releases the tile.
pub(crate) fn release_obligations(vm: &Vm, rect: Rect) -> Vec<u32> {
    let Some(reg) = vm.world.lighting.get() else {
        return vec![];
    };
    let lights = reg.borrow();
    let h = &lights.holders;
    if h.observed.is_empty() {
        return vec![];
    }
    let mut ids = Vec::new();
    for y in rect.y..rect.y + rect.h {
        let first = tile_id(rect.x, y, rect.z);
        for (&id, &birth) in h.observed.range(first..=first + u32::from(rect.w - 1)) {
            if birth == vm.heap().created_seq(id) && h.holder(vm, id).truthy() {
                ids.push(id);
            }
        }
    }
    ids
}

pub(super) fn plan(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let acknowledge_dark = a.get(7).is_some_and(Val::truthy);
    let r = crate::engine::level::bridge::rect(cx, a)?;
    let class = api::arg_class(cx, a, 5)?;
    plan_ids(
        cx,
        r.z,
        class,
        a.get(6).copied(),
        acknowledge_dark,
        usize::from(r.w) * usize::from(r.h),
        r.ids(),
    )
}

/// A tile inside `r` only needs neighbor wake-up callbacks when an adjacent tile
/// exists outside `r`. Physical world edges (`1` / `max_x` / `max_y`) have no
/// exterior neighbors, so whole-level planets need no border fallback holders.
fn is_light_interior(r: Rect, x: u16, y: u16, z: u16, max_x: u16, max_y: u16) -> bool {
    let high_x = r.x + r.w - 1;
    let high_y = r.y + r.h - 1;
    z == r.z
        && x >= r.x
        && y >= r.y
        && x <= high_x
        && y <= high_y
        && (r.x == 1 || x > r.x)
        && (high_x == max_x || x < high_x)
        && (r.y == 1 || y > r.y)
        && (high_y == max_y || y < high_y)
}

/// A cursor batch can cross many cave runs. Validate the complete live batch before
/// installing any mask. An internal border, custom policy, or special turf keeps
/// the original DM runs and their callback order for the entire batch.
pub(super) fn terrain_batch(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let vm = cx.vm;
    let r = crate::engine::level::bridge::rect(cx, a)?;
    let class = api::arg_class(cx, a, 5)?;
    let batch = api::list_items(cx, a[7])?;
    if batch.len() > 255 || a[8].tag != 0x28 {
        return Err("invalid terrain batch".into());
    }
    let fallback = || Ok(BridgeOut::Value(Val::null()));
    let Some(tiles) = vm.world.tiles.as_deref() else {
        return fallback();
    };
    let (max_x, max_y, _) = tiles.dims();
    let mut methods = HashMap::new();
    let mut area_modes = HashMap::new();
    let mut ids = Vec::with_capacity(batch.len());
    for tile in batch {
        if tile.tag != 0x29 || !crate::engine::tiles::is_tile(tile.data) {
            return fallback();
        }
        let id = tile.data;
        let (x, y, z) = tile_xyz(id);
        if !is_light_interior(r, x, y, z, max_x, max_y) {
            return fallback();
        }
        let Some(owner) = tiles.area_of(id) else {
            return fallback();
        };
        let Some(kind) = tiles.class_of(id) else {
            return fallback();
        };
        if !*methods.entry(kind).or_insert_with(|| {
            [
                "rd_wants_light_receiver",
                "skips_lighting_object",
                "rd_dirty_overlay_cell",
            ]
            .iter()
            .into_iter()
            .find(|name| {
                !vm.class_method(kind as usize, name).is_some_and(|i| {
                    vm.proc_paths[i] == format!("/turf/proc/{name}")
                        && vm.previous_proc[i].is_none()
                })
            })
            .map(|name| {
                crate::engine::report::fallback(vm, "lighting.terrain_batch", u64::from(kind), || {
                    format!("{} overrides {name}", vm.class_paths[kind as usize])
                });
            })
            .is_none()
        }) {
            return fallback();
        }
        let area = Val::object(owner);
        let (static_light, ambient, wash) = *area_modes.entry(owner).or_insert_with(|| {
            let flag = |s| vm.field_by_name(area, s).is_some_and(|v| vm.truthy(&v));
            (
                flag("static_lighting"),
                flag("ambient_lighting"),
                flag("base_lighting_alpha"),
            )
        });
        let field = |s| vm.field_by_name(tile, s).unwrap_or_else(Val::null);
        if !vm.lists().get(a[8].data, area).is_some_and(|v| v.truthy())
            || field("flags_1").as_f32() as u32 & 32 == 0
            || field("space_lit").truthy()
            || field("rd_explicit_light_links").truthy()
            || field("turf_flags").as_f32() as u32 & 4 != 0
            || field("_status_traits").truthy()
        {
            return fallback();
        }
        let range = field("light_range");
        if !static_light && (!ambient || (wash && (!range.truthy() || range == a[9]))) {
            return fallback();
        }
        ids.push(id);
    }
    if a[10].truthy() {
        return plan_ids(cx, r.z, class, Some(a[6]), true, ids.len(), ids.into_iter());
    }
    // The legacy renderer uses real holders immediately. Its committed-interior
    // constructor has no neighboring callbacks until a corner exists. Keep those
    // and any externally observed underlays on the ordinary DM constructor.
    if !bridge::registry(cx).borrow_mut().holders.review(vm, class) {
        return fallback();
    }
    let Some(template) = Template::from_mask(vm, cx.frame, a[6]) else {
        return fallback();
    };
    let mut rejected = Vec::new();
    let mut legacy_installed = 0;
    for id in ids {
        let tile = Val::object(id);
        if ["lighting_corner_NE", "lighting_corner_SE", "lighting_corner_SW", "lighting_corner_NW", super::names::HOLDER]
            .iter().any(|s| vm.field_by_name(tile, s).is_some_and(|v| v.truthy()))
            || vm.world.ref_counts.borrow().vars_memo(id).is_some()
        {
            rejected.push(tile);
            continue;
        }
        let Some((installed, changed)) = Installed::install(vm, id, &template) else {
            rejected.push(tile);
            continue;
        };
        let mask = installed.materialize_mask(vm, id);
        vm.allocate_lighting_holder(class, id, mask);
        legacy_installed += 1;
        if changed { luminosity_changed(vm, id); }
    }
    bridge::registry(cx).borrow_mut().holders.legacy_installed += legacy_installed;
    Ok(BridgeOut::Value(api::make_assoc(cx, &[
        ("legacy_installed", Val::num(legacy_installed as f32)),
        ("visibility_changed", api::make_list(cx, &[])),
        ("rejected", api::make_list(cx, &rejected)),
    ])))
}

fn plan_ids(
    cx: &BridgeCx,
    z: u16,
    class: u32,
    mask: Option<Val>,
    acknowledge_dark: bool,
    count: usize,
    ids: impl Iterator<Item = u32>,
) -> BridgeResult {
    let start = Instant::now();
    let vm = cx.vm;
    let reg = bridge::registry(cx);
    let mut lights = reg.borrow_mut();
    let h = &mut lights.holders;
    let reviewed = h.review(vm, class);
    let template = if available(vm) && reviewed {
        match mask {
            Some(mask) => Template::from_mask(vm, cx.frame, mask),
            None => Template::read(vm, cx.frame, i32::from(z)),
        }
    } else {
        None
    };
    let template = template.map(Arc::new);
    if h.reviewed != Some((class, true)) {
        h.unsupported_class += count;
        if available(vm) {
            crate::engine::report::switch_off(vm, "lighting.holders", crate::engine::report::Cause::Game, || {
                super::holder_schema::check(vm, class).err().unwrap_or_default()
            });
        }
    } else if template.is_none() {
        h.unsupported_template += count;
        if available(vm) {
            crate::engine::report::fallback(vm, "lighting.holders", u64::from(z), || {
                format!("no readable holder template on z {z}")
            });
        }
    }
    let mut rejected = Vec::new();
    let mut visibility = Vec::new();
    let mut accepted = 0;
    let mut newly_planned = Vec::new();
    for id in ids {
        let (x, y, z) = tile_xyz(id);
        let p = (i32::from(x), i32::from(y), i32::from(z));
        let birth = vm.heap().created_seq(id);
        // A duplicate submission on the same generation is idempotent.
        if template.is_some()
            && lights
                .holders
                .planned
                .get(&id)
                .is_some_and(|old| old.birth == birth && old.class == class)
        {
            if lights.receivers.set(p, true) {
                lights.dirty.set(p, true);
                vm.world.tiles.as_ref().unwrap().band_watch.write(id);
            }
            accepted += 1;
            continue;
        }
        let eligible = template.is_some()
            && birth != 0
            && !lights.receivers.has(p)
            // Declared vertical aperture rows come from class metadata; only explicit
            // per-tile link overrides (e.g. shifted reservations or custom traits) stay on DM.
            && !lights.topology.tiles.get(&p).is_some_and(|row| !row.declared)
            && !lights.holders.holder(vm, id).truthy()
            && vm.world.ref_counts.borrow().vars_memo(id).is_none();
        if let Some(template) = template.as_ref().filter(|_| eligible)
            && let Some((mask, changed)) = Installed::install(vm, id, template)
        {
            lights.holders.planned.insert(
                id,
                Planned {
                    birth,
                    class,
                    mask,
                    template: template.clone(),
                },
            );
            newly_planned.push(p);
            if changed {
                visibility.push(Val::object(id));
            }
            accepted += 1;
        } else {
            rejected.push(Val::object(id));
        }
    }
    lights.holders.accepted += newly_planned.len();
    if !newly_planned.is_empty() {
        vm.world.has_planned_light_holders.set(true);
    }
    for p in newly_planned {
        lights.receivers.set(p, true);
        // The freshly installed mask already displays darkness. New emitters
        // still mark these corners dirty when their first generation lands.
        if !acknowledge_dark || corners(p).iter().any(|&c| display(lights.raw(c)).1) {
            lights.dirty.set(p, true);
        }
    }
    drop(lights);
    for tile in &visibility {
        luminosity_changed(vm, tile.data);
    }
    reg.borrow_mut().holders.plan_time += start.elapsed();
    Ok(BridgeOut::Value(api::make_assoc(
        cx,
        &[
            ("accepted", Val::num(accepted as f32)),
            ("rejected", api::make_list(cx, &rejected)),
            ("visibility_changed", api::make_list(cx, &visibility)),
        ],
    )))
}

fn luminosity_changed(vm: &Vm, id: u32) {
    vm.world
        .light_field_changed(id, 0x0a, vm.alloc_name("luminosity"));
}

pub(super) enum RenderTemplate {
    Supplied,
    Level(Template),
    Unsupported,
}

impl RenderTemplate {
    pub(super) fn for_level(cx: &BridgeCx, z: i32) -> Self {
        match Template::level_mask(cx.vm, z) {
            None => Self::Supplied,
            Some(mask) => {
                Template::from_mask(cx.vm, cx.frame, mask).map_or(Self::Unsupported, Self::Level)
            }
        }
    }
}

pub(super) fn render(
    cx: &BridgeCx,
    id: u32,
    tile: Option<&TileLight>,
    template: &RenderTemplate,
) -> bool {
    let vm = cx.vm;
    let reg = vm.world.lighting.get().unwrap();
    let mut lights = reg.borrow_mut();
    let h = &mut lights.holders;
    let Some(p) = h.planned.get_mut(&id) else {
        return false;
    };
    if p.birth != vm.heap().created_seq(id) {
        h.forget_replaced(id);
        return false;
    }
    let changed = match (tile, template) {
        (None, _) => {
            let changed = p.mask.remove(vm, id);
            h.planned.remove(&id);
            h.disabled += 1;
            changed
        }
        (Some(light), RenderTemplate::Level(t)) => p.mask.render(vm, cx.frame, id, t, light),
        (Some(light), RenderTemplate::Supplied) => {
            p.mask.render(vm, cx.frame, id, &p.template, light)
        }
        (Some(_), RenderTemplate::Unsupported) => {
            // A game changed the per-z prototype to an unsupported appearance.
            drop(lights);
            let z = tile_xyz(id).2;
            crate::engine::report::fallback(vm, "lighting.holders", u64::from(z), || {
                format!("unsupported per-z holder prototype on z {z}")
            });
            materialize_holder(vm, id);
            return false;
        }
    };
    drop(lights);
    if changed {
        luminosity_changed(vm, id);
    }
    true
}

/// An admitted raw replacement would otherwise observe the old mask and
/// convert it into a DM holder just as the old turf's fields are discarded.
/// Withdraw only the still-private plan belonging to the caller's receipt.
pub(super) fn retire_plan(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let vm = cx.vm;
    let pos = bridge::turf(cx, args, 0)?;
    let id = args[0].data;
    let serial = api::arg_text(cx, args, 1)?;
    let birth = u32::from_str_radix(&serial, 16)
        .ok().filter(|_| serial.len() == 8 && serial.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("expected an eight-digit turf creation serial")?;
    let unchanged = BridgeOut::Value(Val::num(0.));
    let Some(reg) = vm.world.lighting.get() else { return Ok(unchanged) };
    let mut lights = reg.borrow_mut();
    if !lights.holders.planned.get(&id).is_some_and(|p| p.birth == birth)
        || vm.heap().created_seq(id) != birth || lights.holders.holder(vm, id).truthy()
    {
        return Ok(unchanged);
    }
    let plan = lights.holders.planned.remove(&id).unwrap();
    lights.holders.dropped += 1;
    lights.receivers.set(pos, false);
    lights.dirty.set(pos, false);
    drop(lights);
    if let Some(tiles) = &vm.world.tiles {
        tiles.band_watch.write(id);
    }
    if plan.mask.remove(vm, id) {
        luminosity_changed(vm, id);
    }
    if let Some(trace) = &vm.engine.bridge.light_trace {
        trace.event(vm, id, "retire_private_plan", None);
    }
    Ok(BridgeOut::Value(Val::num(1.)))
}

pub(super) fn dm_holder(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let id = api::arg_object(cx, a, 0)?;
    if cx.vm.heap().kind_of(id) != 0x0a {
        return Err("expected a turf".into());
    }
    // Ordinary holders can predate the first plan. During a full release the
    // compiled field ids have already been resolved for this world.
    if let Some(reg) = cx.vm.world.lighting.get() {
        let lights = reg.borrow();
        if !lights.holders.holder_fields.is_empty() {
            return Ok(BridgeOut::Value(lights.holders.holder(cx.vm, id)));
        }
    }
    let holder = cx
        .vm
        .string_ids(super::names::HOLDER)
        .into_iter()
        .find_map(|f| cx.vm.heap().get(id, f).filter(|v| v.tag != 0));
    Ok(BridgeOut::Value(holder.unwrap_or_else(Val::null)))
}

pub(super) fn stats(cx: &BridgeCx, _: &[Val]) -> BridgeResult {
    let registry = bridge::registry(cx).borrow();
    let h = &registry.holders;
    let callers = api::make_list(cx, &[]);
    let caller_ms = api::make_list(cx, &[]);
    for (&proc, &count) in &h.callers {
        let name = cx
            .vm
            .proc_paths
            .get(proc)
            .map_or("<runtime>", String::as_str);
        let key = api::make_text(cx, name);
        cx.vm.lists().set(callers.data, key, Val::num(count as f32));
        cx.vm.lists().set(caller_ms.data, key,
            Val::num(h.caller_time[&proc].as_secs_f32() * 1000.));
    }
    Ok(BridgeOut::Value(api::make_assoc(
        cx,
        &[
            ("accepted", Val::num(h.accepted as f32)),
            ("legacy_installed", Val::num(h.legacy_installed as f32)),
            ("anonymous", Val::num(h.planned.len() as f32)),
            ("materialized", Val::num(h.materialized as f32)),
            ("dropped", Val::num(h.dropped as f32)),
            ("replaced", Val::num(h.replaced as f32)),
            ("disabled", Val::num(h.disabled as f32)),
            ("unsupported_class", Val::num(h.unsupported_class as f32)),
            (
                "unsupported_template",
                Val::num(h.unsupported_template as f32),
            ),
            ("callers", callers),
            ("caller_ms", caller_ms),
            ("plan_ms", Val::num(h.plan_time.as_secs_f32() * 1000.)),
        ],
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{test_light_call, with_lighting_fixture};

    #[test]
    fn retiring_the_private_birth_prevents_raw_swap_from_republishing_the_old_receiver() {
        with_lighting_fixture(0, |vm, _| {
            for name in ["lighting_object", "affected_turf", "current_underlay", "underlays"] {
                vm.alloc_name(name);
            }
            let class = |path: &str| vm.class_paths.iter().position(|p| p == path).unwrap() as u32;
            let holder = Val { tag: 0x20, data: class("/datum/lighting_object") };
            let mask = Val::object(vm.heap().alloc(class("/mutable_appearance"), &[]));
            let mut args = [1., 1., 1., 2., 1.].map(Val::num).to_vec();
            args.extend([holder, mask]);
            test_light_call(vm, "rd_light_receiver_plan", &args).unwrap();
            let turf = |x| Val::object(vm.turf_at(x, 1, 1).unwrap());
            let (unobserved, observed) = (turf(1), turf(2));
            let retire = |t: Val, n: u32| {
                let serial = Val { tag: 6, data: vm.alloc_string(format!("{n:08x}")) };
                test_light_call(vm, "rd_light_retire_plan", &[t, serial]).unwrap()
            };
            let birth = vm.heap().created_seq(unobserved.data);
            assert_eq!(retire(unobserved, birth + 1), Val::num(0.));
            materialize_holder(vm, observed.data);
            let real = test_light_call(vm, "rd_light_dm_holder", &[observed]).unwrap();
            assert!(real.truthy());
            assert_eq!(retire(observed, vm.heap().created_seq(observed.data)), Val::num(0.));
            assert_eq!(test_light_call(vm, "rd_light_dm_holder", &[observed]).unwrap(), real);

            assert_eq!(retire(unobserved, birth), Val::num(1.));
            assert_eq!(retire(unobserved, birth), Val::num(0.));
            // The new opcode performs these steps on the two sides of raw replacement.
            materialize_holder(vm, unobserved.data);
            vm.world.light_turf_replaced(unobserved.data);
            let lights = vm.world.lighting.get().unwrap().borrow();
            assert!(!lights.receiver_at(unobserved.data));
            assert!(!lights.dirty.has((1, 1, 1)));
            assert!(lights.receiver_at(observed.data));
            assert!(lights.dirty.has((2, 1, 1)));
        });
    }

    #[test]
    fn acknowledging_the_initial_dark_mask_keeps_preexisting_lit_rows() {
        with_lighting_fixture(0, |vm, _| {
            for name in ["lighting_object", "affected_turf", "current_underlay", "underlays"] {
                vm.alloc_name(name);
            }
            let class = |path: &str| vm.class_paths.iter().position(|p| p == path).unwrap() as u32;
            let holder = Val { tag: 0x20, data: class("/datum/lighting_object") };
            let mask = Val::object(vm.heap().alloc(class("/mutable_appearance"), &[]));
            let lamp = Val::object(vm.turf_at(1, 1, 1).unwrap());
            test_light_call(vm, "rd_light_set", &[lamp, Val::num(3.), Val::num(1.), Val::null()]).unwrap();
            vm.advance_tick();
            let plan = |x, acknowledge| {
                let mut args = [1., x, 1., 1., 1.].map(Val::num).to_vec();
                args.extend([holder, mask, Val::num(acknowledge)]);
                let result = test_light_call(vm, "rd_light_receiver_plan", &args).unwrap();
                let accepted = Val { tag: 6, data: vm.alloc_name("accepted") };
                assert_eq!(vm.lists().index_get(result.data, accepted), Val::num(1.));
            };
            plan(1., 1.);
            plan(18., 1.);
            plan(20., 0.);
            let lights = vm.world.lighting.get().unwrap().borrow();
            assert!(lights.dirty.has((1, 1, 1)));
            assert!(!lights.dirty.has((18, 1, 1)));
            assert!(lights.dirty.has((20, 1, 1)));
        });
    }

    #[test]
    fn world_edge_borders_are_light_interior_while_internal_footprint_borders_are_not() {
        let whole = Rect { z: 3, x: 1, y: 1, w: 255, h: 255 };
        for (x, y) in [(1, 1), (255, 1), (1, 255), (255, 255), (1, 100), (255, 100), (100, 1), (100, 255), (100, 100)] {
            assert!(is_light_interior(whole, x, y, 3, 255, 255), "whole-level ({x},{y}) should be light_interior");
        }
        assert!(!is_light_interior(whole, 100, 100, 2, 255, 255));

        let packed = Rect { z: 3, x: 3, y: 3, w: 123, h: 123 };
        for (x, y) in [(3, 3), (3, 50), (125, 50), (50, 3), (50, 125), (125, 125), (2, 50), (126, 50)] {
            assert!(!is_light_interior(packed, x, y, 3, 255, 255), "packed border ({x},{y}) must fall back");
        }
        assert!(is_light_interior(packed, 4, 4, 3, 255, 255));
        assert!(is_light_interior(packed, 124, 124, 3, 255, 255));

        let flush_west = Rect { z: 3, x: 1, y: 3, w: 125, h: 123 };
        assert!(is_light_interior(flush_west, 1, 50, 3, 255, 255));
        assert!(!is_light_interior(flush_west, 1, 3, 3, 255, 255));
        assert!(!is_light_interior(flush_west, 125, 50, 3, 255, 255));
    }

    #[test]
    fn declared_aperture_links_accept_planned_holders_while_explicit_links_reject() {
        with_lighting_fixture(0, |vm, proto| {
            for name in ["lighting_object", "affected_turf", "current_underlay", "underlays"] {
                vm.alloc_name(name);
            }
            let tiles = vm.world.tiles.as_ref().unwrap();
            tiles
                .vertical
                .register(proto.class, crate::engine::level::vertical::Vertical::Open)
                .unwrap();
            tiles.see_through.register(proto.class, true);
            test_light_call(vm, "rd_light_stack", &[1., 1., 0., 2.].map(Val::num)).unwrap();
            test_light_call(vm, "rd_light_stack", &[2., 1., 1., 0.].map(Val::num)).unwrap();

            let declared_id = vm.turf_at(1, 1, 2).unwrap();
            let explicit_id = vm.turf_at(2, 1, 2).unwrap();
            let below_declared = vm.turf_at(1, 1, 1).unwrap();
            let below_explicit = vm.turf_at(2, 1, 1).unwrap();

            // Override (2, 1, 2) with an explicit DM link row (declared = false).
            test_light_call(
                vm,
                "rd_light_links",
                &[
                    Val::object(explicit_id),
                    Val::num(1.),
                    Val::object(below_explicit),
                    Val::null(),
                ],
            )
            .unwrap();
            {
                let lights = vm.world.lighting.get().unwrap().borrow();
                assert!(lights.topology.tiles.get(&(1, 1, 2)).is_some_and(|r| r.declared && r.transparent));
                assert!(lights.topology.tiles.get(&(2, 1, 2)).is_some_and(|r| !r.declared && r.transparent));
            }

            let class = |path: &str| vm.class_paths.iter().position(|p| p == path).unwrap() as u32;
            let holder = Val { tag: 0x20, data: class("/datum/lighting_object") };
            let mask = Val::object(vm.heap().alloc(class("/mutable_appearance"), &[]));
            let mut args = [2., 1., 1., 2., 1.].map(Val::num).to_vec();
            args.extend([holder, mask, Val::num(1.)]);
            let plan = test_light_call(vm, "rd_light_receiver_plan", &args).unwrap();
            let accepted = Val { tag: 6, data: vm.alloc_name("accepted") };
            let rejected = Val { tag: 6, data: vm.alloc_name("rejected") };
            assert_eq!(vm.lists().index_get(plan.data, accepted), Val::num(1.));
            let rejected_list = vm.lists().index_get(plan.data, rejected);
            assert_eq!(vm.lists().items(rejected_list.data), vec![Val::object(explicit_id)]);

            assert_eq!(
                test_light_call(vm, "rd_light_dm_holder", &[Val::object(declared_id)]).unwrap(),
                Val::null()
            );
            {
                let lights = vm.world.lighting.get().unwrap().borrow();
                assert!(lights.holders.planned.contains_key(&declared_id));
                assert!(lights.receivers.has((1, 1, 2)));
                assert!(!lights.dirty.has((1, 1, 2)));
                assert!(!lights.holders.planned.contains_key(&explicit_id));
            }

            // A light emitter directly below propagates up through the declared aperture
            // onto the anonymous planned holder without materializing a DM datum.
            test_light_call(
                vm,
                "rd_light_set",
                &[Val::object(below_declared), Val::num(3.), Val::num(1.), Val::null()],
            )
            .unwrap();
            vm.advance_tick();
            {
                let lights = vm.world.lighting.get().unwrap().borrow();
                assert!(lights.dirty.has((1, 1, 2)), "vertical light from z=1 must dirty planned aperture on z=2");
            }
            assert_eq!(
                test_light_call(vm, "rd_light_dm_holder", &[Val::object(declared_id)]).unwrap(),
                Val::null()
            );
        });
    }
}
