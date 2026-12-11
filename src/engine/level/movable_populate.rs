//! Certified native population of simple `/obj` movables during planet build.
//! Double-probes candidate classes via the write barrier to prove constructor
//! purity and exact post-Initialize field/overlay shape, then spawns unmodified
//! instances directly without entering DM `New`/`InitAtom`/`Initialize`.
use super::*;
use crate::engine::level::stack::Plane;
use crate::runtime::{APPEARANCE, MapMutation, set_loc};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

const EXCLUDED_ROOTS: &[&str] = &[
    "/obj/machinery",
    "/obj/effect/abstract",
    "/obj/docking_port",
    "/obj/structure/overmap",
    "/obj/item/organ",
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
    "custom_materials",
    "greyscale_config",
    "burning_particles",
];

const NO_RUINS: u32 = 1 << 4;
const TURF_BLOCKS_POPULATE_TERRAIN_FLORAFEATURES: u32 = 1 << 8;
const INITIALIZED_1: u32 = 1 << 5;
const INITIALIZATION_INNEW_REGULAR: i32 = 1;

fn names(vm: &Vm, name: &str) -> Vec<u32> {
    let ids = vm.string_ids(name);
    if ids.is_empty() {
        vec![vm.alloc_name(name)]
    } else {
        ids
    }
}

fn canonical_field(vm: &Vm, class: u32, name: &str) -> u32 {
    let ids = vm.string_ids(name);
    ids.iter()
        .copied()
        .find(|&f| class_default_value(&vm.world.class_defaults, &vm.world.class_tags, class, f).is_some())
        .or_else(|| ids.first().copied())
        .unwrap_or_else(|| vm.alloc_name(name))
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

fn is_text_val(vm: &Vm, v: Val, ids: &[u32], text: &str) -> bool {
    v.tag == 0x06
        && (ids.contains(&v.data)
            || (v.data as usize >= vm.strings.len() && vm.string_of(v.data) == text))
}

struct PopulateSchema {
    excluded_classes: Vec<bool>,
    armor_classes: Vec<bool>,
    special_turf_classes: Vec<bool>,
    forbidden: HashSet<u32>,
    flags_1: Vec<u32>,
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
    plane: Vec<u32>,
    icon_state: Vec<u32>,
    base_icon_state: Vec<u32>,
    overlays: Vec<u32>,
    managed_overlays: Vec<u32>,
    armor: Vec<u32>,
    smoothing_groups: Vec<u32>,
    can_smooth_with: Vec<u32>,
    loc: Vec<u32>,
    turf_flags: Vec<u32>,
    planet_river: Vec<u32>,
    generating_biome: Vec<u32>,
    listen_lookup: Vec<u32>,
    open_turf_types: Vec<u32>,
    post_init_sig_ids: Vec<u32>,
}

impl PopulateSchema {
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
        let special_turf_classes = crate::classes_under(
            vm.class_paths,
            &vm.world.class_parents,
            &["/turf/open/openspace", "/turf/open/water"],
        );
        Self {
            excluded_classes,
            armor_classes,
            special_turf_classes,
            forbidden,
            flags_1: names(vm, "flags_1"),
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
            plane: names(vm, "plane"),
            icon_state: names(vm, "icon_state"),
            base_icon_state: names(vm, "base_icon_state"),
            overlays: names(vm, "overlays"),
            managed_overlays: names(vm, "managed_overlays"),
            armor: names(vm, "armor"),
            smoothing_groups: names(vm, "smoothing_groups"),
            can_smooth_with: names(vm, "canSmoothWith"),
            loc: names(vm, "loc"),
            turf_flags: names(vm, "turf_flags"),
            planet_river: names(vm, "planet_river"),
            generating_biome: names(vm, "generating_biome"),
            listen_lookup: names(vm, "_listen_lookup"),
            open_turf_types: names(vm, "open_turf_types"),
            post_init_sig_ids: vm.string_ids("!atom_after_post_init"),
        }
    }

    #[inline]
    fn get_any(&self, vm: &Vm, id: u32, fields: &[u32]) -> Option<Val> {
        fields.iter().find_map(|&f| vm.heap().get(id, f))
    }

    #[inline]
    fn default_any(&self, vm: &Vm, class: u32, fields: &[u32]) -> Option<Val> {
        fields.iter().find_map(|&f| {
            class_default_value(&vm.world.class_defaults, &vm.world.class_tags, class, f)
        })
    }

    fn class_static_ok(&self, vm: &Vm, class: u32) -> Result<(), String> {
        let c = class as usize;
        if vm.world.class_tags.get(c).copied().unwrap_or(0) != 0x09 {
            return Err("class is not a /obj subtype".into());
        }
        if self.excluded_classes.get(c).copied().unwrap_or(false) {
            return Err("class is in an excluded /obj hierarchy".into());
        }
        if self.default_any(vm, class, &self.opacity).is_some_and(|v| v.truthy()) {
            return Err("class has opacity".into());
        }
        if self
            .default_any(vm, class, &self.smoothing_flags)
            .is_some_and(|v| (v.as_f32() as u32) & 19 != 0)
        {
            return Err("class uses smoothing".into());
        }
        if self
            .default_any(vm, class, &self.light_system)
            .is_some_and(|v| (v.as_f32() as i32) >= 2)
        {
            return Err("class uses overlay lighting".into());
        }
        if self.default_any(vm, class, &self.light_range).is_some_and(|v| v.truthy())
            && self.default_any(vm, class, &self.light_power).is_some_and(|v| v.truthy())
        {
            return Err("class emits light".into());
        }
        if self
            .default_any(vm, class, &self.bound_width)
            .is_some_and(|v| v.tag == 0x2a && v.as_f32() > 32.0)
            || self
                .default_any(vm, class, &self.bound_height)
                .is_some_and(|v| v.tag == 0x2a && v.as_f32() > 32.0)
        {
            return Err("class is multi-tile".into());
        }
        let atmos = self
            .default_any(vm, class, &self.can_atmos_pass)
            .filter(|v| v.tag == 0x2a)
            .map_or(1, |v| v.as_f32() as i32);
        let dense = self.default_any(vm, class, &self.density).is_some_and(|v| v.truthy());
        if atmos == 0 || atmos == -1 || (atmos == -2 && dense) {
            return Err("class affects atmos passability".into());
        }
        Ok(())
    }

    fn check_live_instance(&self, vm: &Vm, id: u32, class: u32) -> Result<u16, String> {
        if vm.heap().class_of(id) != Some(class) {
            return Err("probe instance has unexpected class or was deleted".into());
        }
        let Some(tile_id) = vm.heap().loc_of(id).filter(|&t| is_tile(t)) else {
            return Err("probe instance is not located on a turf".into());
        };
        if !self
            .get_any(vm, id, &self.flags_1)
            .is_some_and(|v| v.tag == 0x2a && (v.as_f32() as u32) & INITIALIZED_1 != 0)
        {
            return Err("probe instance is not initialized".into());
        }
        if self
            .get_any(vm, id, &self.datum_flags)
            .is_some_and(|v| (v.as_f32() as u32) & 6 != 0)
        {
            return Err("probe instance is processing or var-edited".into());
        }
        if vm.has_gc_tag(id)
            || vm.world.animations.has_steps(id)
            || vm.world.dir_set.has_attached_images(id)
        {
            return Err("probe instance has gc tag, animations, or attached images".into());
        }
        {
            let contents = vm.world.contents.borrow();
            if !contents.get(id).is_empty()
                || contents.has_extra_locs(id)
                || contents.contents_view(id).is_some()
                || contents.vis.contents_list(id).is_some()
                || contents.vis.locs_list(id).is_some()
            {
                return Err("probe instance has contents, extra_locs, or vis lists".into());
            }
        }
        if self.get_any(vm, id, &self.opacity).is_some_and(|v| v.truthy()) {
            return Err("probe instance set opacity".into());
        }
        if self
            .get_any(vm, id, &self.smoothing_flags)
            .is_some_and(|v| (v.as_f32() as u32) & 19 != 0)
        {
            return Err("probe instance enabled smoothing".into());
        }
        if self.get_any(vm, id, &self.light_range).is_some_and(|v| v.truthy())
            && self.get_any(vm, id, &self.light_power).is_some_and(|v| v.truthy())
        {
            return Err("probe instance enabled lighting".into());
        }
        if self
            .get_any(vm, id, &self.bound_width)
            .is_some_and(|v| v.tag == 0x2a && v.as_f32() > 32.0)
            || self
                .get_any(vm, id, &self.bound_height)
                .is_some_and(|v| v.tag == 0x2a && v.as_f32() > 32.0)
        {
            return Err("probe instance became multi-tile".into());
        }
        let atmos = self
            .get_any(vm, id, &self.can_atmos_pass)
            .filter(|v| v.tag == 0x2a)
            .map_or(1, |v| v.as_f32() as i32);
        let dense = self.get_any(vm, id, &self.density).is_some_and(|v| v.truthy());
        if atmos == 0 || atmos == -1 || (atmos == -2 && dense) {
            return Err("probe instance blocks atmos".into());
        }
        Ok(tile_xyz(tile_id).2)
    }

    fn has_global_post_init_listener(&self, vm: &Vm) -> bool {
        let Some(ssdcs) = global(vm, "SSdcs") else {
            return false;
        };
        let Some(lookup) = vm.field_by_name(ssdcs, "_listen_lookup") else {
            return false;
        };
        if !lookup.truthy() {
            return false;
        }
        let lists = vm.lists();
        if lookup.tag != 0x28 || !lists.is_live(lookup.data) {
            return true;
        }
        lists.with_positions(lookup.data, |keys| {
            keys.iter()
                .any(|&k| is_text_val(vm, k, &self.post_init_sig_ids, "!atom_after_post_init"))
        })
    }
}

struct BlockerSpec {
    base_raw: Val,
    base_plane: Val,
    follows_state: bool,
    write_managed: bool,
    cache: HashMap<(u16, u16), (Val, Val)>,
}

struct SpawnSpec {
    class: u32,
    type_val: Val,
    plane_field: u32,
    base_plane: Option<Val>,
    write_plane_at_zero: bool,
    icon_state_field: u32,
    base_icon_state_field: u32,
    overlays_field: u32,
    managed_overlays_field: u32,
    static_fields: Vec<(u32, Val)>,
    static_icon_state: Option<Val>,
    icon_state_domain: Vec<Val>,
    sync_base_icon_state: bool,
    blocker: Option<BlockerSpec>,
    private_lists: Vec<(u32, Vec<Val>, Vec<(Val, Val)>)>,
}

impl SpawnSpec {
    fn visit_roots(&self, visit: &mut impl FnMut(Val)) {
        for &(_, v) in &self.static_fields {
            visit(v);
        }
        if let Some(v) = self.static_icon_state {
            visit(v);
        }
        for &v in &self.icon_state_domain {
            visit(v);
        }
        if let Some(b) = &self.blocker {
            visit(b.base_raw);
            for &(raw, list) in b.cache.values() {
                visit(raw);
                visit(list);
            }
        }
        for (_, keys, assoc) in &self.private_lists {
            for &v in keys {
                visit(v);
            }
            for &(k, v) in assoc {
                visit(k);
                visit(v);
            }
        }
    }

    fn spawn_on(
        &mut self,
        cx: &BridgeCx,
        tile_id: u32,
        plane: Plane,
        fields_buf: &mut Vec<(u32, Val)>,
    ) -> Result<u32, String> {
        let vm = cx.vm;
        fields_buf.clear();
        fields_buf.push((vm.type_field, self.type_val));
        fields_buf.extend_from_slice(&self.static_fields);

        if let Some(bp) = self.base_plane {
            if plane.offset != 0 {
                let shifted = plane
                    .shifted(vm, bp)
                    .ok_or_else(|| "cannot shift movable plane".to_string())?;
                fields_buf.push((self.plane_field, shifted));
            } else if self.write_plane_at_zero {
                fields_buf.push((self.plane_field, bp));
            }
        }

        let state_idx: u16;
        if self.icon_state_domain.len() > 1 {
            let draw = (vm.rng.borrow_mut().next_u32() as usize) % self.icon_state_domain.len();
            state_idx = draw as u16;
            let state_val = self.icon_state_domain[draw];
            fields_buf.push((self.icon_state_field, state_val));
            if self.sync_base_icon_state {
                fields_buf.push((self.base_icon_state_field, state_val));
            }
        } else {
            state_idx = 0;
            if let Some(st) = self.static_icon_state {
                fields_buf.push((self.icon_state_field, st));
            }
        }

        if let Some(blocker) = &mut self.blocker {
            let key = (if blocker.follows_state { state_idx } else { 0 }, plane.offset);
            let (raw_app, frozen_list) = if let Some(&cached) = blocker.cache.get(&key) {
                cached
            } else {
                let app_ids = vm.appearance_var_ids();
                let mut changes = Vec::with_capacity(2);
                if blocker.follows_state {
                    changes.push((app_ids.icon_state, self.icon_state_domain[usize::from(state_idx)]));
                }
                if plane.offset != 0
                    && blocker.base_plane.tag == 0x2a
                    && blocker.base_plane != Val::num(-32767.)
                {
                    let shifted = plane
                        .shifted(vm, blocker.base_plane)
                        .ok_or_else(|| "cannot shift emissive blocker plane".to_string())?;
                    changes.push((app_ids.plane, shifted));
                }
                let raw_app = if changes.is_empty() {
                    blocker.base_raw
                } else {
                    vm.appearance_with_fields(cx.frame, blocker.base_raw, &changes)
                };
                let overlay_app = vm.overlay_appearance(cx.frame, raw_app).0;
                let frozen = vm.frozen_single_overlay(cx.frame, overlay_app);
                blocker.cache.insert(key, (raw_app, frozen));
                (raw_app, frozen)
            };
            fields_buf.push((self.overlays_field, frozen_list));
            if blocker.write_managed {
                fields_buf.push((self.managed_overlays_field, raw_app));
            }
        }

        for (field, keys, assoc) in &self.private_lists {
            let list_id = vm.lists().create(keys.clone(), false);
            for &(k, v) in assoc {
                vm.lists().set_assoc(list_id, k, v);
            }
            fields_buf.push((*field, Val { tag: 0x28, data: list_id }));
        }

        let id = cx.frame.heap().alloc(self.class, fields_buf);
        cx.frame.world.dir_set.init_image_family(id, self.class);
        cx.frame.world.note_mutation(MapMutation::Created(id));
        set_loc(cx.frame, id, Val::object(tile_id));
        Ok(id)
    }
}

#[derive(Default)]
pub(crate) struct Registry {
    certified: HashMap<u32, SpawnSpec>,
    rejected: HashSet<u32>,
    schema: Option<PopulateSchema>,
}

impl Registry {
    fn ensure_schema(&mut self, vm: &Vm) -> &PopulateSchema {
        self.schema.get_or_insert_with(|| PopulateSchema::new(vm))
    }

    pub(crate) fn visit_roots(&self, visit: &mut impl FnMut(Val)) {
        for spec in self.certified.values() {
            spec.visit_roots(visit);
        }
    }
}

fn extract_single_overlay(vm: &Vm, id: u32, overlays_fields: &[u32]) -> Result<Option<Val>, String> {
    let Some(v) = overlays_fields.iter().find_map(|&f| vm.heap().get(id, f)) else {
        return Ok(None);
    };
    if v.tag == 0 {
        return Ok(None);
    }
    if v.tag != 0x28 || !vm.lists().is_live(v.data) {
        return Err("probe overlays is not a live list".into());
    }
    let items = vm.lists().items(v.data);
    match items.as_slice() {
        [] => Ok(None),
        [only] if only.tag == APPEARANCE => Ok(Some(*only)),
        _ => Err("probe overlays must be empty or a single flattened appearance".into()),
    }
}

fn build_spawn_spec(
    cx: &BridgeCx,
    schema: &PopulateSchema,
    class: u32,
    claim_id: u32,
) -> Result<SpawnSpec, String> {
    let vm = cx.vm;
    schema.class_static_ok(vm, class)?;

    let evidence = lookup_key(vm, claim_id, "evidence")
        .filter(|v| v.tag == 0x06)
        .map(|v| vm.string_of(v.data))
        .unwrap_or_default();
    if evidence != "probe" {
        return Err(format!("unsupported movable spawn evidence '{evidence}'"));
    }

    let probe1 = lookup_key(vm, claim_id, "probe1").unwrap_or_else(Val::null);
    let probe2 = lookup_key(vm, claim_id, "probe2").unwrap_or_else(Val::null);
    movable_unload::validate_probe_report(vm, probe1, true)?;
    movable_unload::validate_probe_report(vm, probe2, true)?;

    let inst1 = lookup_key(vm, claim_id, "inst1").unwrap_or_else(Val::null);
    let inst2 = lookup_key(vm, claim_id, "inst2").unwrap_or_else(Val::null);
    if inst1.tag != 0x29 || inst2.tag != 0x29 || inst1.data == inst2.data {
        return Err("probe requires two distinct live instances".into());
    }
    let id1 = inst1.data;
    let id2 = inst2.data;
    let z1 = schema.check_live_instance(vm, id1, class)?;
    let z2 = schema.check_live_instance(vm, id2, class)?;
    if Plane::read(vm, z1).is_none_or(|p| p.offset != 0)
        || Plane::read(vm, z2).is_none_or(|p| p.offset != 0)
    {
        return Err("spawn probe must run on a plane-offset-0 scratch turf".into());
    }

    let mut domain = Vec::new();
    let mut domain_texts = HashSet::new();
    if let Some(dval) = lookup_key(vm, claim_id, "icon_states").filter(|v| v.tag != 0) {
        if dval.tag != 0x28 || !vm.lists().is_live(dval.data) {
            return Err("icon_states domain must be a list".into());
        }
        for item in vm.lists().items(dval.data) {
            if item.tag != 0x06 {
                return Err("icon_states domain entries must be text".into());
            }
            let text = vm.string_of(item.data);
            if domain_texts.insert(text) {
                domain.push(item);
            }
        }
    }

    let state1 = schema.get_any(vm, id1, &schema.icon_state).unwrap_or_else(Val::null);
    let state2 = schema.get_any(vm, id2, &schema.icon_state).unwrap_or_else(Val::null);
    let state1_text = (state1.tag == 0x06).then(|| vm.string_of(state1.data));
    let state2_text = (state2.tag == 0x06).then(|| vm.string_of(state2.data));

    let static_icon_state;
    if domain.len() > 1 {
        let Some(ref t1) = state1_text else {
            return Err("randomized probe inst1 has non-text icon_state".into());
        };
        let Some(ref t2) = state2_text else {
            return Err("randomized probe inst2 has non-text icon_state".into());
        };
        if !domain_texts.contains(t1) || !domain_texts.contains(t2) {
            return Err("probe icon_state outside declared icon_states domain".into());
        }
        if t1 == t2 {
            return Err("randomized probe instances must observe distinct icon_states".into());
        }
        static_icon_state = None;
    } else {
        if state1 != state2 {
            return Err("probe icon_state differs without declared icon_states domain".into());
        }
        let default_state = schema.default_any(vm, class, &schema.icon_state);
        static_icon_state = (Some(state1) != default_state).then_some(state1);
    }

    let base1 = schema.get_any(vm, id1, &schema.base_icon_state).unwrap_or_else(Val::null);
    let base2 = schema.get_any(vm, id2, &schema.base_icon_state).unwrap_or_else(Val::null);
    let mut sync_base_icon_state = false;
    let mut static_base_icon_state = None;
    if base1 == base2 {
        let default_base = schema.default_any(vm, class, &schema.base_icon_state);
        if Some(base1) != default_base {
            static_base_icon_state = Some(base1);
        }
    } else if domain.len() > 1 && base1 == state1 && base2 == state2 {
        sync_base_icon_state = true;
    } else {
        return Err("probe base_icon_state differs across samples".into());
    }

    let plane1 = schema.get_any(vm, id1, &schema.plane);
    let plane2 = schema.get_any(vm, id2, &schema.plane);
    if plane1 != plane2 {
        return Err("probe plane differs across samples".into());
    }
    let base_plane = match plane1 {
        Some(p) if p.tag == 0x2a && p.as_f32().is_finite() => Some(p),
        None => None,
        _ => return Err("probe plane is not a finite number".into()),
    };
    let default_plane = schema.default_any(vm, class, &schema.plane);
    let write_plane_at_zero = base_plane.is_some() && base_plane != default_plane;

    let ov1 = extract_single_overlay(vm, id1, &schema.overlays)?;
    let ov2 = extract_single_overlay(vm, id2, &schema.overlays)?;
    let mo1 = schema.get_any(vm, id1, &schema.managed_overlays).filter(|v| v.tag != 0);
    let mo2 = schema.get_any(vm, id2, &schema.managed_overlays).filter(|v| v.tag != 0);
    let blocker = match (ov1, ov2) {
        (None, None) => {
            if mo1.is_some() || mo2.is_some() {
                return Err("managed_overlays set without matching overlay".into());
            }
            None
        }
        (Some(flat1), Some(flat2)) => {
            let (raw1, raw2, write_managed) = match (mo1, mo2) {
                (Some(m1), Some(m2)) if m1.tag == APPEARANCE && m2.tag == APPEARANCE => {
                    if vm.overlay_appearance(cx.frame, m1).0 != flat1
                        || vm.overlay_appearance(cx.frame, m2).0 != flat2
                    {
                        return Err(
                            "managed_overlays does not convert to single overlay appearance".into(),
                        );
                    }
                    (m1, m2, true)
                }
                (None, None) => (flat1, flat2, false),
                _ => {
                    return Err(
                        "managed_overlays does not match single overlay appearance".into(),
                    );
                }
            };
            let app_ids = vm.appearance_var_ids();
            let base_blocker_plane = vm.appearance_field(raw1, app_ids.plane);
            let follows_state = if raw1 == raw2 {
                false
            } else if domain.len() > 1 {
                let f1_state = vm.appearance_field(raw1, app_ids.icon_state);
                let f2_state = vm.appearance_field(raw2, app_ids.icon_state);
                if f1_state != state1 || f2_state != state2 {
                    return Err("overlay appearance differs in a way unrelated to icon_state".into());
                }
                let derived = vm.appearance_with_fields(cx.frame, raw1, &[(app_ids.icon_state, state2)]);
                if derived != raw2 {
                    return Err("overlay appearance has non-icon_state variation across samples".into());
                }
                true
            } else {
                return Err("overlay appearance differs across static samples".into());
            };
            Some(BlockerSpec {
                base_raw: raw1,
                base_plane: base_blocker_plane,
                follows_state,
                write_managed,
                cache: HashMap::new(),
            })
        }
        _ => return Err("overlays presence differs across probe samples".into()),
    };

    let mut own1 = Vec::new();
    let mut own2 = Vec::new();
    vm.heap().own_fields(id1, &mut own1);
    vm.heap().own_fields(id2, &mut own2);
    let mut union = BTreeSet::new();
    for &(f, _) in own1.iter().chain(own2.iter()) {
        union.insert(f);
    }

    let mut static_fields = Vec::new();
    let mut private_lists = Vec::new();
    let mut seen_lists1 = HashSet::new();
    let mut seen_lists2 = HashSet::new();
    let counts = vm.world.ref_counts.borrow();
    let lists = vm.lists();
    for f in union {
        if f == vm.type_field
            || schema.loc.contains(&f)
            || schema.plane.contains(&f)
            || schema.icon_state.contains(&f)
            || schema.base_icon_state.contains(&f)
            || schema.overlays.contains(&f)
            || schema.managed_overlays.contains(&f)
        {
            continue;
        }
        let v1 = vm.heap().get(id1, f).unwrap_or_else(Val::null);
        let v2 = vm.heap().get(id2, f).unwrap_or_else(Val::null);
        if schema.forbidden.contains(&f) {
            if (v1.truthy() && (v1.tag != 0x28 || lists.len(v1.data) != 0))
                || (v2.truthy() && (v2.tag != 0x28 || lists.len(v2.data) != 0))
            {
                return Err(format!("probe wrote forbidden field {}", vm.string_of(f)));
            }
            continue;
        }
        if v1 != v2 {
            if v1.tag == 0x28 && v2.tag == 0x28 {
                if !lists.is_live(v1.data)
                    || !lists.is_live(v2.data)
                    || lists.is_alist(v1.data)
                    || lists.is_alist(v2.data)
                {
                    return Err(format!("probe list field {} is not a live /list", vm.string_of(f)));
                }
                if counts.is_pinned(v1.data)
                    || counts.is_pinned(v2.data)
                    || !seen_lists1.insert(v1.data)
                    || !seen_lists2.insert(v2.data)
                {
                    return Err(format!("probe list field {} is pinned or aliased", vm.string_of(f)));
                }
                let items1 = lists.items(v1.data);
                let items2 = lists.items(v2.data);
                let assoc1 = lists.assoc_pairs(v1.data);
                let assoc2 = lists.assoc_pairs(v2.data);
                let scalar = |x: Val| !matches!(x.tag, 0x28 | 0x29);
                if items1.len() <= 16
                    && assoc1.len() <= 16
                    && items1 == items2
                    && assoc1 == assoc2
                    && items1.iter().copied().all(scalar)
                    && assoc1.iter().all(|&(k, v)| scalar(k) && scalar(v))
                {
                    private_lists.push((f, items1, assoc1));
                    continue;
                }
                return Err(format!(
                    "probe list field {} differs or contains non-scalar entries",
                    vm.string_of(f)
                ));
            }
            return Err(format!(
                "probe field {} differs across samples",
                vm.string_of(f)
            ));
        }
        let default = class_default_value(&vm.world.class_defaults, &vm.world.class_tags, class, f);
        if default == Some(v1) {
            continue;
        }
        match v1.tag {
            0x29 => {
                if !schema.armor.contains(&f) {
                    return Err(format!("per-instance object field {}", vm.string_of(f)));
                }
                let Some(ac) = vm.heap().class_of(v1.data) else {
                    return Err("armor field points to deleted object".into());
                };
                if !schema.armor_classes.get(ac as usize).copied().unwrap_or(false)
                    || counts.object(v1.data) <= 2
                {
                    return Err("armor is not a shared /datum/armor singleton".into());
                }
                static_fields.push((f, v1));
            }
            0x28 => {
                if schema.smoothing_groups.contains(&f) || schema.can_smooth_with.contains(&f) {
                    let sig_name = if schema.smoothing_groups.contains(&f) {
                        "smoothing_groups"
                    } else {
                        "canSmoothWith"
                    };
                    let Some(sig) = class_field(vm, class, sig_name).filter(|v| v.truthy()) else {
                        return Err(format!("unexpected dynamic {sig_name} list"));
                    };
                    if table(vm, "GLOB", "bitflag_lists", sig) != Some(v1) {
                        return Err(format!("{sig_name} is not an interned bitflag list"));
                    }
                    static_fields.push((f, v1));
                } else {
                    return Err(format!("per-instance list field {}", vm.string_of(f)));
                }
            }
            _ => static_fields.push((f, v1)),
        }
    }
    drop(counts);

    let base_icon_state_field = canonical_field(vm, class, "base_icon_state");
    if let Some(v) = static_base_icon_state {
        static_fields.push((base_icon_state_field, v));
    }

    Ok(SpawnSpec {
        class,
        type_val: Val { tag: 0x09, data: class },
        plane_field: canonical_field(vm, class, "plane"),
        base_plane,
        write_plane_at_zero,
        icon_state_field: canonical_field(vm, class, "icon_state"),
        base_icon_state_field,
        overlays_field: vm.special_list_ids()[0],
        managed_overlays_field: canonical_field(vm, class, "managed_overlays"),
        static_fields,
        static_icon_state,
        icon_state_domain: domain,
        sync_base_icon_state,
        blocker,
        private_lists,
    })
}

/// `rd_movable_spawn_certify(path, claim)`
/// Certifies an `/obj` class for native planet object population from two live
/// write-barrier constructor probes. Returns 1 on certification or a reason text.
pub(super) fn certify(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let class = api::arg_class(cx, args, 0)?;
    let claim = args.get(1).copied().unwrap_or_else(Val::null);
    if claim.tag != 0x28 || !cx.vm.lists().is_live(claim.data) {
        return Err("claim must be an associative list".into());
    }
    let vm = cx.vm;
    let mut reg = vm.engine.bands.populate.borrow_mut();
    let verdict = {
        let schema = reg.ensure_schema(vm);
        build_spawn_spec(cx, schema, class, claim.data)
    };
    match verdict {
        Ok(spec) => {
            reg.rejected.remove(&class);
            reg.certified.insert(class, spec);
            Ok(BridgeOut::Value(Val::num(1.)))
        }
        Err(reason) => {
            reg.certified.remove(&class);
            reg.rejected.insert(class);
            Ok(BridgeOut::Value(api::make_text(cx, &reason)))
        }
    }
}

/// `rd_planet_populate_objects(job, z_surface, low_x, low_y, strip_top, areas[, budget_us])`
/// Drains `plans.objects` in bounded time slices, spawning certified `/obj`
/// instances directly in Rust and returning uncertified or hook-sensitive rows
/// in `fallback` for ordinary DM `new spawn_type(tile)`.
/// Returns `null` if global runtime gates require the DM loop.
pub(super) fn populate_objects(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let start = Instant::now();
    let vm = cx.vm;
    let handle = crate::engine::planet::bridge::job(cx, args[0])?;
    let z_surface = word(cx, args, 1)?;
    let low_x = word(cx, args, 2)?;
    let low_y = word(cx, args, 3)?;
    let strip_top = word(cx, args, 4)?;
    let areas = args[5];
    if areas.tag != 0x28 || !vm.lists().is_live(areas.data) {
        return Err("areas must be a live list".into());
    }
    let budget_us = if args.get(6).is_some() {
        u64::try_from(api::arg_int(cx, args, 6)?).map_err(|_| "negative budget")?
    } else {
        2000
    };
    let budget = (budget_us > 0).then(|| Duration::from_micros(budget_us));

    // Global InitAtom safety checks: fall back cleanly to DM when active.
    let ss_atoms_ok = global(vm, "SSatoms")
        .and_then(|s| vm.field_by_name(s, "initialized"))
        .is_some_and(|v| v.tag == 0x2a && v.as_f32() as i32 == INITIALIZATION_INNEW_REGULAR);
    if !ss_atoms_ok {
        return Ok(BridgeOut::Value(Val::null()));
    }
    let glob_truthy = |name: &str| {
        global(vm, name).is_some_and(|v| v.truthy())
            || global(vm, "GLOB")
                .and_then(|g| vm.field_by_name(g, name))
                .is_some_and(|v| v.truthy())
    };
    if glob_truthy("use_preloader") || glob_truthy("rd_census_seed") {
        return Ok(BridgeOut::Value(Val::null()));
    }
    if let Some(bench) = global(vm, "SSrustdream_bench")
        && vm
            .field_by_name(bench, "wp244_detail_timers")
            .is_some_and(|v| v.truthy())
    {
        return Ok(BridgeOut::Value(Val::null()));
    }
    let Some(map) = vm.world.tiles.as_deref() else {
        return Ok(BridgeOut::Value(Val::null()));
    };
    let (max_x, max_y, max_z) = map.dims();

    let mut reg = vm.engine.bands.populate.borrow_mut();
    let has_global_listener = reg.ensure_schema(vm).has_global_post_init_listener(vm);
    if has_global_listener {
        return Ok(BridgeOut::Value(Val::null()));
    }

    let mut planes: Vec<Option<Plane>> = Vec::new();
    let mut area_ok: HashMap<u32, bool> = HashMap::new();
    let mut biome_open: HashMap<u32, HashSet<u32>> = HashMap::new();
    let mut raw_rows = Vec::with_capacity(256);
    let mut fields_buf = Vec::with_capacity(16);
    let mut fallback: Vec<Val> = Vec::new();
    let mut total_processed = 0usize;
    let mut total_spawned = 0usize;
    let mut total_skipped = 0usize;
    let mut done = false;
    let mut chunks = 0usize;

    let Registry {
        certified,
        schema,
        ..
    } = &mut *reg;
    let schema = schema.as_ref().unwrap();

    loop {
        if chunks > 0
            && (budget.is_some_and(|lim| start.elapsed() >= lim) || fallback.len() >= 64)
        {
            break;
        }
        let Some((next_offsets, reached_end)) =
            crate::engine::planet::bridge::v2::peek_objects_batch(cx, handle, 256, &mut raw_rows)?
        else {
            return Ok(BridgeOut::Value(Val::null()));
        };
        chunks += 1;
        done = reached_end;
        if raw_rows.is_empty() {
            break;
        }
        total_processed += raw_rows.len();

        for &(depth_0, cell, spawn_class, width) in &raw_rows {
            let w = u32::from(width);
            let lx = (cell % w) as u16;
            let ly = (cell / w) as u16;
            let tx = low_x.saturating_add(lx);
            let ty = low_y.saturating_add(ly);
            let Some(tz) = z_surface.checked_sub(depth_0 as u16) else {
                total_skipped += 1;
                continue;
            };
            if tx == 0 || ty == 0 || tz == 0 || tx > max_x || ty > max_y || tz > max_z {
                total_skipped += 1;
                continue;
            }
            let tid = tile_id(tx, ty, tz);
            let Some(owner_area) = map.area_of(tid) else {
                total_skipped += 1;
                continue;
            };
            let in_areas = *area_ok.entry(owner_area).or_insert_with(|| {
                vm.lists()
                    .get(areas.data, Val::object(owner_area))
                    .is_some_and(|v| v.truthy())
            });
            if !in_areas {
                total_skipped += 1;
                continue;
            }
            let flags = schema
                .get_any(vm, tid, &schema.turf_flags)
                .filter(|v| v.tag == 0x2a)
                .map_or(0u32, |v| v.as_f32() as u32);
            if (depth_0 > 0 || ty > strip_top) && (flags & NO_RUINS != 0) {
                total_skipped += 1;
                continue;
            }
            if schema.get_any(vm, tid, &schema.density).is_some_and(|v| v.truthy())
                || schema
                    .get_any(vm, tid, &schema.planet_river)
                    .is_some_and(|v| v.truthy())
            {
                total_skipped += 1;
                continue;
            }
            let Some(biome_val) = schema
                .get_any(vm, tid, &schema.generating_biome)
                .filter(|v| v.tag == 0x29)
            else {
                total_skipped += 1;
                continue;
            };
            let Some(tile_class) = map.class_of(tid) else {
                total_skipped += 1;
                continue;
            };
            let open_set = biome_open.entry(biome_val.data).or_insert_with(|| {
                let mut set = HashSet::new();
                if let Some(open_list) = schema
                    .get_any(vm, biome_val.data, &schema.open_turf_types)
                    .filter(|v| v.tag == 0x28 && vm.lists().is_live(v.data))
                {
                    for item in vm.lists().items(open_list.data) {
                        if item.tag == 0x0a {
                            set.insert(item.data);
                        }
                    }
                }
                set
            });
            if !open_set.contains(&tile_class) {
                total_skipped += 1;
                continue;
            }
            if flags & TURF_BLOCKS_POPULATE_TERRAIN_FLORAFEATURES != 0 {
                total_skipped += 1;
                continue;
            }

            if depth_0 >= planes.len() {
                planes.resize(depth_0 + 1, None);
            }
            let plane = match planes[depth_0] {
                Some(p) => Some(p),
                None => {
                    let read = Plane::read(vm, tz);
                    planes[depth_0] = read;
                    read
                }
            };

            let tile_special = schema
                .special_turf_classes
                .get(tile_class as usize)
                .copied()
                .unwrap_or(false);
            let tile_listened = schema
                .get_any(vm, tid, &schema.listen_lookup)
                .is_some_and(|v| v.truthy());
            let tile_occupied = !vm.world.contents.borrow().get(tid).is_empty();

            if let (Some(spec), Some(p)) = (certified.get_mut(&spawn_class), plane)
                && !tile_special
                && !tile_listened
                && !tile_occupied
            {
                spec.spawn_on(cx, tid, p, &mut fields_buf)?;
                total_spawned += 1;
            } else {
                fallback.push(api::make_list(
                    cx,
                    &[
                        Val::num(f32::from(lx)),
                        Val::num(f32::from(ly)),
                        Val::num((depth_0 + 1) as f32),
                        Val {
                            tag: cx.frame.world.class_tags[spawn_class as usize],
                            data: spawn_class,
                        },
                    ],
                ));
            }
        }

        crate::engine::planet::bridge::v2::advance_objects_cursor(cx, handle, &next_offsets)?;
        if done {
            break;
        }
    }

    Ok(BridgeOut::Value(api::make_assoc(
        cx,
        &[
            ("done", Val::num(if done { 1. } else { 0. })),
            ("processed", Val::num(total_processed as f32)),
            ("spawned", Val::num(total_spawned as f32)),
            ("skipped", Val::num(total_skipped as f32)),
            ("fallback", api::make_list(cx, &fallback)),
        ],
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{WORLD, with_test_vm};
    use std::rc::Rc;

    #[test]
    fn certified_spawn_spec_shifts_plane_and_shares_frozen_blocker_overlay() {
        with_test_vm(|vm| {
            let turf_class = vm.world.default_turf;
            let area = vm.heap().alloc(vm.world.default_area, &[]);
            let proto = Proto { class: turf_class, area };
            let world = Rc::get_mut(&mut vm.world).unwrap();
            let map = TileMap::new(
                vm.type_field,
                vm.density_id,
                vm.opacity_id,
                vec![],
                world.ref_counts.clone(),
                world.next_object_creation.clone(),
            );
            let tiles = Rc::new(map);
            tiles.resize_xy(4, 4);
            tiles.grow_z(1, proto);
            world.bindings = tiles.bindings.clone();
            world.tiles = Some(tiles.clone());
            let grid = world.grid.get_mut();
            grid.dimensions = (4, 4, 1);
            grid.turfs.clear();
            grid.positions.tiles = Some(tiles.clone());
            world.contents.get_mut().tiles = Some(tiles.clone());
            let _binding = vm.exec.bind_world(&vm.world);
            vm.rebuild_ref_counts();

            let frame = vm.standalone_frame(WORLD, 0);
            let cx = BridgeCx {
                vm,
                frame: &frame,
                depth: 0,
                func: "rd_planet_populate_objects",
            };

            let class = vm
                .world
                .class_tags
                .iter()
                .position(|&t| t == 0x09)
                .expect("test VM has /obj class") as u32;
            let state_a = api::make_text(&cx, "bush_1");
            let state_b = api::make_text(&cx, "bush_2");
            let app_ids = vm.appearance_var_ids();
            let base_raw = vm.intern_appearance(
                &frame,
                vec![
                    (app_ids.icon_state, state_a),
                    (app_ids.plane, Val::num(13.)),
                    (app_ids.dir, Val::num(2.)),
                ],
                crate::runtime::AppearanceBits {
                    dir_valid: true,
                    preserve_dir: false,
                    visible: true,
                },
            );
            let colors_field = canonical_field(vm, class, "atom_colours");
            let products_field = canonical_field(vm, class, "product_types");
            let drop_path = Val { tag: 0x09, data: class };
            let mut spec = SpawnSpec {
                class,
                type_val: Val { tag: 0x09, data: class },
                plane_field: canonical_field(vm, class, "plane"),
                base_plane: Some(Val::num(-4.)),
                write_plane_at_zero: false,
                icon_state_field: canonical_field(vm, class, "icon_state"),
                base_icon_state_field: canonical_field(vm, class, "base_icon_state"),
                overlays_field: vm.special_list_ids()[0],
                managed_overlays_field: canonical_field(vm, class, "managed_overlays"),
                static_fields: vec![(canonical_field(vm, class, "flags_1"), Val::num(32.))],
                static_icon_state: None,
                icon_state_domain: vec![state_a, state_b],
                sync_base_icon_state: true,
                blocker: Some(BlockerSpec {
                    base_raw,
                    base_plane: Val::num(13.),
                    follows_state: true,
                    write_managed: true,
                    cache: HashMap::new(),
                }),
                private_lists: vec![
                    (colors_field, vec![Val::null(), api::make_text(&cx, "#cce9eb")], vec![]),
                    (products_field, vec![drop_path], vec![(drop_path, Val::num(10.))]),
                ],
            };

            let tile_z1 = tile_id(2, 2, 1);
            let plane_d2 = Plane { offset: 2, above: Some(2), below: None };
            let mut buf = Vec::new();
            let id = spec.spawn_on(&cx, tile_z1, plane_d2, &mut buf).unwrap();
            let id2 = spec.spawn_on(&cx, tile_id(3, 2, 1), plane_d2, &mut buf).unwrap();

            assert_eq!(vm.heap().get(id, spec.plane_field), Some(Val::num(-204.)));
            assert_eq!(vm.heap().get(id, canonical_field(vm, class, "flags_1")), Some(Val::num(32.)));
            let rolled = vm.heap().get(id, spec.icon_state_field).unwrap();
            assert!(rolled == state_a || rolled == state_b);
            assert_eq!(vm.heap().get(id, spec.base_icon_state_field), Some(rolled));

            let ov = vm.heap().get(id, spec.overlays_field).unwrap();
            assert_eq!(ov.tag, 0x28);
            let items = vm.lists().items(ov.data);
            assert_eq!(items.len(), 1);
            let flat = items[0];
            assert_eq!(flat.tag, APPEARANCE);
            assert_eq!(vm.appearance_field(flat, app_ids.plane), Val::num(-187.));
            assert_eq!(vm.appearance_field(flat, app_ids.icon_state), rolled);
            assert_eq!(vm.appearance_field(flat, app_ids.dir), Val::num(0.));
            let managed = vm.heap().get(id, spec.managed_overlays_field).unwrap();
            assert_eq!(managed.tag, APPEARANCE);
            assert_ne!(managed, flat, "managed_overlays keeps pre-strip dir_valid appearance");
            assert_eq!(vm.appearance_field(managed, app_ids.dir), Val::num(2.));
            assert_eq!(vm.overlay_appearance(&frame, managed).0, flat);

            let colors = vm.heap().get(id, colors_field).unwrap();
            let colors2 = vm.heap().get(id2, colors_field).unwrap();
            assert_eq!(colors.tag, 0x28);
            assert_ne!(colors.data, colors2.data, "atom_colours must be a private list per instance");
            assert_eq!(vm.lists().items(colors.data), vec![Val::null(), api::make_text(&cx, "#cce9eb")]);
            let products = vm.heap().get(id, products_field).unwrap();
            let products2 = vm.heap().get(id2, products_field).unwrap();
            assert_eq!(products.tag, 0x28);
            assert_ne!(products.data, products2.data, "product_types must be a private list per instance");
            assert_eq!(vm.lists().items(products.data), vec![drop_path]);
            assert_eq!(vm.lists().get(products.data, drop_path), Some(Val::num(10.)));
            assert_eq!(vm.world.ref_counts.borrow().object(id), 1);
            assert_eq!(vm.world.contents.borrow().get(tile_z1), &[id]);
        });
    }
}
