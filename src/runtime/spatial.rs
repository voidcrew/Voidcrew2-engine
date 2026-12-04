use super::state::*;
use crate::engine::tiles::{Proto, tile_id};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};

type Coords = (i32, i32, i32);

/// Whether a proc's bytecode unconditionally returns without observable side
/// effects (an empty body or a bare `return` / `return <scalar literal>`).
pub(crate) fn is_bare_return_code(words: &[u32]) -> bool {
    let mut pc = 0;
    while pc < words.len() {
        let op = words[pc];
        pc += 1;
        match op {
            // End (`return .`) or Ret (`return <top>`): immediate return.
            0x00 | 0x12 => return true,
            // Debug file/line annotations and explicit nop have no side effects.
            0x84 | 0x85 => {
                if pc >= words.len() {
                    return false;
                }
                pc += 1;
            }
            0x9c => {}
            // Bare `return` compiles to `GetVar(Var::Dot); Ret` (or `PushVal(null); Ret`).
            // Allow only pure stack pushes of dot/null or scalar literals.
            0x33 => {
                let var = decode_var(words, &mut pc);
                if pc > words.len() || !matches!(var, Var::Dot | Var::Null) {
                    return false;
                }
            }
            0x50 => {
                if pc >= words.len() {
                    return false;
                }
                pc += 1;
            }
            0x60 => {
                if pc + 2 > words.len() {
                    return false;
                }
                let v = decode_value_val(words, &mut pc);
                if pc > words.len() || !matches!(v.tag, 0x00 | 0x2A | 0x06) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

impl Vm<'_> {
    /// True when instantiating `class` runs no initializer program and its `New`
    /// proc is absent or a bare return with no observable side effects.
    pub(crate) fn can_skip_turf_init(&self, class: u32) -> Result<bool, String> {
        if self.has_initializer(class)? {
            return Ok(false);
        }
        let Some(proc) = self.find_new_proc(class) else {
            return Ok(true);
        };
        let Some(info) = self.procs.get(proc) else {
            return Ok(false);
        };
        let Some(code) = self.lists.get(info.code) else {
            return Ok(false);
        };
        Ok(is_bare_return_code(code))
    }

    pub(crate) fn turf_at(&self, x: i32, y: i32, z: i32) -> Option<u32> {
        let grid = self.world.grid.borrow();
        let (w, h, d) = grid.dimensions;
        if x < 1 || y < 1 || z < 1 || x > w || y > h || z > d {
            return None;
        }
        if let Some(tiles) = &self.world.tiles {
            let id = tile_id(x as u16, y as u16, z as u16);
            return tiles.class_of(id).map(|_| id);
        }
        let idx =
            ((z - 1) as usize * h as usize + (y - 1) as usize) * w as usize + (x - 1) as usize;
        grid.turfs
            .get(idx)
            .copied()
            .filter(|&id| id != u32::MAX)
    }

    /// A turf named by its flat cell id, as DreamSeeker sends for an `in world`
    /// verb argument (`[7][cell u32]`). The wire grid is zero-based and uses
    /// the same cell order as `turf_at`.
    pub(crate) fn turf_by_cell(&self, cell: u32) -> Option<u32> {
        if self.world.tiles.is_some() {
            let (w,h,d) = self.world.grid.borrow().dimensions;
            if w <= 0 || h <= 0 || d <= 0 { return None; }
            let (w,h) = (w as u32,h as u32);
            let z = cell / w / h;
            if z >= d as u32 { return None; }
            return self.turf_at((cell % w + 1) as i32, (cell / w % h + 1) as i32, (z + 1) as i32);
        }
        self.world
            .grid
            .borrow()
            .turfs
            .get(cell as usize)
            .copied()
            .filter(|&id| id != u32::MAX)
    }

    pub(crate) fn resize_z(&self, f: &Frame, value: Val, depth: usize) -> Result<(), String> {
        let n = value.as_f32();
        // On an empty map a maxz below 1 is accepted and kept (`maxz--` from 0 is
        // -1; OpenDream `Runtime/world_remove_zlevel.dm`).
        let (width, height, old_z) = self.world.grid.borrow().dimensions;
        if n.is_finite() && n < 1.0 && n.fract() == 0.0 && n > i32::MIN as f32
            && (old_z < 1 || width < 1 || height < 1)
        {
            self.world.grid.borrow_mut().dimensions.2 = n as i32;
            if let Some(tiles) = &self.world.tiles {
                tiles.truncate_z(0);
            }
            return Ok(());
        }
        if !n.is_finite() || n < 1.0 || n.fract() != 0.0 || n >= i32::MAX as f32 {
            return Err("invalid world.maxz".into());
        }
        let new_z = n as i32;
        if self.world.tiles.is_some() && new_z > 2048 {
            return Err("world.maxz exceeds tile handle range".into());
        }
        let old_z = old_z.max(0);
        if new_z == old_z {
            return Ok(());
        }
        let plane = (width as usize).checked_mul(height as usize).ok_or("map size overflow")?;
        let size = plane.checked_mul(new_z as usize).ok_or("map size overflow")?;
        if new_z < old_z {
            if let Some(tiles) = &self.world.tiles {
                {
                    let mut grid = self.world.grid.borrow_mut();
                    grid.dimensions.2 = new_z;
                    if grid.turfs.len() > size {
                        grid.turfs.truncate(size);
                    }
                }
                for z in new_z + 1..=old_z {
                    for y in 1..=height {
                        for x in 1..=width {
                            let id = tile_id(x as u16, y as u16, z as u16);
                            if tiles.class_of(id).is_some() {
                                self.delete_movable(f, id);
                            }
                        }
                    }
                }
                tiles.truncate_z(new_z as u16);
                f.world.note_mutation(MapMutation::WorldResized);
                return Ok(());
            }
            let removed = {
                let mut grid = self.world.grid.borrow_mut();
                grid.dimensions.2 = new_z;
                let split = size.min(grid.turfs.len());
                let removed = grid.turfs.split_off(split);
                for id in &removed {
                    grid.positions.remove(id);
                }
                removed
            };
            for id in removed.into_iter().filter(|&id| id != u32::MAX) {
                self.delete_movable(f, id);
            }
            f.world.note_mutation(MapMutation::WorldResized);
            return Ok(());
        }

        let turf_class = self.world.default_turf;
        let area_class = self.world.default_area;
        if f.world.class_tags.get(turf_class as usize) != Some(&0x0a)
            || f.world.class_tags.get(area_class as usize) != Some(&0x0b)
        {
            return Err("world defaults do not identify a turf and area class".into());
        }
        let skip_turf_init = self.can_skip_turf_init(turf_class)?;
        let heap = f.heap();
        let create = |class, tag| heap.alloc(class, &[(self.type_field, Val { tag, data: class })]);
        let existing_area = (0..heap.arena_len()).find(|&id| heap.class_of(id) == Some(area_class));
        let area = existing_area.unwrap_or_else(|| create(area_class, 0x0b));
        let initialize = |class, id| -> Result<(), String> {
            let obj = Val::object(id);
            self.run_initializers(class, obj, depth, Some(f))?;
            if let Some(proc) = self.find_new_proc(class) {
                self.call_frame(proc, Vec::new(), depth + 1, obj, f)?;
                self.exec.suspended.set(false);
            }
            Ok(())
        };

        if let Some(tiles) = &self.world.tiles {
            {
                let mut grid = self.world.grid.borrow_mut();
                grid.dimensions.2 = new_z;
                tiles.grow_z(new_z as u16, Proto { class: turf_class, area });
                if self.heap().tagged_class(turf_class) {
                    for z in old_z + 1..=new_z { for y in 1..=height { for x in 1..=width {
                        self.heap().add_tile_tag(tile_id(x as u16,y as u16,z as u16));
                    } } }
                }
                grid.positions.entry(area).or_insert((1, 1, old_z + 1));
            }
            self.boot_progress("z_allocated", true, None);
            f.world.note_mutation(MapMutation::WorldResized);
            if existing_area.is_none() {
                initialize(area_class, area)?;
            }
            if !skip_turf_init {
                for z in old_z + 1..=new_z {
                    for y in 1..=height {
                        for x in 1..=width {
                            initialize(turf_class, tile_id(x as u16, y as u16, z as u16))?;
                        }
                    }
                }
            }
            return Ok(());
        }

        let new_turfs = {
            let mut grid = self.world.grid.borrow_mut();
            let additional = size.saturating_sub(grid.turfs.len());
            grid.turfs.try_reserve(additional).map_err(|err| format!("allocating map: {err}"))?;
            grid.turfs.resize(plane * old_z as usize, u32::MAX);
            grid.dimensions.2 = new_z;
            let mut created = Vec::with_capacity(plane * (new_z - old_z) as usize);
            for z in old_z + 1..=new_z {
                for y in 1..=height {
                    for x in 1..=width {
                        let id = create(turf_class, 0x0a);
                        grid.positions.insert(id, (x, y, z));
                        grid.turfs.push(id);
                        created.push(id);
                    }
                }
            }
            grid.positions.entry(area).or_insert((1, 1, old_z + 1));
            created
        };
        for &id in &new_turfs {
            set_loc(f, id, Val::object(area));
        }
        self.boot_progress("z_allocated", true, None);
        f.world.note_mutation(MapMutation::WorldResized);
        if existing_area.is_none() {
            initialize(area_class, area)?;
        }
        if !skip_turf_init {
            for id in new_turfs {
                initialize(turf_class, id)?;
            }
        }
        Ok(())
    }

    /// BYOND creates the new turfs as soon as `world.maxx`/`world.maxy` grows.
    /// TG's map loader relies on that: `increase_max_x/y` immediately calls
    /// `block()` over the expanded strip before it writes any map atoms into it.
    pub(crate) fn resize_world_dim(
        &self,
        f: &Frame,
        id: u32,
        value: Val,
        depth: usize,
    ) -> Result<(), String> {
        let n = value.as_f32();
        if !n.is_finite() || n < 1.0 || n.fract() != 0.0 || n >= i32::MAX as f32 {
            return Err(format!("invalid world dimension field {id}"));
        }
        let requested = n as i32;
        if self.world.tiles.is_some() && requested > 1024 {
            return Err("world width or height exceeds tile handle range".into());
        }
        let (old_w, old_h, old_d) = self.world.grid.borrow().dimensions;
        let is_x = id == f.world.maxx_id;
        let (new_w, new_h) = if is_x {
            (requested, old_h)
        } else {
            (old_w, requested)
        };
        if new_w == old_w && new_h == old_h {
            self.world.set(id, value);
            return Ok(());
        }
        let new_size = (new_w as usize)
            .checked_mul(new_h as usize)
            .and_then(|plane| plane.checked_mul(old_d.max(0) as usize))
            .ok_or("map size overflow")?;

        let turf_class = self.world.default_turf;
        let area_class = self.world.default_area;
        if f.world.class_tags.get(turf_class as usize) != Some(&0x0a)
            || f.world.class_tags.get(area_class as usize) != Some(&0x0b)
        {
            return Err("world defaults do not identify a turf and area class".into());
        }
        let skip_turf_init = self.can_skip_turf_init(turf_class)?;
        let heap = f.heap();
        let create = |class, tag| heap.alloc(class, &[(self.type_field, Val { tag, data: class })]);
        let existing_area = (0..heap.arena_len()).find(|&id| heap.class_of(id) == Some(area_class));
        let area = existing_area.unwrap_or_else(|| create(area_class, 0x0b));
        let initialize = |class, id| -> Result<(), String> {
            let obj = Val::object(id);
            self.run_initializers(class, obj, depth, Some(f))?;
            if let Some(proc) = self.find_new_proc(class) {
                self.call_frame(proc, Vec::new(), depth + 1, obj, f)?;
                self.exec.suspended.set(false);
            }
            Ok(())
        };

        if let Some(tiles) = &self.world.tiles {
            let mut removed = Vec::new();
            let mut added = Vec::new();
            if new_w < old_w || new_h < old_h {
                for z in 1..=old_d {
                    for y in 1..=old_h {
                        for x in 1..=old_w {
                            if x > new_w || y > new_h {
                                let tile = tile_id(x as u16, y as u16, z as u16);
                                if tiles.class_of(tile).is_some() {
                                    removed.push(tile);
                                }
                            }
                        }
                    }
                }
            }
            if new_w > old_w || new_h > old_h {
                let tagged = self.heap().tagged_class(turf_class);
                let default = Proto { class: turf_class, area };
                tiles.resize_xy_with_default(new_w as u16, new_h as u16, Some(default));
                if tagged || !skip_turf_init {
                    for z in 1..=old_d {
                        for y in 1..=new_h {
                            let first_x = if y > old_h { 1 } else { old_w + 1 };
                            for x in first_x..=new_w {
                                let tile = tile_id(x as u16, y as u16, z as u16);
                                if tagged {
                                    heap.add_tile_tag(tile);
                                }
                                if !skip_turf_init {
                                    added.push(tile);
                                }
                            }
                        }
                    }
                }
            }
            {
                let mut grid = self.world.grid.borrow_mut();
                grid.dimensions = (new_w, new_h, old_d);
                grid.turfs.clear();
                if existing_area.is_none() {
                    grid.positions.entry(area).or_insert((1, 1, 1));
                }
            }
            for turf in removed {
                self.delete_movable(f, turf);
            }
            if new_w < old_w || new_h < old_h {
                tiles.resize_xy(new_w as u16, new_h as u16);
            }
            self.world.set(id, value);
            f.world.note_mutation(MapMutation::WorldResized);
            if existing_area.is_none() {
                initialize(area_class, area)?;
            }
            for turf in added {
                initialize(turf_class, turf)?;
            }
            return Ok(());
        }

        let old_turfs = self.world.grid.borrow().turfs.clone();
        let mut new_turfs = vec![u32::MAX; new_size];
        let mut removed = Vec::new();
        let mut added = Vec::new();
        for z in 0..old_d as usize {
            for y in 0..old_h as usize {
                for x in 0..old_w as usize {
                    let old = old_turfs.get((z * old_h as usize + y) * old_w as usize + x).copied().unwrap_or(u32::MAX);
                    if x < new_w as usize && y < new_h as usize {
                        new_turfs[(z * new_h as usize + y) * new_w as usize + x] = old;
                    } else if old != u32::MAX {
                        removed.push(old);
                    }
                }
            }
        }
        for z in 0..old_d as usize {
            for y in 0..new_h as usize {
                for x in 0..new_w as usize {
                    if x < old_w as usize && y < old_h as usize {
                        continue;
                    }
                    let turf = create(turf_class, 0x0a);
                    new_turfs[(z * new_h as usize + y) * new_w as usize + x] = turf;
                    added.push((turf, x as i32 + 1, y as i32 + 1, z as i32 + 1));
                }
            }
        }
        {
            let mut grid = self.world.grid.borrow_mut();
            grid.turfs = new_turfs;
            grid.dimensions = (new_w, new_h, old_d);
            for turf in &removed {
                grid.positions.remove(turf);
            }
            for (turf, x, y, z) in &added {
                grid.positions.insert(*turf, (*x, *y, *z));
            }
            if existing_area.is_none() {
                grid.positions.entry(area).or_insert((1, 1, 1));
            }
        }
        for (turf, _, _, _) in &added {
            set_loc(f, *turf, Val::object(area));
        }
        // dd.exe deletes the turfs past the new edge together with everything on
        // them, as shrinking `maxz` does (probe: worldshrink).
        for turf in removed {
            self.delete_movable(f, turf);
        }
        self.world.set(id, value);
        f.world.note_mutation(MapMutation::WorldResized);
        if existing_area.is_none() {
            initialize(area_class, area)?;
        }
        if !skip_turf_init {
            for (turf, _, _, _) in added {
                initialize(turf_class, turf)?;
            }
        }
        Ok(())
    }

    /// One-based map coordinates of a movable's location, matching `atom.x/y/z`.
    pub(crate) fn object_coords(&self, id: u32) -> Option<Coords> {
        let loc = self.heap().loc_of(id)?;
        self.world.grid.borrow().positions.coords(loc)
    }

    pub(crate) fn block_coords(&self, a: Coords, b: Coords) -> Vec<Val> {
        let (w, h, d) = self.world.grid.borrow().dimensions;
        let mut out = Vec::new();
        for z in a.2.min(b.2).max(1)..=a.2.max(b.2).min(d) {
            for y in a.1.min(b.1).max(1)..=a.1.max(b.1).min(h) {
                for x in a.0.min(b.0).max(1)..=a.0.max(b.0).min(w) {
                    out.extend(self.turf_at(x, y, z).map(Val::object));
                }
            }
        }
        out
    }

    pub(crate) fn block_items(&self, f: &Frame, a: Val, b: Val) -> Vec<Val> {
        if a.tag == 0x29
            && b.tag == 0x29
            && object_tag(f, a.data) == 0x0A
            && object_tag(f, b.data) == 0x0A
            && let (Some(a), Some(b)) = {
                let grid = f.world.grid.borrow();
                (grid.positions.coords(a.data), grid.positions.coords(b.data))
            }
        {
            return self.block_coords(a, b);
        }
        Vec::new()
    }

    /// `del(x)` on an object: dd.exe runs its `Del()`, then the object is gone and
    /// every reference to it reads as null (tests/probes_diff/delsem). Turfs, areas
    /// and clients keep their own lifecycles.
    pub(crate) fn delete_object(&self, f: &Frame, v: Val, depth: usize) -> Result<(), String> {
        let Some(class) = f.heap().class_of(v.data) else {
            return Ok(());
        };
        if self.class_is_client(class) {
            return Ok(());
        }
        let kind = f.world.class_tags.get(class as usize).copied().unwrap_or(0x20);
        if matches!(kind, 0x0A | 0x0B) {
            return Ok(());
        }
        if let Some(p) = &f.world.region_profile { p.object(f, v, true, "del"); }
        if let Some(proc) = self.destructor(class as usize) {
            // `del` does not wait for a Del() that sleeps.
            let suspended = self.exec.suspended.replace(false);
            let result = self.call_frame(proc, Vec::new(), depth + 1, v, f);
            self.exec.suspended.set(suspended);
            result?;
            // A user destructor can already have deleted or replaced its receiver.
            self.finish_delete(f, v);
        } else {
            self.finish_delete_class(f, v, class, kind);
        }
        Ok(())
    }

    pub(crate) fn finish_delete(&self, f: &Frame, v: Val) {
        let Some(class) = f.heap().class_of(v.data) else { return };
        let kind = f.world.class_tags.get(class as usize).copied().unwrap_or(0x20);
        self.finish_delete_class(f, v, class, kind);
    }

    fn finish_delete_class(&self, f: &Frame, v: Val, class: u32, kind: u8) {
        if self.database_store.delete_crashes(v.data) {
            self.diagnose(f, super::database::SECOND_CLOSE.into());
        }
        if self.is_image_family(class) && self.is_image_value(f, v) {
            self.forget_client_image(f, v.data);
        }
        if matches!(kind, 0x08 | 0x09) {
            self.delete_movable(f, v.data);
        } else {
            self.forget_datum(v.data, class);
            f.heap().tombstone(v.data);
        }
    }

    /// Drops the side tables keyed by an object id that is being deleted.
    pub(crate) fn forget_object(&self, id: u32) {
        if !self.lifecycle.walks.borrow().is_empty() {
            self.lifecycle.walks.borrow_mut().retain(|&mover, walk| mover != id && walk.target != Val::object(id));
        }
        if self.heap().class_of(id).is_some_and(|class| self.world.dir_set.image_class() == Some(class)) {
            self.world.dir_set.set_bits(id, Default::default());
        }
        self.forget_wire_image(id);
        self.world.light_deleted(id);
        self.world.ref_counts.borrow_mut().forget_finalizer(id);
        self.world.filters.forget_object(id);
        self.vis_forget(id);
        self.contents_view_forget(id);
        self.regex_store.remove(id);
        self.database_store.forget(id);
        self.builtin_types.borrow_mut().remove(&id);
        self.savefiles.borrow_mut().remove(&id);
    }

    pub(crate) fn contents_view_forget(&self, id: u32) {
        let Some(view) = self.world.contents.borrow_mut().forget_view(id) else { return };
        self.lists().expire_empty_view(view);
        super::refcount::counted::track_remove(&self.world.ref_counts, Val { tag: 0x28, data: view });
        super::refcount::RefCounts::guard_dirty(&self.world.ref_counts, true, id);
    }

    pub(crate) fn delete_movable(&self, f: &Frame, id: u32) {
        self.forget_object(id);
        f.world.note_mutation(MapMutation::Deleted(id));
        let mut pending = vec![id];
        while let Some(id) = pending.pop() {
            pending.extend_from_slice(f.world.contents.borrow().get(id));
            self.vis_forget(id);
            self.contents_view_forget(id);
            self.image_loc_deleted(f, id);
            set_loc(f, id, Val::null());
            f.heap().tombstone(id);
            f.world.light_deleted(id);
        }
    }

    pub(crate) fn atom_flag(&self, f: &Frame, id: u32, field: u32) -> bool {
        f.heap().get(id, field).is_some_and(|v| v.truthy())
    }

    fn val_coords(&self, f: &Frame, v: Val) -> Option<Coords> {
        if v.tag != 0x29 {
            return None;
        }
        atom_turf(f, v.data)
            .and_then(|id| f.world.grid.borrow().positions.coords(id))
            .or_else(|| atom_coords(f, v.data))
    }

    pub(crate) fn step_dir(&self, f: &Frame, from: Val, dir: i32) -> Val {
        self.val_coords(f, from)
            .and_then(|(x, y, z)| {
                let (dx, dy, dz) = dir_delta(dir);
                self.turf_at(x + dx, y + dy, z + dz).map(Val::object)
            })
            .unwrap_or_else(Val::null)
    }

    pub(crate) fn step_random(&self, f: &Frame, from: Val) -> Val {
        let dirs = [1, 4, 5, 2, 6, 10, 8, 9];
        self.step_dir(f, from, dirs[(self.next_u64() % 8) as usize])
    }

    pub(crate) fn step_towards(&self, f: &Frame, from: Val, target: Val) -> Val {
        if let (Some((x, y, z)), Some((tx, ty, _))) =
            (self.val_coords(f, from), self.val_coords(f, target))
        {
            if let Some(id) = self.turf_at(x + (tx - x).signum(), y + (ty - y).signum(), z) {
                return Val::object(id);
            }
        }
        Val::null()
    }

    pub(crate) fn step_to(&self, f: &Frame, from: Val, target: Val, min: Val) -> Val {
        let (Some((x, y, z)), Some((tx, ty, tz))) =
            (self.val_coords(f, from), self.val_coords(f, target))
        else {
            return Val::null();
        };
        let tag = object_tag(f, from.data);
        let (dx, dy) = (tx - x, ty - y);
        let dist = dx.abs().max(dy.abs());
        if !matches!(tag, 0x08 | 0x09)
            || z != tz
            || dist == 0
            || (min.as_f32() > 0.0 && dist <= min.as_f32() as i32 + 1)
        {
            return Val::null();
        }
        let min = min.as_f32().max(0.0) as i32;
        let distance = |x: i32, y: i32| {
            let (dx, dy) = ((tx - x).abs(), (ty - y).abs());
            let (major, minor) = (dx.max(dy), dx.min(dy));
            let remaining = (major - min).max(0);
            (major, 10 * remaining + 4 * (minor - min).max(0))
        };
        let target_turf = self.turf_at(tx, ty, z);
        let mut visited = HashMap::from([((x, y), 0)]);
        let mut frontier = BinaryHeap::from([Reverse((distance(x, y).1, 0, 0, 0, x, y, None))]);
        let mut order = 0;
        while let Some(Reverse((_, rank, cost, _, x, y, first))) = frontier.pop() {
            if cost != visited[&(x, y)] {
                continue;
            }
            if let Some(first) = first {
                if distance(x, y).0 <= min {
                    return Val::object(first);
                }
            }
            let (dx, dy) = (tx - x, ty - y);
            let mut directions = [
                (0, -1),
                (-1, 0),
                (1, 0),
                (0, 1),
                (-1, -1),
                (1, -1),
                (-1, 1),
                (1, 1),
            ];
            // Among equally short routes, favor the dominant axis for longer runs.
            let preferred = match (dx.abs(), dy.abs()) {
                (ax, ay) if ax > ay && ay > 1 => (dx.signum(), 0),
                (ax, ay) if ay > ax && ax > 1 => (0, dy.signum()),
                _ => (dx.signum(), dy.signum()),
            };
            directions.sort_by_key(|&(sx, sy)| (sx, sy) != preferred);
            for (direction_rank, (sx, sy)) in directions.into_iter().enumerate() {
                let (nx, ny) = (x + sx, y + sy);
                let Some(turf) = self.turf_at(nx, ny, z) else {
                    continue;
                };
                if tag == 0x08
                    && Some(turf) != target_turf
                    && self.atom_flag(f, turf, self.density_id)
                {
                    continue;
                }
                let next = cost + if sx != 0 && sy != 0 { 14 } else { 10 };
                let best = visited.entry((nx, ny)).or_insert(i32::MAX);
                if next < *best {
                    *best = next;
                    order += 1;
                    let rank = if first.is_some() {
                        rank
                    } else {
                        direction_rank
                    };
                    frontier.push(Reverse((
                        next + distance(nx, ny).1,
                        rank,
                        next,
                        order,
                        nx,
                        ny,
                        first.or(Some(turf)),
                    )));
                }
            }
        }
        Val::null()
    }

    pub(crate) fn steps_to(&self, f: &Frame, from: Val, target: Val, min: Val) -> Val {
        let (Some((x, y, z)), Some((tx, ty, tz))) =
            (self.val_coords(f, from), self.val_coords(f, target))
        else {
            return Val::null();
        };
        let tag = object_tag(f, from.data);
        if !matches!(tag, 0x08 | 0x09) || z != tz {
            return Val::null();
        }
        let min = min.as_f32().max(0.0) as i32;
        let goal = |cx: i32, cy: i32| (tx - cx).abs().max((ty - cy).abs()) <= min;
        if goal(x, y) {
            return Val::null();
        }
        let target_turf = self.turf_at(tx, ty, z);
        let estimate = |cx: i32, cy: i32| -> i32 {
            let (dx, dy) = ((tx - cx).abs(), (ty - cy).abs());
            let (major, minor) = (dx.max(dy), dx.min(dy));
            10 * major + 4 * minor
        };
        let mut visited = HashMap::from([((x, y), 0)]);
        let mut parent: HashMap<(i32, i32), (i32, i32)> = HashMap::new();
        let mut frontier = BinaryHeap::from([Reverse((estimate(x, y), 0, 0, x, y))]);
        let mut order = 0;
        let mut reached = None;
        while let Some(Reverse((_, cost, _, cx, cy))) = frontier.pop() {
            if cost != *visited.get(&(cx, cy)).unwrap_or(&i32::MAX) {
                continue;
            }
            if goal(cx, cy) {
                reached = Some((cx, cy));
                break;
            }
            let (dx, dy) = (tx - cx, ty - cy);
            let mut directions = [
                (0, -1), (-1, 0), (1, 0), (0, 1),
                (-1, -1), (1, -1), (-1, 1), (1, 1),
            ];
            let preferred = match (dx.abs(), dy.abs()) {
                (ax, ay) if ax > ay && ay > 1 => (dx.signum(), 0),
                (ax, ay) if ay > ax && ax > 1 => (0, dy.signum()),
                _ => (dx.signum(), dy.signum()),
            };
            directions.sort_by_key(|&(sx, sy)| (sx, sy) != preferred);
            for (sx, sy) in directions {
                let (nx, ny) = (cx + sx, cy + sy);
                let Some(turf) = self.turf_at(nx, ny, z) else { continue };
                if tag == 0x08
                    && Some(turf) != target_turf
                    && self.atom_flag(f, turf, self.density_id)
                {
                    continue;
                }
                let next = cost + if sx != 0 && sy != 0 { 14 } else { 10 };
                let best = visited.entry((nx, ny)).or_insert(i32::MAX);
                if next < *best {
                    *best = next;
                    parent.insert((nx, ny), (cx, cy));
                    order += 1;
                    frontier.push(Reverse((next + estimate(nx, ny), next, order, nx, ny)));
                }
            }
        }
        let Some(mut cur) = reached else { return Val::null() };
        let mut coords = Vec::new();
        while cur != (x, y) {
            coords.push(cur);
            let Some(&prev) = parent.get(&cur) else { return Val::null() };
            cur = prev;
        }
        coords.reverse();
        let mut dirs = Vec::with_capacity(coords.len());
        let mut prev = (x, y);
        for &(cx, cy) in &coords {
            dirs.push(Val::num(delta_dir(cx - prev.0, cy - prev.1)));
            prev = (cx, cy);
        }
        Val { tag: 0x28, data: f.push_list(dirs) }
    }

    pub(crate) fn step_away(&self, f: &Frame, from: Val, target: Val, max: Val) -> Val {
        if let (Some((x, y, z)), Some((tx, ty, _))) =
            (self.val_coords(f, from), self.val_coords(f, target))
        {
            let (dx, dy) = (x - tx, y - ty);
            // Max defaults to 5, and an explicit 0 means the default too (DM
            // reference; dd.exe, probes `viewrules`, `boundsicon`).
            let max = if max.tag == 0 || max.as_f32() as i32 == 0 { 5 } else { max.as_f32() as i32 };
            if dx.abs().max(dy.abs()) > max {
                return Val::null();
            }
            if dx == 0 && dy == 0 {
                let mut neighbors = Vec::new();
                for direction in [1, 2, 4, 8, 5, 6, 9, 10] {
                    let turf = self.step_dir(f, from, direction);
                    if turf.tag != 0 {
                        neighbors.push(turf);
                    }
                }
                if !neighbors.is_empty() {
                    return neighbors[(self.next_u64() as usize) % neighbors.len()];
                }
            } else if let Some(id) = self.turf_at(x + dx.signum(), y + dy.signum(), z) {
                return Val::object(id);
            }
        }
        Val::null()
    }

    pub(crate) fn dist_between(&self, f: &Frame, a: Val, b: Val) -> f32 {
        if val_eq(&a, &b) {
            return -1.0;
        }
        if let (Some((x, y, _)), Some((tx, ty, _))) = (self.val_coords(f, a), self.val_coords(f, b))
        {
            return (x - tx).abs().max((y - ty).abs()) as f32;
        }
        f32::INFINITY
    }

    pub(crate) fn dir_between(&self, f: &Frame, a: Val, b: Val) -> f32 {
        if let (Some((x, y, _)), Some((tx, ty, _))) = (self.val_coords(f, a), self.val_coords(f, b))
        {
            return delta_dir(tx - x, ty - y);
        }
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::is_bare_return_code;
    use crate::bytecode::{AM_ARG, AM_DOT, AM_NULL};

    #[test]
    fn bare_return_code_accepts_empty_and_bare_returns_only() {
        assert!(is_bare_return_code(&[]));
        assert!(is_bare_return_code(&[0x00]));
        assert!(is_bare_return_code(&[0x12]));
        // Voidcrew /turf/open/space/basic/New: DbgFile, DbgLine, DbgLine, End, End.
        assert!(is_bare_return_code(&[0x84, 169255, 0x85, 90, 0x85, 92, 0x00, 0x00]));
        // Explicit `return` (`GetVar(Dot); Ret`), `return null`, `return 0`, `Nop; Ret`.
        assert!(is_bare_return_code(&[0x84, 1, 0x85, 5, 0x33, AM_DOT, 0x12, 0x00]));
        assert!(is_bare_return_code(&[0x33, AM_NULL, 0x12]));
        assert!(is_bare_return_code(&[0x60, 0x00, 0x0000, 0x12]));
        assert!(is_bare_return_code(&[0x50, 0, 0x12]));
        assert!(is_bare_return_code(&[0x9c, 0x12]));
        // Side effects, parent calls, default-arg checks, and truncated streams are rejected.
        assert!(!is_bare_return_code(&[0x2c, 0x00]));
        assert!(!is_bare_return_code(&[0x33, AM_ARG, 0, 0x12]));
        assert!(!is_bare_return_code(&[0x34, 5, 0x00]));
        assert!(!is_bare_return_code(&[0x66, 5, 0x00]));
        assert!(!is_bare_return_code(&[0x84]));
        assert!(!is_bare_return_code(&[0x60, 0x00]));
    }
}
