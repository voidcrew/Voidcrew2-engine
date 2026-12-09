//! Network-facing input that has to run inside the VM: arrow-key movement.
//!
//! DreamSeeker's movement command is authoritative for nothing. BYOND runs the
//! bound mob's `Move()` (including DM overrides, `Enter`/`Exit`/`Cross` and
//! `Bump`) and only then tells the client the new position. The server decodes
//! the key and keeps the VM queue; this module turns one decoded step into that
//! VM call.

use super::state::*;

#[derive(Clone, Copy)]
pub(crate) struct Walk {
    pub(crate) kind: u32,
    pub(crate) target: Val,
    pub(crate) limit: Val,
    interval: u64,
    next: u64,
}

impl<'a> Vm<'a> {

    pub(crate) fn start_walk(&self, f: &Frame, from: Val, kind: u32, target: Val, limit: Val, lag: Val) {
        if from.tag != 0x29 || !matches!(object_tag(f, from.data), 0x08 | 0x09) { return; }
        let mut walks = self.lifecycle.walks.borrow_mut();
        if kind == 0x86 && target.as_f32() == 0.0 || (0x87..=0x89).contains(&kind) && target.tag != 0x29 {
            walks.remove(&from.data);
            return;
        }
        // The 516 tile walk with lag 1 steps at world.time +1, +2, ...
        // even on a 0.2-decisecond tick. Round up to a scheduler deadline.
        let tick_lag = self.world.tick_lag.get().max(0.001);
        let interval = ((lag.as_f32().max(0.0) / tick_lag).ceil() as u64).max(1);
        walks.insert(from.data, Walk { kind, target, limit, interval, next: self.now.get().saturating_add(interval) });
    }

    /// Move can cancel, replace, or delete another walk. Check each deadline
    /// again and release the queue borrow before calling game code.
    pub(crate) fn advance_walks(&self) {
        let now = self.now.get();
        let due: Vec<_> = self.lifecycle.walks.borrow().iter()
            .filter_map(|(&id, walk)| (walk.next <= now).then_some(id)).collect();
        for id in due {
            let walk = {
                let mut walks = self.lifecycle.walks.borrow_mut();
                let Some(walk) = walks.get_mut(&id).filter(|w| w.next <= now) else { continue };
                walk.next = now.saturating_add(walk.interval);
                *walk
            };
            let from = Val::object(id);
            let mut f = self.standalone_frame(from, 0);
            f.usr = Val::null();
            if walk.kind == 0x87 && self.dist_between(&f, from, walk.target) > (self.view_size.0.max(self.view_size.1) - 1) as f32 {
                continue;
            }
            let Some((dest, direction)) = self.step_destination(&f, from, walk.kind, walk.target, walk.limit) else { continue };
            let saved = self.exec.suspended.replace(false);
            if let Err(error) = self.call_hook(from, "Move", vec![dest, Val::num(direction)], &f, 0) {
                eprintln!("walk Move error: {error}");
            }
            self.exec.suspended.set(saved);
        }
    }

    pub(crate) fn step_destination(&self, f: &Frame, from: Val, kind: u32, target: Val, limit: Val) -> Option<(Val, f32)> {
        let dest = match kind {
            0x86 => self.step_dir(f, from, target.as_f32() as i32),
            0x87 => self.step_to(f, from, target, limit),
            0x88 => self.step_away(f, from, target, limit),
            0x89 if self.dist_between(f, from, target) <= 0.0 => Val::null(),
            0x89 => self.step_towards(f, from, target),
            _ => self.step_random(f, from),
        };
        if dest.tag == 0 || (dest.tag == 0x29 && atom_turf(f, from.data) == Some(dest.data)) { return None; }
        let dir = if kind == 0x86 { target.as_f32() } else { self.dir_between(f, from, dest) };
        Some((dest, dir))
    }

    /// Move the mob bound to a wire connection one step in `dir`, using the real
    /// movement chain. Returns the mob and its new turf, if it moved.
    ///
    /// `dir` is the BYOND direction byte from the client's input frame. Movement
    /// is only applied when the client still owns `mob`, matching DD's rule that
    /// input goes to the current eye/mob rather than to whatever was bound when
    /// the packet was queued.
    pub(crate) fn walk_client_mob(
        &self,
        client: Val,
        mob: Val,
        dir: u8,
    ) -> Result<Option<(Val, u32)>, String> {
        if client.tag != 0x29 || mob.tag != 0x29 {
            return Ok(None);
        }
        let owned = self.field_by_name(client, "mob") == Some(mob);
        if !owned {
            return Ok(None);
        }
        let depth = 0;
        let old_turf = atom_turf_of(self, mob.data);
        // dd.exe routes a direction key through the client's direction proc
        // (`client.North()`), whose default calls `client.Move()`, whose default
        // calls `mob.Move()`. Worlds put move delays and restraint checks in
        // `/client/Move`, so the chain must start at the client.
        let Some(name) = client_dir_proc(dir) else {
            return Ok(None);
        };
        let frame = self.standalone_frame(mob, depth);
        let client_class = self.heap().class_of(client.data).map(|class| class as usize);
        let moved = match client_class.and_then(|class| self.class_method(class, name)) {
            Some(proc) => self.call_as(proc, Vec::new(), depth + 1, client, mob)?,
            None => match self.client_builtin(name, client, &[], &frame, depth) {
                Some(result) => result?,
                None => Val::null(),
            },
        };
        drop(frame);
        if !self.truthy(&moved) {
            return Ok(None);
        }
        let new_turf = atom_turf_of(self, mob.data);
        if new_turf.is_none() || new_turf == old_turf {
            return Ok(None);
        }
        Ok(Some((mob, new_turf.unwrap())))
    }

    /// Where a direction key sends `mob` (BYOND's ClientStep): the turf one step
    /// from the mob's own turf in `dir`, with each coordinate clamped to the map,
    /// so a step off the edge targets the current turf. A mob that is not directly
    /// on a turf (in a container, or nowhere) gets null.
    pub(crate) fn step_from_mob(&self, mob: Val, dir: u8) -> Val {
        let frame = self.standalone_frame(mob, 0);
        let loc = object_loc(&frame, mob.data).filter(|&loc| object_tag(&frame, loc) == 0x0A);
        drop(frame);
        let Some(turf) = loc else { return Val::null() };
        let Some((x, y, z)) = self.world.grid.borrow().positions.get(&turf).copied() else {
            return Val::null();
        };
        let (w, h, d) = self.world.grid.borrow().dimensions;
        let (dx, dy, dz) = dir_delta(i32::from(dir));
        let target = self.turf_at((x + dx).clamp(1, w), (y + dy).clamp(1, h), (z + dz).clamp(1, d.max(1)));
        target.map_or_else(Val::null, Val::object)
    }

    /// A frame tied to the world but with no active proc, for built-ins that need
    /// the VM's shared maps (`step_dir`, `call_hook`, movement). Not pushed on
    /// the trace stack: it is not a DM call.
    pub(crate) fn standalone_frame(&self, src: Val, _depth: usize) -> Frame {
        vm_count!(standalone_frames);
        Frame {
            profile_wall: std::cell::Cell::new(None),
            profile_fresh: std::cell::Cell::new(true),
            detached_spawn: false,
            proc_index: usize::MAX,
            proc_ref: std::cell::RefCell::new(None),
            world: self.world.clone(),
            args: frame_args(Vec::new()),
            args_list: std::cell::Cell::new(None),
            locals: Vec::new(),
            src,
            usr: src,
            dot: Val::null(),
            aug_rhs: Val::null(),
            cache: std::cell::Cell::new(Val::null()),
            cache_key: std::cell::Cell::new(Val::null()),
            flag: false,
            iters: Vec::new(),
            saved_iters: Vec::new(),
            tries: Vec::new(),
            error_reported: false,
            dbg_file: super::errors::NO_FILE,
            dbg_line: 0,
            loop_slice: LoopSlice::new(false, self.world.ticker.loop_budget),
        }
    }
}

/// Metres-of-code helper: the containing turf of a mob/obj, through containers.
fn atom_turf_of(vm: &Vm<'_>, id: u32) -> Option<u32> {
    let frame = vm.standalone_frame(Val::object(id), 0);
    let turf = atom_turf(&frame, id);
    drop(frame);
    turf
}

/// The `/client` proc a direction key calls, by BYOND direction value.
pub(crate) fn client_dir_proc(dir: u8) -> Option<&'static str> {
    Some(match dir {
        1 => "North",
        2 => "South",
        4 => "East",
        8 => "West",
        5 => "Northeast",
        9 => "Northwest",
        6 => "Southeast",
        10 => "Southwest",
        _ => return None,
    })
}

/// The BYOND direction a `/client` direction proc steps in.
pub(crate) fn client_proc_dir(name: &str) -> Option<u8> {
    (1..=10).find(|&d| client_dir_proc(d) == Some(name))
}
