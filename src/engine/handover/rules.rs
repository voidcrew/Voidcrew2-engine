//! Rule table and fail-closed validation for ruin hand-over (WP-256).
//!
//! Every tie crossing the boundary of a captured ruin — outside holders pointing in,
//! outside values pointed at, positional paths, sleeping tasks, uncarried values, and
//! live-world conflicts — must match an explicit rule or be refused BEFORE the live
//! world is mutated.
use super::class_name;
use crate::engine::bridge::{self as api, BridgeCx};
use crate::runtime::Val;
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::SystemTime;

/// Pre-parsed rule table and field sets cached once per world via `rd_ho_set_rules`.
pub(crate) struct CompiledRules {
    pub(crate) rules: RuleSet,
    pub(crate) time_fields: HashSet<u32>,
    pub(crate) skip_fields: HashSet<u32>,
}

/// A parsed capture cached on `Handover` so `rd_ho_prepare` followed by `rd_ho_install`
/// does not read and parse the JSON capture twice.
#[derive(Clone)]
pub(crate) struct CachedCapture {
    pub(crate) path: String,
    pub(crate) len: u64,
    pub(crate) modified: Option<SystemTime>,
    pub(crate) doc: Arc<Value>,
    pub(crate) stale_tokens: Vec<String>,
    pub(crate) pure_lists: Rc<RefCell<HashMap<usize, u32>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RuleAction {
    /// Positional items appended; assoc keys set if absent/equal (refuse on conflict).
    Append,
    /// Positional items appended only if not already present; assoc keys set if absent/equal.
    AppendUnique,
    /// Set field / assoc key / global only if currently null or equal (refuse on conflict).
    SetIfEmpty,
    /// Overwrite an existing field unconditionally (e.g. noop turf's shared air replaced by materialized gas mix).
    Overwrite,
    /// Idempotent pure cache write: insert if absent, keep existing silently if already present.
    KeepIfPresent,
    /// Field write where both old and new may be lists: append into existing list, or set if null.
    SetOrMergeList,
    /// Assoc list entry where the value is itself a list: append into existing list if present.
    MergeAssocList,
    /// Z-level indexed list (`parent[z - 1]`): rewrite builder z index to live target z.
    ZIndexedAppend { unique: bool },
    /// Signal table merge (`_listen_lookup` 0/1/N or `_signal_procs` per-target map).
    SignalMerge,
    /// Explicitly delegated to DM post-install semantic join (or rebuilt by border work).
    SkipSemantic,
    /// Explicitly refuse the capture if this tie is present.
    Refuse,
}

impl RuleAction {
    pub(super) fn parse(s: &str) -> Result<Self, String> {
        match s {
            "append" => Ok(Self::Append),
            "append_unique" => Ok(Self::AppendUnique),
            "set_if_empty" => Ok(Self::SetIfEmpty),
            "overwrite" => Ok(Self::Overwrite),
            "keep_if_present" | "set_if_missing" => Ok(Self::KeepIfPresent),
            "set_or_merge_list" => Ok(Self::SetOrMergeList),
            "merge_assoc_list" => Ok(Self::MergeAssocList),
            "z_indexed_append" => Ok(Self::ZIndexedAppend { unique: false }),
            "z_indexed_append_unique" => Ok(Self::ZIndexedAppend { unique: true }),
            "signal_merge" => Ok(Self::SignalMerge),
            "skip_semantic" => Ok(Self::SkipSemantic),
            "refuse" => Ok(Self::Refuse),
            other => Err(format!("unknown handover rule action {other:?}")),
        }
    }

    pub(super) fn is_skip(self) -> bool {
        matches!(self, Self::SkipSemantic)
    }

    pub(super) fn is_z_indexed(self) -> bool {
        matches!(self, Self::ZIndexedAppend { .. })
    }
}

#[derive(Clone, Debug)]
pub(super) struct Rule {
    pub(super) name: String,
    pub(super) kind: String,
    pub(super) holder_class: Option<String>,
    pub(super) field: Option<String>,
    pub(super) path_prefix: Option<String>,
    pub(super) path_contains: Option<String>,
    pub(super) global: Option<String>,
    pub(super) action: RuleAction,
    pub(super) shift_time_value: bool,
}

#[derive(Clone, Debug, Default)]
pub(super) struct RuleSet {
    pub(super) rules: Vec<Rule>,
    pub(super) allow_positional: Vec<String>,
    pub(super) strict: bool,
}

/// Hierarchical DM class match: `/area` matches `/area` and `/area/ruin/foo`, not `/area_other`.
pub(super) fn class_matches(actual: &str, expected: &str) -> bool {
    actual == expected
        || (actual.starts_with(expected)
            && actual.as_bytes().get(expected.len()) == Some(&b'/'))
}

impl Rule {
    pub(super) fn matches(
        &self,
        kind: &str,
        holder_class: Option<&str>,
        field: Option<&str>,
        path: &str,
        global: Option<&str>,
    ) -> bool {
        if self.kind != "any" && self.kind != kind {
            return false;
        }
        if let Some(want_class) = self.holder_class.as_deref() {
            let Some(actual) = holder_class else { return false };
            if !class_matches(actual, want_class) {
                return false;
            }
        }
        if let Some(want_field) = self.field.as_deref() {
            if field != Some(want_field) {
                return false;
            }
        }
        if let Some(prefix) = self.path_prefix.as_deref() {
            if !path.starts_with(prefix) {
                return false;
            }
        }
        if let Some(needle) = self.path_contains.as_deref() {
            if !path.contains(needle) {
                return false;
            }
        }
        if let Some(want_global) = self.global.as_deref() {
            if global != Some(want_global) {
                return false;
            }
        }
        true
    }
}

impl RuleSet {
    pub(super) fn parse(cx: &BridgeCx, spec: &[(String, Val)]) -> Result<Self, String> {
        let mut out = Self::default();
        let has_rules = spec.iter().any(|(k, _)| k == "rules");
        let strict_override = spec.iter().find(|(k, _)| k == "strict").map(|(_, v)| v.truthy());
        out.strict = strict_override.unwrap_or(has_rules);

        if let Some((_, pos_val)) = spec.iter().find(|(k, _)| k == "allow_positional") {
            if let Ok(items) = api::list_items(cx, *pos_val) {
                for item in items {
                    if item.tag == 0x06 {
                        out.allow_positional.push(cx.vm.string_of(item.data));
                    }
                }
            }
        }

        let Some((_, rules_val)) = spec.iter().find(|(k, _)| k == "rules") else {
            return Ok(out);
        };
        for (idx, row_val) in api::list_items(cx, *rules_val)?.into_iter().enumerate() {
            let pairs = api::assoc_items(cx, row_val)?;
            let get_text = |key: &str| -> Option<String> {
                pairs.iter().find_map(|(k, v)| {
                    (k.tag == 0x06 && cx.vm.string_of(k.data) == key && v.tag == 0x06)
                        .then(|| cx.vm.string_of(v.data))
                })
            };
            let action_str = get_text("action").ok_or_else(|| format!("rule #{idx} needs action"))?;
            let action = RuleAction::parse(&action_str)?;
            let kind = get_text("kind").unwrap_or_else(|| "any".to_string());
            let name = get_text("name").unwrap_or_else(|| format!("rule_{idx}_{action_str}"));
            let shift_time_value = pairs.iter().any(|(k, v)| {
                k.tag == 0x06 && cx.vm.string_of(k.data) == "shift_time_value" && v.truthy()
            });
            out.rules.push(Rule {
                name,
                kind,
                holder_class: get_text("holder_class"),
                field: get_text("field"),
                path_prefix: get_text("path_prefix"),
                path_contains: get_text("path_contains"),
                global: get_text("global"),
                action,
                shift_time_value,
            });
        }
        Ok(out)
    }

    pub(super) fn match_in(
        &self,
        kind: &str,
        holder_class: Option<&str>,
        field: Option<&str>,
        path: &str,
        global: Option<&str>,
    ) -> Option<&Rule> {
        self.rules
            .iter()
            .find(|r| r.matches(kind, holder_class, field, path, global))
    }

    pub(super) fn positional_allowed(&self, path: &str) -> bool {
        self.allow_positional.iter().any(|p| path.starts_with(p.as_str()) || path.contains(p.as_str()))
    }
}

/// Extract holder metadata from an `ext` row for rule matching: `(holder_class, holder_field, holder_global)`.
pub(super) fn ext_holder_meta(cx: &BridgeCx, row: &Value) -> (Option<String>, Option<String>, Option<String>) {
    let class = row["c"]
        .as_u64()
        .or_else(|| row["hc"].as_u64())
        .map(|c| class_name(cx, c as u32));
    let field = row["hf"].as_str().map(str::to_owned);
    let global = row["hg"].as_str().map(str::to_owned);
    (class, field, global)
}

#[derive(Default)]
pub(super) struct ValidationSummary {
    pub(super) refusals: BTreeMap<String, u64>,
    pub(super) missing_areas: BTreeSet<String>,
    pub(super) missing_shared_particles: BTreeMap<String, Value>,
    pub(super) missing_materials: BTreeSet<String>,
    pub(super) missing_material_combos: BTreeMap<String, Value>,
    pub(super) missing_fantasy_affixes: bool,
    pub(super) missing_orion_events: bool,
    pub(super) missing_chameleon_outfits: bool,
    pub(super) missing_rpd_pipe_recipes: bool,
    pub(super) missing_radio_frequencies: BTreeSet<String>,
    pub(super) missing_human_npc_singletons: BTreeSet<String>,
    pub(super) missing_elements: Vec<Value>,
    pub(super) missing_immerse_overlays: Vec<(Val, String, Option<Value>)>,
    pub(super) pending_immerse_overlays: usize,
    pub(super) auto_static_globals: u64,
    pub(super) auto_cache_entries: u64,
}

impl ValidationSummary {
    pub(super) fn refuse(&mut self, reason: impl Into<String>) {
        *self.refusals.entry(reason.into()).or_default() += 1;
    }

    pub(super) fn has_refusals(&self) -> bool {
        !self.refusals.is_empty()
    }

    pub(super) fn has_dm_singletons(&self) -> bool {
        !self.missing_areas.is_empty()
            || !self.missing_shared_particles.is_empty()
            || !self.missing_materials.is_empty()
            || !self.missing_material_combos.is_empty()
            || self.missing_fantasy_affixes
            || self.missing_orion_events
            || self.missing_chameleon_outfits
            || self.missing_rpd_pipe_recipes
            || !self.missing_radio_frequencies.is_empty()
            || !self.missing_human_npc_singletons.is_empty()
            || !self.missing_elements.is_empty()
            || !self.missing_immerse_overlays.is_empty()
            || self.pending_immerse_overlays > 0
    }

    pub(super) fn to_json(&self) -> Value {
        let refusals: serde_json::Map<String, Value> =
            self.refusals.iter().map(|(k, &v)| (k.clone(), json!(v))).collect();
        let immerse_json: Vec<Value> = self
            .missing_immerse_overlays
            .iter()
            .map(|(_, okey, ekey)| json!({"overlay_key": okey, "element_key": ekey}))
            .collect();
        json!({
            "ok": !self.has_refusals(),
            "refused": self.has_refusals(),
            "refusal_count": self.refusals.values().sum::<u64>(),
            "refusals": refusals,
            "needs_dm_singletons": self.has_dm_singletons(),
            "missing_singletons": {
                "areas": self.missing_areas.iter().cloned().collect::<Vec<_>>(),
                "shared_particles": self.missing_shared_particles.values().cloned().collect::<Vec<_>>(),
                "materials": self.missing_materials.iter().cloned().collect::<Vec<_>>(),
                "material_combos": self.missing_material_combos.values().cloned().collect::<Vec<_>>(),
                "fantasy_affixes": self.missing_fantasy_affixes,
                "orion_events": self.missing_orion_events,
                "chameleon_outfits": self.missing_chameleon_outfits,
                "rpd_pipe_recipes": self.missing_rpd_pipe_recipes,
                "radio_frequencies": self.missing_radio_frequencies.iter().cloned().collect::<Vec<_>>(),
                "human_npc_singletons": self.missing_human_npc_singletons.iter().cloned().collect::<Vec<_>>(),
                "elements": self.missing_elements,
                "immerse_overlays": immerse_json,
                "pending_immerse_overlays": self.pending_immerse_overlays,
                "auto_static_globals": self.auto_static_globals,
                "auto_cache_entries": self.auto_cache_entries,
            }
        })
    }

    pub(super) fn missing_singletons_dm(&self, cx: &BridgeCx) -> Val {
        let areas: Vec<Val> = self.missing_areas.iter().map(|s| api::make_text(cx, s)).collect();
        let shared_particles: Vec<Val> = self
            .missing_shared_particles
            .values()
            .map(|v| json_to_dm_val(cx, v))
            .collect();
        let materials: Vec<Val> = self.missing_materials.iter().map(|s| api::make_text(cx, s)).collect();
        let material_combos: Vec<Val> = self
            .missing_material_combos
            .values()
            .map(|v| json_to_dm_val(cx, v))
            .collect();
        let radio_frequencies: Vec<Val> = self
            .missing_radio_frequencies
            .iter()
            .map(|s| api::make_text(cx, s))
            .collect();
        let human_npc_singletons: Vec<Val> = self
            .missing_human_npc_singletons
            .iter()
            .map(|s| api::make_text(cx, s))
            .collect();
        let elements: Vec<Val> = self.missing_elements.iter().map(|v| json_to_dm_val(cx, v)).collect();
        let immerse_overlays: Vec<Val> = self
            .missing_immerse_overlays
            .iter()
            .map(|(elem_val, okey, _)| {
                api::make_assoc(
                    cx,
                    &[
                        ("element", *elem_val),
                        ("overlay_key", api::make_text(cx, okey)),
                    ],
                )
            })
            .collect();
        api::make_assoc(
            cx,
            &[
                ("areas", api::make_list(cx, &areas)),
                ("shared_particles", api::make_list(cx, &shared_particles)),
                ("materials", api::make_list(cx, &materials)),
                ("material_combos", api::make_list(cx, &material_combos)),
                ("fantasy_affixes", api::make_num(if self.missing_fantasy_affixes { 1.0 } else { 0.0 })),
                ("orion_events", api::make_num(if self.missing_orion_events { 1.0 } else { 0.0 })),
                ("chameleon_outfits", api::make_num(if self.missing_chameleon_outfits { 1.0 } else { 0.0 })),
                ("rpd_pipe_recipes", api::make_num(if self.missing_rpd_pipe_recipes { 1.0 } else { 0.0 })),
                ("radio_frequencies", api::make_list(cx, &radio_frequencies)),
                ("human_npc_singletons", api::make_list(cx, &human_npc_singletons)),
                ("elements", api::make_list(cx, &elements)),
                ("immerse_overlays", api::make_list(cx, &immerse_overlays)),
                ("auto_static_globals", api::make_num(self.auto_static_globals as f64)),
                ("auto_cache_entries", api::make_num(self.auto_cache_entries as f64)),
            ],
        )
    }
}

pub(super) fn json_to_dm_val(cx: &BridgeCx, v: &Value) -> Val {
    match v {
        Value::Null => Val::null(),
        Value::Bool(b) => api::make_num(if *b { 1.0 } else { 0.0 }),
        Value::Number(n) => api::make_num(n.as_f64().unwrap_or(0.0)),
        Value::String(s) => api::make_text(cx, s),
        Value::Array(arr) => {
            let items: Vec<Val> = arr.iter().map(|e| json_to_dm_val(cx, e)).collect();
            api::make_list(cx, &items)
        }
        Value::Object(map) => {
            let lists = cx.frame.lists();
            let id = lists.create(Vec::new(), false);
            for (k, val) in map {
                lists.set(id, api::make_text(cx, k), json_to_dm_val(cx, val));
            }
            Val { tag: 0x28, data: id }
        }
    }
}

/// Check if an `ext` row's path has a trailing z-level index (`["i", origin_z - 1]`) and NO
/// earlier positional indices.
pub(super) fn is_trailing_z_index(row: &Value, origin_z: i64) -> bool {
    let Some(steps) = row["p"].as_array() else { return false };
    let Some(last) = steps.last().and_then(Value::as_array) else { return false };
    if last.first().and_then(Value::as_str) != Some("i") {
        return false;
    }
    if last.get(1).and_then(Value::as_i64) != Some(origin_z - 1) {
        return false;
    }
    !steps[..steps.len() - 1]
        .iter()
        .any(|s| s.as_array().and_then(|a| a.first()).and_then(Value::as_str) == Some("i"))
}
