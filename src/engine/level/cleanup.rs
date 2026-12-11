//! Read-only DM teardown obligations. A coordinate handle survives replacement;
//! its creation serial is part of every row. This code never runs game procs.
use super::*;
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
#[path = "cleanup/registrations.rs"]
mod registrations;
pub(crate) use registrations::{Index, Journal};

const HOLDER: u32 = 1;
const CORNER: u32 = 2;
const SOURCE: u32 = 4;
const LISTENER: u32 = 8;
const COMPONENT: u32 = 16;
const SHAFT: u32 = 32;
const ATMOS: u32 = 64;
const STAR: u32 = 128;
const EMITTER: u32 = 256;
const UNKNOWN: u32 = 512;
const OCCUPIED: u32 = 1024;
const PROTOTYPE: u32 = 2048;
const AREA: u32 = 4096;
const GENERATION: u32 = 8192;
const INITIALIZED: u32 = 16384;
const WRITTEN: u32 = 32768;
const RECEIVER: u32 = 65536;
const CHECKED_LIMIT: usize = 4096;

const FIELD_FLAGS: &[(&str, u32)] = &[
    (crate::engine::lighting::names::HOLDER, HOLDER),
    ("lighting_corner_NE", CORNER),
    ("lighting_corner_NW", CORNER),
    ("lighting_corner_SE", CORNER),
    ("lighting_corner_SW", CORNER),
    ("light", SOURCE),
    ("light_sources", SOURCE),
    ("rd_light_registered", EMITTER),
    ("_listen_lookup", LISTENER),
    ("_signal_procs", LISTENER),
    ("_datum_components", COMPONENT),
    ("_status_traits", SHAFT),
    ("rd_explicit_light_links", SHAFT),
    ("excited", ATMOS),
    ("excited_group", ATMOS),
    ("datum_flags", UNKNOWN),
    ("_active_timers", UNKNOWN),
];

const SAFE_DETACH_ELEMENTS: &[&str] = &[
    "/datum/element/watery_tile",
    "/datum/element/swimming_tile",
    "/datum/element/decal",
    "/datum/element/diggable",
    "/datum/element/soft_landing",
    "/datum/element/elevation_core",
    "/datum/element/rust",
    "/datum/element/contextual_screentip_tools",
];

fn names(vm: &Vm, name: &str) -> Vec<u32> {
    let ids = vm.string_ids(name);
    if ids.is_empty() {
        vec![vm.alloc_name(name)]
    } else {
        ids
    }
}

#[derive(Default)]
pub(crate) struct Schema {
    reasons: HashMap<u32, u32>,
    metadata: HashMap<u32, &'static str>,
    init: Vec<u32>,
    transparent: Option<Val>,
    matrix_class: Option<u32>,
    lighting_object_class: Option<u32>,
    needs_update_fields: Vec<u32>,
    affected_turf_fields: Vec<u32>,
    gas_forbidden: HashSet<u32>,
    listen_lookup_fields: Vec<u32>,
    signal_procs_fields: Vec<u32>,
    components_fields: Vec<u32>,
    traits_fields: Vec<u32>,
    datum_flags_fields: Vec<u32>,
    qdeleting_ids: Vec<u32>,
    element_detach_ids: Vec<u32>,
    decal_detached_ids: Vec<u32>,
    safe_detach_elements: HashSet<u32>,
    safe_turf_destroy: RefCell<HashMap<u32, bool>>,
    safe_air_class: RefCell<HashMap<u32, u8>>,
}

fn is_text_val(vm: &Vm, v: Val, ids: &[u32], text: &str) -> bool {
    v.tag == 0x06
        && (ids.contains(&v.data)
            || (v.data as usize >= vm.strings.len() && vm.string_of(v.data) == text))
}

/// Hoisted read-only borrows + scratch buffer for evaluating tile obligations
/// across a region without per-tile RefCell borrows or Vec allocations.
struct EvalCx<'a> {
    items: std::cell::Ref<'a, crate::runtime::ListRows<crate::runtime::Positions>>,
    assoc: std::cell::Ref<'a, crate::runtime::ListRows<crate::runtime::Assoc>>,
    alists: std::cell::Ref<'a, HashSet<u32>>,
    native_adj: std::cell::Ref<'a, crate::IdBits>,
    counts: std::cell::Ref<'a, crate::runtime::refcount::RefCounts>,
    scratch: Vec<(u32, Val)>,
    suppressed_holders: Vec<u32>,
}

impl<'a> EvalCx<'a> {
    fn new(vm: &'a Vm) -> Self {
        Self {
            items: vm.world.dmlists.borrow(),
            assoc: vm.world.assoc.borrow(),
            alists: vm.world.alist_ids.borrow(),
            native_adj: vm.world.native_adj.borrow(),
            counts: vm.world.ref_counts.borrow(),
            scratch: Vec::new(),
            suppressed_holders: Vec::new(),
        }
    }

    #[inline]
    fn list_len(&self, id: u32) -> usize {
        if self.alists.contains(&id) {
            self.assoc.get(id as usize).map_or(0, |a| a.len())
        } else {
            self.items.get(id as usize).map_or(0, |p| p.len())
        }
    }

    #[inline]
    fn list_all_entries(&self, id: u32, mut pred: impl FnMut(Val) -> bool) -> bool {
        if let Some(pos) = self.items.get(id as usize)
            && !pos.as_slice().iter().copied().all(&mut pred)
        {
            return false;
        }
        if let Some(tree) = self.assoc.get(id as usize) {
            for (k, v) in tree.iter() {
                if !pred(k) || !pred(v) {
                    return false;
                }
            }
        }
        true
    }

    #[inline]
    fn list_contains_text(&self, id: u32, target: Val) -> bool {
        if self.alists.contains(&id) {
            self.assoc
                .get(id as usize)
                .is_some_and(|a| a.iter().any(|(k, _)| k == target))
        } else {
            self.items
                .get(id as usize)
                .is_some_and(|p| p.as_slice().contains(&target))
        }
    }
}

fn safe_status_traits(cx: &EvalCx<'_>, list_id: u32) -> bool {
    if cx.list_len(list_id) > 64 {
        return false;
    }
    cx.list_all_entries(list_id, |entry| match entry.tag {
        0x29 => false,
        0x28 => {
            cx.list_len(entry.data) <= 32
                && cx.list_all_entries(entry.data, |inner| !matches!(inner.tag, 0x28 | 0x29))
        }
        _ => true,
    })
}

impl Schema {
    fn new(vm: &Vm) -> Self {
        let mut s = Self::default();
        for &(field, flag) in FIELD_FLAGS {
            for f in names(vm, field) {
                s.reasons.insert(f, flag);
            }
        }
        for name in [
            "atmos_adjacent_turfs",
            "overlays",
            "underlays",
            "baseturfs",
            "smoothing_groups",
            "canSmoothWith",
            "generating_biome",
            "air",
            "transform",
            "vis_contents",
            "vis_locs",
        ] {
            for f in names(vm, name) {
                s.metadata.insert(f, name);
            }
        }
        if !crate::engine::rustdream_disabled("cleanup_turf_metadata") {
            for name in [
                "managed_overlays",
                "fixed_underlay",
                "atmos_overlay_types",
                "managed_vis_overlays",
            ] {
                for f in names(vm, name) {
                    s.metadata.insert(f, name);
                }
            }
        }
        for name in [
            "_listen_lookup",
            "_signal_procs",
            "_datum_components",
            "_status_traits",
            "gc_destroyed",
            "_active_timers",
            "isprocessing",
        ] {
            for f in names(vm, name) {
                s.gas_forbidden.insert(f);
            }
        }
        s.init = names(vm, "flags_1");
        s.transparent = Some(Val {
            tag: 6,
            data: vm.alloc_name("turf_z_transparent"),
        });
        s.matrix_class = vm
            .class_paths
            .iter()
            .position(|p| p == "/matrix")
            .map(|i| i as u32);
        s.lighting_object_class = vm
            .class_paths
            .iter()
            .position(|p| p == "/datum/lighting_object")
            .map(|i| i as u32);
        s.needs_update_fields = names(vm, "needs_update");
        s.affected_turf_fields = names(vm, "affected_turf");
        s.listen_lookup_fields = names(vm, "_listen_lookup");
        s.signal_procs_fields = names(vm, "_signal_procs");
        s.components_fields = names(vm, "_datum_components");
        s.traits_fields = names(vm, "_status_traits");
        s.datum_flags_fields = names(vm, "datum_flags");
        s.qdeleting_ids = vm.string_ids("parent_qdeleting");
        s.element_detach_ids = vm.string_ids("element_detach");
        s.decal_detached_ids = vm.string_ids("turf_decal_detached");
        for &path in SAFE_DETACH_ELEMENTS {
            if path == "/datum/element/contextual_screentip_tools"
                && crate::engine::rustdream_disabled("cleanup_turf_metadata")
            {
                continue;
            }
            if let Some(c) = vm.class_paths.iter().position(|p| p == path)
                && vm.destructor(c).is_none()
            {
                s.safe_detach_elements.insert(c as u32);
            }
        }
        s
    }

    fn turf_destroy_safe(&self, vm: &Vm, class: u32) -> bool {
        if let Some(&cached) = self.safe_turf_destroy.borrow().get(&class) {
            return cached;
        }
        let safe = vm.destructor(class as usize).is_none()
            && match vm.class_method_with_owner(class as usize, "Destroy") {
                None => true,
                Some((owner, _)) => matches!(
                    vm.class_paths.get(owner).map(String::as_str),
                    Some(
                        "/datum"
                            | "/atom"
                            | "/turf"
                            | "/turf/open"
                            | "/turf/open/floor"
                            | "/turf/open/water"
                            | "/turf/open/lava"
                            | "/turf/open/misc/grass"
                            | "/turf/open/misc/asteroid/basalt"
                            | "/turf/open/misc/asteroid/planetary_basalt"
                            | "/turf/open/cliff"
                            | "/turf/open/space"
                            | "/turf/closed/wall"
                    )
                ),
            };
        self.safe_turf_destroy.borrow_mut().insert(class, safe);
        safe
    }

    /// 0 = unsafe, 1 = shared_turf (always safe), 2 = immutable planetary (safe on safe turf),
    /// 3 = private turf gas_mixture (safe on safe turf when sole-owned and clean).
    fn air_class_kind(&self, vm: &Vm, class: u32) -> u8 {
        if let Some(&cached) = self.safe_air_class.borrow().get(&class) {
            return cached;
        }
        let path = vm.class_paths.get(class as usize).map(String::as_str);
        let no_custom_destroy = vm.destructor(class as usize).is_none()
            && match vm.class_method_with_owner(class as usize, "Destroy") {
                None => true,
                Some((owner, _)) => vm.class_paths.get(owner).map(String::as_str) == Some("/datum"),
            };
        let kind = match path {
            Some("/datum/gas_mixture/immutable/planetary/shared_turf") => 1,
            Some("/datum/gas_mixture/immutable/planetary") if no_custom_destroy => 2,
            Some("/datum/gas_mixture/turf") if no_custom_destroy => 3,
            _ => 0,
        };
        self.safe_air_class.borrow_mut().insert(class, kind);
        kind
    }

    fn is_plain_matrix(&self, vm: &Vm, cx: &mut EvalCx<'_>, id: u32) -> bool {
        let builtin = vm
            .builtin_types
            .borrow()
            .get(&id)
            .is_some_and(|t| t.path == "/matrix");
        if !builtin {
            let Some(mc) = self.matrix_class else { return false };
            if vm.heap().class_of(id) != Some(mc) {
                return false;
            }
            if vm.destructor(mc as usize).is_some()
                || vm.class_method(mc as usize, "Destroy").is_some()
            {
                return false;
            }
        }
        cx.scratch.clear();
        vm.heap().own_fields(id, &mut cx.scratch);
        cx.scratch.iter().all(|&(_, v)| !matches!(v.tag, 0x28 | 0x29))
    }

    fn native_holders_allowed(&self, vm: &Vm, z: u16) -> bool {
        let Some(hc) = self.lighting_object_class else { return false };
        if vm.world.lighting.get().is_none() || vm.destructor(hc as usize).is_some() {
            return false;
        }
        if let Some((owner, _)) = vm.class_method_with_owner(hc as usize, "Destroy")
            && !matches!(
                vm.class_paths.get(owner).map(String::as_str),
                Some("/datum/lighting_object" | "/datum")
            )
        {
            return false;
        }
        let lists = vm.lists();
        let has_watcher_on_z = |watchers: Val| -> bool {
            if !watchers.truthy() {
                return false;
            }
            if watchers.tag != 0x28 || !lists.is_live(watchers.data) {
                return true;
            }
            if lists.is_alist(watchers.data) {
                return !lists.all_entries(watchers.data, |v| {
                    v.tag != 0x29 || !is_tile(v.data) || tile_xyz(v.data).2 != z
                });
            }
            lists.with_positions(watchers.data, |items| {
                items.iter().any(|&v| {
                    if !v.truthy() {
                        false
                    } else if v.tag == 0x29 && is_tile(v.data) {
                        tile_xyz(v.data).2 == z
                    } else {
                        true
                    }
                })
            })
        };
        if let Some(ss) = global(vm, "SSlighting")
            && let Some(watchers) = vm.field_by_name(ss, "rd_overlay_watchers")
            && has_watcher_on_z(watchers)
        {
            return false;
        }
        if let Some(watchers) = global(vm, "rd_overlay_watchers")
            && has_watcher_on_z(watchers)
        {
            return false;
        }
        true
    }

    fn is_clean_native_holder(&self, vm: &Vm, cx: &mut EvalCx<'_>, tile_id: u32, holder_id: u32) -> bool {
        let Some(hc) = self.lighting_object_class else { return false };
        if vm.heap().class_of(holder_id) != Some(hc) {
            return false;
        }
        if cx.counts.object(holder_id) != 1 {
            return false;
        }
        if self.needs_update_fields.iter().any(|&f| vm.heap().get(holder_id, f).is_some_and(|v| v.truthy())) {
            return false;
        }
        if !self.affected_turf_fields.iter().any(|&f| vm.heap().get(holder_id, f) == Some(Val::object(tile_id))) {
            return false;
        }
        cx.scratch.clear();
        vm.heap().own_fields(holder_id, &mut cx.scratch);
        for &(f, v) in &cx.scratch {
            if self.datum_flags_fields.contains(&f) && (v.as_f32() as u32) & 4 != 0 {
                return false;
            }
            if self.gas_forbidden.contains(&f) && v.truthy() {
                return false;
            }
        }
        true
    }

    fn is_clean_private_air(&self, vm: &Vm, cx: &mut EvalCx<'_>, id: u32) -> bool {
        if cx.counts.object(id) != 1 {
            return false;
        }
        cx.scratch.clear();
        vm.heap().own_fields(id, &mut cx.scratch);
        cx.scratch.iter().all(|&(f, v)| {
            (!self.datum_flags_fields.contains(&f) || (v.as_f32() as u32) & 4 == 0)
                && (!self.gas_forbidden.contains(&f) || !v.truthy())
                && v.tag != 0x29
        })
    }

    fn value(&self, vm: &Vm, cx: &mut EvalCx<'_>, f: u32, v: Val) -> u32 {
        self.value_for_turf_lazy(vm, cx, None, || None, f, v, false, false)
    }

    fn value_for_turf(
        &self,
        vm: &Vm,
        cx: &mut EvalCx<'_>,
        tile_id: Option<u32>,
        tile_class: Option<u32>,
        f: u32,
        v: Val,
        native_emitters: bool,
        native_holders: bool,
    ) -> u32 {
        self.value_for_turf_lazy(vm, cx, tile_id, || tile_class, f, v, native_emitters, native_holders)
    }

    #[allow(clippy::too_many_arguments)]
    fn value_for_turf_lazy(
        &self,
        vm: &Vm,
        cx: &mut EvalCx<'_>,
        tile_id: Option<u32>,
        tile_class: impl FnOnce() -> Option<u32>,
        f: u32,
        v: Val,
        native_emitters: bool,
        native_holders: bool,
    ) -> u32 {
        if !v.truthy() {
            return 0;
        }
        if let Some(&flag) = self.reasons.get(&f) {
            if self.datum_flags_fields.contains(&f) {
                return if (v.as_f32() as u32) & 4 != 0 { UNKNOWN } else { 0 };
            }
            if v.tag == 0x28 && cx.list_len(v.data) == 0 {
                return 0;
            }
            if flag == EMITTER && native_emitters {
                return 0;
            }
            if flag == HOLDER
                && native_holders
                && v.tag == 0x29
                && let Some(tid) = tile_id
                && self.is_clean_native_holder(vm, cx, tid, v.data)
            {
                cx.suppressed_holders.push(tid);
                return 0;
            }
            if flag == SHAFT && v.tag == 0x28 {
                if cx.list_contains_text(v.data, self.transparent.unwrap()) {
                    return SHAFT;
                }
                if tile_class().is_some_and(|c| self.turf_destroy_safe(vm, c))
                    && safe_status_traits(cx, v.data)
                {
                    return 0;
                }
                return UNKNOWN;
            }
            return flag;
        }
        if !matches!(v.tag, 0x29 | 0x28) {
            return 0;
        }
        let safe = match self.metadata.get(&f).copied() {
            Some("transform") => {
                v.tag == 0x29
                    && (vm.is_shared_transform(v.data)
                        || (tile_class().is_some_and(|c| self.turf_destroy_safe(vm, c))
                            && self.is_plain_matrix(vm, cx, v.data)))
            }
            Some("vis_contents" | "vis_locs" | "managed_vis_overlays") => {
                v.tag == 0x28 && cx.list_len(v.data) == 0
            }
            Some("atmos_adjacent_turfs")
                if v.tag == 0x28
                    && !crate::engine::rustdream_disabled("cleanup_fast_cert")
                    && cx.native_adj.contains(v.data) =>
            {
                true
            }
            Some("managed_overlays") if v.tag == 0x29 => class_path(vm, v)
                .is_some_and(|p| matches!(p, "/image" | "/mutable_appearance" | "/appearance")),
            Some("air") if v.tag == 0x29 => {
                let Some(air_class) = vm.heap().class_of(v.data) else {
                    return UNKNOWN;
                };
                match self.air_class_kind(vm, air_class) {
                    1 => true,
                    2 => tile_class().is_some_and(|c| self.turf_destroy_safe(vm, c)),
                    3 => {
                        tile_class().is_some_and(|c| self.turf_destroy_safe(vm, c))
                            && self.is_clean_private_air(vm, cx, v.data)
                    }
                    _ => false,
                }
            }
            Some("generating_biome") => class_path(vm, v)
                .is_some_and(|p| p == "/datum/biome" || p.starts_with("/datum/biome/")),
            Some(name) if v.tag == 0x28 && cx.list_len(v.data) <= 256 => {
                let safe_value = |v: Val| match v.tag {
                    0x28 => false,
                    0x29 if name == "atmos_adjacent_turfs" => is_tile(v.data),
                    0x29 if matches!(name, "overlays" | "underlays" | "managed_overlays") => {
                        class_path(vm, v).is_some_and(|p| {
                            matches!(p, "/image" | "/mutable_appearance" | "/appearance")
                        })
                    }
                    0x29 => false,
                    _ => true,
                };
                cx.list_all_entries(v.data, safe_value)
            }
            _ => false,
        };
        if safe { 0 } else { UNKNOWN }
    }
}

// Class defaults are shared by all coordinates of a given prototype. Keep
// only defaults which could require work, then honor explicit null shadows.
struct Local<'a> {
    schema: &'a Schema,
    defaults: HashMap<u32, (bool, Vec<u32>)>,
    fields: Vec<(u32, Val)>,
}
fn class_default_info<'a>(
    schema: &Schema,
    cx: &mut EvalCx<'_>,
    cache: &'a mut HashMap<u32, (bool, Vec<u32>)>,
    vm: &Vm,
    tiles: &TileMap,
    class: u32,
) -> &'a (bool, Vec<u32>) {
    cache.entry(class).or_insert_with(|| {
        let path = &vm.class_paths[class as usize];
        let shaft =
            path.split('/').any(|part| part == "openspace") && !tiles.see_through.is_class(class);
        let fields = vm
            .world
            .class_defaults
            .get(class as usize)
            .into_iter()
            .flatten()
            .filter(|&&(f, v)| schema.value_for_turf(vm, cx, None, Some(class), f, v, false, false) != 0)
            .map(|&(f, _)| f)
            .collect();
        (shaft, fields)
    })
}

impl Local<'_> {
    fn flags(&mut self, vm: &Vm, cx: &mut EvalCx<'_>, tiles: &TileMap, id: u32, class: u32) -> u32 {
        let (shaft, defaults) =
            class_default_info(self.schema, cx, &mut self.defaults, vm, tiles, class);
        let mut flags = if *shaft { SHAFT } else { 0 };
        for &f in defaults.iter() {
            if let Some(v) = vm.heap().get(id, f) {
                flags |= self.schema.value_for_turf(vm, cx, Some(id), Some(class), f, v, false, false);
            }
        }
        // Registered image rows are validated by rd_image_define. Any override,
        // including an unknown datum stored in a bound column, is still examined.
        if tiles.has_own(id) {
            tiles.stored_fields(id, &mut self.fields);
            for &(f, v) in &self.fields {
                flags |= self.schema.value_for_turf(vm, cx, Some(id), Some(class), f, v, false, false);
            }
        }
        flags
    }
}

type Flags = BTreeMap<u32, u32>;

pub(crate) fn obligations(
    vm: &Vm,
    rect: Rect,
    index: &Index,
    include_native: bool,
    native_release: bool,
    whole_plane: bool,
) -> Result<Flags, String> {
    let tiles = rect.check(vm)?;
    let schema = index.schema();
    let native_emitters = native_release && vm.world.lighting.get().is_some();
    let native_holders = native_release && whole_plane && schema.native_holders_allowed(vm, rect.z);
    let mut flags = Flags::new();
    let eval = RefCell::new(EvalCx::new(vm));
    let class_cache = RefCell::new(HashMap::<u32, (bool, Vec<u32>)>::new());
    tiles.visit_class_obligations(
        rect,
        |class| {
            let mut cache = class_cache.borrow_mut();
            let mut cx = eval.borrow_mut();
            let (shaft, defaults) = class_default_info(schema, &mut cx, &mut cache, vm, tiles, class);
            *shaft || !defaults.is_empty()
        },
        |id, class| {
            let mut cache = class_cache.borrow_mut();
            let mut cx = eval.borrow_mut();
            let (shaft, defaults) = class_default_info(schema, &mut cx, &mut cache, vm, tiles, class);
            let mut reason = if *shaft { SHAFT } else { 0 };
            for &f in defaults.iter() {
                if let Some(v) = vm.heap().get(id, f) {
                    reason |= schema.value_for_turf(
                        vm,
                        &mut cx,
                        Some(id),
                        Some(class),
                        f,
                        v,
                        native_emitters,
                        native_holders,
                    );
                }
            }
            if reason != 0 {
                *flags.entry(id).or_default() |= reason;
            }
        },
    );
    {
        let mut cx = eval.borrow_mut();
        tiles.visit_unbound_fields(rect, |id, class, f, v| {
            let reason = schema.value_for_turf(
                vm,
                &mut cx,
                Some(id),
                Some(class),
                f,
                v,
                native_emitters,
                native_holders,
            );
            if reason != 0 {
                *flags.entry(id).or_default() |= reason;
            }
        });
    }
    tiles.bindings.visit_tile_rect_obligations(
        rect,
        |f| schema.reasons.contains_key(&f),
        |fields, v| {
            let mut cx = eval.borrow_mut();
            fields.iter().any(|&f| schema.value(vm, &mut cx, f, v) != 0)
        },
        |id| tiles.class_of(id),
        |id, f, v| {
            let mut cx = eval.borrow_mut();
            let reason = schema.value_for_turf_lazy(
                vm,
                &mut cx,
                Some(id),
                || tiles.class_of(id),
                f,
                v,
                native_emitters,
                native_holders,
            );
            if reason != 0 {
                *flags.entry(id).or_default() |= reason;
            }
        },
    );
    let suppressed_holders = eval.into_inner().suppressed_holders;
    for id in tiles.occupied_tiles_in(rect) {
        *flags.entry(id).or_default() |= OCCUPIED;
    }
    if include_native {
        vm.world.light_cleanup_cells(rect, false, |id, source, _| {
            if source && native_emitters {
                return;
            }
            *flags.entry(id).or_default() |= if source { EMITTER } else { SHAFT };
        });
    }
    index.visit(vm, rect, |id, _, _, flag| {
        *flags.entry(id).or_default() |= flag
    });
    // Only suppress HOLDER on tiles released natively; tiles that DM must retire
    // or scrub lighting on (UNKNOWN/SHAFT/CORNER/SOURCE) need their DM lighting
    // holder deleted first so rd_retire_candidate does not skip them.
    if native_holders {
        for id in suppressed_holders {
            if let Some(reason) = flags.get_mut(&id)
                && *reason & (UNKNOWN | SHAFT | CORNER | SOURCE) != 0
            {
                *reason |= HOLDER;
            }
        }
    }
    Ok(flags)
}

pub(in super::super) fn trace_obligation(vm: &Vm, index: &Index, id: u32, flags: u32, newly_skipped: bool) {
    let map = vm.world.tiles.as_ref().unwrap();
    let tile_class = map.class_of(id);
    let mut fields = Vec::new();
    map.stored_fields(id, &mut fields);
    let mut eval = EvalCx::new(vm);
    let details: Vec<_> = fields.into_iter().filter_map(|(field, value)| {
        let reason = index.schema().value_for_turf(vm, &mut eval, Some(id), tile_class, field, value, false, false);
        (reason != 0).then(|| (vm.string_of(field), reason, value.tag, value.data))
    }).take(16).collect();
    drop(eval);
    let (x, y, z) = tile_xyz(id);
    let mut registrations = Vec::new();
    index.visit(vm, Rect { x, y, z, w: 1, h: 1 }, |_, owner, field, flag| {
        if registrations.len() < 16 { registrations.push((owner, vm.string_of(field), flag)); }
    });
    let occupants: Vec<_> = vm.world.contents.borrow().get(id).iter().take(16)
        .map(|&o| (o, vm.heap().class_of(o).and_then(|n| vm.class_paths.get(n as usize)))).collect();
    eprintln!("RELEASE-WRITER {}", serde_json::json!({
        "event": "checked_obligation", "world_time": vm.world.time.get(), "xyz": (x, y, z),
        "flags": flags, "caused_skip": newly_skipped, "fields": details,
        "occupants": occupants, "registrations": registrations, "birth": map.created_seq(id),
    }));
}

fn serial(cx: &BridgeCx, id: u32) -> Val {
    api::make_text(cx, &format!("{:08x}", cx.vm.heap().created_seq(id)))
}

pub(super) fn query(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let r = rect(cx, args)?;
    if usize::from(r.w) * usize::from(r.h) > CHECKED_LIMIT {
        return Err("cleanup query exceeds 4096 cells".into());
    }
    let mut index = cx.vm.engine.bands.cleanup.borrow_mut();
    if !index.sync(cx.vm)? {
        return Ok(pending(cx));
    }
    let offset = if args.len() > 5 {
        usize::try_from(api::arg_int(cx, args, 5)?).map_err(|_| "negative registration offset")?
    } else {
        0
    };
    let native_mode = if args.len() > 6 {
        api::arg_int(cx, args, 6)?
    } else {
        0
    };
    let native_release = native_mode > 0;
    let whole_plane = native_mode >= 2;
    let flags = obligations(cx.vm, r, &index, true, native_release, whole_plane)?;
    let mut rows = Vec::with_capacity(flags.len());
    for (id, flags) in flags {
        let occupants = cx.vm.world.contents.borrow().get(id).to_vec();
        rows.push(api::make_list(
            cx,
            &[
                Val::object(id),
                Val::num(flags as f32),
                serial(cx, id),
                object_list(cx, occupants),
            ],
        ));
    }
    let (count, registrations) = registration_rows(cx, &index, r, offset);
    Ok(BridgeOut::Value(api::make_assoc(
        cx,
        &[
            ("ready", Val::num(1.)),
            ("rows", api::make_list(cx, &rows)),
            ("registration_count", Val::num(count as f32)),
            ("registrations", registrations),
        ],
    )))
}

pub(super) fn pending(cx: &BridgeCx) -> BridgeOut {
    BridgeOut::Value(api::make_assoc(cx, &[("ready", Val::num(0.))]))
}

pub(super) fn sync(cx: &BridgeCx, _: &[Val]) -> BridgeResult {
    Ok(BridgeOut::Value(Val::num(
        cx.vm.engine.bands.cleanup.borrow_mut().sync(cx.vm)? as u8 as f32,
    )))
}

/// Natively detach safe signal registrations and audited signal-only turf
/// elements inside `rect` before obligation scanning. Any turf with components,
/// occupants, unknown/shaft state, aliased signal tables, or uncertified
/// `COMSIG_QDELETING` listeners is skipped and stays on DM cleanup.
pub(super) fn scrub_safe_signals(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let r = rect(cx, args)?;
    let budget = if args.len() > 5 {
        let us = u64::try_from(api::arg_int(cx, args, 5)?).map_err(|_| "negative scrub budget")?;
        (us > 0).then(|| std::time::Duration::from_micros(us))
    } else {
        None
    };
    let start = Instant::now();
    let vm = cx.vm;
    let map = tiles(cx)?;
    vm.engine.bands.cleanup.borrow_mut().ensure_init(vm);
    let mut by_row: BTreeMap<u16, Vec<u32>> = BTreeMap::new();
    let (listen_fields, sigproc_fields) = {
        let index = vm.engine.bands.cleanup.borrow();
        let s = index.schema();
        (s.listen_lookup_fields.clone(), s.signal_procs_fields.clone())
    };
    let is_sig_field = |f: u32| listen_fields.contains(&f) || sigproc_fields.contains(&f);
    let sig_in_bound = map.bindings.any_tile_column_has_field(is_sig_field);
    let mut seen = HashSet::new();
    struct TileClear {
        tile: u32,
        listen_field: Option<u32>,
        sigproc_field: Option<u32>,
        fast_unbound: bool,
    }
    let mut accepted = Vec::new();
    let mut remove_from_sigprocs: HashMap<(u32, u32, u32), Vec<Val>> = HashMap::new();
    let mut remove_from_lookups: HashMap<(u32, u32, u32), Vec<(Val, Val)>> = HashMap::new();
    let mut skipped = 0usize;
    let mut done = true;
    let mut next_y = r.y + r.h;
    {
        let index = vm.engine.bands.cleanup.borrow();
        let schema = index.schema();
        let has_unsafe_bound_col = map.bindings.any_tile_column_has_field(|f| {
            !is_sig_field(f)
                && schema
                    .reasons
                    .get(&f)
                    .is_some_and(|&fl| fl & (UNKNOWN | SHAFT | COMPONENT) != 0)
        });
        let sig_in_images = map.any_image_has_field(is_sig_field);
        let sig_in_defaults = map.level_may_have(r.z, |c| {
            vm.world
                .class_defaults
                .get(c as usize)
                .is_some_and(|d| d.iter().any(|&(f, v)| is_sig_field(f) && v.truthy()))
        });
        let is_comp_or_trait = |f: u32| {
            schema.components_fields.contains(&f) || schema.traits_fields.contains(&f)
        };
        let comp_or_trait_in_defaults = map.any_image_has_field(is_comp_or_trait)
            || map.level_may_have(r.z, |c| {
                vm.world
                    .class_defaults
                    .get(c as usize)
                    .is_some_and(|d| d.iter().any(|&(f, v)| is_comp_or_trait(f) && v.truthy()))
            });
        let can_fast_unset = !sig_in_bound && !sig_in_images && !sig_in_defaults;
        let lists = vm.lists();
        let mut eval = EvalCx::new(vm);
        let contents = vm.world.contents.borrow();
        let mut fields = Vec::new();
        let mut ext_listeners: Vec<(u32, u32, u32)> = Vec::new();
        let mut ext_targets: Vec<(u32, u32, u32, Vec<Val>)> = Vec::new();
        let mut sig_keys_buf: Vec<Val> = Vec::new();
        let mut listeners_buf: Vec<u32> = Vec::new();
        let mut targets_buf: Vec<Val> = Vec::new();
        let mut rows_done = 0usize;
        let mut chunks_done = 0usize;
        let chunk_rows: u16 = if crate::engine::rustdream_disabled("movable_bulk_fast") {
            r.h.max(1)
        } else {
            16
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
            seen.clear();
            by_row.clear();
            if sig_in_bound {
                map.bindings.visit_tile_rect_obligations(
                    chunk,
                    is_sig_field,
                    |fields, v| v.tag != 0 && fields.iter().any(|&f| is_sig_field(f)),
                    |id| map.class_of(id),
                    |id, f, v| {
                        if is_sig_field(f) && v.tag != 0 && seen.insert(id) {
                            let (_, y, _) = tile_xyz(id);
                            by_row.entry(y).or_default().push(id);
                        }
                    },
                );
            }
            map.visit_unbound_fields(chunk, |id, _, f, v| {
                if is_sig_field(f) && v.tag != 0 && seen.insert(id) {
                    let (_, y, _) = tile_xyz(id);
                    by_row.entry(y).or_default().push(id);
                }
            });
            for (row_y, row_ids) in std::mem::take(&mut by_row) {
                if rows_done > 0
                    && budget.is_some_and(|lim| start.elapsed() >= lim || accepted.len() >= 4096)
                {
                    done = false;
                    next_y = row_y;
                    break 'chunks;
                }
                rows_done += 1;
                for id in row_ids {
                let Some(tile_class) = map.class_of(id) else {
                    skipped += 1;
                    continue;
                };
                if !schema.turf_destroy_safe(vm, tile_class) || !contents.get(id).is_empty() {
                    skipped += 1;
                    continue;
                }
                // Reject any tile whose other fields trigger UNKNOWN, SHAFT, or COMPONENT.
                if has_unsafe_bound_col || sig_in_bound {
                    map.stored_fields(id, &mut fields);
                } else {
                    map.unbound_fields_of(id, &mut fields);
                }
                let mut other_unsafe = false;
                let mut listen_pair: Option<(u32, Val)> = None;
                let mut sigproc_pair: Option<(u32, Val)> = None;
                for &(f, v) in &fields {
                    if listen_fields.contains(&f) {
                        if v.tag != 0 && listen_pair.is_none() {
                            listen_pair = Some((f, v));
                        }
                        continue;
                    }
                    if sigproc_fields.contains(&f) {
                        if v.tag != 0 && sigproc_pair.is_none() {
                            sigproc_pair = Some((f, v));
                        }
                        continue;
                    }
                    let reason = schema.value_for_turf(vm, &mut eval, Some(id), Some(tile_class), f, v, true, true);
                    if reason & (UNKNOWN | SHAFT | COMPONENT) != 0 {
                        other_unsafe = true;
                        break;
                    }
                }
                if other_unsafe {
                    skipped += 1;
                    continue;
                }
                if comp_or_trait_in_defaults
                    && (schema.components_fields.iter().any(|&f| {
                        vm.heap()
                            .get(id, f)
                            .is_some_and(|v| v.truthy() && (v.tag != 0x28 || eval.list_len(v.data) != 0))
                    }) || schema.traits_fields.iter().any(|&f| {
                        vm.heap().get(id, f).is_some_and(|v| {
                            v.tag == 0x28 && eval.list_contains_text(v.data, schema.transparent.unwrap())
                        })
                    }))
                {
                    skipped += 1;
                    continue;
                }
                if !can_fast_unset {
                    if listen_pair.is_none() {
                        listen_pair = listen_fields.iter().find_map(|&f| {
                            let v = vm.heap().get(id, f)?;
                            (v.tag != 0).then_some((f, v))
                        });
                    }
                    if sigproc_pair.is_none() {
                        sigproc_pair = sigproc_fields.iter().find_map(|&f| {
                            let v = vm.heap().get(id, f)?;
                            (v.tag != 0).then_some((f, v))
                        });
                    }
                }
                ext_listeners.clear();
                ext_targets.clear();
                let mut safe = true;

                if let Some((_, lv)) = listen_pair {
                    if lv.tag != 0x28 || !lists.is_live(lv.data) || eval.counts.list(lv.data) != 1 {
                        safe = false;
                    } else {
                        let lid = lv.data;
                        sig_keys_buf.clear();
                        if eval.alists.contains(&lid) {
                            if let Some(a) = eval.assoc.get(lid as usize) {
                                sig_keys_buf.extend(a.iter().map(|(k, _)| k));
                            }
                        } else if let Some(p) = eval.items.get(lid as usize) {
                            sig_keys_buf.extend_from_slice(p.as_slice());
                        }
                        'sigs: for &sig_key in &sig_keys_buf {
                            if is_text_val(vm, sig_key, &schema.element_detach_ids, "element_detach")
                                || is_text_val(
                                    vm,
                                    sig_key,
                                    &schema.decal_detached_ids,
                                    "turf_decal_detached",
                                )
                            {
                                safe = false;
                                break;
                            }
                            let is_qdel =
                                is_text_val(vm, sig_key, &schema.qdeleting_ids, "parent_qdeleting");
                            let lval_opt = eval
                                .assoc
                                .get(lid as usize)
                                .and_then(|a| a.get(lists.key(sig_key)));
                            let Some(lval) = lval_opt else {
                                safe = false;
                                break;
                            };
                            listeners_buf.clear();
                            if lval.tag == 0x29 {
                                listeners_buf.push(lval.data);
                            } else if lval.tag == 0x28 && lists.is_live(lval.data) {
                                if eval.alists.contains(&lval.data) {
                                    if let Some(a) = eval.assoc.get(lval.data as usize) {
                                        for (k, _) in a.iter() {
                                            if k.tag != 0x29 {
                                                safe = false;
                                                break 'sigs;
                                            }
                                            listeners_buf.push(k.data);
                                        }
                                    }
                                } else if let Some(p) = eval.items.get(lval.data as usize) {
                                    for &v in p.as_slice() {
                                        if v.tag != 0x29 {
                                            safe = false;
                                            break 'sigs;
                                        }
                                        listeners_buf.push(v.data);
                                    }
                                }
                            } else {
                                safe = false;
                                break;
                            }
                            for &listener_id in &listeners_buf {
                                if listener_id == id {
                                    continue;
                                }
                                let Some(lclass) = vm.heap().class_of(listener_id) else {
                                    safe = false;
                                    break 'sigs;
                                };
                                if is_qdel && !schema.safe_detach_elements.contains(&lclass) {
                                    safe = false;
                                    break 'sigs;
                                }
                                let lsp_val = sigproc_fields.iter().find_map(|&f| {
                                    let v = vm.heap().get(listener_id, f)?;
                                    (v.tag != 0).then_some((f, v))
                                });
                                if let Some((lsp_field, spv)) = lsp_val {
                                    if spv.tag != 0x28 || !lists.is_live(spv.data) {
                                        safe = false;
                                        break 'sigs;
                                    }
                                    let lsp_id = spv.data;
                                    let tp_opt = eval
                                        .assoc
                                        .get(lsp_id as usize)
                                        .and_then(|a| a.get(lists.key(Val::object(id))));
                                    if let Some(tp_val) = tp_opt {
                                        if tp_val.tag != 0x28
                                            || !lists.is_live(tp_val.data)
                                            || eval.alists.contains(&tp_val.data)
                                        {
                                            safe = false;
                                            break 'sigs;
                                        }
                                        let lid_assoc = eval.assoc.get(lid as usize);
                                        let all_in_lookup = eval
                                            .items
                                            .get(tp_val.data as usize)
                                            .is_some_and(|ks| {
                                                ks.as_slice().iter().all(|&k| {
                                                    lid_assoc.is_some_and(|a| a.get(lists.key(k)).is_some())
                                                })
                                            });
                                        if !all_in_lookup {
                                            safe = false;
                                            break 'sigs;
                                        }
                                        let entry = (listener_id, lsp_field, lsp_id);
                                        if !ext_listeners.contains(&entry) {
                                            ext_listeners.push(entry);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                if safe && let Some((_, sv)) = sigproc_pair {
                    if sv.tag != 0x28 || !lists.is_live(sv.data) || eval.counts.list(sv.data) != 1 {
                        safe = false;
                    } else {
                        let sp_id = sv.data;
                        targets_buf.clear();
                        if eval.alists.contains(&sp_id) {
                            if let Some(a) = eval.assoc.get(sp_id as usize) {
                                targets_buf.extend(a.iter().map(|(k, _)| k));
                            }
                        } else if let Some(p) = eval.items.get(sp_id as usize) {
                            targets_buf.extend_from_slice(p.as_slice());
                        }
                        for &tval in &targets_buf {
                            if tval.tag != 0x29 {
                                safe = false;
                                break;
                            }
                            let tid = tval.data;
                            if tid == id {
                                continue;
                            }
                            if vm.heap().class_of(tid).is_none() {
                                safe = false;
                                break;
                            }
                            let Some(tp_val) = eval
                                .assoc
                                .get(sp_id as usize)
                                .and_then(|a| a.get(lists.key(tval)))
                            else {
                                safe = false;
                                break;
                            };
                            if tp_val.tag != 0x28
                                || !lists.is_live(tp_val.data)
                                || eval.alists.contains(&tp_val.data)
                            {
                                safe = false;
                                break;
                            }
                            let tl_pair = listen_fields.iter().find_map(|&f| {
                                let v = vm.heap().get(tid, f)?;
                                (v.tag != 0).then_some((f, v))
                            });
                            if let Some((tl_f, tlv)) = tl_pair {
                                if tlv.tag != 0x28 || !lists.is_live(tlv.data) {
                                    safe = false;
                                    break;
                                }
                                let sigs = eval
                                    .items
                                    .get(tp_val.data as usize)
                                    .map(|p| p.as_slice().to_vec())
                                    .unwrap_or_default();
                                ext_targets.push((tid, tl_f, tlv.data, sigs));
                            }
                        }
                    }
                }

                if !safe {
                    skipped += 1;
                    continue;
                }
                for &entry in &ext_listeners {
                    remove_from_sigprocs
                        .entry(entry)
                        .or_default()
                        .push(Val::object(id));
                }
                for (tid, tl_f, tl_id, sigs) in ext_targets.drain(..) {
                    let entry = remove_from_lookups.entry((tid, tl_f, tl_id)).or_default();
                    for sig in sigs {
                        entry.push((sig, Val::object(id)));
                    }
                }
                accepted.push(TileClear {
                    tile: id,
                    listen_field: listen_pair.map(|(f, _)| f),
                    sigproc_field: sigproc_pair.map(|(f, _)| f),
                    fast_unbound: can_fast_unset,
                });
                }
            }
            chunks_done += 1;
            chunk_y += chunk_h;
        }
    }

    let lists = vm.lists();
    let inc_sync = !crate::engine::rustdream_disabled("cleanup_inc_sync");
    let mut listener_updates: Vec<(u32, u32, u32, Vec<(u32, Val)>)> = Vec::new();
    for ((listener_id, lsp_field, lsp_id), tile_vals) in remove_from_sigprocs {
        if !lists.is_live(lsp_id) {
            continue;
        }
        if inc_sync {
            let (ok, removed) = lists.scrub_signal_procs_keys(lsp_id, &tile_vals);
            if ok && !removed.is_empty() {
                listener_updates.push((listener_id, lsp_field, lsp_id, removed));
            }
        } else if lists.is_alist(lsp_id) {
            for tv in tile_vals {
                lists.remove_key(lsp_id, tv);
            }
        } else {
            lists.subtract_items(lsp_id, &tile_vals);
        }
    }
    for ((tid, tl_f, tl_id), pairs) in remove_from_lookups {
        if !lists.is_live(tl_id) {
            continue;
        }
        let mut by_sig: HashMap<(u8, u32), (Val, Vec<Val>)> = HashMap::new();
        for (sig, tv) in pairs {
            by_sig
                .entry((sig.tag, sig.data))
                .or_insert_with(|| (sig, Vec::new()))
                .1
                .push(tv);
        }
        let mut drop_sigs = Vec::new();
        for (_, (sig, tvs)) in by_sig {
            let Some(cur) = lists.get(tl_id, sig) else {
                continue;
            };
            if cur.tag == 0x29 {
                if tvs.contains(&cur) {
                    drop_sigs.push(sig);
                }
            } else if cur.tag == 0x28 && lists.is_live(cur.data) {
                lists.subtract_items(cur.data, &tvs);
                match lists.len(cur.data) {
                    0 => drop_sigs.push(sig),
                    1 => {
                        let sole = lists.items(cur.data)[0];
                        lists.set(tl_id, sig, sole);
                    }
                    _ => {}
                }
            }
        }
        if !drop_sigs.is_empty() {
            if lists.is_alist(tl_id) {
                for sig in drop_sigs {
                    lists.remove_key(tl_id, sig);
                }
            } else {
                lists.subtract_items(tl_id, &drop_sigs);
            }
        }
        if lists.len(tl_id) == 0 {
            vm.heap().set(tid, tl_f, Val::null());
        }
    }
    let scrubbed = accepted.len();
    let mut fast_clears: Vec<(u32, Option<u32>, Option<u32>)> = Vec::new();
    let mut scrubbed_ids: Vec<u32> = Vec::with_capacity(scrubbed);
    for clear in accepted {
        scrubbed_ids.push(clear.tile);
        if clear.fast_unbound {
            fast_clears.push((clear.tile, clear.listen_field, clear.sigproc_field));
        } else {
            if let Some(f) = clear.listen_field {
                vm.heap().set(clear.tile, f, Val::null());
            }
            if let Some(f) = clear.sigproc_field {
                vm.heap().set(clear.tile, f, Val::null());
            }
        }
    }
    if !fast_clears.is_empty() {
        map.scrub_unbound_fields(r.z, &fast_clears);
    }
    {
        let mut index = vm.engine.bands.cleanup.borrow_mut();
        for (listener_id, lsp_field, lsp_id, removed) in &listener_updates {
            index.apply_scrubbed_listener_removals(vm, *listener_id, *lsp_field, *lsp_id, removed);
        }
        index.apply_scrubbed_tiles(vm, r.z, &scrubbed_ids);
    }
    Ok(BridgeOut::Value(api::make_assoc(
        cx,
        &[
            ("scrubbed", Val::num(scrubbed as f32)),
            ("skipped", Val::num(skipped as f32)),
            ("done", Val::num(done as u8 as f32)),
            ("next_y", Val::num(next_y as f32)),
        ],
    )))
}

/// Final read-only publication after a checked release. The optional work limit
/// lets a wide caller fall back to its watched bands on an expensive live face.
/// 1 = clean, 0 = dirty, -1 = journal pending, -2 = time limit.
pub(super) fn released(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let start = Instant::now();
    let limit = if args.len() > 7 {
        let us = u64::try_from(api::arg_int(cx, args, 7)?).map_err(|_| "negative seal budget")?;
        Some(std::time::Duration::from_micros(us))
    } else {
        None
    };
    let result = |n| Ok(BridgeOut::Value(Val::num(n)));
    let rect = rect(cx, args)?;
    let vm = cx.vm;
    let proto = Proto { class: api::arg_class(cx, args, 5)?, area: area(cx, args[6])? };
    let mut index = vm.engine.bands.cleanup.borrow_mut();
    if !index.sync(vm)? {
        return result(-1.);
    }
    let map = tiles(cx)?;
    if vm.world.light_plane_registered(rect) {
        return result(0.);
    }
    let mut local = Local { schema: index.schema(), defaults: Default::default(), fields: vec![] };
    let mut eval = EvalCx::new(vm);
    let contents = vm.world.contents.borrow();
    let first = rect.id(0);
    if local.flags(vm, &mut eval, map, first, proto.class) != 0 || index.schema().init.iter().any(|&f| {
        vm.heap().get(first, f).is_some_and(|v| v.as_f32() as u32 & 32 != 0)
    }) {
        return result(0.);
    }
    drop(eval);
    let rows = if limit.is_some() { (1024 / rect.w).max(1) } else { rect.h };
    let mut y = rect.y;
    while y < rect.y + rect.h {
        if limit.is_some_and(|limit| start.elapsed() >= limit) {
            return result(-2.);
        }
        let strip = Rect { y, h: rows.min(rect.y + rect.h - y), ..rect };
        if !map.matches_pristine(strip, proto)
            || contents.vis.has_any_in(strip)
            || vm.world.dir_set.has_bits_in(strip)
            || strip.boundary_air(vm, map, Some(proto), |_, _, _, _| true)
        {
            return result(0.);
        }
        let mut dirty = false;
        index.visit(vm, strip, |_, _, _, _| dirty = true);
        vm.world.light_cleanup_cells(strip, true, |_, _, _| dirty = true);
        if dirty {
            return result(0.);
        }
        y += strip.h;
    }
    result(1.)
}

#[derive(Default)]
pub(super) struct Census {
    next_row: u16,
    flags: Flags,
}

/// Keep the release watch open across census slices. Writes to previously
/// visited cells, lighting changes and cross-coordinate registrations all enter
/// the same journal as writes during replacement. Finish syncs it before sealing.
pub(super) fn certificate(
    cx: &BridgeCx,
    op: &bands::Operation,
    census: &mut Census,
    max_rows: u16,
) -> Result<Option<Val>, String> {
    let vm = cx.vm;
    let tiles = op.rect.check(vm)?;
    let index = vm.engine.bands.cleanup.borrow();
    let height = max_rows.min(op.rect.h - census.next_row);
    let strip = Rect { y: op.rect.y + census.next_row, h: height, ..op.rect };
    let proto_init_default = index.schema().init.iter().any(|&f| {
        class_default_value(
            &vm.world.class_defaults,
            &vm.world.class_tags,
            op.proto.class,
            f,
        )
        .is_some_and(|v| v.as_f32() as u32 & 32 != 0)
    });
    let pristine_strip = !proto_init_default
        && tiles.matches_pristine(strip, op.proto)
        && tiles.births_match(strip, &op.births, op.rect);
    let fast_pristine = pristine_strip
        && !crate::engine::rustdream_disabled("cleanup_fast_cert")
        && tiles.occupied_tiles_in(strip).is_empty()
        && {
            let mut eval = EvalCx::new(vm);
            let mut cache = HashMap::new();
            let (shaft, defaults) =
                class_default_info(index.schema(), &mut eval, &mut cache, vm, tiles, op.proto.class);
            !*shaft && defaults.is_empty()
        };
    let mut flags = if fast_pristine {
        let mut flags = Flags::new();
        index.visit(vm, strip, |id, _, _, flag| {
            *flags.entry(id).or_default() |= flag;
        });
        flags
    } else {
        obligations(vm, strip, &index, false, false, false)?
    };
    vm.world
        .light_cleanup_cells(strip, true, |id, source, receiver| {
            *flags.entry(id).or_default() |= if source {
                EMITTER
            } else if receiver {
                RECEIVER
            } else {
                SHAFT
            };
        });
    if !pristine_strip {
        let first = usize::from(census.next_row) * usize::from(op.rect.w);
        for (offset, id) in strip.ids().enumerate() {
            let i = first + offset;
            let mut reason = 0;
            if tiles.class_of(id) != Some(op.proto.class) {
                reason |= PROTOTYPE;
            }
            if tiles.area_of(id) != Some(op.proto.area) {
                reason |= AREA;
            }
            if op.births.serial(i) != Some(tiles.created_seq(id)) {
                reason |= GENERATION;
            }
            if index.schema().init.iter().any(|&f| {
                vm.heap()
                    .get(id, f)
                    .is_some_and(|v| v.as_f32() as u32 & 32 != 0)
            }) {
                reason |= INITIALIZED;
            }
            if reason != 0 {
                *flags.entry(id).or_default() |= reason;
            }
        }
    }
    census.flags.extend(flags);
    census.next_row += height;
    if census.next_row < op.rect.h {
        return Ok(None);
    }
    // A write behind either cursor invalidates the receipt, even if it put
    // the same value back. Include writes since the first verification slice.
    let flags = &mut census.flags;
    for &i in &op.modified {
        *flags.entry(op.rect.id(i)).or_default() |= WRITTEN;
    }
    if let Some(trace) = &vm.engine.bridge.light_trace {
        trace.certificate(vm, op.rect, flags);
    }
    const LIMIT: usize = 64;
    let mut rows = Vec::new();
    for (&id, &reason) in flags.iter().take(LIMIT) {
        let occupants = vm.world.contents.borrow().get(id).to_vec();
        rows.push(api::make_list(
            cx,
            &[
                Val::object(id),
                Val::num(reason as f32),
                serial(cx, id),
                object_list(cx, occupants),
            ],
        ));
    }
    let (count, registrations) = registration_rows(cx, &index, op.rect, 0);
    let plane_links = vm.world.light_plane_registered(op.rect);
    let coords =
        |items: &BTreeSet<usize>| object_list(cx, items.iter().map(|&i| op.rect.id(i)).collect());
    let resized = op.was_resized(tiles);
    Ok(Some(api::make_assoc(
        cx,
        &[
            (
                "clean",
                Val::num(
                    (flags.is_empty() && !plane_links && !resized) as u8
                        as f32,
                ),
            ),
            (
                "resized",
                Val::num(resized as u8 as f32),
            ),
            ("checked", Val::num(op.total() as f32)),
            ("plane_links", Val::num(plane_links as u8 as f32)),
            ("exception_count", Val::num(flags.len() as f32)),
            ("exceptions", api::make_list(cx, &rows)),
            ("registration_count", Val::num(count as f32)),
            ("registrations", registrations),
            ("written_behind", coords(&op.modified)),
            ("conflicts", coords(&op.skipped)),
        ],
    )))
}

fn registration_rows(cx: &BridgeCx, index: &Index, r: Rect, offset: usize) -> (usize, Val) {
    let mut registrations = Vec::new();
    let mut count = 0;
    index.visit(cx.vm, r, |id, owner, f, _| {
        if count >= offset && registrations.len() < 64 {
            registrations.push(api::make_list(
                cx,
                &[
                    Val::object(id),
                    owner.map_or(Val::null(), Val::object),
                    api::make_text(cx, &cx.vm.string_of(f)),
                ],
            ));
        }
        count += 1;
    });
    (count, api::make_list(cx, &registrations))
}

/// Native equivalent of `/datum/proc/_clear_signal_refs()`: detaches every
/// incoming listener in `src._listen_lookup` and every outgoing registration
/// in `src._signal_procs`, using incremental cleanup-journal filtering so
/// detaching non-tile datums from singleton elements does not dirty their owners.
pub(super) fn clear_signal_refs(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let target = args[0];
    if target.tag != 0x29 || cx.vm.heap().class_of(target.data).is_none() {
        return Ok(BridgeOut::Value(Val::num(0.)));
    }
    clear_signal_refs_inner(cx.vm, target.data);
    Ok(BridgeOut::Value(Val::num(1.)))
}

fn remove_one_list_entry(vm: &Vm, list_id: u32, key: Val) {
    let lists = vm.lists();
    if lists.is_alist(list_id) {
        lists.remove_key(list_id, key);
    } else if let Some(pos) = lists.last_position(list_id, key) {
        lists.cut(list_id, pos..pos + 1);
    }
}

pub(super) fn clear_signal_refs_inner(vm: &Vm, src_id: u32) {
    let listen_fields = vm.string_ids("_listen_lookup");
    let sigproc_fields = vm.string_ids("_signal_procs");
    let lists = vm.lists();
    let src_val = Val::object(src_id);

    let find_field = |obj: u32, fields: &[u32]| -> Option<(u32, u32)> {
        fields.iter().find_map(|&f| {
            let v = vm.heap().get(obj, f)?;
            (v.tag == 0x28 && lists.is_live(v.data)).then_some((f, v.data))
        })
    };

    // Part 1: incoming listeners (`src._listen_lookup`).
    if let Some((src_ll_field, src_ll_id)) = find_field(src_id, &listen_fields) {
        let entries = lists.assoc_pairs(src_ll_id);
        let mut incoming: Vec<(Val, u32)> = Vec::new();
        for (sig, entry) in entries {
            if entry.tag == 0x29 {
                incoming.push((sig, entry.data));
            } else if entry.tag == 0x28 && lists.is_live(entry.data) {
                for listener in lists.items(entry.data) {
                    if listener.tag == 0x29 {
                        incoming.push((sig, listener.data));
                    }
                }
            }
        }
        vm.heap().set(src_id, src_ll_field, Val::null());
        for (sig, listener_id) in incoming {
            if listener_id == src_id || vm.heap().class_of(listener_id).is_none() {
                continue;
            }
            let Some((_, lsp_id)) = find_field(listener_id, &sigproc_fields) else {
                continue;
            };
            let Some(tp_val) = lists.get(lsp_id, src_val) else {
                continue;
            };
            if tp_val.tag != 0x28 || !lists.is_live(tp_val.data) {
                continue;
            }
            remove_one_list_entry(vm, tp_val.data, sig);
            if lists.len(tp_val.data) == 0 {
                remove_one_list_entry(vm, lsp_id, src_val);
            }
        }
    }

    // Part 2: outgoing registrations (`src._signal_procs`).
    if let Some((src_sp_field, src_sp_id)) = find_field(src_id, &sigproc_fields) {
        let outgoing: Vec<(u32, Vec<Val>)> = lists
            .assoc_pairs(src_sp_id)
            .into_iter()
            .filter_map(|(target_val, tp_val)| {
                if target_val.tag != 0x29 || target_val.data == src_id {
                    return None;
                }
                if tp_val.tag != 0x28 || !lists.is_live(tp_val.data) {
                    return None;
                }
                let sigs: Vec<Val> = if lists.is_alist(tp_val.data) {
                    lists.assoc_pairs(tp_val.data).into_iter().map(|(k, _)| k).collect()
                } else {
                    lists.items(tp_val.data)
                };
                Some((target_val.data, sigs))
            })
            .collect();
        vm.heap().set(src_id, src_sp_field, Val::null());
        for (target_id, sigs) in outgoing {
            if vm.heap().class_of(target_id).is_none() {
                continue;
            }
            let Some((tll_field, tll_id)) = find_field(target_id, &listen_fields) else {
                continue;
            };
            for sig in sigs {
                let Some(entry) = lists.get(tll_id, sig) else {
                    continue;
                };
                if entry == src_val {
                    remove_one_list_entry(vm, tll_id, sig);
                    if lists.len(tll_id) == 0 {
                        vm.heap().set(target_id, tll_field, Val::null());
                        break;
                    }
                } else if entry.tag == 0x28 && lists.is_live(entry.data) {
                    let listeners_id = entry.data;
                    remove_one_list_entry(vm, listeners_id, src_val);
                    match lists.len(listeners_id) {
                        0 => {
                            remove_one_list_entry(vm, tll_id, sig);
                            if lists.len(tll_id) == 0 {
                                vm.heap().set(target_id, tll_field, Val::null());
                                break;
                            }
                        }
                        1 => {
                            let sole = lists.index_get(listeners_id, Val::num(1.));
                            lists.set(tll_id, sig, sole);
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}
