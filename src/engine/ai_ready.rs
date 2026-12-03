//! Voidcrew's opt-in base AI process admission check. A frozen worker can
//! suggest skipping an idle controller. Only these live, read-only checks at
//! its original dispatch point authorize the skip.
use super::bridge::{self, BridgeCx, BridgeEntry, BridgeOut, BridgeResult};
use super::world_read::WorldRead;
use crate::bytecode::{AM_SET_CACHE, AM_SRC};
use crate::runtime::{Val, Vm, WORLD_CONTENTS};
use std::cell::{Cell, OnceCell};

#[derive(Default)]
pub(super) struct State {
    schema: OnceCell<Option<Schema>>,
    attempts: Cell<u64>,
    accepted: Cell<u64>,
}

pub(super) fn entries() -> &'static [BridgeEntry] {
    &[
        BridgeEntry {
            name: "rd_ai_plan",
            system: "level_ai",
            min_args: 1,
            max_args: 1,
            call: super::ai_plan::prepare,
        },
        BridgeEntry {
            name: "rd_ai_waiting",
            system: "level_ai",
            min_args: 2,
            max_args: 2,
            call: waiting,
        },
        BridgeEntry {
            name: "rd_ai_waiting_stats",
            system: "level_ai",
            min_args: 0,
            max_args: 0,
            call: stats,
        },
    ]
}

pub(super) struct Schema {
    controllers: Vec<bool>,
    behaviors: Vec<bool>,
    pawn: u32,
    current: u32,
    deadlines: u32,
    action_cooldown: u32,
    flags: u32,
}

/// BYOND's compiled `return src.action_cooldown`, excluding file/line
/// directives. Check opcodes at instruction boundaries, never strip operands.
fn getter_body(mut code: &[u32], field: u32) -> bool {
    while let [0x84 | 0x85, _, rest @ ..] = code {
        code = rest;
    }
    matches!(code, [0x33, AM_SET_CACHE, AM_SRC, id, 0x12, 0] if id & !0x1000_0000 == field)
}

fn bind(vm: &Vm) -> Option<Schema> {
    let field = |name| match vm.string_ids(name).as_slice() {
        [id] => Some(*id),
        _ => None,
    };
    let action_cooldown = field("action_cooldown")?;
    let base = *vm.proc_index.get("/datum/ai_behavior/proc/get_cooldown")?;
    let info = vm.procs.get(base)?;
    let getter_ok = vm.previous_proc[base].is_none()
        && info.waitfor
        && !info.is_background()
        && !info.is_instant()
        && getter_body(vm.lists.get(info.code)?, action_cooldown);
    let mut controllers = Vec::with_capacity(vm.class_paths.len());
    let mut behaviors = Vec::with_capacity(vm.class_paths.len());
    for (class, path) in vm.class_paths.iter().enumerate() {
        // Only explicitly descended datum classes with ordinary, instance
        // fields. If a DMB changes its schema or uses a static, run its DM.
        let family = |root: &str| {
            path == root
                || path
                    .strip_prefix(root)
                    .is_some_and(|tail| tail.starts_with('/'))
        };
        let ordinary = |fields: &[&str]| {
            vm.world.class_tags[class] == 0x20
                && fields
                    .iter()
                    .all(|name| vm.class_static_slot(class, name).is_none())
        };
        controllers.push(
            family("/datum/ai_controller")
                && ordinary(&["pawn", "current_behaviors", "behavior_cooldowns"]),
        );
        behaviors.push(
            getter_ok
                && family("/datum/ai_behavior")
                && ordinary(&["action_cooldown", "behavior_flags"])
                && vm.class_method(class, "get_cooldown") == Some(base),
        );
    }
    Some(Schema {
        controllers,
        behaviors,
        pawn: field("pawn")?,
        current: field("current_behaviors")?,
        deadlines: field("behavior_cooldowns")?,
        flags: field("behavior_flags")?,
        action_cooldown,
    })
}

pub(super) fn schema<'v>(vm: &'v Vm<'_>) -> Option<&'v Schema> {
    vm.engine.ai_ready.schema.get_or_init(|| bind(vm)).as_ref()
}

// The checker has no mutable operations. In a frozen window the VM-only
// appearance tables are unavailable. Live admission also checks their views.
trait Read {
    fn class(&self, id: u32) -> Option<u32>;
    fn kind(&self, id: u32) -> u8;
    fn loc(&self, id: u32) -> Option<u32>;
    fn tile_z(&self, id: u32) -> Option<i32>;
    fn field(&self, id: u32, field: u32) -> Option<Val>;
    fn ordinary(&self, list: Val) -> bool;
    fn every(&self, list: Val, check: impl Fn(Val) -> bool) -> bool;
    fn deadline(&self, list: Val, behavior: Val) -> Option<Val>;
}

impl Read for WorldRead<'_> {
    fn class(&self, id: u32) -> Option<u32> {
        self.class_of(id)
    }
    fn kind(&self, id: u32) -> u8 {
        self.class_of(id)
            .and_then(|c| self.classes().tags.get(c as usize).copied())
            .unwrap_or(0)
    }
    fn loc(&self, id: u32) -> Option<u32> {
        self.loc(id)
    }
    fn tile_z(&self, id: u32) -> Option<i32> {
        Some(self.coordinates(id)?.2)
    }
    fn field(&self, id: u32, field: u32) -> Option<Val> {
        self.field(id, field)
    }
    fn ordinary(&self, list: Val) -> bool {
        list.tag == 0x28
            && list != WORLD_CONTENTS
            && !self.lists().is_alist(list.data)
            && self.vars_proxy(list.data).is_none()
            && self.area_of_view(list.data).is_none()
            && self.lists().positions(list.data).is_some()
    }
    fn every(&self, list: Val, check: impl Fn(Val) -> bool) -> bool {
        self.lists()
            .positions(list.data)
            .is_some_and(|v| v.len() <= MAX_BEHAVIORS && v.iter().copied().all(check))
    }
    fn deadline(&self, list: Val, behavior: Val) -> Option<Val> {
        // The worker exposes immutable tree iteration. Bound that scan on
        // unusually long history lists and defer them to normal DM processing.
        self.lists()
            .associations(list.data)?
            .take(MAX_HISTORY)
            .find(|(k, _)| *k == behavior)
            .map(|(_, v)| v)
    }
}

impl Read for Vm<'_> {
    fn class(&self, id: u32) -> Option<u32> {
        self.heap().class_of(id)
    }
    fn kind(&self, id: u32) -> u8 {
        self.heap().kind_of(id)
    }
    fn loc(&self, id: u32) -> Option<u32> {
        self.heap().loc_of(id)
    }
    fn tile_z(&self, id: u32) -> Option<i32> {
        Some(self.world.grid.borrow().positions.coords(id)?.2)
    }
    fn field(&self, id: u32, field: u32) -> Option<Val> {
        self.heap().get(id, field)
    }
    fn ordinary(&self, list: Val) -> bool {
        list.tag == 0x28
            && list != WORLD_CONTENTS
            && self.lists().is_live(list.data)
            && !self.lists().is_alist(list.data)
            && !self.world.vars_proxies.borrow().contains_key(&list.data)
            && self
                .world
                .contents
                .borrow()
                .area_of_view(list.data)
                .is_none()
            && self.overlay_list_owner(list.data).is_none()
            && self.vis_view(list).is_none()
            && self.known_filter_list_owner(list).is_none()
    }
    fn every(&self, list: Val, check: impl Fn(Val) -> bool) -> bool {
        self.lists().with_positions(list.data, |v| {
            v.len() <= MAX_BEHAVIORS && v.iter().copied().all(check)
        })
    }
    fn deadline(&self, list: Val, behavior: Val) -> Option<Val> {
        self.lists().get(list.data, behavior)
    }
}

const MAX_BEHAVIORS: usize = 16;
const MAX_HISTORY: usize = 128;

fn object(v: Val) -> Option<u32> {
    (v.tag == 0x29).then_some(v.data)
}
fn number(v: Val) -> Option<f32> {
    (v.tag == 0x2a && v.as_f32().is_finite()).then_some(v.as_f32())
}

fn level(view: &impl Read, s: &Schema, id: u32) -> Option<i32> {
    if !s.controllers.get(view.class(id)? as usize).copied()? {
        return None;
    }
    let mut current = object(view.field(id, s.pawn)?)?;
    for _ in 0..32 {
        match view.kind(current) {
            0x08 | 0x09 => current = view.loc(current)?,
            0x0a => return view.tile_z(current).filter(|z| *z > 0),
            _ => return None,
        }
    }
    None
}

pub(super) fn pawn_level(read: &WorldRead, s: &Schema, id: u32) -> Option<i32> {
    level(read, s, id)
}

fn all_waiting(view: &impl Read, s: &Schema, id: u32, now: f32) -> bool {
    let Some(current) = view.field(id, s.current).filter(|v| view.ordinary(*v)) else {
        return false;
    };
    let cooldowns = view.field(id, s.deadlines);
    view.every(current, |behavior| {
        let Some(row) = object(behavior) else {
            return false;
        };
        if !view
            .class(row)
            .and_then(|c| s.behaviors.get(c as usize))
            .copied()
            .unwrap_or(false)
        {
            return false;
        }
        let Some(flags) = view.field(row, s.flags).and_then(number) else {
            return false;
        };
        if !(0.0..=0xffffff as f32).contains(&flags)
            || flags.fract() != 0.
            || flags as u32 & 1 != 0
            || view
                .field(row, s.action_cooldown)
                .and_then(number)
                .is_none()
        {
            return false;
        }
        cooldowns
            .filter(|v| *v != current && view.ordinary(*v))
            .and_then(|list| view.deadline(list, behavior))
            .and_then(number)
            .is_some_and(|end| end > now)
    })
}

pub(super) fn waiting_on_snapshot(read: &WorldRead, s: &Schema, controller: u32, now: f32) -> bool {
    // ai_plan invokes this only for controllers for which pawn_level succeeded.
    all_waiting(read, s, controller, now)
}

fn waiting(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let vm = cx.vm;
    let state = &vm.engine.ai_ready;
    state.attempts.set(state.attempts.get() + 1);
    let skip = number(args[1]).is_some()
        && object(args[0]).is_some_and(|id| {
            let Some(z) = super::ai_plan::predicted(vm, id) else {
                return false;
            };
            schema(vm).is_some_and(|s| {
                level(vm, s, id) == Some(z) && all_waiting(vm, s, id, vm.world.time.get() as f32)
            })
        });
    if skip {
        state.accepted.set(state.accepted.get() + 1);
    }
    Ok(BridgeOut::Value(Val::num(u8::from(skip) as f32)))
}

fn stats(cx: &BridgeCx, _: &[Val]) -> BridgeResult {
    let state = &cx.vm.engine.ai_ready;
    let mut counts = vec![
        ("attempted", state.attempts.get()),
        ("accepted", state.accepted.get()),
        ("fallback", state.attempts.get() - state.accepted.get()),
    ];
    counts.extend(super::ai_plan::stats(cx.vm));
    let fields: Vec<_> = counts
        .into_iter()
        .map(|(name, count)| (name, bridge::make_num(count as f64)))
        .collect();
    Ok(BridgeOut::Value(bridge::make_assoc(cx, &fields)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::lighting::with_lighting_fixture;
    use crate::runtime::{VarProxy, set_loc};

    #[test]
    fn only_the_plain_cooldown_getter_is_eligible() {
        let canonical = [0x84, 0x33, 0x85, 3, 0x33, AM_SET_CACHE, AM_SRC, 19, 0x12, 0];
        assert!(getter_body(&canonical, 19));
        assert!(!getter_body(&canonical, 18));
        assert!(!getter_body(&canonical[..7], 19));
        assert!(!getter_body(
            &[0x33, AM_SET_CACHE, AM_SRC, 19, 0x34, AM_SRC, 0x12, 0],
            19
        ));
    }

    #[test]
    fn a_frozen_hint_survives_only_while_its_live_inputs_remain_safe() {
        with_lighting_fixture(1, |vm, _| {
            let frame = vm.standalone_frame(Val::null(), 0);
            let id = |name: &str| vm.alloc_string(name.to_owned());
            let mut s = Schema {
                controllers: vec![false; vm.class_paths.len()],
                behaviors: vec![false; vm.class_paths.len()],
                pawn: id("pawn"),
                current: id("current_behaviors"),
                deadlines: id("behavior_cooldowns"),
                action_cooldown: id("action_cooldown"),
                flags: id("behavior_flags"),
            };
            s.controllers[0] = true;
            s.behaviors[9] = true;
            let pawn = vm.heap().alloc(4, &[]);
            let z1 = Val::object(vm.turf_at(2, 2, 1).unwrap());
            let z2 = Val::object(vm.turf_at(2, 2, 2).unwrap());
            set_loc(&frame, pawn, z1);
            let behavior = Val::object(vm.heap().alloc(
                9,
                &[(s.flags, Val::num(0.)), (s.action_cooldown, Val::num(5.))],
            ));
            let list = |values| Val {
                tag: 0x28,
                data: vm.lists().create(values, false),
            };
            let current = list(vec![behavior]);
            let deadlines = list(vec![]);
            vm.lists().set(deadlines.data, behavior, Val::num(12.));
            let controller = vm.heap().alloc(
                0,
                &[
                    (s.pawn, Val::object(pawn)),
                    (s.current, current),
                    (s.deadlines, deadlines),
                ],
            );
            let hint_z = vm.world.shared().freeze(|_, read| {
                assert!(waiting_on_snapshot(read, &s, controller, 10.));
                pawn_level(read, &s, controller)
            });
            assert_eq!(hint_z, Some(1));
            assert!(all_waiting(vm, &s, controller, 10.));
            assert!(!all_waiting(vm, &s, controller, 12.));
            set_loc(&frame, pawn, z2);
            assert_ne!(hint_z, level(vm, &s, controller));
            vm.heap().set(behavior.data, s.flags, Val::num(1.));
            assert!(!all_waiting(vm, &s, controller, 10.));
            vm.heap().set(behavior.data, s.flags, Val::num(0.));
            vm.world
                .vars_proxies
                .borrow_mut()
                .insert(deadlines.data, VarProxy::Global);
            assert!(!all_waiting(vm, &s, controller, 10.));
            vm.world.vars_proxies.borrow_mut().remove(&deadlines.data);
            s.behaviors[9] = false;
            assert!(!all_waiting(vm, &s, controller, 10.));
            vm.lists().clear(current.data);
            assert!(all_waiting(vm, &s, controller, 10.));
        });
    }
}
