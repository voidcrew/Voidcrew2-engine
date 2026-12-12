//! Image declarations belong to one VM. Keep only owned strings after the bridge call.
use super::bridge::{class_field, shared_air, table};
use super::stack::{Plane, plane_blacklisted};
use crate::engine::bridge::{self as api, BridgeCx, BridgeOut, BridgeResult};
use crate::runtime::Val;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

mod smoothed;
pub(crate) use smoothed::Smoothed;

#[derive(Clone, Debug, PartialEq)]
struct Declaration {
    states: BTreeSet<String>,
    emitting: BTreeSet<String>,
    evidence: Evidence,
    smoothed: Option<Smoothed>,
    static_overlay: Option<Val>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Evidence {
    Probe,
    Reviewed,
}

#[derive(Default)]
pub(crate) struct Registry(RefCell<Option<BTreeMap<String, Declaration>>>);

impl Registry {
    pub(crate) fn is_smoothed(&self, path: &str) -> bool {
        self.0.borrow().as_ref().is_some_and(|m| m.get(path).is_some_and(|d| d.smoothed.is_some()))
    }

    pub(super) fn smoothed(&self, path: &str) -> Option<Smoothed> {
        self.0.borrow().as_ref()?.get(path)?.smoothed.clone()
    }

    pub(super) fn static_overlay(&self, path: &str) -> Option<Val> {
        self.0.borrow().as_ref()?.get(path)?.static_overlay
    }

    pub(super) fn is_legacy(&self) -> bool {
        self.0.borrow().is_none()
    }

    pub(super) fn reviewed(&self, path: &str) -> bool {
        self.0.borrow().as_ref().map_or_else(
            || super::bridge::legacy_reviewed(path),
            |m| m.contains_key(path),
        )
    }

    pub(super) fn reviewed_state(&self, path: &str, state: &str) -> bool {
        self.0.borrow().as_ref().map_or_else(
            || super::bridge::legacy_state(path, state),
            |m| m.get(path).is_some_and(|d| d.states.contains(state)),
        )
    }

    pub(super) fn permits_null(&self, path: &str) -> bool {
        self.0
            .borrow()
            .as_ref()
            .is_none_or(|m| m.get(path).is_some_and(|d| d.states.contains("")))
    }

    pub(super) fn emitting(&self, path: &str, state: &str) -> bool {
        self.0.borrow().as_ref().map_or_else(
            || super::bridge::legacy_emitting(path, state),
            |m| m.get(path).is_some_and(|d| d.emitting.contains(state)),
        )
    }

    fn record(&self, path: &str, claim: Result<Declaration, String>) -> Result<(), String> {
        // Even a refused first claim ends the implicit legacy allowlist.
        let mut registry = self.0.borrow_mut();
        let classes = registry.get_or_insert_with(BTreeMap::new);
        let claim = claim.inspect_err(|_| {
            classes.remove(path);
        })?;
        if let Some(old) = classes.get(path) {
            return if old == &claim {
                Ok(())
            } else {
                classes.remove(path);
                Err("conflicting declaration for certified class".into())
            };
        }
        classes.insert(path.to_owned(), claim);
        Ok(())
    }
}

fn field(cx: &BridgeCx, row: Val, key: &str) -> Result<Val, String> {
    if row.tag != 0x28 {
        return Err("expected an associative list".into());
    }
    cx.vm
        .lists()
        .get(row.data, api::make_text(cx, key))
        .ok_or_else(|| format!("missing {key}"))
}

fn strings(cx: &BridgeCx, list: Val) -> Result<BTreeSet<String>, String> {
    api::list_items(cx, list)?
        .into_iter()
        .map(|v| api::arg_text(cx, &[v], 0))
        .collect()
}

fn image_var(key: &str) -> Result<(), String> {
    let reason = match key {
        "_listen_lookup" | "_signal_procs" => "registered signal listener",
        "_datum_components" => "registered component",
        "light" | "light_sources" | "rd_light_registered" => "per-instance light source",
        "_active_timers" => "registered timer",
        "isprocessing" => "processing registration",
        _ if super::bridge::image_field(key) => return Ok(()),
        _ => "unsupported per-instance variable",
    };
    Err(format!("{reason}: self.{key}"))
}

fn check_state(states: &BTreeSet<String>, state: &str) -> Result<(), String> {
    if states.contains(state) {
        Ok(())
    } else {
        Err(format!("icon_state '{state}' outside the declared domain"))
    }
}

fn icon(cx: &BridgeCx, value: Val) -> Result<String, String> {
    if value.tag == 0 {
        Ok(String::new())
    } else {
        api::arg_text(cx, &[value], 0)
    }
}

fn check_plane_probe(
    cx: &BridgeCx,
    class: u32,
    probe: Val,
    row_plane: Option<Val>,
    requested: i64,
) -> Result<(), String> {
    let samples_val = field(cx, probe, "plane_samples").ok().filter(|v| v.tag != 0);
    let Some(row_plane) = row_plane else {
        if samples_val.is_some() {
            return Err("unexpected plane_samples without self.plane".into());
        }
        return Ok(());
    };
    let samples_val = samples_val.ok_or("unsupported per-instance variable: self.plane")?;
    let samples = api::list_items(cx, samples_val)?;
    if samples.len() as i64 != requested {
        return Err("incomplete plane_samples coverage for self.plane".into());
    }
    let vm = cx.vm;
    let mapping = super::bridge::global(vm, "SSmapping")
        .ok_or("self.plane write requires active SSmapping plane offsets")?;
    if !vm
        .field_by_name(mapping, "max_plane_offset")
        .is_some_and(|v| v.truthy())
    {
        return Err("self.plane written while SSmapping.max_plane_offset is zero".into());
    }
    let class_plane = class_field(vm, class, "plane")
        .filter(|v| v.tag == 0x2a && v.as_f32().is_finite())
        .ok_or("self.plane write requires numeric class plane default")?;
    if plane_blacklisted(vm, class_plane) {
        return Err("self.plane written for a blacklisted plane".into());
    }
    let turf_init = match vm.text_to_path("/turf") {
        Val { tag: 0x0a, data } => vm
            .class_method(data as usize, "Initialize")
            .and_then(|idx| vm.proc_paths.get(idx))
            .map(String::as_str)
            .unwrap_or("/turf/Initialize"),
        _ => "/turf/Initialize",
    };
    let max_z = vm.world.tiles.as_deref().map_or(0, |t| t.dims().2);
    for sample in samples {
        let writers = api::list_items(cx, field(cx, sample, "writers")?)?;
        if writers.len() != 1 || api::arg_text(cx, &[writers[0]], 0)? != turf_init {
            return Err("unsupported per-instance self.plane writer".into());
        }
        let z_int = api::arg_int(cx, &[field(cx, sample, "z")?], 0)?;
        let z = u16::try_from(z_int)
            .ok()
            .filter(|&z| z > 0 && z <= max_z)
            .ok_or("invalid sample z for self.plane")?;
        let plane =
            Plane::read(vm, z).ok_or("invalid stack topology for self.plane sample")?;
        let expected = plane
            .shifted(vm, class_plane)
            .ok_or("invalid shifted plane for self.plane")?;
        let value = field(cx, sample, "value")?;
        if value != expected || value != row_plane {
            return Err("unsupported probe value for self.plane".into());
        }
    }
    Ok(())
}

fn check_probe(
    cx: &BridgeCx,
    class: u32,
    probe: Val,
    states: &BTreeSet<String>,
    smoothed: Option<&Smoothed>,
    static_overlay: Option<Val>,
) -> Result<(), String> {
    let vm = cx.vm;
    let path = &vm.class_paths[class as usize];
    if api::arg_text(cx, &[field(cx, probe, "type")?], 0)? != *path {
        return Err("probe type differs from declaration".into());
    }
    let requested = api::arg_int(cx, &[field(cx, probe, "requested")?], 0)?;
    if requested < 2 || requested != api::arg_int(cx, &[field(cx, probe, "completed")?], 0)? {
        return Err("incomplete probe sample coverage".into());
    }
    if let Some(appearance) = smoothed {
        appearance.check_samples(cx, class, probe, requested)?;
    }
    let row = field(cx, probe, "row")?;
    let default = |key: &str| class_field(vm, class, key).unwrap_or_else(Val::null);
    let mut row_plane = None;
    for (k, v) in api::assoc_items(cx, row)? {
        let key = api::arg_text(cx, &[k], 0)?;
        if key == "plane" {
            row_plane = Some(v);
            continue;
        }
        if let Some(appearance) = smoothed
            && appearance.check_probe_field(cx, &key, v)?
        {
            continue;
        }
        if key == "overlays"
            && let Some(expected) = static_overlay
        {
            if v.tag != 0x28 || api::list_items(cx, v)? != [expected] {
                return Err("probe self.overlays differs from declared static_overlay".into());
            }
            continue;
        }
        if key == "alpha" {
            if v.tag == 0x2a && v == default("alpha") {
                continue;
            }
            return Err("unsupported probe value for self.alpha".into());
        }
        image_var(&key)?;
        let valid = match key.as_str() {
            "flags_1" => v.tag == 0x2a && v.as_f32() as u32 & 32 != 0,
            "air" => shared_air(
                vm,
                field(cx, row, "initial_gas_mix").unwrap_or_else(|_| default("initial_gas_mix")),
                v,
            ),
            "baseturfs" if v.tag == 0x28 => {
                let paths = api::list_items(cx, v)?
                    .iter()
                    .map(|p| {
                        vm.class_paths
                            .get(p.data as usize)
                            .filter(|_| p.tag == 0x0a)
                            .map(String::as_str)
                    })
                    .collect::<Option<Vec<_>>>()
                    .ok_or("invalid baseturf stack")?;
                table(
                    vm,
                    "GLOB",
                    "string_lists",
                    api::make_text(cx, &paths.join("-")),
                ) == Some(v)
            }
            "baseturfs" => v.tag == 0x0a,
            "smoothing_groups" | "canSmoothWith" => {
                table(vm, "GLOB", "bitflag_lists", default(&key)) == Some(v)
            }
            "icon_state" => {
                check_state(states, &icon(cx, v)?)?;
                true
            }
            "name" | "initial_gas_mix" => v.tag == 0x06,
            "planetary_atmos" | "directional_opacity" => v.tag == 0x2a,
            _ => false,
        };
        if !valid {
            return Err(format!("unsupported probe value for self.{key}"));
        }
    }
    check_plane_probe(cx, class, probe, row_plane, requested)?;
    if field(cx, row, "flags_1").is_err() {
        return Err("probe row has no INITIALIZED_1".into());
    }
    // finish() folds varying icon_state out of the live row. Check the actual
    // observations, including the default when Initialize never wrote the field.
    let observed = field(cx, probe, "observed")?;
    if let Ok(values) = field(cx, observed, "icon_state") {
        let values = strings(cx, values)?;
        if values.is_empty() {
            return Err("empty icon_state observations".into());
        }
        for value in values {
            let state = if value == "null" {
                ""
            } else {
                value
                    .strip_prefix("text:")
                    .ok_or("invalid icon_state observation")?
            };
            check_state(states, state)?;
        }
    } else {
        check_state(states, &icon(cx, default("icon_state"))?)?;
    }
    let reasons = strings(cx, field(cx, probe, "reasons")?)?;
    if !reasons.is_empty() {
        return Err(reasons.into_iter().collect::<Vec<_>>().join(", "));
    }
    for site in api::list_items(cx, field(cx, probe, "other")?)? {
        let raw = api::list_items(cx, field(cx, site, "site")?)?;
        let [target, member, caller, _line] = raw.as_slice() else {
            return Err("invalid probe store site".into());
        };
        let target = api::arg_text(cx, &[*target], 0)?;
        let member = api::arg_text(cx, &[*member], 0)?;
        let caller = api::arg_text(cx, &[*caller], 0)?;
        let effect = field(cx, site, "effect")?;
        let effect = icon(cx, effect)?;
        // WP-34 assigns these allowances after checking the cold cache identities
        // and exact write sites. Also reject unrelated stores carrying those labels.
        let allowed = match effect.as_str() {
            "temporary list" => target == "/list (new)",
            "temporary mutable_appearance" => {
                static_overlay.is_some()
                    && (target == "/mutable_appearance"
                        || target.starts_with("/mutable_appearance/"))
            }
            "overlay stats" => {
                static_overlay.is_some()
                    && target == "/list"
                    && caller == "/atom/proc/add_overlay"
            }
            "native smoothing queue" => {
                caller == "/datum/controller/subsystem/icon_smooth/proc/add_to_queue"
                    && (target == "/list"
                        || (target == "/datum/controller/subsystem/icon_smooth"
                            && matches!(member.as_str(), "smooth_queue" | "can_fire")))
            }
            "first use: intern this baseturf path" | "first use: intern this baseturf stack" => {
                target == "/list"
                    && matches!(
                        caller.as_str(),
                        "/turf/proc/assemble_baseturfs" | "/proc/string_list"
                    )
            }
            "first use: intern shared planetary air" | "first use: register planetary mix" => {
                target == "/list"
                    && matches!(
                        caller.as_str(),
                        "/turf/open/proc/planetary_shared_air" | "/turf/open/Initialize"
                    )
            }
            "first use: construct canonical gas mixture"
            | "first use: parse canonical gas mixture"
            | "first use: initialize shared temperature" => matches!(
                target.as_str(),
                "/datum/gas_mixture/immutable/planetary"
                    | "/datum/gas_mixture/immutable/planetary/shared_turf"
            ),
            _ => false,
        };
        if !allowed {
            return Err(format!("external write: {target}.{member} at {caller}"));
        }
    }
    if !matches!(
        api::arg_text(cx, &[field(cx, probe, "verdict")?], 0)?.as_str(),
        "image" | "variants"
    ) {
        return Err("probe verdict requires eager initialization".into());
    }
    Ok(())
}

pub(super) fn parse_static_overlay(cx: &BridgeCx, value: Val) -> Result<Val, String> {
    let vm = cx.vm;
    let app = if value.tag == 0x29
        && vm
            .heap()
            .class_of(value.data)
            .and_then(|c| vm.class_paths.get(c as usize))
            .map(String::as_str)
            == Some("/mutable_appearance")
    {
        let (over, under) = vm.layered_appearances(value);
        if !over.is_empty() || !under.is_empty() {
            return Err("static_overlay cannot have nested overlays or underlays".into());
        }
        let _site = crate::runtime::reclaim::Site::enter(crate::runtime::reclaim::SITE_LEVEL_BRIDGE);
        vm.read_appearance(cx.frame, value)
    } else {
        value
    };
    if app.tag != crate::runtime::APPEARANCE {
        return Err("expected a static mutable_appearance for static_overlay".into());
    }
    let mut allowed = Vec::new();
    for name in [
        "icon",
        "icon_state",
        "alpha",
        "color",
        "layer",
        "plane",
        "dir",
        "appearance_flags",
        "pixel_x",
        "pixel_y",
        "pixel_w",
        "pixel_z",
        "blend_mode",
        "mouse_opacity",
        "name",
        "invisibility",
        "glide_size",
        "animate_movement",
    ] {
        allowed.extend(vm.string_ids(name));
    }
    let valid = vm
        .appearances
        .borrow()
        .entries
        .get(app.data as usize)
        .is_some_and(|entry| {
            entry.entries().all(|(id, val)| {
                !matches!(val.tag, 0x28 | 0x29 | crate::runtime::FROZEN_TRANSFORM)
                    && (id >= u32::MAX - 3 || allowed.contains(&id))
            })
        });
    if !valid {
        return Err("static_overlay must contain only static scalar/icon fields".into());
    }
    Ok(app)
}

fn parse(cx: &BridgeCx, class: u32, row: Val) -> Result<Declaration, String> {
    let fields: BTreeMap<_, _> = api::spec_fields(
        cx,
        row,
        &[
            "icon_states",
            "emitting",
            "evidence",
            "probe",
            "smoothed",
            "static_overlay",
        ],
    )?
    .into_iter()
    .collect();
    let states = match fields.get("icon_states").filter(|v| v.tag != 0) {
        Some(list) => strings(cx, *list)?,
        None => BTreeSet::from([icon(
            cx,
            class_field(cx.vm, class, "icon_state").unwrap_or_else(Val::null),
        )?]),
    };
    if states.is_empty() {
        return Err("empty icon_states domain".into());
    }
    let emitting = fields
        .get("emitting")
        .filter(|v| v.tag != 0)
        .map(|v| strings(cx, *v))
        .transpose()?
        .unwrap_or_default();
    if !emitting.is_subset(&states) {
        return Err("emitting state outside icon_states".into());
    }
    let smoothed = fields
        .get("smoothed")
        .filter(|v| v.tag != 0)
        .map(|&value| Smoothed::parse(cx, class, value))
        .transpose()?;
    let static_overlay = fields
        .get("static_overlay")
        .filter(|v| v.tag != 0)
        .map(|&value| {
            if super::bridge::mineral(&cx.vm.class_paths[class as usize]) || smoothed.is_some() {
                return Err("static_overlay is only supported on non-smoothed open turfs".into());
            }
            parse_static_overlay(cx, value)
        })
        .transpose()?;
    let evidence =
        match api::arg_text(cx, &[*fields.get("evidence").ok_or("missing evidence")?], 0)?.as_str()
        {
            "reviewed" if smoothed.is_none() && static_overlay.is_none() => Evidence::Reviewed,
            "reviewed" => {
                return Err(
                    "smoothed and static_overlay images require constructor probe evidence".into(),
                )
            }
            "probe" => {
                check_probe(
                    cx,
                    class,
                    *fields.get("probe").ok_or("missing probe evidence")?,
                    &states,
                    smoothed.as_ref(),
                    static_overlay,
                )?;
                Evidence::Probe
            }
            _ => return Err("unknown evidence kind".into()),
        };
    Ok(Declaration {
        states,
        emitting,
        evidence,
        smoothed,
        static_overlay,
    })
}

pub(super) fn certify(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let Ok(class) = api::arg_class(cx, args, 0) else {
        return Ok(BridgeOut::Value(api::make_text(cx, "expected a turf path")));
    };
    if args[0].tag != 0x0a {
        return Ok(BridgeOut::Value(api::make_text(cx, "expected a turf path")));
    }
    let path = &cx.vm.class_paths[class as usize];
    let tiles = cx
        .vm
        .world
        .tiles
        .as_deref()
        .ok_or("certification requires RUSTYOND_TILES=all")?;
    let registry = &tiles.certified;
    let already_declared = registry
        .0
        .borrow()
        .as_ref()
        .is_some_and(|m| m.contains_key(path));
    let claim = if !already_declared && !tiles.class_images(class).is_empty() {
        Err("declare class before registering its image rows".into())
    } else {
        parse(cx, class, args[1])
    };
    let result = registry.record(path, claim);
    Ok(BridgeOut::Value(match result {
        Ok(()) => Val::num(1.),
        Err(reason) => api::make_text(cx, &format!("{path}: {reason}")),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn declarations_replace_fallback_and_are_world_local() {
        let registry = Registry::default();
        let legacy = "/turf/open/misc/dirt/dry";
        let new = "/turf/open/declared";
        let claim = Declaration {
            states: ["a", "b"].map(String::from).into(),
            emitting: ["b".to_owned()].into(),
            evidence: Evidence::Reviewed,
            smoothed: None,
            static_overlay: None,
        };
        assert!(registry.reviewed(legacy));
        assert!(registry.record(legacy, Err("listener".into())).is_err());
        assert!(!registry.reviewed(legacy));
        registry.record(new, Ok(claim.clone())).unwrap();
        registry.record(new, Ok(claim)).unwrap();
        assert!(registry.reviewed(new));
        assert!(registry.reviewed_state(new, "a"));
        assert!(!registry.reviewed_state(new, "c"));
        assert!(!registry.emitting(new, "a"));
        assert!(registry.emitting(new, "b"));
        assert!(
            registry
                .record(new, Err("new probe found a listener".into()))
                .is_err()
        );
        assert!(!registry.reviewed(new));
        assert!(!registry.emitting(new, "b"));
        assert!(Registry::default().reviewed(legacy));
    }
    #[test]
    fn probe_refusals_name_the_field() {
        for (field, reason) in [
            ("_listen_lookup", "registered signal listener"),
            ("light", "per-instance light source"),
            ("plane", "unsupported per-instance variable"),
            ("stray", "unsupported per-instance variable"),
            ("_active_timers", "registered timer"),
            ("isprocessing", "processing registration"),
            ("_datum_components", "registered component"),
        ] {
            assert_eq!(image_var(field), Err(format!("{reason}: self.{field}")));
        }
    }

    #[test]
    fn plane_probe_certification_accepts_only_native_turf_offset_writes() {
        use crate::engine::tiles::{Proto, TileMap};
        use crate::runtime::{
            TestClassDefault, WORLD, byondapi::ApiCall, with_custom_classes_and_procs_vm,
        };
        use std::rc::Rc;

        let gas = "o2=21;n2=79;TEMP=293.15";
        with_custom_classes_and_procs_vm(
            &[
                ("/turf/open", "/turf"),
                ("/turf/open/sand", "/turf/open"),
                ("/turf/open/sand/bad", "/turf/open/sand"),
                ("/datum/gas_mixture", "/datum"),
                ("/datum/gas_mixture/immutable", "/datum/gas_mixture"),
                (
                    "/datum/gas_mixture/immutable/planetary",
                    "/datum/gas_mixture/immutable",
                ),
                (
                    "/datum/gas_mixture/immutable/planetary/shared_turf",
                    "/datum/gas_mixture/immutable/planetary",
                ),
            ],
            &[
                ("/turf/open/sand", "plane", TestClassDefault::Num(-6.0)),
                ("/turf/open/sand", "layer", TestClassDefault::Num(2.0)),
                ("/turf/open/sand", "icon_state", TestClassDefault::Text("sand")),
                ("/turf/open/sand", "initial_gas_mix", TestClassDefault::Text(gas)),
                ("/turf/open/sand", "planetary_atmos", TestClassDefault::Num(1.0)),
                ("/turf/open/sand", "flags_1", TestClassDefault::Num(0.0)),
                (
                    "/turf/open/sand",
                    "baseturfs",
                    TestClassDefault::ClassPath(0x0a, "/turf/open/sand"),
                ),
            ],
            &[
                ("/turf", "Initialize"),
                ("/turf/open/sand/bad", "Initialize"),
            ],
            |vm| {
                let sand_path = vm.text_to_path("/turf/open/sand");
                let sand = sand_path.data;
                let area = vm.heap().alloc(vm.world.default_area, &[]);
                let ssmapping = vm.heap().alloc(0, &[]);
                let glob = vm.heap().alloc(0, &[]);
                let ssair = vm.heap().alloc(0, &[]);
                let shared_air = vm
                    .heap()
                    .alloc(vm.text_to_path("/datum/gas_mixture/immutable/planetary/shared_turf").data, &[]);
                let planet_air = vm
                    .heap()
                    .alloc(vm.text_to_path("/datum/gas_mixture/immutable/planetary").data, &[]);
                let gas_val = Val {
                    tag: 6,
                    data: vm.alloc_string(gas.into()),
                };
                let shared_map = vm.lists().create(vec![], false);
                vm.lists().set(shared_map, gas_val, Val::object(shared_air));
                let planetary_map = vm.lists().create(vec![], false);
                vm.lists().set(planetary_map, gas_val, Val::object(planet_air));
                vm.heap().set(
                    glob,
                    vm.alloc_name("planetary_shared_turf_air"),
                    Val { tag: 0x28, data: shared_map },
                );
                vm.heap().set(
                    ssair,
                    vm.alloc_name("planetary"),
                    Val { tag: 0x28, data: planetary_map },
                );

                // Stack z=3 (offset 0), z=2 (offset 1), z=1 (offset 2); z=4 is flat (offset 0).
                let stack_list = Val {
                    tag: 0x28,
                    data: vm.lists().create(vec![Val::num(3.), Val::num(2.), Val::num(1.)], false),
                };
                let z_to_stack = Val {
                    tag: 0x28,
                    data: vm.lists().create(vec![stack_list, stack_list, stack_list, Val::null()], false),
                };
                let z_to_offset = Val {
                    tag: 0x28,
                    data: vm.lists().create(vec![Val::num(2.), Val::num(1.), Val::num(0.), Val::num(0.)], false),
                };
                let blacklist_id = vm.lists().create(vec![], false);
                let max_offset_field = vm.alloc_name("max_plane_offset");
                vm.heap().set(ssmapping, max_offset_field, Val::num(2.));
                vm.heap().set(ssmapping, vm.alloc_name("z_level_to_stack"), z_to_stack);
                vm.heap().set(ssmapping, vm.alloc_name("z_level_to_plane_offset"), z_to_offset);
                vm.heap().set(
                    ssmapping,
                    vm.alloc_name("plane_offset_blacklist"),
                    Val { tag: 0x28, data: blacklist_id },
                );

                {
                    let world = Rc::get_mut(&mut vm.world).unwrap();
                    let tiles = Rc::new(TileMap::new(
                        vm.type_field,
                        vm.density_id,
                        vm.opacity_id,
                        vec![],
                        world.ref_counts.clone(),
                        world.next_object_creation.clone(),
                    ));
                    tiles.resize_xy(4, 4);
                    tiles.grow_z(4, Proto { class: sand, area });
                    world.tiles = Some(tiles.clone());
                    world.bindings = tiles.bindings.clone();
                    let grid = world.grid.get_mut();
                    grid.dimensions = (4, 4, 4);
                    grid.positions.tiles = Some(tiles.clone());
                    grid.turfs.clear();
                    world.contents.get_mut().tiles = Some(tiles);
                }
                for (name, id) in [("SSmapping", ssmapping), ("GLOB", glob), ("SSair", ssair)] {
                    let name_id = vm.alloc_name(name);
                    let world = Rc::get_mut(&mut vm.world).unwrap();
                    let slot = {
                        let mut globals = world.globals.borrow_mut();
                        let slot = globals.len();
                        globals.push(Val::object(id));
                        slot
                    };
                    world.global_vars.entries.push((name_id, slot, 0));
                    world.global_vars.entries.sort_by_key(|e| e.0);
                }

                let _binding = vm.exec.bind_world(&vm.world);
                let frame = vm.standalone_frame(WORLD, 0);
                let cx = BridgeCx { vm, frame: &frame, depth: 0, func: "rd_class_certify" };
                let mk_sample = |writers: &[&str], value: f32, z: f32| {
                    let w: Vec<_> = writers.iter().map(|s| api::make_text(&cx, s)).collect();
                    api::make_assoc(
                        &cx,
                        &[
                            ("writers", api::make_list(&cx, &w)),
                            ("value", Val::num(value)),
                            ("z", Val::num(z)),
                        ],
                    )
                };
                let run_certify = |row_plane: Option<f32>, samples: Option<Vec<Val>>| -> Result<(), String> {
                    let mut row_entries = vec![
                        ("flags_1", Val::num(32.)),
                        ("baseturfs", sand_path),
                        ("air", Val::object(shared_air)),
                        ("planetary_atmos", Val::num(1.)),
                    ];
                    if let Some(p) = row_plane {
                        row_entries.push(("plane", Val::num(p)));
                    }
                    let mut probe_entries = vec![
                        ("type", api::make_text(&cx, "/turf/open/sand")),
                        ("requested", Val::num(2.)),
                        ("completed", Val::num(2.)),
                        ("row", api::make_assoc(&cx, &row_entries)),
                        ("observed", api::make_list(&cx, &[])),
                        ("reasons", api::make_list(&cx, &[])),
                        ("other", api::make_list(&cx, &[])),
                        ("verdict", api::make_text(&cx, "image")),
                    ];
                    if let Some(s) = samples {
                        probe_entries.push(("plane_samples", api::make_list(&cx, &s)));
                    }
                    let claim = api::make_assoc(
                        &cx,
                        &[
                            ("evidence", api::make_text(&cx, "probe")),
                            ("probe", api::make_assoc(&cx, &probe_entries)),
                        ],
                    );
                    let BridgeOut::Value(out) = certify(&cx, &[sand_path, claim]).unwrap() else {
                        panic!("expected immediate certify result");
                    };
                    if out == Val::num(1.) {
                        Ok(())
                    } else {
                        Err(vm.string_of(out.data))
                    }
                };

                // Positive: flat z=4 (offset 0 -> -6), stacked z=2 (offset 1 -> -106), stacked z=1 (offset 2 -> -206).
                let s0 = mk_sample(&["/turf/Initialize"], -6., 4.);
                assert_eq!(run_certify(Some(-6.), Some(vec![s0, s0])), Ok(()));
                let s1 = mk_sample(&["/turf/Initialize"], -106., 2.);
                assert_eq!(run_certify(Some(-106.), Some(vec![s1, s1])), Ok(()));
                let s2 = mk_sample(&["/turf/Initialize"], -206., 1.);
                assert_eq!(run_certify(Some(-206.), Some(vec![s2, s2])), Ok(()));
                // Positive: no plane write at all (e.g. single-level boot).
                assert_eq!(run_certify(None, None), Ok(()));

                // Negatives: missing/extra/short plane_samples.
                assert!(run_certify(Some(-6.), None).unwrap_err().contains("unsupported per-instance variable: self.plane"));
                assert!(run_certify(None, Some(vec![s0, s0])).unwrap_err().contains("plane_samples"));
                assert!(run_certify(Some(-6.), Some(vec![s0])).unwrap_err().contains("incomplete plane_samples"));

                // Negatives: wrong writer or multiple writers even with the exact right numeric value.
                let bad_writer = mk_sample(&["/turf/open/sand/bad/Initialize"], -6., 4.);
                assert!(run_certify(Some(-6.), Some(vec![bad_writer, bad_writer])).unwrap_err().contains("writer"));
                let two_writers = mk_sample(&["/turf/Initialize", "/turf/open/sand/bad/Initialize"], -6., 4.);
                assert!(run_certify(Some(-6.), Some(vec![two_writers, two_writers])).unwrap_err().contains("writer"));

                // Negatives: wrong plane value, mismatched z offset, out-of-range z.
                let bad_val = mk_sample(&["/turf/Initialize"], -5., 4.);
                assert!(run_certify(Some(-5.), Some(vec![bad_val, bad_val])).unwrap_err().contains("self.plane"));
                let bad_z = mk_sample(&["/turf/Initialize"], -6., 2.);
                assert!(run_certify(Some(-6.), Some(vec![bad_z, bad_z])).unwrap_err().contains("self.plane"));
                let oob_z = mk_sample(&["/turf/Initialize"], -6., 99.);
                assert!(run_certify(Some(-6.), Some(vec![oob_z, oob_z])).unwrap_err().contains("sample z"));

                // Negative: blacklisted plane cannot take turf/Initialize's shift branch.
                vm.lists().set(blacklist_id, api::make_text(&cx, "-6"), Val::num(1.));
                assert!(run_certify(Some(-6.), Some(vec![s0, s0])).unwrap_err().contains("blacklisted"));
                vm.lists().set(blacklist_id, api::make_text(&cx, "-6"), Val::num(0.));

                // Negative: max_plane_offset == 0 rejects self.plane writes.
                vm.heap().set(ssmapping, max_offset_field, Val::num(0.));
                assert!(run_certify(Some(-6.), Some(vec![s0, s0])).unwrap_err().contains("max_plane_offset"));
                vm.heap().set(ssmapping, max_offset_field, Val::num(2.));

                // Re-certify cleanly, then prove rd_image_define STILL rejects caller-supplied plane.
                assert_eq!(run_certify(Some(-6.), Some(vec![s0, s0])), Ok(()));
                let bad_image = api::make_assoc(
                    &cx,
                    &[
                        ("flags_1", Val::num(32.)),
                        ("baseturfs", sand_path),
                        ("name", api::make_text(&cx, "sand")),
                        ("initial_gas_mix", gas_val),
                        ("air", Val::object(shared_air)),
                        ("icon_state", api::make_text(&cx, "sand")),
                        ("plane", Val::num(-6.)),
                        ("version", Val::num(3.)),
                    ],
                );
                let err = api::try_call(
                    vm,
                    &frame,
                    0,
                    api::make_text(&cx, "rustdream"),
                    api::make_text(&cx, "byond:rd_image_define"),
                    &[sand_path, bad_image],
                )
                .unwrap()
                .err()
                .expect("rd_image_define must reject plane");
                assert!(err.contains("unsupported image var plane"), "{err}");

                // Without plane, rd_image_define succeeds and returns a valid image handle.
                let good_image = api::make_assoc(
                    &cx,
                    &[
                        ("flags_1", Val::num(32.)),
                        ("baseturfs", sand_path),
                        ("name", api::make_text(&cx, "sand")),
                        ("initial_gas_mix", gas_val),
                        ("air", Val::object(shared_air)),
                        ("icon_state", api::make_text(&cx, "sand")),
                        ("version", Val::num(3.)),
                    ],
                );
                let ok = api::try_call(
                    vm,
                    &frame,
                    0,
                    api::make_text(&cx, "rustdream"),
                    api::make_text(&cx, "byond:rd_image_define"),
                    &[sand_path, good_image],
                )
                .unwrap()
                .expect("rd_image_define without plane must succeed");
                let ApiCall::Value(handle) = ok else { panic!() };
                assert!(handle.as_f32() >= 1.0);
            },
        );
    }

    #[test]
    fn static_overlay_certification_and_image_define_checks() {
        use crate::engine::tiles::{Proto, TileMap};
        use crate::runtime::{
            TestClassDefault, WORLD, byondapi::ApiCall, with_custom_classes_and_procs_vm,
        };
        use std::rc::Rc;

        let gas = "o2=21;n2=79;TEMP=293.15";
        with_custom_classes_and_procs_vm(
            &[
                ("/turf/open", "/turf"),
                ("/turf/open/openspace", "/turf/open"),
                ("/turf/open/openspace/tidal_water", "/turf/open/openspace"),
                ("/mutable_appearance", "/image"),
                ("/datum/gas_mixture", "/datum"),
                ("/datum/gas_mixture/immutable", "/datum/gas_mixture"),
                (
                    "/datum/gas_mixture/immutable/planetary",
                    "/datum/gas_mixture/immutable",
                ),
                (
                    "/datum/gas_mixture/immutable/planetary/shared_turf",
                    "/datum/gas_mixture/immutable/planetary",
                ),
            ],
            &[
                ("/turf/open/openspace/tidal_water", "plane", TestClassDefault::Num(-6.0)),
                ("/turf/open/openspace/tidal_water", "layer", TestClassDefault::Num(2.0)),
                ("/turf/open/openspace/tidal_water", "icon_state", TestClassDefault::Text("pure_open")),
                ("/turf/open/openspace/tidal_water", "initial_gas_mix", TestClassDefault::Text(gas)),
                ("/turf/open/openspace/tidal_water", "planetary_atmos", TestClassDefault::Num(1.0)),
                ("/turf/open/openspace/tidal_water", "flags_1", TestClassDefault::Num(0.0)),
                (
                    "/turf/open/openspace/tidal_water",
                    "baseturfs",
                    TestClassDefault::ClassPath(0x0a, "/turf/open/openspace/tidal_water"),
                ),
            ],
            &[("/turf", "Initialize")],
            |vm| {
                let water_path = vm.text_to_path("/turf/open/openspace/tidal_water");
                let water = water_path.data;
                let ma_class = vm.text_to_path("/mutable_appearance").data;
                let area = vm.heap().alloc(vm.world.default_area, &[]);
                let glob = vm.heap().alloc(0, &[]);
                let ssair = vm.heap().alloc(0, &[]);
                let shared_air = vm
                    .heap()
                    .alloc(vm.text_to_path("/datum/gas_mixture/immutable/planetary/shared_turf").data, &[]);
                let planet_air = vm
                    .heap()
                    .alloc(vm.text_to_path("/datum/gas_mixture/immutable/planetary").data, &[]);
                let gas_val = Val {
                    tag: 6,
                    data: vm.alloc_string(gas.into()),
                };
                let shared_map = vm.lists().create(vec![], false);
                vm.lists().set(shared_map, gas_val, Val::object(shared_air));
                let planetary_map = vm.lists().create(vec![], false);
                vm.lists().set(planetary_map, gas_val, Val::object(planet_air));
                vm.heap().set(
                    glob,
                    vm.alloc_name("planetary_shared_turf_air"),
                    Val { tag: 0x28, data: shared_map },
                );
                vm.heap().set(
                    ssair,
                    vm.alloc_name("planetary"),
                    Val { tag: 0x28, data: planetary_map },
                );
                {
                    let world = Rc::get_mut(&mut vm.world).unwrap();
                    let tiles = Rc::new(TileMap::new(
                        vm.type_field,
                        vm.density_id,
                        vm.opacity_id,
                        vec![],
                        world.ref_counts.clone(),
                        world.next_object_creation.clone(),
                    ));
                    tiles.resize_xy(2, 2);
                    tiles.grow_z(2, Proto { class: water, area });
                    world.tiles = Some(tiles.clone());
                    world.bindings = tiles.bindings.clone();
                    let grid = world.grid.get_mut();
                    grid.dimensions = (2, 2, 2);
                    grid.positions.tiles = Some(tiles.clone());
                    grid.turfs.clear();
                    world.contents.get_mut().tiles = Some(tiles);
                }
                for (name, id) in [("GLOB", glob), ("SSair", ssair)] {
                    let name_id = vm.alloc_name(name);
                    let world = Rc::get_mut(&mut vm.world).unwrap();
                    let slot = {
                        let mut globals = world.globals.borrow_mut();
                        let slot = globals.len();
                        globals.push(Val::object(id));
                        slot
                    };
                    world.global_vars.entries.push((name_id, slot, 0));
                    world.global_vars.entries.sort_by_key(|e| e.0);
                }

                let _binding = vm.exec.bind_world(&vm.world);
                let frame = vm.standalone_frame(WORLD, 0);
                let cx = BridgeCx { vm, frame: &frame, depth: 0, func: "rd_class_certify" };
                let mk_ma = |state: &str, plane: f32, alpha: f32| {
                    let id = vm.heap().alloc(
                        ma_class,
                        &[
                            (vm.alloc_name("icon_state"), api::make_text(&cx, state)),
                            (vm.alloc_name("plane"), Val::num(plane)),
                            (vm.alloc_name("alpha"), Val::num(alpha)),
                        ],
                    );
                    Val::object(id)
                };
                let good_ma = mk_ma("water", -32767., 100.);
                let other_ma = mk_ma("lava", -32767., 100.);
                let good_app = vm.read_appearance(&frame, good_ma);
                let other_app = vm.read_appearance(&frame, other_ma);

                let run_certify = |evidence: &str, declared: Val, probe_overlays: Val| -> Result<(), String> {
                    let row = api::make_assoc(
                        &cx,
                        &[
                            ("flags_1", Val::num(32.)),
                            ("baseturfs", water_path),
                            ("air", Val::object(shared_air)),
                            ("planetary_atmos", Val::num(1.)),
                            ("overlays", probe_overlays),
                        ],
                    );
                    let probe = api::make_assoc(
                        &cx,
                        &[
                            ("type", api::make_text(&cx, "/turf/open/openspace/tidal_water")),
                            ("requested", Val::num(2.)),
                            ("completed", Val::num(2.)),
                            ("row", row),
                            ("observed", api::make_list(&cx, &[])),
                            ("reasons", api::make_list(&cx, &[])),
                            ("other", api::make_list(&cx, &[])),
                            ("verdict", api::make_text(&cx, "image")),
                        ],
                    );
                    let claim = api::make_assoc(
                        &cx,
                        &[
                            ("evidence", api::make_text(&cx, evidence)),
                            ("static_overlay", declared),
                            ("probe", probe),
                        ],
                    );
                    let BridgeOut::Value(out) = certify(&cx, &[water_path, claim]).unwrap() else {
                        panic!("expected immediate certify result");
                    };
                    if out == Val::num(1.) {
                        Ok(())
                    } else {
                        Err(vm.string_of(out.data))
                    }
                };

                // Reviewed evidence is rejected when static_overlay is set.
                assert!(
                    run_certify("reviewed", good_ma, api::make_list(&cx, &[good_app]))
                        .unwrap_err()
                        .contains("probe evidence")
                );
                // Mismatched probe overlays are rejected.
                assert!(
                    run_certify("probe", good_ma, api::make_list(&cx, &[other_app]))
                        .unwrap_err()
                        .contains("differs from declared static_overlay")
                );
                // Matching static_overlay certifies cleanly.
                assert_eq!(
                    run_certify("probe", good_ma, api::make_list(&cx, &[good_app])),
                    Ok(())
                );

                // rd_image_define rejects missing or mismatched static_overlay.
                let call_define = |extra: Option<(&str, Val)>| {
                    let mut fields = vec![
                        ("flags_1", Val::num(32.)),
                        ("baseturfs", water_path),
                        ("name", api::make_text(&cx, "tidal water")),
                        ("initial_gas_mix", gas_val),
                        ("air", Val::object(shared_air)),
                        ("icon_state", api::make_text(&cx, "pure_open")),
                        ("version", Val::num(3.)),
                    ];
                    if let Some(pair) = extra {
                        fields.push(pair);
                    }
                    let spec = api::make_assoc(&cx, &fields);
                    api::try_call(
                        vm,
                        &frame,
                        0,
                        api::make_text(&cx, "rustdream"),
                        api::make_text(&cx, "byond:rd_image_define"),
                        &[water_path, spec],
                    )
                    .unwrap()
                };
                assert!(
                    call_define(None)
                        .err()
                        .expect("missing static_overlay must fail")
                        .contains("missing static_overlay")
                );
                assert!(
                    call_define(Some(("static_overlay", other_ma)))
                        .err()
                        .expect("mismatched static_overlay must fail")
                        .contains("differs from certified declaration")
                );
                let ApiCall::Value(handle) =
                    call_define(Some(("static_overlay", good_ma))).expect("matching static_overlay")
                else {
                    panic!()
                };
                assert!(handle.as_f32() >= 1.0);

                // Resolving rows on a stacked plane (offset 1) preserves FLOAT_PLANE (-32767)
                // on the static overlay instead of shifting it to the wall plane.
                let tiles = vm.world.tiles.as_deref().unwrap();
                let overlays_field = vm.special_list_ids()[0];
                let list_val = tiles.image_value(handle.as_f32() as u16, overlays_field).unwrap();
                let items = vm.lists().items(list_val.data);
                assert_eq!(items, vec![good_app]);
                assert_eq!(
                    vm.appearance_field(items[0], vm.alloc_name("plane")),
                    Val::num(-32767.)
                );
            },
        );
    }

    #[test]
    fn static_overlay_probe_accepts_add_overlay_and_class_default_alpha() {
        use crate::runtime::{TestClassDefault, WORLD, with_custom_classes_vm};
        use std::rc::Rc;

        with_custom_classes_vm(
            &[
                ("/turf/open", "/turf"),
                ("/turf/open/tidal_sea_test", "/turf/open"),
                ("/turf/open/openspace", "/turf/open"),
                ("/turf/open/openspace/tidal_water_test", "/turf/open/openspace"),
                ("/datum/gas_mixture", "/datum"),
                ("/datum/gas_mixture/immutable", "/datum/gas_mixture"),
                ("/datum/gas_mixture/immutable/planetary", "/datum/gas_mixture/immutable"),
                ("/datum/gas_mixture/immutable/planetary/shared_turf", "/datum/gas_mixture/immutable/planetary"),
                ("/datum/controller", "/datum"),
                ("/image", "/datum"),
                ("/mutable_appearance", "/image"),
            ],
            &[
                ("/turf/open/tidal_sea_test", "icon_state", TestClassDefault::Text("water")),
                ("/turf/open/tidal_sea_test", "alpha", TestClassDefault::Num(165.)),
                ("/turf/open/tidal_sea_test", "planetary_atmos", TestClassDefault::Num(1.)),
                ("/turf/open/tidal_sea_test", "initial_gas_mix", TestClassDefault::Text("o2=21")),
                ("/turf/open/openspace/tidal_water_test", "icon_state", TestClassDefault::Text("pure_open")),
                ("/turf/open/openspace/tidal_water_test", "planetary_atmos", TestClassDefault::Num(1.)),
                ("/turf/open/openspace/tidal_water_test", "initial_gas_mix", TestClassDefault::Text("o2=21")),
                ("/mutable_appearance", "plane", TestClassDefault::Num(-32767.)),
                ("/mutable_appearance", "alpha", TestClassDefault::Num(255.)),
            ],
            |vm| {
                let class = |path: &str| vm.text_to_path(path).data;
                let sea_path = vm.text_to_path("/turf/open/tidal_sea_test");
                let water_path = vm.text_to_path("/turf/open/openspace/tidal_water_test");
                let shared_air = vm.heap().alloc(class("/datum/gas_mixture/immutable/planetary/shared_turf"), &[]);
                let planet_air = vm.heap().alloc(class("/datum/gas_mixture/immutable/planetary"), &[]);
                let ctrl = class("/datum/controller");
                let glob = vm.heap().alloc(ctrl, &[]);
                let ssair = vm.heap().alloc(ctrl, &[]);
                let gas_val = Val { tag: 6, data: vm.alloc_name("o2=21") };
                let shared_map = vm.lists().create(vec![], false);
                vm.lists().set(shared_map, gas_val, Val::object(shared_air));
                let planet_map = vm.lists().create(vec![], false);
                vm.lists().set(planet_map, gas_val, Val::object(planet_air));
                vm.heap().set(glob, vm.alloc_name("planetary_shared_turf_air"), Val { tag: 0x28, data: shared_map });
                vm.heap().set(ssair, vm.alloc_name("planetary"), Val { tag: 0x28, data: planet_map });
                let ma_class = class("/mutable_appearance");
                let default_area = vm.heap().alloc(vm.world.default_area, &[]);
                {
                    let world = Rc::get_mut(&mut vm.world).unwrap();
                    let tiles = Rc::new(crate::engine::tiles::TileMap::new(
                        vm.type_field,
                        vm.density_id,
                        vm.opacity_id,
                        vec![],
                        world.ref_counts.clone(),
                        world.next_object_creation.clone(),
                    ));
                    tiles.resize_xy(2, 2);
                    tiles.grow_z(1, crate::engine::tiles::Proto {
                        class: world.default_turf,
                        area: default_area,
                    });
                    world.tiles = Some(tiles.clone());
                    world.bindings = tiles.bindings.clone();
                    let grid = world.grid.get_mut();
                    grid.dimensions = (2, 2, 1);
                    grid.positions.tiles = Some(tiles.clone());
                    grid.turfs.clear();
                    world.contents.get_mut().tiles = Some(tiles);
                }
                for (name, id) in [("GLOB", glob), ("SSair", ssair)] {
                    let name_id = vm.alloc_name(name);
                    let world = Rc::get_mut(&mut vm.world).unwrap();
                    let slot = {
                        let mut globals = world.globals.borrow_mut();
                        let slot = globals.len();
                        globals.push(Val::object(id));
                        slot
                    };
                    world.global_vars.entries.push((name_id, slot, 0));
                    world.global_vars.entries.sort_by_key(|e| e.0);
                }

                let _binding = vm.exec.bind_world(&vm.world);
                let frame = vm.standalone_frame(WORLD, 0);
                let cx = BridgeCx { vm, frame: &frame, depth: 0, func: "rd_class_certify" };

                // 1. self.alpha matching compiled class default (165) certifies; differing (200) is rejected.
                let try_alpha = |alpha_val: f32| -> Result<(), String> {
                    let row = api::make_assoc(
                        &cx,
                        &[
                            ("flags_1", Val::num(32.)),
                            ("baseturfs", sea_path),
                            ("air", Val::object(shared_air)),
                            ("planetary_atmos", Val::num(1.)),
                            ("alpha", Val::num(alpha_val)),
                        ],
                    );
                    let probe = api::make_assoc(
                        &cx,
                        &[
                            ("type", api::make_text(&cx, "/turf/open/tidal_sea_test")),
                            ("requested", Val::num(2.)),
                            ("completed", Val::num(2.)),
                            ("row", row),
                            ("observed", api::make_list(&cx, &[])),
                            ("reasons", api::make_list(&cx, &[])),
                            ("other", api::make_list(&cx, &[])),
                            ("verdict", api::make_text(&cx, "image")),
                        ],
                    );
                    let claim = api::make_assoc(&cx, &[("evidence", api::make_text(&cx, "probe")), ("probe", probe)]);
                    let BridgeOut::Value(out) = certify(&cx, &[sea_path, claim]).unwrap() else { panic!() };
                    if out == Val::num(1.) { Ok(()) } else { Err(vm.string_of(out.data)) }
                };
                assert!(try_alpha(200.).unwrap_err().contains("self.alpha"));
                assert_eq!(try_alpha(165.), Ok(()));

                // 2. static_overlay probe accepts temporary /mutable_appearance and /atom/proc/add_overlay stats writes,
                //    but rejects them when static_overlay is absent or when caller/target differs.
                let ma_id = vm.heap().alloc(
                    ma_class,
                    &[
                        (vm.alloc_name("icon_state"), api::make_text(&cx, "water")),
                        (vm.alloc_name("plane"), Val::num(-32767.)),
                        (vm.alloc_name("alpha"), Val::num(110.)),
                    ],
                );
                let good_ma = Val::object(ma_id);
                let good_app = vm.read_appearance(&frame, good_ma);
                let mk_other_site = |target: &str, member: &str, caller: &str, effect: &str| {
                    let site = api::make_list(
                        &cx,
                        &[
                            api::make_text(&cx, target),
                            api::make_text(&cx, member),
                            api::make_text(&cx, caller),
                            Val::num(86.),
                        ],
                    );
                    api::make_assoc(&cx, &[("site", site), ("effect", api::make_text(&cx, effect))])
                };
                let ok_sites = api::make_list(
                    &cx,
                    &[
                        mk_other_site("/mutable_appearance", "alpha", "/proc/mutable_appearance", "temporary mutable_appearance"),
                        mk_other_site("/list", "list", "/atom/proc/add_overlay", "overlay stats"),
                    ],
                );
                let bad_sites = api::make_list(
                    &cx,
                    &[mk_other_site("/list", "list", "/turf/open/Initialize", "overlay stats")],
                );
                let run_water = |with_overlay: bool, other: Val| -> Result<(), String> {
                    let mut row_fields = vec![
                        ("flags_1", Val::num(32.)),
                        ("baseturfs", water_path),
                        ("air", Val::object(shared_air)),
                        ("planetary_atmos", Val::num(1.)),
                    ];
                    if with_overlay {
                        row_fields.push(("overlays", api::make_list(&cx, &[good_app])));
                    }
                    let probe = api::make_assoc(
                        &cx,
                        &[
                            ("type", api::make_text(&cx, "/turf/open/openspace/tidal_water_test")),
                            ("requested", Val::num(2.)),
                            ("completed", Val::num(2.)),
                            ("row", api::make_assoc(&cx, &row_fields)),
                            ("observed", api::make_list(&cx, &[])),
                            ("reasons", api::make_list(&cx, &[])),
                            ("other", other),
                            ("verdict", api::make_text(&cx, "image")),
                        ],
                    );
                    let mut claim_fields = vec![("evidence", api::make_text(&cx, "probe")), ("probe", probe)];
                    if with_overlay {
                        claim_fields.push(("static_overlay", good_ma));
                    }
                    let claim = api::make_assoc(&cx, &claim_fields);
                    let BridgeOut::Value(out) = certify(&cx, &[water_path, claim]).unwrap() else { panic!() };
                    if out == Val::num(1.) { Ok(()) } else { Err(vm.string_of(out.data)) }
                };
                assert!(run_water(false, ok_sites).is_err(), "overlay stats must be rejected without static_overlay");
                assert!(run_water(true, bad_sites).is_err(), "mismatched caller must be rejected");
                assert_eq!(run_water(true, ok_sites), Ok(()));
            },
        );
    }
}
