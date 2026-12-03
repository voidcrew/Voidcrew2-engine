//! Network-facing input that has to run inside the VM: arrow-key movement.
//!
//! DreamSeeker's movement command is authoritative for nothing. BYOND runs the
//! bound mob's `Move()` (including DM overrides, `Enter`/`Exit`/`Cross` and
//! `Bump`) and only then tells the client the new position. The server decodes
//! the key and keeps the VM queue; this module turns one decoded step into that
//! VM call.

use super::state::*;

impl<'a> Vm<'a> {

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
        let mut poison = self.exec.poison_on_panic();
        let frame = self.standalone_frame(mob, depth);
        let client_class = self.heap().class_of(client.data).map(|class| class as usize);
        let moved = match client_class.and_then(|class| self.class_method(class, name)) {
            Some(proc) => self.call_as(proc, Vec::new(), depth + 1, client, mob),
            None => match self.client_builtin(name, client, &[], &frame, depth) {
                Some(result) => result,
                None => Ok(Val::null()),
            },
        };
        drop(frame);
        poison.disarm();
        let moved = moved?;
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
