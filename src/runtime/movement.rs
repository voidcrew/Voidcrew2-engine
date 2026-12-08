//! BYOND's built-in atom movement procs: what `..()` reaches when a DM override of
//! `Move`, `Enter`, `Exit`, `Cross`, `Uncross`, `Entered`, `Exited`, `Crossed`,
//! `Uncrossed` or `Bump` has no DM parent, and what a call to one of those procs runs
//! when no DM override exists at all.
//!
//! Behaviour follows the DM reference (Move, Enter, Exit, Bump) for the default
//! LEGACY_MOVEMENT_MODE, with call order, arguments and return values checked against
//! dd.exe 516.1667 by a probe that traces every hook (turf to turf, across areas, into
//! a dense turf, into a dense obj, into and out of a container, to null, to the same
//! loc):
//!
//! - Checks: `oldloc.Exit(src, newloc)`, then the old area's `Exit` if the area
//!   changes; then `newloc.Enter(src, oldloc)`, then the new area's `Enter` if it
//!   changes. A failed `Exit` fails the move. A failed `Enter` still runs the area's
//!   `Enter`, then calls `src.Bump(obstacle)` and fails.
//! - A turf's `Exit` calls `Uncross(src)` on the turf and then on each atom in it; a
//!   turf's `Enter` calls `Cross(src)` on the turf and, if that passes, on each atom in
//!   it. An area's `Enter` calls the area's `Cross`. Other atoms permit both.
//! - `Cross` denies when both atoms are dense; `Uncross` permits.
//! - On success `loc` changes, then: `Exited` on the old loc, `Uncrossed` on the atoms
//!   left behind on the old turf, the old area's `Exited`, `Entered` on the new loc,
//!   `Crossed` on the atoms on the new turf, the new area's `Entered`.
//! - Returns the pixels moved (`world.icon_size` width) for a one-tile slide between
//!   turfs on one z level, 1 for any other successful move, 0 on failure or a null
//!   destination. Moving to the current loc returns 1 with no hooks. A non-zero `Dir`
//!   is stored in `dir` even when the move fails.

use super::state::*;
use super::refcount::counted;

impl<'a> Vm<'a> {
    /// Call `name` on `target` the way a DM proc call would: the most derived DM
    /// definition if there is one, else the built-in proc, else null.
    pub(crate) fn call_hook(&self, target: Val, name: &'static str, args: Vec<Val>, f: &Frame, depth: usize) -> Result<Val, String> {
        if let Some(proc) = self.dm_method(target, name) {
            return self.call_frame(proc, args, depth + 1, target, f);
        }
        self.atom_builtin(name, target, &args, f, depth).unwrap_or(Ok(Val::null()))
    }

    fn dm_method(&self, target: Val, name: &'static str) -> Option<usize> {
        if target.tag != 0x29 {
            return None;
        }
        let class = self.heap().class_of(target.data)?;
        *self.movement_hooks.borrow_mut().entry((class, name))
            .or_insert_with(|| self.resolve_movement_hook(class, name))
    }

    fn resolve_movement_hook(&self, class: u32, name: &str) -> Option<usize> {
        let mut c = class as usize;
        for _ in 0..64 {
            let path = self.class_paths.get(c)?;
            if let Some(&i) = self.proc_index.get(&format!("{path}/proc/{name}"))
                .or_else(|| self.proc_index.get(&format!("{path}/{name}")))
            {
                return Some(i);
            }
            c = *self.world.class_parents.get(c)? as usize;
            if c == 0xffff { break; }
        }
        None
    }

    /// The built-in version of an atom movement proc, or None if `name` isn't one or
    /// `src` isn't an atom.
    pub(crate) fn atom_builtin(&self, name: &str, src: Val, argv: &[Val], f: &Frame, depth: usize) -> Option<Result<Val, String>> {
        if src.tag != 0x29 || !matches!(object_tag(f, src.data), 0x08 | 0x09 | 0x0A | 0x0B) {
            return None;
        }
        let arg = |i: usize| argv.get(i).copied().unwrap_or_else(Val::null);
        let movable = matches!(object_tag(f, src.data), 0x08 | 0x09);
        Some(match name {
            "Move" if movable => self.builtin_move(src, arg(0), arg(1), argv.get(2).copied(), argv.get(3).copied(), f, depth),
            "Enter" => self.builtin_enter(src, arg(0), f, depth),
            "Exit" => self.builtin_exit(src, arg(0), f, depth),
            "Cross" => Ok(Val::num(f32::from(u8::from(self.cross_allows(src, arg(0), f))))),
            "Uncross" => Ok(Val::num(1.0)),
            "Entered" | "Exited" | "Crossed" | "Uncrossed" => Ok(Val::null()),
            "Bump" if movable => self.builtin_bump(src, arg(0), f, depth),
            _ => return None,
        })
    }

    /// The built-in `Bump`: two group-mates swap positions when a move into the
    /// obstacle was refused. Locs are written directly, so no movement hooks fire.
    fn builtin_bump(&self, src: Val, obstacle: Val, f: &Frame, depth: usize) -> Result<Val, String> {
        if obstacle.tag != 0x29 || object_tag(f, obstacle.data) != 0x08 {
            return Ok(Val::null());
        }
        if object_tag(f, src.data) != 0x08 {
            return Ok(Val::null());
        }
        let field = |id: u32, name: &str| -> Val {
            let field_id = self.alloc_name(name);
            f.heap().get(id, field_id)
                .unwrap_or_else(Val::null)
        };
        let pixel_mover = |id: u32| -> bool {
            field(id, "step_x").as_f32() != 0.0 || field(id, "step_y").as_f32() != 0.0
        };
        // Both sides pixel movers: the default does not swap.
        if pixel_mover(src.data) && pixel_mover(obstacle.data) {
            return Ok(Val::null());
        }
        let group = field(obstacle.data, "group");
        if group.tag != 0x28 || !f.list_items(group.data).iter().any(|v| v.tag == 0x29 && v.data == src.data) {
            return Ok(Val::null());
        }
        let (Some(old_src), Some(old_obstacle)) = (object_loc(f, src.data), object_loc(f, obstacle.data)) else {
            return Ok(Val::null());
        };
        if old_src == old_obstacle {
            return Ok(Val::null());
        }
        set_loc(f, src.data, Val::null());
        set_loc(f, obstacle.data, Val::null());
        set_loc(f, src.data, Val::object(old_obstacle));
        set_loc(f, obstacle.data, Val::object(old_src));
        let _ = depth;
        Ok(Val::null())
    }

    fn is_dense(&self, f: &Frame, v: Val) -> bool {
        v.tag == 0x29 && f.heap().get(v.data, self.density_id)
            .is_some_and(|v| v.truthy())
    }

    fn cross_allows(&self, src: Val, mover: Val, f: &Frame) -> bool {
        object_tag(f, src.data) == 0x0B || !(self.is_dense(f, src) && self.is_dense(f, mover))
    }

    /// Atoms directly inside `loc` other than `except`, snapshotted.
    fn contents_except(&self, f: &Frame, loc: u32, except: u32) -> Vec<Val> {
        f.world.contents.borrow().get(loc).iter().copied()
            .filter(|&id| id != except)
            .map(Val::object)
            .collect()
    }

    fn set_move_obstacle(&self, value: Option<Val>) {
        if let Some(old) = self.exec.move_obstacle.replace(value) {
            counted::candidate(&self.world.ref_counts, old);
        }
    }

    fn take_move_obstacle(&self) -> Option<Val> {
        let value = self.exec.move_obstacle.take();
        if let Some(value) = value {
            counted::candidate(&self.world.ref_counts, value);
        }
        value
    }

    fn builtin_enter(&self, src: Val, mover: Val, f: &Frame, depth: usize) -> Result<Val, String> {
        let allowed = match object_tag(f, src.data) {
            0x0A => {
                let mut ok = self.truthy(&self.call_hook(src, "Cross", vec![mover], f, depth)?);
                if ok {
                    for thing in self.contents_except(f, src.data, mover.data) {
                        if !self.truthy(&self.call_hook(thing, "Cross", vec![mover], f, depth)?) {
                            self.set_move_obstacle(Some(thing));
                            ok = false;
                            break;
                        }
                    }
                } else {
                    self.set_move_obstacle(Some(src));
                }
                ok
            }
            0x0B => {
                let ok = self.truthy(&self.call_hook(src, "Cross", vec![mover], f, depth)?);
                if !ok {
                    self.set_move_obstacle(Some(src));
                }
                ok
            }
            _ => true,
        };
        Ok(Val::num(f32::from(u8::from(allowed))))
    }

    fn builtin_exit(&self, src: Val, mover: Val, f: &Frame, depth: usize) -> Result<Val, String> {
        let mut ok = true;
        if object_tag(f, src.data) == 0x0A {
            ok = self.truthy(&self.call_hook(src, "Uncross", vec![mover], f, depth)?);
            if ok {
                for thing in self.contents_except(f, src.data, mover.data) {
                    if !self.truthy(&self.call_hook(thing, "Uncross", vec![mover], f, depth)?) {
                        ok = false;
                        break;
                    }
                }
            }
        }
        Ok(Val::num(f32::from(u8::from(ok))))
    }

    /// The area a turf sits in, or None for anything that isn't a turf.
    fn area_of_loc(&self, f: &Frame, loc: Option<u32>) -> Option<u32> {
        let loc = loc?;
        (object_tag(f, loc) == 0x0A).then(|| object_loc(f, loc)).flatten()
    }

    /// dd.exe's derived `dir` for a Move with a zero/omitted Dir argument.
    fn derived_move_dir(&self, f: &Frame, src: Val, new_loc: Val) -> f32 {
        let old = object_loc(f, src.data);
        let old_turf = old.filter(|&id| object_tag(f, id) == 0x0A);
        let new_turf = (object_tag(f, new_loc.data) == 0x0A).then_some(new_loc.data);
        let (Some(a), Some(b)) = (old_turf, new_turf) else {
            // Either endpoint is not a turf: dd.exe uses SOUTH (2).
            return 2.0;
        };
        let grid = f.world.grid.borrow();
        let (Some((ax, ay, az)), Some((bx, by, bz))) = (grid.positions.coords(a), grid.positions.coords(b)) else {
            return 2.0;
        };
        if az != bz {
            return if bz > az { 16.0 } else { 32.0 };
        }
        let (dx, dy) = ((bx - ax) as f32, (by - ay) as f32);
        let mut dir = 0.0;
        if dx.abs() > 0.41421357 * dy.abs() {
            dir += if dx > 0.0 { 4.0 } else { 8.0 };
        }
        if dy.abs() > 0.41421357 * dx.abs() {
            dir += if dy > 0.0 { 1.0 } else { 2.0 };
        }
        dir
    }

    fn builtin_move(
        &self,
        src: Val,
        mut new_loc: Val,
        dir: Val,
        step_x_arg: Option<Val>,
        step_y_arg: Option<Val>,
        f: &Frame,
        depth: usize,
    ) -> Result<Val, String> {
        let mut dir = dir.as_f32();
        // A zero/omitted Dir is derived from the destination before any checks:
        // a same-tile result leaves dir untouched, a non-turf endpoint is SOUTH,
        // and a turf-to-turf move uses the per-axis 0.414 (tan 22.5) threshold.
        if dir == 0.0 && new_loc.tag == 0x29 {
            dir = self.derived_move_dir(f, src, new_loc);
        }
        if dir != 0.0 {
            let dir_id = self.alloc_name("dir");
            let old = f.heap().get(src.data, dir_id);
            f.heap().set(src.data, dir_id, Val::num(dir));
            note_dir_write(f, src.data, old, Val::num(dir));
        }
        if new_loc.tag != 0x29 {
            return Ok(Val::num(0.0));
        }
        let read_step = |fid: u32| -> i32 {
            if fid == 0xFFFF { return 0; }
            f.heap().get(src.data, fid).filter(|v| v.tag == 0x2A).map_or(0, |v| v.as_f32() as i32)
        };
        let cur_sx = read_step(f.world.step_x_id);
        let cur_sy = read_step(f.world.step_y_id);
        let explicit_step = step_x_arg.is_some() || step_y_arg.is_some();
        let (mut next_sx, mut next_sy) = if explicit_step {
            let sx = step_x_arg.filter(|v| v.tag == 0x2A).map_or(0, |v| v.as_f32() as i32);
            let sy = step_y_arg.filter(|v| v.tag == 0x2A).map_or(0, |v| v.as_f32() as i32);
            (sx, sy)
        } else {
            (0, 0)
        };
        if explicit_step && object_tag(f, new_loc.data) == 0x0A {
            let tw = i32::from(f.world.tile_w).max(1);
            let th = i32::from(f.world.tile_h).max(1);
            let dx_tiles = next_sx.div_euclid(tw);
            let dy_tiles = next_sy.div_euclid(th);
            next_sx = next_sx.rem_euclid(tw);
            next_sy = next_sy.rem_euclid(th);
            if dx_tiles != 0 || dy_tiles != 0 {
                let Some((tx, ty, tz)) = f.world.grid.borrow().positions.coords(new_loc.data) else {
                    return Ok(Val::num(0.0));
                };
                let Some(shifted) = self.turf_at(tx + dx_tiles, ty + dy_tiles, tz) else {
                    return Ok(Val::num(0.0));
                };
                new_loc = Val::object(shifted);
            }
        }
        let write_steps = |sx: i32, sy: i32| {
            if sx == cur_sx && sy == cur_sy {
                return;
            }
            if let Some(class) = f.heap().class_of(src.data) {
                let mut frame = self.standalone_frame(src, depth);
                if sx != cur_sx && f.world.step_x_id != 0xFFFF {
                    set_object_field(&mut frame, src.data, class, f.world.step_x_id, Val::num(sx as f32), None);
                }
                if sy != cur_sy && f.world.step_y_id != 0xFFFF {
                    set_object_field(&mut frame, src.data, class, f.world.step_y_id, Val::num(sy as f32), None);
                }
                sync_extra_locs(&frame, src.data);
            }
            f.world.note_mutation(MapMutation::Visual(src.data));
        };
        let old = object_loc(f, src.data);
        if old == Some(new_loc.data) {
            if explicit_step {
                write_steps(next_sx, next_sy);
            }
            return Ok(Val::num(1.0));
        }
        let old_val = old.map_or_else(Val::null, Val::object);
        let old_area = self.area_of_loc(f, old);
        let new_area = self.area_of_loc(f, Some(new_loc.data));
        let area_changes = old_area != new_area;

        if let Some(o) = old {
            if !self.truthy(&self.call_hook(Val::object(o), "Exit", vec![src, new_loc], f, depth)?) {
                return Ok(Val::num(0.0));
            }
        }
        if area_changes && let Some(a) = old_area {
            if !self.truthy(&self.call_hook(Val::object(a), "Exit", vec![src, new_loc], f, depth)?) {
                return Ok(Val::num(0.0));
            }
        }
        self.set_move_obstacle(None);
        let mut entered = self.truthy(&self.call_hook(new_loc, "Enter", vec![src, old_val], f, depth)?);
        let mut obstacle = (!entered).then(|| self.take_move_obstacle().unwrap_or(new_loc));
        if area_changes && let Some(a) = new_area {
            self.set_move_obstacle(None);
            let area = Val::object(a);
            if !self.truthy(&self.call_hook(area, "Enter", vec![src, old_val], f, depth)?) {
                entered = false;
                obstacle.get_or_insert_with(|| self.take_move_obstacle().unwrap_or(area));
            }
        }
        if !entered {
            if let Some(obstacle) = obstacle {
                self.call_hook(src, "Bump", vec![obstacle], f, depth)?;
            }
            return Ok(Val::num(0.0));
        }

        let slide = match (old, old.map(|o| object_tag(f, o)), object_tag(f, new_loc.data)) {
            (Some(o), Some(0x0A), 0x0A) => {
                let grid = f.world.grid.borrow();
                match (grid.positions.coords(o), grid.positions.coords(new_loc.data)) {
                    (Some((ax, ay, az)), Some((bx, by, bz))) =>
                        az == bz && (ax - bx).abs() <= 1 && (ay - by).abs() <= 1,
                    _ => false,
                }
            }
            _ => false,
        };

        // A hook can delete the mover; do not reinsert a dead slot or run post-move hooks.
        if !matches!(object_tag(f, src.data), 0x08 | 0x09) {
            return Ok(Val::num(0.0));
        }
        set_loc(f, src.data, new_loc);
        if explicit_step || cur_sx != 0 || cur_sy != 0 {
            write_steps(next_sx, next_sy);
        }

        if let Some(o) = old {
            let o = Val::object(o);
            self.call_hook(o, "Exited", vec![src, new_loc], f, depth)?;
            if object_tag(f, o.data) == 0x0A {
                for thing in self.contents_except(f, o.data, src.data) {
                    self.call_hook(thing, "Uncrossed", vec![src], f, depth)?;
                }
            }
        }
        if area_changes && let Some(a) = old_area {
            self.call_hook(Val::object(a), "Exited", vec![src, new_loc], f, depth)?;
        }
        self.call_hook(new_loc, "Entered", vec![src, old_val], f, depth)?;
        if object_tag(f, new_loc.data) == 0x0A {
            for thing in self.contents_except(f, new_loc.data, src.data) {
                self.call_hook(thing, "Crossed", vec![src, old_val], f, depth)?;
            }
        }
        if area_changes && let Some(a) = new_area {
            self.call_hook(Val::object(a), "Entered", vec![src, old_val], f, depth)?;
        }
        // A slide returns the pixels moved: one tile, `world.icon_size` wide.
        Ok(Val::num(if slide { f32::from(self.world.tile_w) } else { 1.0 }))
    }
}
