//! `animate()` (opcodes 0x128 Animate and 0x129 NullAnimate).
//!
//! Behaviour from the DM reference ("animate proc"), DD's animation code (the step list
//! an object carries and the `0x00f0` message built from it) and the `animate` probe:
//!
//! - The opcode gets one argument list. Named entries are vars or the named parameters
//!   (`time`, `loop`, `easing`, `flags`, `delay`, `tag`, `command`, `appearance`, `space`);
//!   unnamed entries are, in order, the object, an optional var source (a list, an
//!   appearance or a mutable appearance), then time, loop, easing, flags and delay.
//! - Only appearance vars that the client can animate are accepted; any other name is
//!   `bad arg name 'x'` before anything changes.
//! - The vars take their final values at once, through the normal var write. With
//!   `ANIMATION_RELATIVE`, numbers add, `transform` multiplies (current then new) and
//!   `color` multiplies.
//! - Leaving out the object continues the last animated object's sequence, across procs.
//!   If that object is gone the call fails with `nothing to animate`.
//! - Each call records a step: the appearance before and after it, time, loop, easing,
//!   flags, start time, sequence id, tag and command. The net loop turns an object's
//!   step list into a `0x00f0` frame for every client that holds the object.

use super::state::*;
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

pub(crate) const ANIMATION_END_NOW: u32 = 0x1;
pub(crate) const ANIMATION_PARALLEL: u32 = 0x4;
pub(crate) const ANIMATION_SLICE: u32 = 0x8;
pub(crate) const ANIMATION_END_LOOP: u32 = 0x10;
pub(crate) const ANIMATION_RELATIVE: u32 = 0x100;
pub(crate) const ANIMATION_CONTINUE: u32 = 0x200;
/// Internal: an earlier sequence was superseded by a later one.
pub(crate) const STEP_SUPERSEDED: u32 = 0x2000;
/// Internal: a step carries a client command.
pub(crate) const STEP_HAS_COMMAND: u32 = 0x1000_0000;
/// Internal: the sequence holds a step with a command.
pub(crate) const SEQ_HAS_COMMAND: u32 = 0x0800_0000;
/// Internal: the sequence was told to stop looping (`ANIMATION_END_LOOP`).
pub(crate) const SEQ_END_LOOP: u32 = 0x2000_0000;
/// Internal: the first step of a sequence that supersedes the ones before it.
pub(crate) const SEQ_HEAD: u32 = 0x4000_0000;

/// The vars animate() accepts (everything else is "bad arg name"). Checked against
/// dd.exe by the `animate` probe; `glide_size` is rejected there despite the reference.
const ANIMATABLE: &[&str] = &[
    "alpha", "color", "transform", "pixel_x", "pixel_y", "pixel_w", "pixel_z", "layer",
    "maptext", "maptext_x", "maptext_y", "maptext_width", "maptext_height", "luminosity",
    "infra_luminosity", "invisibility", "icon", "icon_state", "dir", "suffix",
];

/// Vars that `ANIMATION_RELATIVE` adds to.
const RELATIVE_NUMBERS: &[&str] = &[
    "maptext_x", "maptext_y", "maptext_width", "maptext_height", "pixel_x", "pixel_y",
    "pixel_w", "pixel_z", "luminosity", "layer", "alpha",
];

/// The recorded fields of a step, nameable outside the runtime.
pub(crate) type StepFields = Fields;

/// The filter objects attached to an animated owner and their fields at one end
/// of a step. A filter write changes the filter object, not the owner's own
/// field map, so the net loop needs this snapshot to build a before/after
/// appearance that actually differs in the filter.
pub(crate) type FilterSnapshot = Vec<(u32, Fields)>;

pub(crate) type ClientMatrices = [Option<[f32; 6]>; 2];

/// Pruning runs at least once per this many animate() calls, so a run with no net loop
/// (probes, run-to-completion) keeps only live sequences.
const PRUNE_EVERY: u32 = 256;

/// One recorded step. `from`/`to` are the animated object's fields before and after the
/// step, for the net loop to turn into appearance ids. They are dropped once the net
/// loop has taken them (it keeps the ids by `uid`), so a long-running loop=-1 step holds
/// no field snapshot.
#[derive(Clone, Debug)]
pub(crate) struct AnimStep {
    /// Unique per recorded step, so the net loop can reuse a step's appearance ids
    /// when the list is sent again.
    pub(crate) uid: u64,
    pub(crate) from: Option<Rc<Fields>>,
    pub(crate) to: Option<Rc<Fields>>,
    /// Filter object fields at the same two points. `None` for an ordinary
    /// atom step; `Some` when animate() targeted a filter.
    pub(crate) from_filters: Option<Rc<FilterSnapshot>>,
    pub(crate) to_filters: Option<Rc<FilterSnapshot>>,
    /// Private desktop transform at each endpoint. A plain transform-only
    /// call goes through /client's var setter and keeps its displayed matrix.
    pub(crate) client_matrices: Option<Rc<ClientMatrices>>,
    /// Min/max effective client pixel offsets `[min_x, max_x, min_y, max_y]`
    /// (`pixel_x + pixel_w`, `pixel_y + pixel_z`) across `from`/`to`, retained
    /// after `take_animations_where` drops the field snapshots so `0x003e`
    /// overscan margins stay widened for the full sequence + 3.5-tick grace.
    pub(crate) client_pixel_bounds: Option<[i32; 4]>,
    /// This step's time, in deciseconds.
    pub(crate) time: f32,
    /// On a sequence's first step: the sequence's total time.
    pub(crate) duration: f32,
    /// On a sequence's first step: the loop count (-1 forever); 1 on later steps.
    pub(crate) loops: i32,
    pub(crate) easing: u8,
    pub(crate) flags: u32,
    /// World time the step (for a first step, its sequence) starts.
    pub(crate) start: f64,
    /// On a sequence's first step: when the sequence ends, or -1 when it loops forever.
    pub(crate) end: f64,
    pub(crate) seq: u16,
    /// Interned tag string id + 1, or 0 for no tag.
    pub(crate) tag: u32,
    pub(crate) command: Option<String>,
    /// The animate() call that recorded this step. The net loop sends all steps
    /// from one call in a single 0x00f0, as DD does.
    pub(crate) call_id: u64,
    /// Whether the call continued the last animated sequence. On the wire this
    /// is the inverse of the chain byte (a continued call writes 0).
    pub(crate) continued: bool,
}

impl AnimStep {
    /// Whether this step starts a sequence.
    pub(crate) fn is_head(&self) -> bool {
        self.flags & (SEQ_HEAD | ANIMATION_PARALLEL) != 0
    }
}

fn for_each_fields_value(fields: &Fields, mut visit: impl FnMut(Val)) {
    for (_, value) in fields.entries() {
        visit(value);
    }
}

fn for_each_step_value(step: &AnimStep, mut visit: impl FnMut(Val)) {
    if let Some(snapshot) = &step.from {
        for_each_fields_value(snapshot, &mut visit);
    }
    if let Some(snapshot) = &step.to {
        for_each_fields_value(snapshot, &mut visit);
    }
    for snapshot in step.from_filters.iter().chain(step.to_filters.iter()) {
        for (_, fields) in snapshot.iter() {
            for_each_fields_value(fields, &mut visit);
        }
    }
}

/// The steps still held by one world's animation registry.
#[derive(Default)]
pub(crate) struct AnimRegistry {
    inner: RefCell<Registry>,
}

impl AnimRegistry {
    pub(crate) fn client_matrix(&self, object: u32) -> Option<[f32; 6]> {
        self.inner.borrow().client_matrices.get(&object).copied()
    }

    pub(crate) fn assert_idle(&self) {
        drop(self.inner.borrow_mut());
    }

    /// The steps still held by the animation registry. They are native snapshots,
    /// so they keep their values alive until the net loop takes them.
    pub(crate) fn for_each_value(&self, mut visit: impl FnMut(Val)) -> bool {
        let Ok(registry) = self.inner.try_borrow() else { return false };
        for anim in registry.objects.values() {
            for step in &anim.steps {
                for_each_step_value(step, &mut visit);
            }
        }
        true
    }

    // Only the implicit continuation operand holds the target. A filter
    // continuation names the filter itself. The step index is weak.
    pub(crate) fn try_owner_roots(&self, mut visit: impl FnMut(Val)) -> Option<()> {
        let r = self.inner.try_borrow().ok()?;
        if let Some((target, _)) = r.last {
            visit(Val::object(target.write));
        }
        Some(())
    }

    pub(crate) fn has_steps(&self, id: u32) -> bool {
        self.inner.borrow().objects.get(&id).is_some_and(|anim| !anim.steps.is_empty())
    }

    pub(crate) fn step_bytes(&self) -> usize {
        let registry = self.inner.borrow();
        crate::engine::memory::map_bytes(&registry.objects)
            + crate::engine::memory::map_bytes(&registry.client_matrices) + registry.objects.values().map(|anim| {
            crate::engine::memory::vec_bytes(&anim.steps)
                + anim.steps.iter().filter_map(|s| s.command.as_ref()).map(String::capacity).sum::<usize>()
                + anim.steps.iter().filter(|s| s.client_matrices.is_some()).count() * size_of::<ClientMatrices>()
        }).sum::<usize>()
    }

}

fn release_step(counts: &RefCell<super::refcount::RefCounts>, step: &AnimStep) {
    for_each_step_value(step, |v| super::refcount::counted::track_remove(counts, v));
}

fn clear_steps(counts: &RefCell<super::refcount::RefCounts>, steps: &mut Vec<AnimStep>) {
    for step in steps.iter() {
        release_step(counts, step);
    }
    steps.clear();
}

#[derive(Default)]
struct ObjAnim {
    created: u32,
    steps: Vec<AnimStep>,
}

/// An object whose step list changed since the net loop last looked.
pub(crate) struct AnimUpdate {
    pub(crate) object: u32,
    pub(crate) steps: Vec<AnimStep>,
    pub(crate) cause: UpdateCause,
}

/// If several changes happened before dispatch, an explicit call takes priority.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum UpdateCause {
    #[default]
    Pruned,
    Expired,
    Call,
}

#[derive(Default)]
struct Registry {
    /// The last animated target and its owner's creation number (ids are reused).
    /// A filter target stays a filter: continuing it must write the filter's vars,
    /// not the atom that owns the step list.
    last: Option<(Target, u32)>,
    objects: HashMap<u32, ObjAnim>,
    /// /client has no transform var of its own. The appearance setter used by
    /// multi-var and relative calls can nevertheless transform its desktop.
    client_matrices: HashMap<u32, [f32; 6]>,
    seq: u16,
    next_uid: u64,
    dirty: std::collections::BTreeMap<u32, UpdateCause>,
    /// Earliest published finite sequence end per target. World time is nonnegative,
    /// so its f64 bits preserve order and allow replacing an object's deadline exactly.
    ends: BTreeSet<(u64, u32)>,
    end_by_object: HashMap<u32, u64>,
    flushes: u32,
    calls: u32,
}

impl Registry {
    fn mark(&mut self, object: u32, cause: UpdateCause) {
        let entry = self.dirty.entry(object).or_default();
        *entry = (*entry).max(cause);
    }

    fn schedule_end(&mut self, object: u32, end: Option<u64>) {
        if let Some(old) = self.end_by_object.remove(&object) {
            self.ends.remove(&(old, object));
        }
        if let Some(end) = end {
            self.ends.insert((end, object));
            self.end_by_object.insert(object, end);
        }
    }
}

/// Whether the current var write is animate()'s appearance-setter path.
pub(crate) fn in_appearance_write() -> bool {
    super::exec_ctx::ExecCtx::try_current().is_some_and(|exec| exec.appearance_write.get())
}

/// Whether the current var write came from animate().
pub(crate) fn in_animate_write() -> bool {
    super::exec_ctx::ExecCtx::try_current().is_some_and(|exec| exec.animate_write.get())
}

/// Drop DD's global remembered `animate()` target.
///
/// byond-re clears this value after due sleepers have resumed and again after
/// queued client commands have been dispatched (`1017a1b0`, `101c40a0`), so a
/// target does not survive into the next map-send phase. Sleep/spawn do not
/// save or restore it.
pub(crate) fn clear_last_target(world: &WorldState) {
    if let Some((old, _)) = world.animations.inner.borrow_mut().last.take() {
        super::refcount::counted::candidate(&world.ref_counts, Val::object(old.write));
    }
}

fn debug_enabled() -> bool {
    static FLAG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FLAG.get_or_init(|| std::env::var_os("DM_DEBUG_ANIMATE").is_some())
}

/// The parsed argument list.
#[derive(Default)]
struct Args {
    object: Option<Val>,
    vars: Vec<(String, Val)>,
    source: Option<Val>,
    time: f32,
    loops: i32,
    easing: u8,
    flags: u32,
    delay: f32,
    time_set: bool,
    loop_set: bool,
    easing_set: bool,
    flags_set: bool,
    delay_set: bool,
    tag: Option<Val>,
    command: Option<Val>,
}

/// Add one animated var, keeping DM's last-writer-wins for a repeated name and the
/// engine's 21-entry cap.
fn push_animate_var(vars: &mut Vec<(String, Val)>, name: &str, value: Val) -> Result<(), String> {
    if let Some(slot) = vars.iter_mut().find(|(n, _)| n == name) {
        slot.1 = value;
        return Ok(());
    }
    if vars.len() >= 21 {
        return Err("too many args".into());
    }
    vars.push((name.to_owned(), value));
    Ok(())
}

/// Where an animate() call writes and whose sequence it extends.
#[derive(Clone, Copy)]
struct Target {
    /// Object whose vars are written (a filter for `animate(filter, ...)`).
    write: u32,
    /// Object that owns the step list (the filter's owner).
    owner: u32,
    client: bool,
}

impl Vm<'_> {
    /// Opcode 0x128: `animate(...)` with its argument list.
    pub(crate) fn animate_op(&self, f: &mut Frame, args: Val, depth: usize) -> Result<(), String> {
        let parsed = self.animate_args(f, args)?;
        let saved_cache = f.cache.get();
        let result = self.animate_apply(f, parsed, depth);
        f.set_cache(saved_cache);
        result
    }

    /// A removed object cannot replay its chain. Notify the wire cache on its
    /// next publication so already published endpoints get their normal grace.
    pub(crate) fn forget_animation_target(&self, id: u32) {
        let mut registry = self.world.animations.inner.borrow_mut();
        if !registry.client_matrices.is_empty() { registry.client_matrices.remove(&id); }
        if registry.last.is_some_and(|(target, _)| target.owner == id || target.write == id)
            && let Some((target, _)) = registry.last.take()
            && target.write != id {
            super::refcount::counted::candidate(&self.world.ref_counts, Val::object(target.write));
        }
        if let Some(mut anim) = registry.objects.remove(&id) {
            clear_steps(&self.world.ref_counts, &mut anim.steps);
            registry.dirty.insert(id, UpdateCause::Pruned);
        }
    }

    pub(crate) fn forget_animation_targets_in(&self, rect: crate::engine::level::Rect) {
        let mut registry = self.world.animations.inner.borrow_mut();
        if registry.objects.is_empty() && registry.client_matrices.is_empty() && registry.last.is_none() {
            return;
        }
        if !registry.client_matrices.is_empty() {
            registry.client_matrices.retain(|&id, _| !rect.contains(id));
        }
        if registry.last.is_some_and(|(target, _)| rect.contains(target.owner) || rect.contains(target.write))
            && let Some((target, _)) = registry.last.take()
            && !rect.contains(target.write)
        {
            super::refcount::counted::candidate(&self.world.ref_counts, Val::object(target.write));
        }
        if registry.objects.is_empty() {
            return;
        }
        let area = usize::from(rect.w) * usize::from(rect.h);
        if registry.objects.len() < area {
            let ids: Vec<u32> = registry.objects.keys().copied().filter(|&id| rect.contains(id)).collect();
            for id in ids {
                if let Some(mut anim) = registry.objects.remove(&id) {
                    clear_steps(&self.world.ref_counts, &mut anim.steps);
                    registry.dirty.insert(id, UpdateCause::Pruned);
                }
            }
        } else {
            for id in rect.ids() {
                if let Some(mut anim) = registry.objects.remove(&id) {
                    clear_steps(&self.world.ref_counts, &mut anim.steps);
                    registry.dirty.insert(id, UpdateCause::Pruned);
                }
            }
        }
    }

    /// Opcode 0x129: `animate(object)` stops every animation on the object.
    /// An object that cannot be animated is ignored: the type error belongs to 0x128's
    /// argument parsing, which this opcode skips.
    pub(crate) fn null_animate_op(&self, f: &mut Frame, object: Val) -> Result<(), String> {
        let Ok(target) = self.animate_target(f, object) else { return Ok(()) };
        // NullAnimate is a one-shot SetSrc_Animate in dd.exe: it stops the object but
        // never writes the remembered animate target (animate T47).
        let mut r = self.world.animations.inner.borrow_mut();
        if let Some(mut old) = r.objects.remove(&target.owner) && !old.steps.is_empty() {
            clear_steps(&f.world.ref_counts, &mut old.steps);
            r.mark(target.owner, UpdateCause::Call);
        }
        Ok(())
    }

    /// Step lists changed since the last call, for the net loop. The field snapshots
    /// of the steps handed out are dropped here: the net loop keeps their appearance ids.
    pub(crate) fn take_animations(&self) -> Vec<AnimUpdate> {
        self.take_animations_where(false)
    }

    pub(crate) fn take_image_animations(&self) -> Vec<AnimUpdate> {
        self.take_animations_where(true)
    }

    pub(crate) fn has_dirty_image_animations(&self) -> bool {
        self.world.animations.inner.borrow().dirty.keys().any(|&object| self.is_image_object(object))
    }

    /// Visit the retained `[min_x, max_x, min_y, max_y]` client pixel bounds of
    /// every active (non-superseded, not yet past the 3.5-tick expiry cutoff)
    /// animation step on `object`.
    pub(crate) fn for_each_active_client_pixel_bounds(
        &self,
        object: u32,
        mut visit: impl FnMut([i32; 4]),
    ) {
        let send_cutoff = self.world.time.get() - 3.5;
        let r = self.world.animations.inner.borrow();
        let Some(anim) = r.objects.get(&object) else { return };
        let steps = &anim.steps;
        let mut i = 0;
        while i < steps.len() {
            let mut end = i + 1;
            while end < steps.len() && !steps[end].is_head() {
                end += 1;
            }
            let head = &steps[i];
            let retired = head.flags & STEP_SUPERSEDED != 0
                || (head.end >= 0.0 && head.end <= send_cutoff);
            if !retired {
                for step in &steps[i..end] {
                    if let Some(bounds) = step.client_pixel_bounds {
                        visit(bounds);
                    }
                }
            }
            i = end;
        }
    }

    fn take_animations_where(&self, images_only: bool) -> Vec<AnimUpdate> {
        let now = self.world.time.get();
        let mut r = self.world.animations.inner.borrow_mut();
        r.flushes = r.flushes.wrapping_add(1);
        if r.flushes % 256 == 0 {
            self.prune_animations(&mut r, now);
        }
        // A connected viewer gets an empty fresh frame when the last sequence
        // ages out. Visit due targets each pass without scanning all animations.
        let send_cutoff = now - 3.5;
        while let Some(&(end, object)) = r.ends.first() {
            if f64::from_bits(end) > send_cutoff { break; }
            r.schedule_end(object, None);
            if let Some(anim) = r.objects.get_mut(&object) {
                let changed = prune_sequences_where(&self.world.ref_counts, &mut anim.steps,
                    |time| time <= send_cutoff);
                let finished = anim.steps.is_empty();
                if finished { r.objects.remove(&object); }
                if changed { r.mark(object, if finished { UpdateCause::Expired } else { UpdateCause::Pruned }); }
            }
        }
        let dirty = std::mem::take(&mut r.dirty);
        let (selected, deferred): (std::collections::BTreeMap<_, _>, _) = dirty.into_iter()
            .partition(|(object, _)| !images_only || self.is_image_object(*object));
        r.dirty = deferred;
        selected.into_iter().map(|(object, cause)| {
            let mut next_end = None;
            let steps = match r.objects.get_mut(&object) {
                Some(anim) => {
                    let mut end = anim.steps.first().map_or(0.0, |step| step.end);
                    anim.steps.iter_mut().enumerate().map(|(i, step)| {
                        if i == 0 || step.is_head() {
                            end = step.end;
                            if end >= 0.0 && end.is_finite() {
                                let bits = end.abs().to_bits();
                                next_end = Some(next_end.map_or(bits, |old: u64| old.min(bits)));
                            }
                        }
                        // Appending or ending a loop can revise the head after an
                        // intermediate step was recorded. Its endpoints must
                        // survive through the last iteration of the whole chain.
                        let mut published = step.clone();
                        published.end = end;
                        release_step(&self.world.ref_counts, step);
                        step.from = None;
                        step.to = None;
                        step.from_filters = None;
                        step.to_filters = None;
                        step.client_matrices = None;
                        published
                    }).collect()
                }
                None => Vec::new(),
            };
            r.schedule_end(object, next_end);
            AnimUpdate { object, steps, cause }
        }).collect()
    }

    /// The wire cache also needs partial expiry on objects that still have other
    /// animations. A pruning-only update retires old endpoints without sending
    /// a new animation call to clients.
    fn prune_animations(&self, r: &mut Registry, now: f64) {
        let heap = self.heap();
        let dirty = &mut r.dirty;
        r.objects.retain(|&id, anim| {
            let alive = heap.exists(id) && heap.created_seq(id) == anim.created;
            let expired = if alive {
                prune_elapsed_sequences(&self.world.ref_counts, &mut anim.steps, now)
            } else {
                clear_steps(&self.world.ref_counts, &mut anim.steps);
                true
            };
            let keep = !anim.steps.is_empty();
            if expired || !keep {
                let cause = if alive && expired && !keep { UpdateCause::Expired } else { UpdateCause::Pruned };
                let entry = dirty.entry(id).or_default();
                *entry = (*entry).max(cause);
            }
            keep
        });
    }

    fn creation_of(&self, object: u32) -> u32 {
        self.heap().allocated_created_seq(object).unwrap_or(0)
    }

    fn animate_args(&self, f: &Frame, args: Val) -> Result<Args, String> {
        let mut out = Args::default();
        if args.tag != 0x28 {
            return Ok(out);
        }
        let lists = f.lists();
        let items = lists.items(args.data);
        for item in &items {
            let named = (item.tag == 0x06).then(|| lists.get(args.data, *item)).flatten();
            match named {
                Some(value) => {
                    let name = self.string_of(item.data);
                    match name.as_str() {
                        "time" => { out.time = value.as_f32(); out.time_set = true; }
                        "loop" => { out.loops = value.as_f32() as i32; out.loop_set = true; }
                        "easing" => { out.easing = value.as_f32() as i32 as u8; out.easing_set = true; }
                        "flags" => { out.flags = value.as_f32() as i32 as u32; out.flags_set = true; }
                        "delay" => { out.delay = value.as_f32(); out.delay_set = true; }
                        "tag" => out.tag = Some(value),
                        "command" => out.command = Some(value),
                        "appearance" => out.source = Some(value),
                        "Object" => out.object = Some(value),
                        // The color space for a color step; it changes no var.
                        "space" => {}
                        _ => push_animate_var(&mut out.vars, &name, value)?,
                    }
                }
                None => {
                    // Entries are read left to right. The first positional is the
                    // object, the next var-source-shaped one is its appearance/list,
                    // and each unnamed number fills the first still-unset trailing
                    // parameter slot. A named parameter later in the list overwrites
                    // a slot a positional filled earlier (last writer wins).
                    if out.object.is_none() {
                        out.object = Some(*item);
                    } else if out.source.is_none() && self.is_var_source(f, *item) {
                        out.source = Some(*item);
                    } else {
                        // byond-re coerces every non-string positional after the
                        // object/appearance into the first unset scalar slot with
                        // Value2Num (null becomes 0), not just numeric values. An
                        // omitted DM argument such as `time = 5, , easing = ...`
                        // therefore fills `loop` with 0. Only a sixth scalar
                        // positional is "too many args".
                        let v = item.as_f32();
                        if !out.time_set { out.time = v; out.time_set = true; }
                        else if !out.loop_set { out.loops = v as i32; out.loop_set = true; }
                        else if !out.easing_set { out.easing = v as i32 as u8; out.easing_set = true; }
                        else if !out.flags_set { out.flags = v as i32 as u32; out.flags_set = true; }
                        else if !out.delay_set { out.delay = v; out.delay_set = true; }
                        else { return Err("too many args".into()); }
                    }
                }
            }
        }
        if debug_enabled() {
            let shown: Vec<String> = items.iter().map(|item| {
                let value = (item.tag == 0x06).then(|| lists.get(args.data, *item)).flatten();
                match value {
                    Some(v) => format!("{}={}", self.render_val(item), self.render_val(&v)),
                    None => format!("#{:02x}:{}", item.tag, self.render_val(item)),
                }
            }).collect();
            eprintln!("[animate] args [{}]", shown.join(", "));
        }
        // A var list's names are checked like named arguments.
        if let Some(source) = out.source
            && source.tag == 0x28
        {
            for key in lists.items(source.data) {
                if key.tag == 0x06 && self.string_of(key.data) != "space" {
                    let value = lists.get(source.data, key).unwrap_or_else(Val::null);
                    push_animate_var(&mut out.vars, &self.string_of(key.data), value)?;
                }
            }
            out.source = None;
        }
        Ok(out)
    }

    /// A list, an appearance or an image-family object in the var-source position.
    fn is_var_source(&self, f: &Frame, v: Val) -> bool {
        match v.tag {
            0x28 => true,
            super::appearance::APPEARANCE => true,
            0x29 => f.heap().class_of(v.data).is_some_and(|class| self.is_image_family(class)),
            _ => false,
        }
    }

    /// Resolve an explicit animate() object.
    fn animate_target(&self, f: &Frame, object: Val) -> Result<Target, String> {
        if object.tag == 0x29 {
            if let Some(class) = f.heap().class_of(object.data) {
                if self.is_filter(object) {
                    let owner = self.filter_owner(object).unwrap_or(object.data);
                    return Ok(Target { write: object.data, owner, client: false });
                }
                let atom = matches!(f.world.class_tags.get(class as usize), Some(0x08..=0x0B));
                let client = !atom && self.class_is_client(class);
                if atom || client || self.is_image_family(class) {
                    return Ok(Target { write: object.data, owner: object.data, client });
                }
                // A datum: dd.exe names its own datum type code.
                return Err(format!("invalid object type 33:{}", object.data));
            }
        }
        let tag = match object.tag {
            0x28 => 0x0f,
            t => t,
        };
        Err(format!("invalid object type {tag}:{}", object.data))
    }

    fn animate_apply(&self, f: &mut Frame, args: Args, depth: usize) -> Result<(), String> {
        let continue_flag = args.flags & ANIMATION_CONTINUE != 0;
        let last = self.world.animations.inner.borrow().last;
        let last_alive = last.filter(|&(target, created)| {
            f.heap().exists(target.owner) && f.heap().created_seq(target.owner) == created
        });
        let (target, mut chain) = match args.object {
            Some(object) => {
                let target = self.animate_target(f, object)?;
                let same_owner = last_alive.is_some_and(|(prev, _)| prev.owner == target.owner);
                // Switching between an owner and one of its filters (or between two
                // distinct filters on the same owner) continues the same sequence in
                // dd.exe (DM ref "animate proc / Filters"), whereas repeating the exact
                // same filter or atom explicitly starts a new sequence.
                let filter_switch = last_alive.is_some_and(|(prev, _)| {
                    prev.owner == target.owner && prev.write != target.write
                });
                (target, (continue_flag && same_owner) || filter_switch)
            }
            None => {
                let Some((target, _)) = last_alive else {
                    return Err("nothing to animate".into());
                };
                // The remembered target already keeps a filter as the write target
                // while its owner holds the step list (probe animate T42).
                (target, true)
            }
        };
        // A filter value read directly out of a filters list whose name has several
        // slots is a stale inline proxy in dd.exe (animate T49/T53/T54).
        if args.object.is_some_and(|o| self.is_filter(o) && self.is_inline_filter_ref(f, o)) {
            return Err("list index out of bounds".into());
        }
        // dd.exe resolves an animate filter target through its owner's current
        // filters list before validating named args. A deleted owner or removed
        // filter makes the first filter var look unknown, not a missing object.
        if self.is_filter(Val::object(target.write))
            && !self.filter_target_live(f, Val::object(target.write), target.owner)
            && let Some((name, _)) = args.vars.first()
        {
            return Err(format!("bad arg name '{name}'"));
        }
        // A filter's own vars go through the filter; everything else must be animatable.
        if target.write == target.owner {
            for (name, _) in &args.vars {
                if !ANIMATABLE.contains(&name.as_str()) {
                    return Err(format!("bad arg name '{name}'"));
                }
            }
        }
        let tag = match args.tag {
            Some(v) if v.tag == 0x06 => v.data + 1,
            Some(v) if v.tag != 0x00 => self.alloc_string(self.render_val(&v)) + 1,
            _ => 0,
        };
        let mut flags = args.flags & !ANIMATION_CONTINUE;
        if tag != 0 {
            flags |= ANIMATION_PARALLEL;
        }
        if args.tag.is_some() || flags & (ANIMATION_PARALLEL | ANIMATION_END_NOW) != 0 {
            chain = false;
        }
        if flags & ANIMATION_SLICE != 0 {
            // DD's slice branch writes no vars: it adds or updates a slice node at the
            // head of the step list (time, loop, start, and `delay` as the slice point).
            // rustyond keeps no slice node, so the client is sent nothing for it.
            self.diagnose(f, "animate(): ANIMATION_SLICE's slice node is not modelled; no frame is sent".into());
            return Ok(());
        }
        let has_step = !args.vars.is_empty() || args.source.is_some() || args.time > 0.0;
        if !has_step {
            // dd.exe raises here for a loop/other non-parallel call with no vars,
            // no appearance, no positive time and no tag. The stop path must not
            // update the remembered animate target either.
            if args.loops != 0 && flags & ANIMATION_PARALLEL == 0 && tag == 0 {
                return Err("no named args".into());
            }
            self.animate_stop(target.owner, tag, flags);
            return Ok(());
        }

        let creation = self.creation_of(target.owner);
        // The call id is the shared VM order, not a local animation counter:
        // image writes and frames need one timeline to interleave correctly.
        let call_id = self.world.next_vm_order();
        {
            let mut r = self.world.animations.inner.borrow_mut();
            if let Some((old, _)) = r.last.replace((target, creation))
                && old.write != target.write {
                super::refcount::counted::candidate(&self.world.ref_counts, Val::object(old.write));
            }
            r.calls = r.calls.wrapping_add(1);
        }
        let read_client_pixels = |owner: u32| -> (i32, i32) {
            let num = |name: &str| -> i32 {
                self.field_by_name(Val::object(owner), name)
                    .filter(|v| v.tag == 0x2a)
                    .map_or(0, |v| i32::from(v.as_f32().clamp(-32768.0, 32767.0) as i16))
            };
            (num("pixel_x") + num("pixel_w"), num("pixel_y") + num("pixel_z"))
        };
        let from_px = target.client.then(|| read_client_pixels(target.owner));
        let filter_step = target.write != target.owner;
        let from = self.fields_of(target.owner);
        // Freeze attached filter fields on owner steps too: a chained filter
        // animate() in the same tick mutates those filter objects before the
        // net loop builds the earlier steps' endpoint appearances.
        let from_filters = self.filter_snapshot_opt(target.owner);
        self.exec.animate_call.set(call_id);
        self.exec.animate_write.set(true);
        let written = self.animate_write(f, target, &args, flags, depth);
        self.exec.animate_write.set(false);
        self.exec.animate_call.set(0);
        written?;
        let client_pixel_bounds = from_px.map(|(fx, fy)| {
            let (tx, ty) = read_client_pixels(target.owner);
            [fx.min(tx), fx.max(tx), fy.min(ty), fy.max(ty)]
        });
        let to = self.fields_of(target.owner);
        let to_filters = if filter_step || args.source.is_some() {
            self.filter_snapshot_opt(target.owner)
        } else {
            from_filters.clone()
        };
        let client_matrices = if target.client {
            let mut registry = self.world.animations.inner.borrow_mut();
            let before = registry.client_matrices.get(&target.owner).copied();
            let appearance_write = args.vars.len() >= 2 || flags & ANIMATION_RELATIVE != 0;
            let after = if args.source.is_some()
                || (appearance_write && args.vars.iter().any(|(name, _)| name == "transform")) {
                let matrix = self.field_by_name(Val::object(target.owner), "transform")
                    .and_then(|value| self.matrix_components(f, value))
                    .filter(|m| *m != [1., 0., 0., 0., 1., 0.]);
                if let Some(m) = matrix { registry.client_matrices.insert(target.owner, m); }
                else { registry.client_matrices.remove(&target.owner); }
                matrix
            } else { before };
            (before.is_some() || after.is_some()).then(|| Rc::new([before, after]))
        } else { None };
        // dd.exe publishes one appearance change per animate() call, after all
        // of its vars have taken their final values (including filter animations
        // targeting an image's attached filters). Deferred per-var writes in
        // image_write_done are skipped while ANIMATE_WRITE is set.
        let fields_changed = target.write == target.owner && !from.entries().eq(to.entries());
        let filters_changed = !same_filter_snapshot(&from_filters, &to_filters);
        if self.is_image_object(target.owner) && (fields_changed || filters_changed) {
            self.record_image_update_with_filters(target.owner, to.clone(), to_filters.clone(), call_id);
        }
        let now = self.world.time.get() + self.world.animation_clock_gap.get();
        let command = args.command.filter(|v| v.tag != 0x00).map(|v| self.render_val(&v));
        {
            let mut r = self.world.animations.inner.borrow_mut();
            if r.calls % PRUNE_EVERY == 0 {
                self.prune_animations(&mut r, now);
            }
            let Registry { objects, seq, next_uid, dirty, .. } = &mut *r;
            *next_uid += 1;
            let uid = *next_uid;
            let anim = objects.entry(target.owner).or_default();
            if anim.created != creation {
                clear_steps(&f.world.ref_counts, &mut anim.steps);
                anim.created = creation;
            }
            let step_time = args.time.max(0.0);
            let mut step = AnimStep {
                uid,
                from: Some(Rc::new(from)),
                to: Some(Rc::new(to)),
                from_filters,
                to_filters,
                client_matrices,
                client_pixel_bounds,
                time: step_time,
                duration: step_time,
                loops: 1,
                easing: args.easing,
                flags: flags & !ANIMATION_RELATIVE,
                start: now,
                end: -1.0,
                // DD only assigns a sequence id when the call starts a new
                // sequence. Appended steps keep the stale id of the recycled
                // animation node, so leave ours unset in that branch.
                seq: 0,
                tag,
                command,
                call_id: u64::from(call_id),
                continued: chain,
            };
            if step.command.is_some() {
                step.flags |= STEP_HAS_COMMAND;
            }
            if chain && flags & (ANIMATION_PARALLEL | ANIMATION_END_NOW) == 0
                && let Some(head) = last_head(&mut anim.steps)
            {
                // Another step of the same sequence: it lengthens the sequence.
                head.duration += step_time;
                if head.loops > 0 {
                    head.end = head.start + f64::from(head.loops) * f64::from(head.duration);
                }
                if flags & ANIMATION_END_LOOP != 0 {
                    end_loop(head, now);
                }
                // The head owns the current expiry. The net layer reads it
                // for all steps on publication. The sequence id is not copied: DD's
                // appended nodes keep their own stale id.
                step.end = head.end;
                if step.command.is_some() {
                    head.flags |= SEQ_HAS_COMMAND;
                }
                step.tag = head.tag;
                step.flags &= !ANIMATION_PARALLEL;
                for_each_step_value(&step, |v| super::refcount::counted::track_add(&f.world.ref_counts, v));
                anim.steps.push(step);
            } else {
                step.continued = false;
                // Only a new sequence takes the next global sequence id.
                *seq = seq.wrapping_add(1);
                if *seq == 0 {
                    *seq = 1;
                }
                step.seq = *seq;
                let mut delay = f64::from(args.delay);
                start_sequence(&self.world.ref_counts, &mut anim.steps, &mut step, flags, tag, now, &mut delay);
                step.start = now + delay;
                step.loops = if args.loops == 0 { 1 } else { args.loops };
                step.end = if step.loops < 1 {
                    -1.0
                } else {
                    step.start + f64::from(step.loops) * f64::from(step_time)
                };
                if step.command.is_some() {
                    step.flags |= SEQ_HAS_COMMAND;
                }
                for_each_step_value(&step, |v| super::refcount::counted::track_add(&f.world.ref_counts, v));
                anim.steps.push(step);
            }
            dirty.insert(target.owner, UpdateCause::Call);
        }
        if debug_enabled() {
            eprintln!("[animate] object={} chain={chain} flags={flags:#x} time={}", target.owner, args.time);
        }
        Ok(())
    }

    /// `animate(object)` or `animate(object, tag = t)` with nothing to change.
    fn animate_stop(&self, owner: u32, tag: u32, flags: u32) {
        let now = self.world.time.get() + self.world.animation_clock_gap.get();
        let mut r = self.world.animations.inner.borrow_mut();
        let Some(anim) = r.objects.get_mut(&owner) else { return };
        if flags & ANIMATION_END_LOOP != 0 {
            for head in sequence_heads(&mut anim.steps) {
                if tag == 0 || head.tag == tag {
                    end_loop(head, now + 3.5);
                }
            }
        } else if tag == 0 {
            clear_steps(&self.world.ref_counts, &mut anim.steps);
        } else {
            remove_sequences(&self.world.ref_counts, &mut anim.steps, |head| head.tag == tag);
        }
        if anim.steps.is_empty() {
            r.objects.remove(&owner);
        }
        r.mark(owner, UpdateCause::Call);
    }

    pub(crate) fn fields_of(&self, object: u32) -> Fields {
        let mut fields = Vec::new();
        self.heap().allocated_own_fields(object, &mut fields);
        fields.into()
    }

    /// The fields of every filter attached to `owner`. Filter writes change the
    /// filter object, so these are the only record of a filter animation step's
    /// before/after look.
    pub(crate) fn filter_snapshot(&self, owner: u32) -> FilterSnapshot {
        let list = self.heap().allocated_own(owner, self.filters_id());
        let Some(list) = list.filter(|value| value.tag == 0x28) else { return Vec::new() };
        let ids: Vec<u32> = self.lists().items(list.data).into_iter()
            .filter(|value| self.is_filter(*value))
            .map(|value| value.data)
            .collect();
        ids.into_iter().filter(|&id| id < self.heap().arena_len())
            .map(|id| (id, self.fields_of(id))).collect()
    }

    pub(crate) fn filter_snapshot_opt(&self, owner: u32) -> Option<Rc<FilterSnapshot>> {
        let snap = self.filter_snapshot(owner);
        (!snap.is_empty()).then(|| Rc::new(snap))
    }

    /// Give the target its final values.
    fn animate_write(&self, f: &mut Frame, target: Target, args: &Args, flags: u32, depth: usize) -> Result<(), String> {
        let object = Val::object(target.write);
        let relative = flags & ANIMATION_RELATIVE != 0;
        // dd.exe's multi-var/RELATIVE path writes through the appearance setter,
        // which treats dir as a signed byte and clears dir-valid on zero.
        self.exec.appearance_write.set(relative || args.vars.len() >= 2);
        let result = (|| -> Result<(), String> {
            if let Some(source) = args.source
                && target.write == target.owner
            {
                self.write_appearance(f, target.write, source);
            }
            for (name, value) in &args.vars {
                let id = self.alloc_string(name.clone());
                f.set_cache(object);
                let value = if relative {
                    let current = self.read_var(f, &Var::Field(id))?;
                    self.relative_value(f, name, current, *value)
                } else if name == "transform" && value.tag == 0x00 && target.write == target.owner {
                    // `transform = null` animates to the identity matrix (dd.exe, animate probe T7).
                    self.new_matrix(f, [1.0, 0.0, 0.0, 0.0, 1.0, 0.0]).unwrap_or(*value)
                } else {
                    *value
                };
                f.set_cache(object);
                self.assign_var(f, Var::Field(id), value, depth)?;
            }
            Ok(())
        })();
        self.exec.appearance_write.set(false);
        result
    }

    /// The value an `ANIMATION_RELATIVE` step leaves.
    fn relative_value(&self, f: &Frame, name: &str, current: Val, delta: Val) -> Val {
        if RELATIVE_NUMBERS.contains(&name) {
            let base = if current.tag == 0x2a { current.as_f32() } else { 0.0 };
            let add = if delta.tag == 0x2a { delta.as_f32() } else { 0.0 };
            return Val::num(base + add);
        }
        match name {
            "transform" => {
                let identity = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
                let a = self.matrix_components(f, current).unwrap_or(identity);
                let Some(b) = self.matrix_components(f, delta) else { return delta };
                self.new_matrix(f, matrix_then(a, b)).unwrap_or(delta)
            }
            "color" => self.relative_color(f, current, delta),
            _ => delta,
        }
    }

    fn relative_color(&self, f: &Frame, current: Val, delta: Val) -> Val {
        if current.tag == 0x00 {
            return delta;
        }
        if delta.tag == 0x00 {
            return current;
        }
        let as_text = |v: Val| (v.tag == 0x06).then(|| self.string_of(v.data))
            .and_then(|s| super::colors::parse(&s));
        if let (Some((a, a_alpha)), Some((b, b_alpha))) = (as_text(current), as_text(delta)) {
            let channel = |x: u32, y: u32, shift: u32| {
                let x = f64::from((x >> shift) & 0xff);
                let y = f64::from((y >> shift) & 0xff);
                super::colors::channel_round(x * y / 255.0)
            };
            let rgb = [channel(a, b, 16), channel(a, b, 8), channel(a, b, 0)];
            let alpha = match (a_alpha, b_alpha) {
                (None, None) => None,
                (x, y) => Some(super::colors::channel_round(
                    f64::from(x.unwrap_or(255)) * f64::from(y.unwrap_or(255)) / 255.0,
                )),
            };
            return Val { tag: 0x06, data: self.alloc_string(super::colors::hex(rgb, alpha)) };
        }
        let (Some(a), Some(b)) = (self.color_matrix_of(f, current), self.color_matrix_of(f, delta)) else {
            self.diagnose(f, "animate(): relative color with this color form is not modelled; the new color is used".into());
            return delta;
        };
        let product = color_then(&a, &b);
        let items: Vec<Val> = product.iter().map(|v| Val::num(*v)).collect();
        Val { tag: 0x28, data: f.lists().create(items, false) }
    }

    /// A color as the 20-number matrix (rows r, g, b, a, constant).
    fn color_matrix_of(&self, f: &Frame, v: Val) -> Option<[f32; 20]> {
        let mut m = [0.0f32; 20];
        match v.tag {
            0x06 => {
                let (rgb, alpha) = super::colors::parse(&self.string_of(v.data))?;
                m[0] = ((rgb >> 16) & 0xff) as f32 / 255.0;
                m[5] = ((rgb >> 8) & 0xff) as f32 / 255.0;
                m[10] = (rgb & 0xff) as f32 / 255.0;
                m[15] = f32::from(alpha.unwrap_or(255)) / 255.0;
                Some(m)
            }
            0x28 => {
                let items = f.lists().items(v.data);
                if items.iter().any(|x| x.tag != 0x2a) {
                    return None;
                }
                let n: Vec<f32> = items.iter().map(|x| x.as_f32()).collect();
                m[15] = 1.0;
                match n.len() {
                    9 | 12 => {
                        for row in 0..3 {
                            for col in 0..3 {
                                m[row * 4 + col] = n[row * 3 + col];
                            }
                        }
                        if n.len() == 12 {
                            m[16..19].copy_from_slice(&n[9..12]);
                        }
                    }
                    16 | 20 => m[..n.len()].copy_from_slice(&n),
                    _ => return None,
                }
                Some(m)
            }
            _ => None,
        }
    }
}

/// Whether two optional filter snapshots contain identical filter ids and fields.
fn same_filter_snapshot(a: &Option<Rc<FilterSnapshot>>, b: &Option<Rc<FilterSnapshot>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            Rc::ptr_eq(a, b)
                || (a.len() == b.len()
                    && a.iter().zip(b.iter()).all(|((ia, fa), (ib, fb))| ia == ib && fa.entries().eq(fb.entries())))
        }
        _ => false,
    }
}

/// The last sequence's first step.
fn last_head(steps: &mut [AnimStep]) -> Option<&mut AnimStep> {
    let index = steps.iter().rposition(AnimStep::is_head).or(if steps.is_empty() { None } else { Some(0) })?;
    steps.get_mut(index)
}

/// Every sequence's first step (a list's first step always starts one).
fn sequence_heads(steps: &mut [AnimStep]) -> impl Iterator<Item = &mut AnimStep> {
    steps.iter_mut().enumerate().filter(|(i, s)| *i == 0 || s.is_head()).map(|(_, s)| s)
}

/// Remove complete sequences in place. An unchanged chain keeps its allocation
/// and string/snapshot payloads. The first step always begins a sequence.
fn remove_sequences(
    counts: &RefCell<super::refcount::RefCounts>,
    steps: &mut Vec<AnimStep>,
    mut doomed: impl FnMut(&AnimStep) -> bool,
) -> bool {
    remove_sequences_at(counts, steps, |_, head| doomed(head))
}

fn remove_sequences_at(
    counts: &RefCell<super::refcount::RefCounts>,
    steps: &mut Vec<AnimStep>,
    mut doomed: impl FnMut(usize, &AnimStep) -> bool,
) -> bool {
    let old_len = steps.len();
    let mut index = 0;
    let mut remove = false;
    steps.retain(|step| {
        if index == 0 || step.is_head() {
            remove = doomed(index, step);
        }
        index += 1;
        if remove {
            release_step(counts, step);
        }
        !remove
    });
    if let Some(first) = steps.first_mut() {
        first.flags &= !SEQ_HEAD;
    }
    steps.len() != old_len
}

/// A plain successor can finish before the next animate() call. Remove its
/// superseded predecessors in the same pass, while its start is still known.
fn prune_elapsed_sequences(counts: &RefCell<super::refcount::RefCounts>, steps: &mut Vec<AnimStep>, now: f64) -> bool {
    prune_sequences_where(counts, steps, |time| time < now - 3.5)
}

fn prune_sequences_where(counts: &RefCell<super::refcount::RefCounts>, steps: &mut Vec<AnimStep>,
                         elapsed: impl Fn(f64) -> bool) -> bool {
    let successor = steps.iter().rposition(|s| s.flags & SEQ_HEAD != 0 && elapsed(s.start));
    remove_sequences_at(counts, steps, |index, head| {
        (head.end >= 0.0 && elapsed(head.end))
            || (head.flags & STEP_SUPERSEDED != 0 && successor.is_some_and(|next| index < next))
    })
}

/// Stop a sequence looping: it ends at its next loop boundary after `at`.
fn end_loop(head: &mut AnimStep, at: f64) {
    head.flags |= SEQ_END_LOOP;
    let boundary = if head.duration == 0.0 {
        at
    } else {
        let d = f64::from(head.duration);
        let n = ((at - head.start) / d).ceil().max(0.0);
        n * d + head.start
    };
    if head.end < 0.0 || boundary < head.end {
        head.end = boundary;
    }
}

/// Settle the existing sequences before a new one starts.
fn start_sequence(counts: &RefCell<super::refcount::RefCounts>, steps: &mut Vec<AnimStep>, step: &mut AnimStep, flags: u32, tag: u32, now: f64, delay: &mut f64) {
    // Sequences that have run out are dropped (DD allows 3.5 ticks of grace).
    prune_elapsed_sequences(counts, steps, now);
    if flags & ANIMATION_END_NOW != 0 {
        if tag == 0 {
            clear_steps(counts, steps);
        } else {
            remove_sequences(counts, steps, |head| head.tag == tag);
        }
    } else if tag != 0 {
        // A named sequence always replaces an earlier one with the same name.
        remove_sequences(counts, steps, |head| head.tag == tag);
    }
    if flags & ANIMATION_END_LOOP != 0 {
        let mut latest = now;
        for head in sequence_heads(steps) {
            if tag == 0 || head.tag == tag {
                end_loop(head, now);
                latest = latest.max(head.end);
            }
        }
        if latest > now {
            *delay += latest - now;
        }
    }
    if steps.is_empty() || flags & ANIMATION_PARALLEL != 0 {
        return;
    }
    // A plain sequence supersedes the earlier ones, unless they have not started yet,
    // in which case they are dropped.
    if steps[0].start > now + *delay {
        clear_steps(counts, steps);
        return;
    }
    step.flags |= SEQ_HEAD;
    // Sequences superseded by one that has since started are dropped, so repeated plain
    // animate() calls don't pile up looping sequences. DD drops them by a per-step finish
    // test that this approximates (Known gaps).
    let started = steps.iter().any(|s| s.flags & SEQ_HEAD != 0 && s.start <= now);
    if started {
        remove_sequences(counts, steps, |head| head.flags & STEP_SUPERSEDED != 0);
    }
    for head in sequence_heads(steps) {
        head.flags |= STEP_SUPERSEDED;
    }
}

/// `a` then `b` for DM matrices `[a b c d e f]` (x' = a*x + b*y + c, y' = d*x + e*y + f).
pub(crate) fn matrix_then(m1: [f32; 6], m2: [f32; 6]) -> [f32; 6] {
    let [a1, b1, c1, d1, e1, f1] = m1;
    let [a2, b2, c2, d2, e2, f2] = m2;
    [
        a2 * a1 + b2 * d1,
        a2 * b1 + b2 * e1,
        a2 * c1 + b2 * f1 + c2,
        d2 * a1 + e2 * d1,
        d2 * b1 + e2 * e1,
        d2 * c1 + e2 * f1 + f2,
    ]
}

/// `a` then `b` for 20-number color matrices (out = in * M + constant row).
pub(crate) fn color_then(a: &[f32; 20], b: &[f32; 20]) -> [f32; 20] {
    let at = |m: &[f32; 20], row: usize, col: usize| -> f32 {
        if row < 5 { m[row * 4 + col] } else { 0.0 }
    };
    let mut out = [0.0f32; 20];
    for row in 0..5 {
        for col in 0..4 {
            let mut sum = 0.0;
            for k in 0..4 {
                sum += at(a, row, k) * at(b, k, col);
            }
            if row == 4 {
                sum += at(b, 4, col);
            }
            out[row * 4 + col] = sum;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matrix_then_scales_before_translating() {
        assert_eq!(matrix_then([2.0, 0.0, 0.0, 0.0, 2.0, 0.0], [1.0, 0.0, 5.0, 0.0, 1.0, 6.0]),
            [2.0, 0.0, 5.0, 0.0, 2.0, 6.0]);
        assert_eq!(matrix_then([1.0, 0.0, 0.0, 0.0, 1.0, 0.0], [2.0, 0.0, 1.0, 0.0, 3.0, 1.0]),
            [2.0, 0.0, 1.0, 0.0, 3.0, 1.0]);
    }

    #[test]
    fn color_then_multiplies_diagonals() {
        let mut a = [0.0f32; 20];
        let mut b = [0.0f32; 20];
        for i in 0..4 {
            a[i * 5] = 0.5;
            b[i * 5] = 1.0;
        }
        b[16] = 0.25;
        let c = color_then(&a, &b);
        assert_eq!(c[0], 0.5);
        assert_eq!(c[5], 0.5);
        assert_eq!(c[16], 0.25);
    }

    fn step(flags: u32, tag: u32, start: f64, end: f64) -> AnimStep {
        AnimStep {
            uid: 0,
            from: None,
            to: None,
            from_filters: None,
            to_filters: None,
            client_matrices: None,
            client_pixel_bounds: None,
            time: 1.0,
            duration: 1.0,
            loops: 1,
            easing: 0,
            flags,
            start,
            end,
            seq: 1,
            tag,
            command: None,
            call_id: 1,
            continued: false,
        }
    }

    #[test]
    fn deleting_an_animated_container_retires_child_and_parent_in_the_next_publication() {
        crate::runtime::with_test_vm(|vm| {
            let f = vm.standalone_frame(WORLD, 0);
            let parent = vm.heap().alloc(3, &[]);
            let child = vm.heap().alloc(3, &[]);
            set_loc(&f, child, Val::object(parent));
            let mut registry = vm.world.animations.inner.borrow_mut();
            for id in [parent, child] {
                registry.objects.insert(id, ObjAnim {
                    created: vm.creation_of(id), steps: vec![step(0, 0, 0.0, -1.0)],
                });
                registry.mark(id, UpdateCause::Call);
            }
            registry.last = Some((Target { write: child, owner: child, client: false }, vm.creation_of(child)));
            drop(registry);
            vm.delete_movable(&f, parent);
            let updates = vm.take_animations();
            assert_eq!(updates.len(), 2);
            assert!(updates.iter().all(|u| u.steps.is_empty() && u.cause == UpdateCause::Pruned));
            assert!(vm.world.animations.inner.borrow().last.is_none());
        });
    }

    #[test]
    fn published_endpoints_use_the_current_end_of_each_sequence() {
        crate::runtime::with_test_vm(|vm| {
            let id = vm.heap().alloc(0, &[]);
            let created = vm.heap().created_seq(id);
            // The middle step was recorded before the sequence was lengthened.
            // The second chain has since ended what used to be an infinite loop.
            let steps = vec![
                step(0, 0, 0.0, 24.0), step(0, 0, 0.0, 6.0), step(0, 0, 0.0, 24.0),
                step(ANIMATION_PARALLEL, 3, 0.0, 30.0), step(0, 3, 0.0, -1.0),
            ];
            let mut registry = vm.world.animations.inner.borrow_mut();
            registry.objects.insert(id, ObjAnim { created, steps });
            registry.mark(id, UpdateCause::Call);
            drop(registry);
            let updates = vm.take_animations();
            let ends: Vec<_> = updates[0].steps.iter().map(|step| step.end).collect();
            assert_eq!(ends, [24.0, 24.0, 24.0, 30.0, 30.0]);
        });
    }

    #[test]
    fn last_sequence_expiry_publishes_one_empty_list_after_its_current_deadline() {
        crate::runtime::with_test_vm(|vm| {
            let id = vm.heap().alloc(0, &[]);
            let mut r = vm.world.animations.inner.borrow_mut();
            r.objects.insert(id, ObjAnim {
                created: vm.creation_of(id), steps: vec![step(0, 0, 0.0, 8.0)],
            });
            r.mark(id, UpdateCause::Call);
            drop(r);
            assert_eq!(vm.take_animations()[0].steps.len(), 1);
            // Appending extends the head. Its old expiry must not stop the client.
            let mut r = vm.world.animations.inner.borrow_mut();
            r.objects.get_mut(&id).unwrap().steps[0].end = 18.0;
            r.mark(id, UpdateCause::Call);
            drop(r);
            assert_eq!(vm.take_animations()[0].steps.len(), 1);
            vm.world.time.set(12.0);
            assert!(vm.take_animations().is_empty());
            vm.world.time.set(21.0);
            assert!(vm.take_animations().is_empty());
            vm.world.time.set(21.5);
            let updates = vm.take_animations();
            assert_eq!(updates.len(), 1);
            assert_eq!(updates[0].object, id);
            assert!(updates[0].cause == UpdateCause::Expired && updates[0].steps.is_empty());
            assert!(vm.take_animations().is_empty());
        });
    }

    #[test]
    fn partial_expiry_retires_wire_endpoints_without_resending_the_remaining_loop() {
        crate::runtime::with_test_vm(|vm| {
            let id = vm.heap().alloc(0, &[]);
            let created = vm.heap().created_seq(id);
            let make_step = |uid, flags, end| {
                let mut value = step(flags, 0, 0.0, end);
                value.uid = uid;
                value
            };
            let steps = vec![
                make_step(1, 0, 8.0),
                make_step(2, 0, 8.0),
                make_step(3, ANIMATION_PARALLEL, -1.0),
            ];
            let allocation = steps.as_ptr();
            {
                let mut r = vm.world.animations.inner.borrow_mut();
                r.objects.insert(id, ObjAnim { created, steps });
                r.flushes = 255;
            }
            vm.world.time.set(11.5);
            assert!(vm.take_animations().is_empty(), "strict grace boundary");
            {
                let mut r = vm.world.animations.inner.borrow_mut();
                assert_eq!(r.objects[&id].steps.as_ptr(), allocation);
                r.flushes = 255;
            }
            vm.world.time.set(12.0);
            let updates = vm.take_animations();
            assert_eq!(updates.len(), 1);
            assert_eq!(updates[0].object, id);
            assert_eq!(updates[0].cause, UpdateCause::Pruned);
            assert_eq!(updates[0].steps.len(), 1);
            assert_eq!(updates[0].steps[0].uid, 3);
            assert!(vm.take_animations().is_empty());
        });
    }

    #[test]
    fn finite_replacement_retires_old_loop_and_preserves_later_parallel_steps() {
        let mut steps = vec![
            step(STEP_SUPERSEDED, 0, 0.0, -1.0),
            step(0, 0, 0.0, -1.0),
            step(SEQ_HEAD, 0, 10.0, 11.0),
            step(ANIMATION_PARALLEL, 7, 11.0, -1.0),
        ];
        assert!(!prune_elapsed_sequences(&Default::default(), &mut steps, 9.0));
        assert!(!prune_elapsed_sequences(&Default::default(), &mut steps, 13.5));
        assert!(prune_elapsed_sequences(&Default::default(), &mut steps, 15.0));
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].tag, 7);
    }

    #[test]
    fn named_sequence_replaces_its_namesake_only() {
        let mut steps = vec![step(0, 0, 0.0, -1.0), step(ANIMATION_PARALLEL, 7, 0.0, -1.0)];
        let mut new = step(ANIMATION_PARALLEL, 7, 0.0, -1.0);
        let mut delay = 0.0;
        start_sequence(&Default::default(), &mut steps, &mut new, ANIMATION_PARALLEL, 7, 1.0, &mut delay);
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].tag, 0);
    }

    #[test]
    fn plain_sequence_supersedes() {
        let mut steps = vec![step(0, 0, 0.0, -1.0)];
        let mut new = step(0, 0, 1.0, -1.0);
        let mut delay = 0.0;
        start_sequence(&Default::default(), &mut steps, &mut new, 0, 0, 1.0, &mut delay);
        assert_eq!(steps[0].flags & STEP_SUPERSEDED, STEP_SUPERSEDED);
        assert_eq!(new.flags & SEQ_HEAD, SEQ_HEAD);
        // Finished sequences are dropped.
        let mut steps = vec![step(0, 0, 0.0, 2.0)];
        start_sequence(&Default::default(), &mut steps, &mut new, 0, 0, 10.0, &mut delay);
        assert!(steps.is_empty());
    }

    #[test]
    fn end_loop_pushes_the_delay_to_the_loop_boundary() {
        let mut steps = vec![step(0, 0, 0.0, -1.0)];
        steps[0].duration = 4.0;
        let mut new = step(0, 0, 0.0, -1.0);
        let mut delay = 0.0;
        start_sequence(&Default::default(), &mut steps, &mut new, ANIMATION_END_LOOP, 0, 5.0, &mut delay);
        assert_eq!(steps[0].end, 8.0);
        assert_eq!(delay, 3.0);
    }

    fn test_make_filter(vm: &Vm<'_>, f: &Frame, kind: &str, size: f32) -> Val {
        let args = vm.lists().create(vec![], false);
        vm.lists().set(args, Val { tag: 6, data: vm.alloc_name("type") }, Val { tag: 6, data: vm.alloc_name(kind) });
        vm.lists().set(args, Val { tag: 6, data: vm.alloc_name("size") }, Val::num(size));
        vm.make_filter(f, Val { tag: 0x28, data: args }).unwrap()
    }

    fn test_attach_filters(vm: &Vm<'_>, f: &Frame, owner: u32, filters: Vec<Val>) -> Vec<Val> {
        let raw = vm.lists().create(filters, false);
        let list = vm.filters_list_for(f, owner, Val { tag: 0x28, data: raw }).unwrap();
        let filters_id = vm.filters_id();
        vm.heap().set(owner, filters_id, list);
        vm.lists().items(list.data)
    }

    fn test_animate(vm: &Vm<'_>, f: &mut Frame, target: Option<Val>, vars: &[(&str, Val)], time: f32, loops: i32, flags: u32) {
        let pos = target.into_iter().collect();
        let args = vm.lists().create(pos, false);
        for &(name, value) in vars {
            vm.lists().set(args, Val { tag: 6, data: vm.alloc_name(name) }, value);
        }
        vm.lists().set(args, Val { tag: 6, data: vm.alloc_name("time") }, Val::num(time));
        if loops != 0 {
            vm.lists().set(args, Val { tag: 6, data: vm.alloc_name("loop") }, Val::num(loops as f32));
        }
        if flags != 0 {
            vm.lists().set(args, Val { tag: 6, data: vm.alloc_name("flags") }, Val::num(flags as f32));
        }
        vm.animate_op(f, Val { tag: 0x28, data: args }, 0).unwrap();
    }

    #[test]
    fn filter_switch_continues_owner_sequence_and_freezes_earlier_filter_snapshots() {
        crate::runtime::with_test_vm(|vm| {
            let mut f = vm.standalone_frame(Val::null(), 0);
            let class = vm.class_paths.iter().position(|p| p == "/image").unwrap() as u32;
            let image = vm.heap().alloc(class, &[(vm.type_field, Val { tag: 0x3f, data: class })]);
            let f1_tpl = test_make_filter(vm, &f, "outline", 1.0);
            let f2_tpl = test_make_filter(vm, &f, "drop_shadow", 2.0);
            let attached = test_attach_filters(vm, &f, image, vec![f1_tpl, f2_tpl]);
            let (f1, f2) = (attached[0], attached[1]);
            let dim = Val { tag: 6, data: vm.alloc_name("#9a7622") };
            let bright = Val { tag: 6, data: vm.alloc_name("#ffcc44") };

            test_animate(vm, &mut f, Some(Val::object(image)), &[("alpha", Val::num(110.0))], 8.0, -1, 0);
            test_animate(vm, &mut f, None, &[("alpha", Val::num(255.0))], 8.0, 0, 0);
            test_animate(vm, &mut f, Some(f1), &[("color", dim)], 8.0, -1, 0);
            test_animate(vm, &mut f, None, &[("color", bright)], 8.0, 0, 0);
            test_animate(vm, &mut f, Some(f2), &[("size", Val::num(0.0))], 8.0, -1, 0);
            test_animate(vm, &mut f, None, &[("size", Val::num(4.0))], 8.0, 0, 0);

            let size_id = vm.alloc_name("size");
            let snap_f2_size = |snap: &Option<Rc<FilterSnapshot>>| -> f32 {
                snap.as_ref().unwrap()[1].1.entries().find(|&(k, _)| k == size_id).unwrap().1.as_f32()
            };
            let updates = vm.take_animations();
            assert_eq!(updates.len(), 1);
            let steps = &updates[0].steps;
            assert_eq!(steps.len(), 6);
            assert_eq!(steps[0].loops, -1);
            assert!(!steps[0].continued);
            for s in &steps[1..] {
                assert!(s.continued);
                assert_eq!(s.loops, 1);
                assert_eq!(s.flags & (SEQ_HEAD | ANIMATION_PARALLEL), 0);
            }
            // Earlier owner steps keep drop_shadow size 2.0 even though step 5 wrote 4.0.
            assert_eq!(snap_f2_size(&steps[0].from_filters), 2.0);
            assert_eq!(snap_f2_size(&steps[0].to_filters), 2.0);
            assert_eq!(snap_f2_size(&steps[1].to_filters), 2.0);
            assert_eq!(snap_f2_size(&steps[4].from_filters), 2.0);
            assert_eq!(snap_f2_size(&steps[4].to_filters), 0.0);
            assert_eq!(snap_f2_size(&steps[5].from_filters), 0.0);
            assert_eq!(snap_f2_size(&steps[5].to_filters), 4.0);

            // Held-image modifies are emitted for all six calls, including filter writes.
            let image_events = vm.take_animate_image_events();
            assert_eq!(image_events.len(), 6);
            let sizes: Vec<f32> = image_events.iter().map(|e| match e {
                super::super::ImageEvent::Update { filters, .. } => snap_f2_size(filters),
                _ => panic!("expected image update"),
            }).collect();
            assert_eq!(sizes, vec![2.0, 2.0, 2.0, 2.0, 0.0, 4.0]);
        });
    }

    #[test]
    fn filter_chaining_respects_same_target_end_now_parallel_and_end_loop() {
        crate::runtime::with_test_vm(|vm| {
            let mut f = vm.standalone_frame(Val::null(), 0);
            let mk = |vm: &Vm<'_>, f: &Frame| {
                let obj = vm.heap().alloc(3, &[]);
                let f1 = test_make_filter(vm, f, "blur", 1.0);
                let attached = test_attach_filters(vm, f, obj, vec![f1]);
                (obj, attached[0])
            };
            // Same filter explicitly passed twice starts a new superseding sequence.
            let (_o_same, f_same) = mk(vm, &f);
            test_animate(vm, &mut f, Some(f_same), &[("size", Val::num(3.0))], 5.0, 0, 0);
            test_animate(vm, &mut f, Some(f_same), &[("size", Val::num(6.0))], 4.0, 0, 0);
            let steps = &vm.take_animations()[0].steps;
            assert_eq!(steps.len(), 2);
            assert!(!steps[1].continued);
            assert_ne!(steps[1].flags & SEQ_HEAD, 0);

            // ANIMATION_END_NOW replaces the owner sequence instead of chaining.
            let (o_end, f_end) = mk(vm, &f);
            test_animate(vm, &mut f, Some(Val::object(o_end)), &[("alpha", Val::num(100.0))], 5.0, -1, 0);
            test_animate(vm, &mut f, Some(f_end), &[("size", Val::num(5.0))], 4.0, 0, ANIMATION_END_NOW);
            let steps = &vm.take_animations()[0].steps;
            assert_eq!(steps.len(), 1);
            assert!(!steps[0].continued);
            assert_ne!(steps[0].flags & ANIMATION_END_NOW, 0);

            // ANIMATION_PARALLEL starts a parallel sequence instead of chaining.
            let (o_par, f_par) = mk(vm, &f);
            test_animate(vm, &mut f, Some(Val::object(o_par)), &[("alpha", Val::num(100.0))], 5.0, -1, 0);
            test_animate(vm, &mut f, Some(f_par), &[("size", Val::num(5.0))], 4.0, -1, ANIMATION_PARALLEL);
            let steps = &vm.take_animations()[0].steps;
            assert_eq!(steps.len(), 2);
            assert!(!steps[1].continued);
            assert_ne!(steps[1].flags & ANIMATION_PARALLEL, 0);
            assert_eq!(steps[1].loops, -1);

            // ANIMATION_END_LOOP chains onto the head and ends its loop.
            let (o_loop, f_loop) = mk(vm, &f);
            test_animate(vm, &mut f, Some(Val::object(o_loop)), &[("alpha", Val::num(100.0))], 5.0, -1, 0);
            test_animate(vm, &mut f, Some(f_loop), &[("size", Val::num(5.0))], 4.0, 0, ANIMATION_END_LOOP);
            let steps = &vm.take_animations()[0].steps;
            assert_eq!(steps.len(), 2);
            assert!(steps[1].continued);
            assert_ne!(steps[0].flags & SEQ_END_LOOP, 0);
            assert_ne!(steps[1].flags & ANIMATION_END_LOOP, 0);
            assert_eq!(steps[1].flags & SEQ_HEAD, 0);
        });
    }
}
