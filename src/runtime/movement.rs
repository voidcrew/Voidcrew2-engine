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

impl<'a> Vm<'a> {
    /// Call `name` on `target` the way a DM proc call would: the most derived DM
    /// definition if there is one, else the built-in proc, else null.
    pub(crate) fn call_hook(&self, target: Val, name: &str, args: Vec<Val>, f: &Frame, depth: usize) -> Result<Val, String> {
        if let Some(proc) = self.dm_method(target, name) {
            return self.call_frame(proc, args, depth + 1, target, f);
        }
        self.atom_builtin(name, target, &args, f, depth).unwrap_or(Ok(Val::null()))
    }

    fn dm_method(&self, target: Val, name: &str) -> Option<usize> {
        if target.tag != 0x29 {
            return None;
        }
        let mut class = self.objects.borrow().get(target.data as usize).map(|o| o.class_id as usize);
        for _ in 0..64 {
            let c = class?;
            let path = self.class_paths.get(c)?;
            if let Some(&i) = self.proc_index.get(&format!("{path}/proc/{name}"))
                .or_else(|| self.proc_index.get(&format!("{path}/{name}")))
            {
                return Some(i);
            }
            class = self.class_parents.get(c).copied().filter(|&p| p != 0xFFFF).map(|p| p as usize);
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
            "Move" if movable => self.builtin_move(src, arg(0), arg(1), f, depth),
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
            let field_id = self.alloc_string(name.to_owned());
            f.objects.borrow().get(id as usize)
                .and_then(|slot| object_field(f, slot, field_id))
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
        v.tag == 0x29 && f.objects.borrow().get(v.data as usize)
            .and_then(|slot| object_field(f, slot, self.density_id))
            .is_some_and(|v| v.truthy())
    }

    fn cross_allows(&self, src: Val, mover: Val, f: &Frame) -> bool {
        object_tag(f, src.data) == 0x0B || !(self.is_dense(f, src) && self.is_dense(f, mover))
    }

    /// Atoms directly inside `loc` other than `except`, snapshotted.
    fn contents_except(&self, f: &Frame, loc: u32, except: u32) -> Vec<Val> {
        f.contents.borrow().get(loc).iter().copied()
            .filter(|&id| id != except)
            .map(Val::object)
            .collect()
    }

    fn set_move_obstacle(&self, value: Option<Val>) {
        if let Some(old) = self.exec.move_obstacle.replace(value) {
            super::refcount::candidate(old);
        }
    }

    fn take_move_obstacle(&self) -> Option<Val> {
        let value = self.exec.move_obstacle.take();
        if let Some(value) = value {
            super::refcount::candidate(value);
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
        let (Some(&(ax, ay, az)), Some(&(bx, by, bz))) = (grid.positions.get(&a), grid.positions.get(&b)) else {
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

    fn builtin_move(&self, src: Val, new_loc: Val, dir: Val, f: &Frame, depth: usize) -> Result<Val, String> {
        let mut dir = dir.as_f32();
        // A zero/omitted Dir is derived from the destination before any checks:
        // a same-tile result leaves dir untouched, a non-turf endpoint is SOUTH,
        // and a turf-to-turf move uses the per-axis 0.414 (tan 22.5) threshold.
        if dir == 0.0 && new_loc.tag == 0x29 {
            dir = self.derived_move_dir(f, src, new_loc);
        }
        if dir != 0.0 {
            let dir_id = self.alloc_string("dir".to_owned());
            let old = f.objects.borrow().get(src.data as usize).and_then(|slot| object_field(f, slot, dir_id));
            if let Some(slot) = f.objects.borrow_mut().get_mut(src.data as usize) {
                slot.fields.insert(dir_id, Val::num(dir));
            }
            note_dir_write(f, src.data, old, Val::num(dir));
        }
        if new_loc.tag != 0x29 {
            return Ok(Val::num(0.0));
        }
        let old = object_loc(f, src.data);
        if old == Some(new_loc.data) {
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
                match (grid.positions.get(&o), grid.positions.get(&new_loc.data)) {
                    (Some(&(ax, ay, az)), Some(&(bx, by, bz))) =>
                        az == bz && (ax - bx).abs() <= 1 && (ay - by).abs() <= 1,
                    _ => false,
                }
            }
            _ => false,
        };

        set_loc(f, src.data, new_loc);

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
