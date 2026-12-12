//! Certified simple-movable unload: verifies constructor/destructor contracts via
//! write-barrier probes and natively deletes unmodified, unreferenced `/obj`
//! instances during planet teardown without entering DM `qdel` or `SSgarbage`.
use super::*;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};

const SAFE_DESTROY_BASES: &[&str] = &[
    "/datum",
    "/atom",
    "/atom/movable",
    "/obj",
    "/obj/structure",
    "/obj/item",
];

/// Cleanable Destroy() bases whose only side effects are station-level blackbox
/// tallying (`is_station_level(z)`) and optional neighbor smoothing (rejected by
/// `smoothing_flags & 19 != 0`). Only eligible when DM confirms `!is_station_level(z)`.
const SAFE_PLANET_CLEANABLE_DESTROY_BASES: &[&str] = &[
    "/obj/effect/decal/cleanable",
    "/obj/effect/decal/cleanable/dirt",
];

const EXCLUDED_ROOTS: &[&str] = &[
    "/obj/machinery",
    "/obj/effect/abstract",
    "/obj/docking_port",
    "/obj/structure/overmap",
];

/// Signal-only singleton elements whose `Detach()` only unregisters their signals
/// from the host without modifying any other world or element state.
const SAFE_MOVABLE_SIGNAL_ELEMENTS: &[&str] = &[
    "/datum/element/floor_placeable",
    "/datum/element/contextual_screentip_tools",
    "/datum/element/contextual_screentip_bare_hands",
    "/datum/element/contextual_screentip_item_typechecks",
    "/datum/element/contextual_screentip_mob_typechecks",
    "/datum/element/contextual_screentip_sharpness",
    "/datum/element/weapon_description",
    "/datum/element/decal",
    "/datum/element/rust",
    "/datum/element/openspace_item_click_handler",
    "/datum/element/update_icon_blocker",
    "/datum/element/update_icon_updates_onmob",
    "/datum/element/slapcrafting",
    "/datum/element/can_barricade",
    "/datum/element/climbable",
    "/datum/element/watery_tile",
];

/// Turf `COMSIG_ATOM_EXITED` singleton elements whose exit handler is either a
/// no-op on `/obj` (`swimming_tile`) or only unregisters a signal already cleared
/// by `SAFE_MOVABLE_SIGNAL_ELEMENTS` (`watery_tile`).
const SAFE_TURF_EXIT_ELEMENTS: &[&str] = &[
    "/datum/element/watery_tile",
    "/datum/element/swimming_tile",
];

const FORBIDDEN_FIELDS: &[&str] = &[
    "_listen_lookup",
    "_signal_procs",
    "_datum_components",
    "_active_timers",
    "weak_reference",
    "spatial_grid_key",
    "light",
    "light_sources",
    "rd_light_registered",
    "em_block",
    "language_holder",
    "drift_handler",
    "reagents",
    "forensics",
    "atom_storage",
    "wires",
    "ai_controller",
    "orbiting",
    "orbiters",
    "pulledby",
    "pulling",
    "move_packet",
    "client_mobs_in_contents",
    "important_recursive_contents",
    "alternate_appearances",
    "open_uis",
    "id_tag",
    "buckled_mobs",
    "actions",
    "master",
    "gc_destroyed",
    "filters",
    "vis_contents",
    "vis_locs",
    "underlays",
];

fn names(vm: &Vm, name: &str) -> Vec<u32> {
    let ids = vm.string_ids(name);
    if ids.is_empty() {
        vec![vm.alloc_name(name)]
    } else {
        ids
    }
}

fn is_text_val(vm: &Vm, v: Val, ids: &[u32], text: &str) -> bool {
    v.tag == 0x06
        && (ids.contains(&v.data)
            || (v.data as usize >= vm.strings.len() && vm.string_of(v.data) == text))
}

fn safe_status_traits(vm: &Vm, list_id: u32) -> bool {
    let lists = vm.lists();
    if lists.len(list_id) > 64 {
        return false;
    }
    lists.all_entries(list_id, |entry| match entry.tag {
        0x29 => false,
        0x28 => {
            lists.len(entry.data) <= 32
                && lists.all_entries(entry.data, |inner| !matches!(inner.tag, 0x28 | 0x29))
        }
        _ => true,
    })
}

fn is_plain_matrix(vm: &Vm, matrix_class: Option<u32>, id: u32) -> bool {
    let builtin = vm
        .builtin_types
        .borrow()
        .get(&id)
        .is_some_and(|t| t.path == "/matrix");
    if !builtin {
        let Some(mc) = matrix_class else {
            return false;
        };
        if vm.heap().class_of(id) != Some(mc) {
            return false;
        }
        if vm.destructor(mc as usize).is_some()
            || vm.class_method(mc as usize, "Destroy").is_some()
        {
            return false;
        }
    }
    let mut fields = Vec::new();
    vm.heap().own_fields(id, &mut fields);
    fields
        .into_iter()
        .all(|(_, v)| !matches!(v.tag, 0x28 | 0x29))
}

fn is_safe_appearance_obj(vm: &Vm, id: u32) -> bool {
    let Some(class) = vm.heap().class_of(id) else {
        return false;
    };
    if !(vm.world.dir_set.is_image_class(class) || vm.world.dir_set.is_mutable_class(class)) {
        return false;
    }
    vm.destructor(class as usize).is_none()
        && match vm.class_method_with_owner(class as usize, "Destroy") {
            None => true,
            Some((owner, _)) => matches!(
                vm.class_paths.get(owner).map(String::as_str),
                Some("/datum" | "/image" | "/mutable_appearance")
            ),
        }
}

struct MovableSchema {
    excluded_classes: Vec<bool>,
    armor_classes: Vec<bool>,
    matrix_class: Option<u32>,
    forbidden: HashSet<u32>,
    listen_lookup: Vec<u32>,
    signal_procs: Vec<u32>,
    safe_signal_elements: HashSet<u32>,
    safe_turf_exit_elements: HashSet<u32>,
    expand_cleanable: bool,
    beauty_class: Option<u32>,
    beauty_val: Vec<u32>,
    beauty_counter: Vec<u32>,
    area_outdoors: Vec<u32>,
    area_totalbeauty: Vec<u32>,
    important_recursive_contents: Vec<u32>,
    area_sensitive_ids: Vec<u32>,
    beauty_applied_ids: Vec<u32>,
    element_detach_ids: Vec<u32>,
    decal_detached_ids: Vec<u32>,
    datum_flags: Vec<u32>,
    opacity: Vec<u32>,
    smoothing_flags: Vec<u32>,
    bound_width: Vec<u32>,
    bound_height: Vec<u32>,
    can_atmos_pass: Vec<u32>,
    density: Vec<u32>,
    light_system: Vec<u32>,
    light_range: Vec<u32>,
    light_power: Vec<u32>,
    broken: Vec<u32>,
    uprooted: Vec<u32>,
    harvested: Vec<u32>,
    atom_integrity: Vec<u32>,
    max_integrity: Vec<u32>,
    loc: Vec<u32>,
    armor: Vec<u32>,
    transform: Vec<u32>,
    overlays: Vec<u32>,
    managed_overlays: Vec<u32>,
    status_traits: Vec<u32>,
    smoothing_groups: Vec<u32>,
    can_smooth_with: Vec<u32>,
    burning_particles: Vec<u32>,
    atom_exited_ids: Vec<u32>,
    atom_abs_exited_ids: Vec<u32>,
    area_exited_ids: Vec<u32>,
    turf_exited_safe: RefCell<HashMap<u32, bool>>,
    area_exited_safe: RefCell<HashMap<u32, bool>>,
}

impl MovableSchema {
    fn new(vm: &Vm) -> Self {
        let mut forbidden = HashSet::new();
        for &name in FORBIDDEN_FIELDS {
            for f in names(vm, name) {
                forbidden.insert(f);
            }
        }
        let excluded_classes = crate::classes_under(
            vm.class_paths,
            &vm.world.class_parents,
            EXCLUDED_ROOTS,
        );
        let armor_classes = crate::classes_under(
            vm.class_paths,
            &vm.world.class_parents,
            &["/datum/armor"],
        );
        let matrix_class = vm
            .class_paths
            .iter()
            .position(|p| p == "/matrix")
            .map(|i| i as u32);
        let mut safe_signal_elements = HashSet::new();
        let mut safe_turf_exit_elements = HashSet::new();
        if !crate::engine::rustdream_disabled("movable_bulk_fast") {
            for &path in SAFE_MOVABLE_SIGNAL_ELEMENTS {
                if let Some(c) = vm.class_paths.iter().position(|p| p == path)
                    && vm.destructor(c).is_none()
                {
                    safe_signal_elements.insert(c as u32);
                }
            }
            for &path in SAFE_TURF_EXIT_ELEMENTS {
                if let Some(c) = vm.class_paths.iter().position(|p| p == path)
                    && vm.destructor(c).is_none()
                {
                    safe_turf_exit_elements.insert(c as u32);
                }
            }
        }
        let expand_cleanable = !crate::engine::rustdream_disabled("movable_bulk_fast")
            && !crate::engine::rustdream_disabled("movable_bulk_expand");
        if expand_cleanable {
            for &path in &["/datum/element/connect_loc", "/datum/element/swabable"] {
                if let Some(c) = vm.class_paths.iter().position(|p| p == path)
                    && vm.destructor(c).is_none()
                {
                    safe_signal_elements.insert(c as u32);
                }
            }
        }
        let beauty_class = if expand_cleanable {
            vm.class_paths
                .iter()
                .position(|p| p == "/datum/element/beauty")
                .filter(|&c| vm.destructor(c).is_none())
                .map(|c| c as u32)
        } else {
            None
        };
        Self {
            excluded_classes,
            armor_classes,
            matrix_class,
            forbidden,
            listen_lookup: names(vm, "_listen_lookup"),
            signal_procs: names(vm, "_signal_procs"),
            safe_signal_elements,
            safe_turf_exit_elements,
            expand_cleanable,
            beauty_class,
            beauty_val: names(vm, "beauty"),
            beauty_counter: names(vm, "beauty_counter"),
            area_outdoors: names(vm, "outdoors"),
            area_totalbeauty: names(vm, "totalbeauty"),
            important_recursive_contents: names(vm, "important_recursive_contents"),
            area_sensitive_ids: vm.string_ids("recursive_contents_area_sensitive"),
            beauty_applied_ids: vm.string_ids("beauty_applied"),
            element_detach_ids: vm.string_ids("element_detach"),
            decal_detached_ids: vm.string_ids("turf_decal_detached"),
            datum_flags: names(vm, "datum_flags"),
            opacity: names(vm, "opacity"),
            smoothing_flags: names(vm, "smoothing_flags"),
            bound_width: names(vm, "bound_width"),
            bound_height: names(vm, "bound_height"),
            can_atmos_pass: names(vm, "can_atmos_pass"),
            density: names(vm, "density"),
            light_system: names(vm, "light_system"),
            light_range: names(vm, "light_range"),
            light_power: names(vm, "light_power"),
            broken: names(vm, "broken"),
            uprooted: names(vm, "uprooted"),
            harvested: names(vm, "harvested"),
            atom_integrity: names(vm, "atom_integrity"),
            max_integrity: names(vm, "max_integrity"),
            loc: names(vm, "loc"),
            armor: names(vm, "armor"),
            transform: names(vm, "transform"),
            overlays: names(vm, "overlays"),
            managed_overlays: names(vm, "managed_overlays"),
            status_traits: names(vm, "_status_traits"),
            smoothing_groups: names(vm, "smoothing_groups"),
            can_smooth_with: names(vm, "canSmoothWith"),
            burning_particles: names(vm, "burning_particles"),
            atom_exited_ids: vm.string_ids("atom_exited"),
            atom_abs_exited_ids: vm.string_ids("atom_abstract_exited"),
            area_exited_ids: vm.string_ids("area_exited"),
            turf_exited_safe: RefCell::new(HashMap::new()),
            area_exited_safe: RefCell::new(HashMap::new()),
        }
    }

    fn class_contract_ok(&self, vm: &Vm, class: u32) -> Result<bool, String> {
        let c = class as usize;
        let kind = vm.world.class_tags.get(c).copied().unwrap_or(0);
        if kind != 0x09 {
            return Err("class is not a /obj subtype".into());
        }
        if self.excluded_classes.get(c).copied().unwrap_or(false) {
            return Err("class is in an excluded /obj hierarchy".into());
        }
        if vm.destructor(c).is_some() {
            return Err("class defines or inherits a Del() override".into());
        }
        if let Some((owner, _)) = vm.class_method_with_owner(c, "Destroy") {
            let path = vm.class_paths.get(owner).map(String::as_str).unwrap_or("");
            if SAFE_DESTROY_BASES.contains(&path) {
                return Ok(false);
            }
            if self.expand_cleanable && SAFE_PLANET_CLEANABLE_DESTROY_BASES.contains(&path) {
                return Ok(true);
            }
            return Err(format!("Destroy() overridden on {path}"));
        }
        Ok(false)
    }

    fn class_defaults_eligible(&self, vm: &Vm, class: u32) -> bool {
        let default = |fields: &[u32]| {
            fields.iter().find_map(|&f| {
                class_default_value(&vm.world.class_defaults, &vm.world.class_tags, class, f)
            })
        };
        if default(&self.opacity).is_some_and(|v| v.truthy()) {
            return false;
        }
        if default(&self.smoothing_flags).is_some_and(|v| (v.as_f32() as u32) & 19 != 0) {
            return false;
        }
        if default(&self.light_system).is_some_and(|v| (v.as_f32() as i32) >= 2) {
            return false;
        }
        if default(&self.light_range).is_some_and(|v| v.truthy())
            && default(&self.light_power).is_some_and(|v| v.truthy())
        {
            return false;
        }
        true
    }

    fn turf_exited_safe(&self, vm: &Vm, class: u32) -> bool {
        if let Some(&cached) = self.turf_exited_safe.borrow().get(&class) {
            return cached;
        }
        let safe = match vm.class_method_with_owner(class as usize, "Exited") {
            None => true,
            Some((owner, _)) => vm.class_paths.get(owner).map(String::as_str) == Some("/atom"),
        };
        self.turf_exited_safe.borrow_mut().insert(class, safe);
        safe
    }

    fn area_exited_safe(&self, vm: &Vm, class: u32) -> bool {
        if let Some(&cached) = self.area_exited_safe.borrow().get(&class) {
            return cached;
        }
        let safe = match vm.class_method_with_owner(class as usize, "Exited") {
            None => true,
            Some((owner, _)) => vm.class_paths.get(owner).map(String::as_str) == Some("/area"),
        };
        self.area_exited_safe.borrow_mut().insert(class, safe);
        safe
    }

    fn has_turf_exit_listener(&self, vm: &Vm, tile_id: u32) -> bool {
        let lists = vm.lists();
        for &f in &self.listen_lookup {
            let Some(v) = vm.heap().get(tile_id, f) else {
                continue;
            };
            if v.tag == 0 {
                continue;
            }
            if v.tag != 0x28 || !lists.is_live(v.data) {
                return true;
            }
            let lid = v.data;
            let keys = lists.items(lid);
            for k in keys {
                if is_text_val(vm, k, &self.atom_abs_exited_ids, "atom_abstract_exited") {
                    return true;
                }
                if !is_text_val(vm, k, &self.atom_exited_ids, "atom_exited") {
                    continue;
                }
                if self.safe_turf_exit_elements.is_empty() {
                    return true;
                }
                let Some(lval) = lists.get(lid, k) else {
                    return true;
                };
                let safe = if lval.tag == 0x29 {
                    vm.heap()
                        .class_of(lval.data)
                        .is_some_and(|c| self.safe_turf_exit_elements.contains(&c))
                } else if lval.tag == 0x28 && lists.is_live(lval.data) && !lists.is_alist(lval.data) {
                    lists.with_positions(lval.data, |items| {
                        !items.is_empty()
                            && items.iter().all(|&item| {
                                item.tag == 0x29
                                    && vm
                                        .heap()
                                        .class_of(item.data)
                                        .is_some_and(|c| self.safe_turf_exit_elements.contains(&c))
                            })
                    })
                } else {
                    false
                };
                if !safe {
                    return true;
                }
            }
        }
        false
    }

    fn has_area_exit_listener(&self, vm: &Vm, area_id: u32) -> bool {
        let lists = vm.lists();
        for &f in &self.listen_lookup {
            let Some(v) = vm.heap().get(area_id, f) else {
                continue;
            };
            if v.tag == 0 {
                continue;
            }
            if v.tag != 0x28 || !lists.is_live(v.data) {
                return true;
            }
            let blocked = lists.with_positions(v.data, |keys| {
                keys.iter()
                    .any(|&k| is_text_val(vm, k, &self.area_exited_ids, "area_exited"))
            });
            if blocked {
                return true;
            }
        }
        false
    }

    fn get_any(&self, vm: &Vm, id: u32, fields: &[u32]) -> Option<Val> {
        fields.iter().find_map(|&f| vm.heap().get(id, f))
    }

    fn own_any(&self, vm: &Vm, id: u32, fields: &[u32]) -> Option<Val> {
        fields.iter().find_map(|&f| vm.heap().own(id, f))
    }

    fn safe_appearance_list(&self, vm: &Vm, list_id: u32) -> bool {
        let lists = vm.lists();
        if !lists.is_live(list_id) || lists.len(list_id) > 64 {
            return false;
        }
        lists.all_entries(list_id, |v| match v.tag {
            0x28 => false,
            0x29 => is_safe_appearance_obj(vm, v.data),
            _ => true,
        })
    }

    /// Validate that `_listen_lookup` contains only self-signals (`listener == id`),
    /// audited signal-only singleton elements, or `/datum/element/beauty` singletons
    /// whose `beauty_counter` entry is accounted for.
    #[allow(clippy::too_many_arguments)]
    fn extract_safe_signal_listeners(
        &self,
        vm: &Vm,
        id: u32,
        listen_field: u32,
        lv: Val,
        counts: &crate::runtime::refcount::RefCounts,
        out_listeners: &mut Vec<(u32, u32, u32)>,
        out_beauty: &mut Vec<(u32, u32, f32)>,
        self_listen_refs: &mut u32,
    ) -> bool {
        out_listeners.clear();
        out_beauty.clear();
        *self_listen_refs = 0;
        if self.safe_signal_elements.is_empty() {
            return false;
        }
        let lists = vm.lists();
        if lv.tag != 0x28 || !lists.is_live(lv.data) || lists.is_alist(lv.data) || counts.list(lv.data) != 1 {
            return false;
        }
        let lid = lv.data;
        let sig_keys = lists.items(lid);
        if sig_keys.is_empty() {
            return false;
        }
        for sig_key in sig_keys {
            if is_text_val(vm, sig_key, &self.decal_detached_ids, "turf_decal_detached") {
                return false;
            }
            let is_elem_detach =
                is_text_val(vm, sig_key, &self.element_detach_ids, "element_detach");
            if is_elem_detach && self.beauty_class.is_none() {
                return false;
            }
            let Some(lval) = lists.get(lid, sig_key) else {
                return false;
            };
            let mut listener_ids: smallvec::SmallVec<[u32; 4]> = smallvec::SmallVec::new();
            if lval.tag == 0x29 {
                listener_ids.push(lval.data);
            } else if lval.tag == 0x28 && lists.is_live(lval.data) && !lists.is_alist(lval.data) {
                if counts.list(lval.data) != 1 {
                    return false;
                }
                for v in lists.items(lval.data) {
                    if v.tag != 0x29 {
                        return false;
                    }
                    listener_ids.push(v.data);
                }
            } else {
                return false;
            }
            for listener_id in listener_ids {
                if listener_id == id {
                    if is_elem_detach {
                        return false;
                    }
                    *self_listen_refs += 1;
                    continue;
                }
                let Some(lclass) = vm.heap().class_of(listener_id) else {
                    return false;
                };
                let is_beauty = self.beauty_class == Some(lclass);
                if is_elem_detach {
                    if !is_beauty {
                        return false;
                    }
                } else if !is_beauty && !self.safe_signal_elements.contains(&lclass) {
                    return false;
                }
                let Some((lsp_field, spv)) = self.signal_procs.iter().find_map(|&f| {
                    let v = vm.heap().get(listener_id, f)?;
                    (v.tag != 0).then_some((f, v))
                }) else {
                    return false;
                };
                if spv.tag != 0x28 || !lists.is_live(spv.data) {
                    return false;
                }
                let lsp_id = spv.data;
                let Some(tp_val) = lists.get(lsp_id, Val::object(id)) else {
                    return false;
                };
                if tp_val.tag != 0x28 || !lists.is_live(tp_val.data) || lists.is_alist(tp_val.data) {
                    return false;
                }
                // Every signal the listener thinks it has on `id` must be in `id._listen_lookup`.
                let all_in_lookup = lists
                    .items(tp_val.data)
                    .into_iter()
                    .all(|k| lists.get(lid, k).is_some());
                if !all_in_lookup {
                    return false;
                }
                if is_beauty && !out_beauty.iter().any(|&(bid, _, _)| bid == listener_id) {
                    let Some(bcv) = self.get_any(vm, listener_id, &self.beauty_counter) else {
                        return false;
                    };
                    if bcv.tag != 0x28 || !lists.is_live(bcv.data) || lists.is_alist(bcv.data) {
                        return false;
                    }
                    let Some(cnt_val) = lists.get(bcv.data, Val::object(id)) else {
                        return false;
                    };
                    if cnt_val.tag != 0x2a || !cnt_val.as_f32().is_finite() {
                        return false;
                    }
                    let bval = self
                        .get_any(vm, listener_id, &self.beauty_val)
                        .filter(|v| v.tag == 0x2a && v.as_f32().is_finite())
                        .map_or(0.0, |v| v.as_f32());
                    out_beauty.push((listener_id, bcv.data, bval * cnt_val.as_f32()));
                }
                let entry = (listener_id, lsp_field, lsp_id);
                if !out_listeners.contains(&entry) {
                    out_listeners.push(entry);
                }
            }
        }
        let _ = listen_field;
        !out_listeners.is_empty() || *self_listen_refs > 0
    }

    /// Validate that `important_recursive_contents` contains ONLY self area-sensitivity
    /// (`list("recursive_contents_area_sensitive" = list(id))`) with private lists.
    fn extract_safe_self_irc(
        &self,
        vm: &Vm,
        id: u32,
        iv: Val,
        counts: &crate::runtime::refcount::RefCounts,
    ) -> bool {
        if self.beauty_class.is_none() {
            return false;
        }
        let lists = vm.lists();
        if iv.tag != 0x28
            || !lists.is_live(iv.data)
            || lists.is_alist(iv.data)
            || counts.list(iv.data) != 1
        {
            return false;
        }
        let keys = lists.items(iv.data);
        if keys.len() != 1
            || !is_text_val(
                vm,
                keys[0],
                &self.area_sensitive_ids,
                "recursive_contents_area_sensitive",
            )
        {
            return false;
        }
        let Some(inner) = lists.get(iv.data, keys[0]) else {
            return false;
        };
        if inner.tag != 0x28
            || !lists.is_live(inner.data)
            || lists.is_alist(inner.data)
            || counts.list(inner.data) != 1
        {
            return false;
        }
        lists.with_positions(inner.data, |items| {
            items.len() == 1 && items[0] == Val::object(id)
        })
    }

    fn has_beauty_applied_trait(&self, vm: &Vm, st_list: u32) -> bool {
        let lists = vm.lists();
        lists.with_positions(st_list, |keys| {
            keys.iter()
                .any(|&k| is_text_val(vm, k, &self.beauty_applied_ids, "beauty_applied"))
        })
    }

    /// Validate that `_signal_procs` contains ONLY self-registrations (`target == id`)
    /// and/or, when `expand_cleanable` is enabled, `connect_loc` registrations onto the
    /// object's own retiring turf (`target == tile_id`), with private scalar-only lists.
    #[allow(clippy::too_many_arguments)]
    fn extract_safe_sigprocs(
        &self,
        vm: &Vm,
        id: u32,
        tile_id: u32,
        sv: Val,
        counts: &crate::runtime::refcount::RefCounts,
        out_tile_sigs: &mut Vec<(u32, u32, Val)>,
        self_sigproc_refs: &mut u32,
        tile_listen_refs: &mut u32,
    ) -> bool {
        out_tile_sigs.clear();
        *self_sigproc_refs = 0;
        *tile_listen_refs = 0;
        if self.safe_signal_elements.is_empty() {
            return false;
        }
        let lists = vm.lists();
        if sv.tag != 0x28 || !lists.is_live(sv.data) || lists.is_alist(sv.data) || counts.list(sv.data) != 1 {
            return false;
        }
        let sp_id = sv.data;
        let targets = lists.items(sp_id);
        if targets.is_empty() {
            return false;
        }
        for target in targets {
            let Some(tp_val) = lists.get(sp_id, target) else {
                return false;
            };
            if tp_val.tag != 0x28
                || !lists.is_live(tp_val.data)
                || lists.is_alist(tp_val.data)
                || counts.list(tp_val.data) != 1
            {
                return false;
            }
            if !lists.all_entries(tp_val.data, |e| !matches!(e.tag, 0x28 | 0x29)) {
                return false;
            }
            if target == Val::object(id) {
                *self_sigproc_refs += 1;
            } else if self.expand_cleanable && target == Val::object(tile_id) {
                let Some((tile_ll_field, tlv)) = self.listen_lookup.iter().find_map(|&f| {
                    let v = vm.heap().get(tile_id, f)?;
                    (v.tag != 0).then_some((f, v))
                }) else {
                    return false;
                };
                if tlv.tag != 0x28 || !lists.is_live(tlv.data) || lists.is_alist(tlv.data) {
                    return false;
                }
                let sig_keys = lists.items(tp_val.data);
                if sig_keys.is_empty() {
                    return false;
                }
                for sig in sig_keys {
                    let Some(lval) = lists.get(tlv.data, sig) else {
                        return false;
                    };
                    if lval == Val::object(id) {
                        *tile_listen_refs += 1;
                    } else if lval.tag == 0x28
                        && lists.is_live(lval.data)
                        && !lists.is_alist(lval.data)
                        && counts.list(lval.data) == 1
                    {
                        let matches = lists.with_positions(lval.data, |items| {
                            items.iter().filter(|&&x| x == Val::object(id)).count() as u32
                        });
                        if matches == 0 {
                            return false;
                        }
                        *tile_listen_refs += matches;
                    } else {
                        return false;
                    }
                    out_tile_sigs.push((tile_id, tile_ll_field, sig));
                }
            } else {
                return false;
            }
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn instance_eligible(
        &self,
        vm: &Vm,
        tile_id: u32,
        id: u32,
        counts: &crate::runtime::refcount::RefCounts,
        roots: &HashSet<u64>,
        range_members: &HashSet<u32>,
        walk_refs: &HashSet<u32>,
        filter_owners: &HashSet<u32>,
        own: &mut Vec<(u32, Val)>,
        safe_listeners: &mut Vec<(u32, u32, u32)>,
        safe_beauty: &mut Vec<(u32, u32, f32)>,
        safe_tile_sigs: &mut Vec<(u32, u32, Val)>,
        listen_field_out: &mut Option<u32>,
        sigproc_field_out: &mut Option<u32>,
        irc_field_out: &mut Option<u32>,
        beauty_applied_out: &mut bool,
    ) -> bool {
        safe_listeners.clear();
        safe_beauty.clear();
        safe_tile_sigs.clear();
        *listen_field_out = None;
        *sigproc_field_out = None;
        *irc_field_out = None;
        *beauty_applied_out = false;
        let mut self_listen_refs = 0u32;
        let mut self_sigproc_refs = 0u32;
        let mut tile_listen_refs = 0u32;
        let mut self_irc_refs = 0u32;
        let obj_refs = counts.object(id);
        let allow_signal_detach = !self.safe_signal_elements.is_empty();
        if obj_refs == 0 || (!allow_signal_detach && obj_refs != 1) {
            return false;
        }
        if roots.contains(&Vm::root_key(Val::object(id)))
            || range_members.contains(&id)
            || walk_refs.contains(&id)
            || filter_owners.contains(&id)
        {
            return false;
        }
        if vm.has_gc_tag(id)
            || vm.world.animations.has_steps(id)
            || vm.world.dir_set.has_attached_images(id)
        {
            return false;
        }
        {
            let contents = vm.world.contents.borrow();
            if !contents.get(id).is_empty()
                || contents.has_extra_locs(id)
                || contents.contents_view(id).is_some()
                || contents.vis.contents_list(id).is_some()
                || contents.vis.locs_list(id).is_some()
            {
                return false;
            }
        }
        // Effective attributes (including class defaults).
        if self
            .get_any(vm, id, &self.datum_flags)
            .is_some_and(|v| (v.as_f32() as u32) & 6 != 0)
        {
            // DF_VAR_EDITED (2) | DF_ISPROCESSING (4)
            return false;
        }
        if self.get_any(vm, id, &self.opacity).is_some_and(|v| v.truthy()) {
            return false;
        }
        if self
            .get_any(vm, id, &self.smoothing_flags)
            .is_some_and(|v| (v.as_f32() as u32) & 19 != 0)
        {
            // USES_SMOOTHING | SMOOTH_QUEUED
            return false;
        }
        if self
            .get_any(vm, id, &self.bound_width)
            .is_some_and(|v| v.tag == 0x2a && v.as_f32() > 32.0)
            || self
                .get_any(vm, id, &self.bound_height)
                .is_some_and(|v| v.tag == 0x2a && v.as_f32() > 32.0)
        {
            return false;
        }
        let atmos = self
            .get_any(vm, id, &self.can_atmos_pass)
            .filter(|v| v.tag == 0x2a)
            .map_or(1, |v| v.as_f32() as i32);
        let dense = self.get_any(vm, id, &self.density).is_some_and(|v| v.truthy());
        if atmos == 0 || atmos == -1 || (atmos == -2 && dense) {
            // ATMOS_PASS_NO (0), ATMOS_PASS_PROC (-1), or ATMOS_PASS_DENSITY (-2) while dense.
            return false;
        }
        if self.get_any(vm, id, &self.broken).is_some_and(|v| v.truthy())
            || self.get_any(vm, id, &self.uprooted).is_some_and(|v| v.truthy())
            || self.get_any(vm, id, &self.harvested).is_some_and(|v| v.truthy())
        {
            return false;
        }
        if let Some(cur_int) = self.own_any(vm, id, &self.atom_integrity) {
            let max_int = self.get_any(vm, id, &self.max_integrity);
            if Some(cur_int) != max_int {
                return false;
            }
        }
        own.clear();
        vm.heap().own_fields(id, own);
        let lists = vm.lists();
        for &(f, v) in own.iter() {
            if self.forbidden.contains(&f) {
                if v.truthy() && (v.tag != 0x28 || lists.len(v.data) != 0) {
                    if allow_signal_detach
                        && self.listen_lookup.contains(&f)
                        && listen_field_out.is_none()
                        && self.extract_safe_signal_listeners(
                            vm,
                            id,
                            f,
                            v,
                            counts,
                            safe_listeners,
                            safe_beauty,
                            &mut self_listen_refs,
                        )
                    {
                        *listen_field_out = Some(f);
                        continue;
                    }
                    if allow_signal_detach
                        && self.signal_procs.contains(&f)
                        && sigproc_field_out.is_none()
                        && self.extract_safe_sigprocs(
                            vm,
                            id,
                            tile_id,
                            v,
                            counts,
                            safe_tile_sigs,
                            &mut self_sigproc_refs,
                            &mut tile_listen_refs,
                        )
                    {
                        *sigproc_field_out = Some(f);
                        continue;
                    }
                    if allow_signal_detach
                        && self.important_recursive_contents.contains(&f)
                        && irc_field_out.is_none()
                        && self.extract_safe_self_irc(vm, id, v, counts)
                    {
                        *irc_field_out = Some(f);
                        self_irc_refs = 1;
                        continue;
                    }
                    return false;
                }
                continue;
            }
            if self.burning_particles.contains(&f) && v.tag == 0x29 {
                return false;
            }
            match v.tag {
                0x29 => {
                    if self.loc.contains(&f) {
                        if v.data != tile_id {
                            return false;
                        }
                    } else if self.armor.contains(&f) {
                        let Some(ac) = vm.heap().class_of(v.data) else {
                            return false;
                        };
                        if !self.armor_classes.get(ac as usize).copied().unwrap_or(false)
                            || (counts.object(v.data) <= 1 && !vm.has_gc_tag(v.data))
                        {
                            return false;
                        }
                    } else if self.transform.contains(&f) {
                        if !is_plain_matrix(vm, self.matrix_class, v.data) {
                            return false;
                        }
                    } else if self.managed_overlays.contains(&f) {
                        if !is_safe_appearance_obj(vm, v.data) {
                            return false;
                        }
                    } else {
                        return false;
                    }
                }
                0x28 => {
                    if !lists.is_live(v.data) {
                        return false;
                    }
                    if self.overlays.contains(&f) || self.managed_overlays.contains(&f) {
                        if !self.safe_appearance_list(vm, v.data) {
                            return false;
                        }
                    } else if self.status_traits.contains(&f) {
                        if !safe_status_traits(vm, v.data) {
                            return false;
                        }
                        if self.has_beauty_applied_trait(vm, v.data) {
                            *beauty_applied_out = true;
                        }
                    } else if self.smoothing_groups.contains(&f) || self.can_smooth_with.contains(&f)
                    {
                        if !lists.all_entries(v.data, |e| !matches!(e.tag, 0x28 | 0x29)) {
                            return false;
                        }
                    } else if lists.len(v.data) > 32
                        || !lists.all_entries(v.data, |e| !matches!(e.tag, 0x28 | 0x29))
                    {
                        return false;
                    }
                }
                _ => {}
            }
        }
        // Self-signal consistency: if `_listen_lookup` has self-refs, `_signal_procs`
        // must be present (and vice versa).
        if (self_listen_refs > 0) != (self_sigproc_refs > 0) {
            return false;
        }
        // Sole reference check: 1 from tile.contents + 1 from each audited singleton
        // element's `_signal_procs` + 1 from each beauty element's `beauty_counter`
        // + refs from `tile_id._listen_lookup` (connect_loc) + internal self-refs
        // in `_listen_lookup`, `_signal_procs`, and `important_recursive_contents`.
        let expected_refs = 1
            + safe_listeners.len() as u32
            + safe_beauty.len() as u32
            + tile_listen_refs
            + self_listen_refs
            + self_sigproc_refs
            + self_irc_refs;
        if obj_refs != expected_refs {
            return false;
        }
        true
    }
}

#[derive(Default)]
pub(crate) struct Registry {
    certified: HashSet<u32>,
    planet_only: HashSet<u32>,
    rejected: HashSet<u32>,
    schema: Option<MovableSchema>,
}

impl Registry {
    fn ensure_schema(&mut self, vm: &Vm) -> &MovableSchema {
        self.schema.get_or_insert_with(|| MovableSchema::new(vm))
    }
}

fn lua_state_started(vm: &Vm) -> bool {
    if global(vm, "lua_state_started").is_some_and(|v| v.truthy()) {
        return true;
    }
    if let Some(glob) = global(vm, "GLOB")
        && vm
            .field_by_name(glob, "lua_state_started")
            .is_some_and(|v| v.truthy())
    {
        return true;
    }
    false
}

fn list_text(vm: &Vm, v: Val) -> Option<String> {
    (v.tag == 0x06).then(|| vm.string_of(v.data))
}

fn lookup_key(vm: &Vm, list_id: u32, name: &str) -> Option<Val> {
    let lists = vm.lists();
    for id in vm.string_ids(name) {
        if let Some(v) = lists.get(list_id, Val { tag: 0x06, data: id }) {
            return Some(v);
        }
    }
    let dyn_id = vm.alloc_name(name);
    lists.get(list_id, Val { tag: 0x06, data: dyn_id })
}

pub(crate) fn validate_probe_report(vm: &Vm, report: Val, is_ctor: bool) -> Result<(), String> {
    validate_probe_report_inner(vm, report, is_ctor, false, false, false, false)
}

fn validate_probe_report_inner(
    vm: &Vm,
    report: Val,
    is_ctor: bool,
    allow_safe_signals: bool,
    allow_beauty: bool,
    allow_connect_loc: bool,
    allow_expand_elements: bool,
) -> Result<(), String> {
    let kind = if is_ctor { "ctor" } else { "dtor" };
    if report.tag != 0x28 || !vm.lists().is_live(report.data) {
        return Err(format!("missing {kind}_probe report"));
    }
    let Some(other) = lookup_key(vm, report.data, "other") else {
        return Err(format!("{kind}_probe missing 'other' list"));
    };
    if other.tag != 0x28 || !vm.lists().is_live(other.data) {
        return Err(format!("{kind}_probe 'other' is not a list"));
    }
    let lists = vm.lists();
    for entry in lists.items(other.data) {
        if entry.tag != 0x28 || !lists.is_live(entry.data) {
            return Err(format!("malformed {kind}_probe event"));
        }
        let items = lists.items(entry.data);
        if items.len() != 4 {
            return Err(format!("malformed {kind}_probe event length"));
        }
        let target = list_text(vm, items[0]).unwrap_or_default();
        let member = list_text(vm, items[1]).unwrap_or_default();
        let site = list_text(vm, items[2]).unwrap_or_default();
        let line = items[3].as_f32() as i64;
        if target == "/list (new)" {
            continue;
        }
        if is_ctor {
            if target == "/mutable_appearance"
                || target.starts_with("/mutable_appearance/")
                || target == "/image"
                || target == "/matrix"
            {
                continue;
            }
            if target == "/datum/armor" {
                continue;
            }
            if target == "/list"
                && matches!(
                    site.as_str(),
                    "/proc/getArmor"
                        | "/proc/get_armor_by_type"
                        | "/proc/string_list"
                        | "/proc/bitflag_list"
                        | "/proc/_bitflag_list"
                        | "/atom/proc/add_overlay"
                        | "/atom/proc/cut_overlay"
                        | "/atom/proc/cut_overlays"
                        | "/atom/proc/copy_overlays"
                )
            {
                continue;
            }
            if allow_safe_signals
                && ((SAFE_MOVABLE_SIGNAL_ELEMENTS.contains(&target.as_str())
                    && member == "_signal_procs")
                    || (target == "/list"
                        && matches!(
                            site.as_str(),
                            "/datum/proc/RegisterSignal" | "/datum/proc/RegisterSignals"
                        )))
            {
                continue;
            }
            if allow_beauty
                && ((target == "/datum/element/beauty"
                    && matches!(member.as_str(), "_signal_procs" | "beauty_counter" | "beauty"))
                    || (target == "/list" && site == "/datum/element/beauty/Attach"))
            {
                continue;
            }
            if allow_connect_loc
                && ((target == "/datum/element/connect_loc"
                    && matches!(member.as_str(), "_signal_procs" | "connections"))
                    || (target.starts_with("/turf/") && member == "_listen_lookup"))
            {
                continue;
            }
            if allow_expand_elements
                && ((target == "/datum/element/contextual_screentip_tools"
                    && member == "tool_behaviors")
                    || (target == "/datum/element/swabable"
                        && matches!(
                            member.as_str(),
                            "_signal_procs"
                                | "cell_line_define"
                                | "virus_define"
                                | "cell_line_amount"
                                | "virus_chance"
                        )))
            {
                continue;
            }
        }
        if !is_ctor {
            if target == "/list"
                && member == "list"
                && matches!(
                    site.as_str(),
                    "/atom/Destroy" | "/obj/Destroy" | "/atom/movable/Destroy"
                )
            {
                continue;
            }
            if allow_safe_signals
                && ((SAFE_MOVABLE_SIGNAL_ELEMENTS.contains(&target.as_str())
                    && member == "_signal_procs")
                    || (target == "/list"
                        && matches!(
                            site.as_str(),
                            "/datum/proc/UnregisterSignal"
                                | "/datum/proc/_clear_signal_refs"
                                | "/proc/rd_clear_signal_refs"
                        )))
            {
                continue;
            }
            if allow_beauty
                && ((target == "/datum/element/beauty"
                    && matches!(member.as_str(), "_signal_procs" | "beauty_counter"))
                    || (target == "/list"
                        && matches!(
                            site.as_str(),
                            "/datum/element/beauty/Detach"
                                | "/atom/movable/proc/lose_area_sensitivity"
                        )))
            {
                continue;
            }
            if allow_connect_loc
                && ((target == "/datum/element/connect_loc" && member == "_signal_procs")
                    || (target.starts_with("/turf/") && member == "_listen_lookup"))
            {
                continue;
            }
            if allow_expand_elements
                && target == "/datum/element/swabable"
                && member == "_signal_procs"
            {
                continue;
            }
            // /obj/Destroy unconditionally runs STOP_PROCESSING(SSobj, src)
            // (SSobj.processing -= src; SSobj.currentrun -= src). Because the
            // ctor probe forbids touching SSobj and instance_eligible requires
            // counts.object(id) == 1 and (datum_flags & DF_ISPROCESSING) == 0,
            // neither list can contain an eligible instance, so both removals
            // are guaranteed no-ops.
            if site == "/obj/Destroy"
                && target == "/datum/controller/subsystem/processing/obj"
                && matches!(member.as_str(), "processing" | "currentrun")
            {
                continue;
            }
        }
        return Err(format!(
            "{kind} external write: {target}.{member} at {site}:{line}"
        ));
    }
    Ok(())
}

/// `rd_movable_unload_certify(path, claim)`
/// Validates class contract + constructor/destructor write-barrier probes.
/// Returns 1 on certification, or an explanatory reason string on refusal.
pub(super) fn certify(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let class = api::arg_class(cx, args, 0)?;
    let claim = args.get(1).copied().unwrap_or_else(Val::null);
    if claim.tag != 0x28 || !cx.vm.lists().is_live(claim.data) {
        return Err("claim must be an associative list".into());
    }
    let vm = cx.vm;
    let mut reg = vm.engine.bands.movables.borrow_mut();
    let contract_res = {
        let schema = reg.ensure_schema(vm);
        schema.class_contract_ok(vm, class)
    };
    let verdict: Result<bool, String> = contract_res.and_then(|planet_only| {
        let evidence = lookup_key(vm, claim.data, "evidence")
            .and_then(|v| list_text(vm, v))
            .unwrap_or_default();
        if evidence != "probe" {
            return Err(format!("unsupported movable unload evidence '{evidence}'"));
        }
        let ctor = lookup_key(vm, claim.data, "ctor_probe").unwrap_or_else(Val::null);
        let dtor = lookup_key(vm, claim.data, "dtor_probe").unwrap_or_else(Val::null);
        let allow_safe_signals = !crate::engine::rustdream_disabled("movable_bulk_fast")
            && lookup_key(vm, claim.data, "allow_safe_signals").is_some_and(|v| v.truthy());
        let allow_expand_elements = allow_safe_signals
            && !crate::engine::rustdream_disabled("movable_bulk_expand");
        let allow_beauty = allow_expand_elements
            && lookup_key(vm, claim.data, "allow_beauty").is_some_and(|v| v.truthy());
        let allow_connect_loc = allow_expand_elements
            && lookup_key(vm, claim.data, "allow_connect_loc").is_some_and(|v| v.truthy());
        validate_probe_report_inner(
            vm,
            ctor,
            true,
            allow_safe_signals,
            allow_beauty,
            allow_connect_loc,
            allow_expand_elements,
        )?;
        validate_probe_report_inner(
            vm,
            dtor,
            false,
            allow_safe_signals,
            allow_beauty,
            allow_connect_loc,
            allow_expand_elements,
        )?;
        Ok(planet_only)
    });
    match verdict {
        Ok(planet_only) => {
            reg.rejected.remove(&class);
            reg.certified.insert(class);
            if planet_only {
                reg.planet_only.insert(class);
            } else {
                reg.planet_only.remove(&class);
            }
            Ok(BridgeOut::Value(Val::num(1.)))
        }
        Err(reason) => {
            reg.certified.remove(&class);
            reg.planet_only.remove(&class);
            reg.rejected.insert(class);
            Ok(BridgeOut::Value(api::make_text(cx, &reason)))
        }
    }
}

/// `rd_region_movable_candidates(z, x, y, w, h)`
/// Returns distinct uncertified, unrejected `/obj` class paths present in `rect`
/// that pass static class checks and are ready to be probed.
pub(super) fn candidates(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let r = rect(cx, args)?;
    let vm = cx.vm;
    let map = tiles(cx)?;
    let occupied = map.occupied_tiles_in(r);
    if occupied.is_empty() {
        return Ok(BridgeOut::Value(api::make_list(cx, &[])));
    }
    let mut reg = vm.engine.bands.movables.borrow_mut();
    let Registry {
        certified,
        rejected,
        schema,
        ..
    } = &mut *reg;
    let schema = schema.get_or_insert_with(|| MovableSchema::new(vm));
    let contents = vm.world.contents.borrow();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for tile in occupied {
        for &id in contents.get(tile) {
            let Some(class) = vm.heap().class_of(id) else {
                continue;
            };
            if certified.contains(&class) || rejected.contains(&class) || !seen.insert(class) {
                continue;
            }
            if schema.class_contract_ok(vm, class).is_ok()
                && schema.class_defaults_eligible(vm, class)
            {
                out.push(Val {
                    tag: 0x09,
                    data: class,
                });
            }
        }
    }
    Ok(BridgeOut::Value(api::make_list(cx, &out)))
}

/// `rd_region_bulk_delete_movables(z, x, y, w, h[, budget_us[, allow_cleanable]])`
/// Natively deletes certified, unmodified, sole-referenced `/obj` instances in
/// `rect` in bounded row-monotonic slices without touching `SSgarbage`.
pub(super) fn bulk_delete(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let r = rect(cx, args)?;
    let budget = if args.len() > 5 {
        let us = u64::try_from(api::arg_int(cx, args, 5)?)
            .map_err(|_| "negative movable delete budget")?;
        (us > 0).then(|| std::time::Duration::from_micros(us))
    } else {
        None
    };
    let allow_cleanable = args.get(6).is_some_and(|v| v.truthy());
    let start = Instant::now();
    let vm = cx.vm;
    let map = tiles(cx)?;
    let done_empty = |cx: &BridgeCx, next_y: u16| {
        Ok(BridgeOut::Value(api::make_assoc(
            cx,
            &[
                ("deleted", Val::num(0.)),
                ("skipped", Val::num(0.)),
                ("done", Val::num(1.)),
                ("next_y", Val::num(next_y as f32)),
            ],
        )))
    };
    if lua_state_started(vm) {
        return done_empty(cx, r.y + r.h);
    }
    if vm.engine.bands.movables.borrow().certified.is_empty() {
        return done_empty(cx, r.y + r.h);
    }
    let fast_bulk = !crate::engine::rustdream_disabled("movable_bulk_fast");
    let chunk_rows: u16 = if fast_bulk { 16 } else { r.h.max(1) };

    struct BulkEnv {
        roots: HashSet<u64>,
        range_members: HashSet<u32>,
        walk_refs: HashSet<u32>,
        filter_owners: HashSet<u32>,
        screen_items: Option<HashSet<u32>>,
    }
    let mut env: Option<BulkEnv> = None;
    let mut area_clean_cache: HashMap<u32, bool> = HashMap::new();
    let mut deleted = 0usize;
    let mut skipped = 0usize;
    let mut done = true;
    let mut next_y = r.y + r.h;
    let mut rows_done = 0usize;
    let mut chunks_done = 0usize;
    let mut slice_delete: Vec<(u32, Option<u32>, Option<u32>, Option<u32>)> = Vec::new();
    let mut remove_from_sigprocs: HashMap<(u32, u32, u32), Vec<Val>> = HashMap::new();
    let mut remove_from_beauty_counter: HashMap<u32, Vec<Val>> = HashMap::new();
    let mut remove_from_tile_listen: HashMap<(u32, u32), Vec<(Val, Val)>> = HashMap::new();
    let mut area_beauty_delta: HashMap<u32, f32> = HashMap::new();
    let mut area_outdoors_cache: HashMap<u32, bool> = HashMap::new();
    let mut own = Vec::new();
    let mut safe_listeners: Vec<(u32, u32, u32)> = Vec::new();
    let mut safe_beauty: Vec<(u32, u32, f32)> = Vec::new();
    let mut safe_tile_sigs: Vec<(u32, u32, Val)> = Vec::new();
    let mut by_row: BTreeMap<u16, Vec<u32>> = BTreeMap::new();
    let inc_sync = !crate::engine::rustdream_disabled("cleanup_inc_sync");
    let totalbeauty_fields = names(vm, "totalbeauty");

    let flush_batch = |slice_delete: &mut Vec<(u32, Option<u32>, Option<u32>, Option<u32>)>,
                       remove_from_sigprocs: &mut HashMap<(u32, u32, u32), Vec<Val>>,
                       remove_from_beauty_counter: &mut HashMap<u32, Vec<Val>>,
                       remove_from_tile_listen: &mut HashMap<(u32, u32), Vec<(Val, Val)>>,
                       area_beauty_delta: &mut HashMap<u32, f32>,
                       screen_items: Option<&HashSet<u32>>,
                       deleted: &mut usize| {
        if slice_delete.is_empty() {
            return;
        }
        // Detach safe external singleton listeners BEFORE tombstoning the movables so
        // `lists.key(Val::object(id))` still observes each object's live class rank.
        if !remove_from_sigprocs.is_empty() {
            let lists = vm.lists();
            let mut listener_updates: Vec<(u32, u32, u32, Vec<(u32, Val)>)> = Vec::new();
            for ((listener_id, lsp_field, lsp_id), obj_vals) in remove_from_sigprocs.drain() {
                if !lists.is_live(lsp_id) {
                    continue;
                }
                if inc_sync {
                    let (ok, removed) = lists.scrub_signal_procs_keys(lsp_id, &obj_vals);
                    if ok && !removed.is_empty() {
                        listener_updates.push((listener_id, lsp_field, lsp_id, removed));
                    }
                } else if lists.is_alist(lsp_id) {
                    for ov in obj_vals {
                        lists.remove_key(lsp_id, ov);
                    }
                } else {
                    lists.subtract_items(lsp_id, &obj_vals);
                }
            }
            if !listener_updates.is_empty() {
                let mut index = vm.engine.bands.cleanup.borrow_mut();
                for (listener_id, lsp_field, lsp_id, removed) in &listener_updates {
                    index.apply_scrubbed_listener_removals(
                        vm,
                        *listener_id,
                        *lsp_field,
                        *lsp_id,
                        removed,
                    );
                }
            }
        }
        if !remove_from_beauty_counter.is_empty() {
            let lists = vm.lists();
            for (bc_id, obj_vals) in remove_from_beauty_counter.drain() {
                if lists.is_live(bc_id) {
                    lists.subtract_items(bc_id, &obj_vals);
                }
            }
        }
        if !remove_from_tile_listen.is_empty() {
            let lists = vm.lists();
            for ((tile_id, tl_field), entries) in remove_from_tile_listen.drain() {
                let Some(tlv) = vm.heap().get(tile_id, tl_field) else {
                    continue;
                };
                if tlv.tag != 0x28 || !lists.is_live(tlv.data) {
                    continue;
                }
                let tl_id = tlv.data;
                for (sig, id_val) in entries {
                    let Some(lval) = lists.get(tl_id, sig) else {
                        continue;
                    };
                    if lval == id_val {
                        if lists.is_alist(tl_id) {
                            lists.remove_key(tl_id, sig);
                        } else {
                            lists.subtract_items(tl_id, &[sig]);
                        }
                    } else if lval.tag == 0x28 && lists.is_live(lval.data) && !lists.is_alist(lval.data) {
                        lists.subtract_items(lval.data, &[id_val]);
                        match lists.len(lval.data) {
                            0 => {
                                if lists.is_alist(tl_id) {
                                    lists.remove_key(tl_id, sig);
                                } else {
                                    lists.subtract_items(tl_id, &[sig]);
                                }
                            }
                            1 => {
                                if let Some(only) = lists.items(lval.data).into_iter().next() {
                                    lists.set(tl_id, sig, only);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                if lists.len(tl_id) == 0 {
                    vm.heap().set(tile_id, tl_field, Val::null());
                }
            }
        }
        if !area_beauty_delta.is_empty() {
            for (area_id, delta) in area_beauty_delta.drain() {
                if delta == 0.0 {
                    continue;
                }
                if let Some((f, cur)) = totalbeauty_fields
                    .iter()
                    .find_map(|&f| vm.heap().get(area_id, f).map(|v| (f, v)))
                {
                    let old = if cur.tag == 0x2a && cur.as_f32().is_finite() {
                        cur.as_f32()
                    } else {
                        0.0
                    };
                    vm.heap().set(area_id, f, Val::num(old - delta));
                }
            }
        }
        *deleted += slice_delete.len();
        for &(id, listen_field, sigproc_field, irc_field) in slice_delete.iter() {
            if let Some(f) = listen_field {
                vm.heap().set(id, f, Val::null());
            }
            if let Some(f) = sigproc_field {
                vm.heap().set(id, f, Val::null());
            }
            if let Some(f) = irc_field {
                vm.heap().set(id, f, Val::null());
            }
            if screen_items.is_none_or(|set| set.contains(&id)) {
                vm.remove_from_client_screens(cx.frame, id);
            }
            vm.retire_private_movable_views(id);
            if fast_bulk {
                vm.delete_simple_movable_bulk(cx.frame, id);
            } else {
                vm.delete_movable(cx.frame, id);
            }
        }
        slice_delete.clear();
    };

    let mut chunk_y = r.y;
    let end_y = r.y + r.h;
    'chunks: while chunk_y < end_y {
        if (rows_done > 0 || chunks_done > 0) && budget.is_some_and(|lim| start.elapsed() >= lim) {
            done = false;
            next_y = chunk_y;
            break;
        }
        let chunk_h = chunk_rows.min(end_y - chunk_y);
        let chunk = Rect {
            y: chunk_y,
            h: chunk_h,
            ..r
        };
        let occupied = map.occupied_tiles_in(chunk);
        by_row.clear();
        if !occupied.is_empty() {
            if fast_bulk {
                let reg = vm.engine.bands.movables.borrow();
                let contents = vm.world.contents.borrow();
                for tile_id in occupied {
                    let members = contents.get(tile_id);
                    if members.is_empty() {
                        continue;
                    }
                    let has_cert = members.iter().any(|&id| {
                        vm.heap()
                            .class_of(id)
                            .is_some_and(|c| reg.certified.contains(&c))
                    });
                    if has_cert {
                        let (_, y, _) = tile_xyz(tile_id);
                        by_row.entry(y).or_default().push(tile_id);
                    }
                }
            } else {
                for tile_id in occupied {
                    let (_, y, _) = tile_xyz(tile_id);
                    by_row.entry(y).or_default().push(tile_id);
                }
            }
        }
        if by_row.is_empty() {
            chunks_done += 1;
            chunk_y += chunk_h;
            continue;
        }
        if env.is_none() {
            let Ok(roots) = vm.active_and_transient_roots(cx.frame) else {
                return done_empty(cx, r.y + r.h);
            };
            let range_members: HashSet<u32> = vm.world.range_members.borrow().iter().copied().collect();
            let walk_refs: HashSet<u32> = {
                let walks = vm.lifecycle.walks.borrow();
                let mut set = HashSet::with_capacity(walks.len() * 2);
                for (&mover, walk) in walks.iter() {
                    set.insert(mover);
                    if walk.target.tag == 0x29 {
                        set.insert(walk.target.data);
                    }
                }
                set
            };
            let filter_owners = vm.world.filters.active_owners();
            let screen_items: Option<HashSet<u32>> = fast_bulk.then(|| {
                let mut set = HashSet::new();
                let clients = vm.vm_clients.borrow();
                if !clients.is_empty() {
                    let lists = cx.frame.lists();
                    for &client in clients.iter() {
                        if let Some(screen) = vm.field_by_name(Val::object(client), "screen")
                            && screen.tag == 0x28
                        {
                            lists.with_positions(screen.data, |items| {
                                for &v in items {
                                    if v.tag == 0x29 {
                                        set.insert(v.data);
                                    }
                                }
                            });
                        }
                    }
                }
                set
            });
            env = Some(BulkEnv {
                roots,
                range_members,
                walk_refs,
                filter_owners,
                screen_items,
            });
        }
        let env_ref = env.as_ref().unwrap();
        for (row_y, row_tiles) in std::mem::take(&mut by_row) {
            if rows_done > 0 && budget.is_some_and(|lim| start.elapsed() >= lim) {
                done = false;
                next_y = row_y;
                break 'chunks;
            }
            rows_done += 1;
            {
                let mut reg = vm.engine.bands.movables.borrow_mut();
                let Registry {
                    certified,
                    planet_only,
                    schema,
                    ..
                } = &mut *reg;
                let schema = schema.get_or_insert_with(|| MovableSchema::new(vm));
                for tile_id in row_tiles {
                    let members: smallvec::SmallVec<[u32; 4]> =
                        vm.world.contents.borrow().get(tile_id).iter().copied().collect();
                    if members.is_empty() {
                        continue;
                    }
                    let turf_ok = map
                        .class_of(tile_id)
                        .is_some_and(|tc| schema.turf_exited_safe(vm, tc))
                        && !schema.has_turf_exit_listener(vm, tile_id);
                    let area_id = map.area_of(tile_id);
                    let area_ok = if turf_ok {
                        match area_id {
                            Some(aid) => *area_clean_cache.entry(aid).or_insert_with(|| {
                                vm.heap()
                                    .class_of(aid)
                                    .is_some_and(|ac| schema.area_exited_safe(vm, ac))
                                    && !schema.has_area_exit_listener(vm, aid)
                            }),
                            None => false,
                        }
                    } else {
                        false
                    };
                    if !turf_ok || !area_ok {
                        skipped += members.len();
                        continue;
                    }
                    let aid = area_id.unwrap();
                    for id in members {
                        let Some(class) = vm.heap().class_of(id) else {
                            skipped += 1;
                            continue;
                        };
                        if !certified.contains(&class)
                            || (!allow_cleanable && planet_only.contains(&class))
                        {
                            skipped += 1;
                            continue;
                        }
                        let mut listen_field = None;
                        let mut sigproc_field = None;
                        let mut irc_field = None;
                        let mut beauty_applied = false;
                        let eligible = {
                            let counts = vm.world.ref_counts.borrow();
                            schema.instance_eligible(
                                vm,
                                tile_id,
                                id,
                                &counts,
                                &env_ref.roots,
                                &env_ref.range_members,
                                &env_ref.walk_refs,
                                &env_ref.filter_owners,
                                &mut own,
                                &mut safe_listeners,
                                &mut safe_beauty,
                                &mut safe_tile_sigs,
                                &mut listen_field,
                                &mut sigproc_field,
                                &mut irc_field,
                                &mut beauty_applied,
                            )
                        };
                        if !eligible || vm.vars_view_holds(id, &env_ref.roots) {
                            skipped += 1;
                            continue;
                        }
                        for &entry in &safe_listeners {
                            remove_from_sigprocs
                                .entry(entry)
                                .or_default()
                                .push(Val::object(id));
                        }
                        for &(t_id, tl_field, sig) in &safe_tile_sigs {
                            remove_from_tile_listen
                                .entry((t_id, tl_field))
                                .or_default()
                                .push((sig, Val::object(id)));
                        }
                        if !safe_beauty.is_empty() {
                            let outdoors = *area_outdoors_cache.entry(aid).or_insert_with(|| {
                                schema
                                    .get_any(vm, aid, &schema.area_outdoors)
                                    .is_some_and(|v| v.truthy())
                            });
                            for &(_, bc_id, delta) in &safe_beauty {
                                remove_from_beauty_counter
                                    .entry(bc_id)
                                    .or_default()
                                    .push(Val::object(id));
                                if !outdoors && beauty_applied && delta != 0.0 {
                                    *area_beauty_delta.entry(aid).or_insert(0.0) += delta;
                                }
                            }
                        }
                        slice_delete.push((id, listen_field, sigproc_field, irc_field));
                    }
                }
            }
            if fast_bulk && budget.is_some() && slice_delete.len() >= 256 {
                flush_batch(
                    &mut slice_delete,
                    &mut remove_from_sigprocs,
                    &mut remove_from_beauty_counter,
                    &mut remove_from_tile_listen,
                    &mut area_beauty_delta,
                    env_ref.screen_items.as_ref(),
                    &mut deleted,
                );
            }
        }
        chunks_done += 1;
        chunk_y += chunk_h;
    }
    let screen_items = env.as_ref().and_then(|e| e.screen_items.as_ref());
    flush_batch(
        &mut slice_delete,
        &mut remove_from_sigprocs,
        &mut remove_from_beauty_counter,
        &mut remove_from_tile_listen,
        &mut area_beauty_delta,
        screen_items,
        &mut deleted,
    );

    Ok(BridgeOut::Value(api::make_assoc(
        cx,
        &[
            ("deleted", Val::num(deleted as f32)),
            ("skipped", Val::num(skipped as f32)),
            ("done", Val::num(done as u8 as f32)),
            ("next_y", Val::num(next_y as f32)),
        ],
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn beauty_probe_whitelist_requires_opt_in() {
        crate::engine::lighting::with_lighting_fixture(1, |vm, _| {
            let make_report = |entries: &[(&str, &str, &str, i32)]| {
                let mut rows = Vec::with_capacity(entries.len());
                for &(target, member, site, line) in entries {
                    let row = vm.lists().create(
                        vec![
                            Val { tag: 0x06, data: vm.alloc_name(target) },
                            Val { tag: 0x06, data: vm.alloc_name(member) },
                            Val { tag: 0x06, data: vm.alloc_name(site) },
                            Val::num(line as f32),
                        ],
                        false,
                    );
                    rows.push(Val { tag: 0x28, data: row });
                }
                let other = vm.lists().create(rows, false);
                let report = vm.lists().create(vec![], false);
                vm.lists().set(
                    report,
                    Val { tag: 0x06, data: vm.alloc_name("other") },
                    Val { tag: 0x28, data: other },
                );
                Val { tag: 0x28, data: report }
            };

            let ctor_beauty = make_report(&[
                ("/datum/element/beauty", "beauty", "/datum/element/beauty/Attach", 21),
                ("/datum/element/beauty", "_signal_procs", "/datum/proc/RegisterSignal", 33),
                ("/list", "list", "/datum/proc/RegisterSignal", 33),
                ("/list", "list", "/datum/element/beauty/Attach", 37),
            ]);
            assert!(validate_probe_report_inner(vm, ctor_beauty, true, true, false, false, false).is_err());
            assert!(validate_probe_report_inner(vm, ctor_beauty, true, true, true, false, true).is_ok());

            let dtor_beauty = make_report(&[
                ("/datum/element/beauty", "_signal_procs", "/datum/proc/UnregisterSignal", 42),
                ("/list", "list", "/datum/element/beauty/Detach", 102),
                ("/list", "list", "/atom/movable/proc/lose_area_sensitivity", 1063),
                ("/list", "list", "/proc/rd_clear_signal_refs", 161),
            ]);
            assert!(validate_probe_report_inner(vm, dtor_beauty, false, true, false, false, false).is_err());
            assert!(validate_probe_report_inner(vm, dtor_beauty, false, true, true, false, true).is_ok());

            let ctor_connect = make_report(&[
                ("/datum/element/connect_loc", "connections", "/datum/element/connect_loc/Attach", 15),
                ("/datum/element/connect_loc", "_signal_procs", "/datum/proc/RegisterSignal", 17),
                ("/turf/open/floor/iron", "_listen_lookup", "/datum/proc/RegisterSignal", 36),
                ("/list", "list", "/datum/proc/RegisterSignal", 36),
            ]);
            assert!(validate_probe_report_inner(vm, ctor_connect, true, true, true, false, true).is_err());
            assert!(validate_probe_report_inner(vm, ctor_connect, true, true, true, true, true).is_ok());

            let dtor_connect = make_report(&[
                ("/datum/element/connect_loc", "_signal_procs", "/datum/proc/UnregisterSignal", 27),
                ("/turf/open/floor/iron", "_listen_lookup", "/datum/proc/_clear_signal_refs", 112),
                ("/list", "list", "/datum/proc/_clear_signal_refs", 112),
            ]);
            assert!(validate_probe_report_inner(vm, dtor_connect, false, true, true, false, true).is_err());
            assert!(validate_probe_report_inner(vm, dtor_connect, false, true, true, true, true).is_ok());

            let ctor_swab_tools = make_report(&[
                ("/datum/element/contextual_screentip_tools", "tool_behaviors", "/datum/element/contextual_screentip_tools/Attach", 16),
                ("/datum/element/swabable", "cell_line_define", "/datum/element/swabable/Attach", 26),
                ("/datum/element/swabable", "virus_define", "/datum/element/swabable/Attach", 27),
                ("/datum/element/swabable", "cell_line_amount", "/datum/element/swabable/Attach", 28),
                ("/datum/element/swabable", "virus_chance", "/datum/element/swabable/Attach", 29),
                ("/datum/element/swabable", "_signal_procs", "/datum/proc/RegisterSignal", 33),
            ]);
            assert!(validate_probe_report_inner(vm, ctor_swab_tools, true, true, false, false, false).is_err());
            assert!(validate_probe_report_inner(vm, ctor_swab_tools, true, true, false, false, true).is_ok());

            let dtor_swab = make_report(&[
                ("/datum/element/swabable", "_signal_procs", "/datum/proc/UnregisterSignal", 36),
            ]);
            assert!(validate_probe_report_inner(vm, dtor_swab, false, true, false, false, false).is_err());
            assert!(validate_probe_report_inner(vm, dtor_swab, false, true, false, false, true).is_ok());
        });
    }
}
