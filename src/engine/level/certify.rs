//! Image declarations belong to one VM. Keep only owned strings after the bridge call.
use super::bridge::{class_field, shared_air, table};
use crate::engine::bridge::{self as api, BridgeCx, BridgeOut, BridgeResult};
use crate::runtime::Val;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

mod smoothed;
pub(crate) use smoothed::Smoothed;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Declaration {
    states: BTreeSet<String>,
    emitting: BTreeSet<String>,
    evidence: Evidence,
    smoothed: Option<Smoothed>,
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

fn check_probe(
    cx: &BridgeCx,
    class: u32,
    probe: Val,
    states: &BTreeSet<String>,
    smoothed: Option<&Smoothed>,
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
    for (k, v) in api::assoc_items(cx, row)? {
        let key = api::arg_text(cx, &[k], 0)?;
        if let Some(appearance) = smoothed
            && appearance.check_probe_field(cx, &key, v)?
        {
            continue;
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

fn parse(cx: &BridgeCx, class: u32, row: Val) -> Result<Declaration, String> {
    let fields: BTreeMap<_, _> =
        api::spec_fields(cx, row, &["icon_states", "emitting", "evidence", "probe", "smoothed"])?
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
    let smoothed = fields.get("smoothed").filter(|v| v.tag != 0)
        .map(|&value| Smoothed::parse(cx, class, value)).transpose()?;
    let evidence =
        match api::arg_text(cx, &[*fields.get("evidence").ok_or("missing evidence")?], 0)?.as_str()
        {
            "reviewed" if smoothed.is_none() => Evidence::Reviewed,
            "reviewed" => return Err("smoothed images require constructor probe evidence".into()),
            "probe" => {
                check_probe(
                    cx,
                    class,
                    *fields.get("probe").ok_or("missing probe evidence")?,
                    &states,
                    smoothed.as_ref(),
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
            ("stray", "unsupported per-instance variable"),
            ("_active_timers", "registered timer"),
            ("isprocessing", "processing registration"),
            ("_datum_components", "registered component"),
        ] {
            assert_eq!(image_var(field), Err(format!("{reason}: self.{field}")));
        }
    }
}
