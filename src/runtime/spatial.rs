use super::state::*;
use crate::engine::tiles::{Proto, tile_id};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};

type Coords = (i32, i32, i32);

static HARD_DELETE_LOGS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn hard_delete_log_enabled() -> bool {
    static LIMIT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let limit = *LIMIT.get_or_init(|| {
        std::env::var("RUSTYOND_HARD_DELETE_LOG")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    });
    limit > 0 && HARD_DELETE_LOGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < limit
}

#[inline]
pub(crate) fn is_tile_outside(v: Val, keep: (u16, u16, u16)) -> bool {
    if v.tag != 0x29 || !crate::engine::tiles::is_tile(v.data) {
        return false;
    }
    let (x, y, z) = crate::engine::tiles::tile_xyz(v.data);
    x > keep.0 || y > keep.1 || z > keep.2
}

#[inline]
pub(super) fn matches_delete_log(vals: &[(u64, Val)], tiles: &[(u64, (u16, u16, u16))], v: Val) -> bool {
    vals.iter().any(|&(_, dead)| dead == v)
        || tiles.iter().any(|&(_, keep)| is_tile_outside(v, keep))
}

/// Null every value in `f` and `stack` satisfying `pred`, leaving `f.src`
/// untouched so the caller can detect and abort a frame whose `src` was deleted.
/// Returns `true` if `f.src` satisfied `pred`.
pub(super) fn scrub_frame_matching(
    f: &mut Frame,
    stack: &mut [Val],
    pred: impl Fn(Val) -> bool,
) -> bool {
    let src_dead = pred(f.src);
    for slot in &mut f.locals {
        if pred(*slot) {
            *slot = Val::null();
        }
    }
    if f.args_list.get().is_none() && f.args.iter().any(|&v| pred(v)) {
        for slot in std::rc::Rc::make_mut(&mut f.args).iter_mut() {
            if pred(*slot) {
                *slot = Val::null();
            }
        }
    }
    if pred(f.usr) {
        f.usr = Val::null();
    }
    if pred(f.dot) {
        f.dot = Val::null();
    }
    if pred(f.aug_rhs) {
        f.aug_rhs = Val::null();
    }
    if pred(f.cache.get()) {
        f.cache.set(Val::null());
    }
    if pred(f.cache_key.get()) {
        f.cache_key.set(Val::null());
    }
    for iter in &mut f.iters {
        for item in &mut iter.items {
            if pred(*item) {
                *item = Val::null();
            }
        }
    }
    for iter in &mut f.saved_iters {
        for item in &mut iter.items {
            if pred(*item) {
                *item = Val::null();
            }
        }
    }
    if let Some(proc_ref) = f.proc_ref.borrow().as_ref() {
        if pred(proc_ref.usr.get()) {
            proc_ref.usr.set(Val::null());
        }
        if pred(proc_ref.src.get()) {
            proc_ref.src.set(Val { tag: 0x22, data: 0 });
        }
    }
    for slot in stack.iter_mut() {
        if pred(*slot) {
            *slot = Val::null();
        }
    }
    src_dead
}

pub(super) fn scrub_cont_matching(cont: &mut Cont, pred: impl Fn(Val) -> bool) {
    scrub_frame_matching(&mut cont.f, &mut cont.stack, &pred);
    if let ResumeAction::PushConst(val) = &mut cont.action
        && pred(*val)
    {
        *val = Val::null();
    }
}

pub(super) fn scrub_cont(cont: &mut Cont, dead: &[Val]) {
    scrub_cont_matching(cont, |v| dead.contains(&v));
}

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
        self.world.turf_at(x, y, z)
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
                tiles.truncate_z_defer(0, &self.engine.jobs);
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
                let mut shrunk = Vec::new();
                for z in new_z + 1..=old_z {
                    for y in 1..=height {
                        for x in 1..=width {
                            let id = tile_id(x as u16, y as u16, z as u16);
                            if tiles.class_of(id).is_some() {
                                shrunk.push(id);
                            }
                        }
                    }
                }
                self.delete_shrunk_turfs(f, &shrunk);
                tiles.truncate_z_defer(new_z as u16, &self.engine.jobs);
                let keep = (width as u16, height as u16, new_z as u16);
                self.exec.record_shrunk_tiles(keep);
                self.scrub_untracked_refs(|v| is_tile_outside(v, keep));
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
            let removed: Vec<u32> = removed.into_iter().filter(|&id| id != u32::MAX).collect();
            self.delete_shrunk_turfs(f, &removed);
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
            self.delete_shrunk_turfs(f, &removed);
            if new_w < old_w || new_h < old_h {
                tiles.resize_xy(new_w as u16, new_h as u16);
                let keep = (new_w as u16, new_h as u16, old_d as u16);
                self.exec.record_shrunk_tiles(keep);
                self.scrub_untracked_refs(|v| is_tile_outside(v, keep));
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
        self.delete_shrunk_turfs(f, &removed);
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
        self.clear_range_members();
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
        self.clear_range_members();
        Vec::new()
    }

    /// `del(x)` on an object: runs `Del()` when overridden; non-turf objects
    /// are destroyed only when `..()` reaches built-in `/datum/Del` or
    /// `/atom/Del` (or directly if `Del()` is not overridden). Turfs always
    /// replace in place with `world.turf` after running `Del()`.
    pub(crate) fn delete_object(&self, f: &Frame, v: Val, depth: usize) -> Result<(), String> {
        let Some(class) = f.heap().class_of(v.data) else {
            return Ok(());
        };
        if self.class_is_client(class) {
            self.outbound.borrow_mut().push(Outbound::Disconnect { client: v.data });
            self.client_gone(v.data);
            return Ok(());
        }
        let kind = f.world.class_tags.get(class as usize).copied().unwrap_or(0x20);
        if kind == 0x0A {
            return self.delete_turf(f, v, class, depth);
        }
        if let Some(p) = &f.world.region_profile { p.object(f, v, true, "del"); }
        if let Some(proc) = self.destructor(class as usize) {
            // `del` does not wait for a Del() that sleeps, and omits destruction
            // when a Del() override does not call `..()` (dd.exe, delrefs T5/T17/T28).
            if kind == 0x20 {
                self.prepare_datum_del(f, v);
            }
            let suspended = self.exec.suspended.replace(false);
            let result = self.call_frame(proc, Vec::new(), depth + 1, v, f);
            self.exec.suspended.set(suspended);
            result?;
        } else {
            self.finish_delete_class(f, v, class, kind, depth)?;
        }
        Ok(())
    }

    fn delete_turf(&self, f: &Frame, v: Val, class: u32, depth: usize) -> Result<(), String> {
        if let Some(p) = &f.world.region_profile { p.object(f, v, true, "del"); }
        if let Some(proc) = self.destructor(class as usize) {
            let suspended = self.exec.suspended.replace(false);
            let result = self.call_frame(proc, Vec::new(), depth + 1, v, f);
            self.exec.suspended.set(suspended);
            result?;
        }
        let id = v.data;
        if !f.heap().exists(id) {
            return Ok(());
        }
        if !f.world.grid.borrow().positions.contains_key(&id) {
            // Off-grid turf: destroy as an ordinary datum.
            let cur_class = f.heap().class_of(id).unwrap_or(class);
            return self.finish_delete_class(f, v, cur_class, 0x20, depth);
        }
        let default_turf = self.world.default_turf;
        if f.world.class_tags.get(default_turf as usize) != Some(&0x0a) {
            return Ok(());
        }
        let heap = f.heap();
        let area = heap.own(id, f.world.loc_id_spatial);
        self.observe_lighting_turf(v);
        let mut fields = smallvec::SmallVec::<[(u32, Val); 2]>::new();
        fields.push((self.type_field, Val { tag: 0x0a, data: default_turf }));
        if let Some(area) = area {
            fields.push((f.world.loc_id_spatial, area));
            heap.retire_turf_area(id);
        }
        if let Some(tiles) = self.world.tiles.as_deref() {
            crate::engine::level::vertical::retire_air(self, tiles, id);
        }
        self.appearances.borrow_mut().forget_snapshot(id);
        heap.replace(id, default_turf, &fields);
        f.world.dir_set.init_image_family(id, default_turf);
        f.world.light_turf_replaced(id);
        f.world.liquid_turf_replaced(id);
        f.world.note_mutation(MapMutation::Visual(id));
        self.run_initializers(default_turf, v, depth, Some(f))?;
        if let Some(proc) = self.find_new_proc(default_turf) {
            let suspended = self.exec.suspended.replace(false);
            let res = self.call_frame(proc, Vec::new(), depth + 1, v, f);
            self.exec.suspended.set(suspended);
            res?;
        }
        if let Some(tiles) = self.world.tiles.as_deref() {
            crate::engine::level::vertical::replaced(self, tiles, id);
        }
        Ok(())
    }

    pub(crate) fn datum_builtin_del(&self, name: &str, src: Val, f: &Frame, depth: usize) -> Option<Result<Val, String>> {
        if name != "Del" || src.tag != 0x29 {
            return None;
        }
        let class = f.heap().class_of(src.data)?;
        if self.class_is_client(class) {
            return None;
        }
        let kind = f.world.class_tags.get(class as usize).copied().unwrap_or(0x20);
        if kind != 0x20 {
            return None;
        }
        self.world.ref_counts.borrow_mut().native_del(src);
        if let Err(err) = self.finish_delete(f, src, depth) {
            return Some(Err(err));
        }
        self.settle_zero_queue_in_frame(f, &[]);
        Some(Ok(Val::null()))
    }

    pub(crate) fn finish_delete(&self, f: &Frame, v: Val, depth: usize) -> Result<(), String> {
        let Some(class) = f.heap().class_of(v.data) else { return Ok(()) };
        let kind = f.world.class_tags.get(class as usize).copied().unwrap_or(0x20);
        if kind == 0x0A {
            return Ok(());
        }
        self.finish_delete_class(f, v, class, kind, depth)
    }

    fn finish_delete_class(&self, f: &Frame, v: Val, class: u32, kind: u8, depth: usize) -> Result<(), String> {
        if self.database_store.delete_crashes(v.data) {
            self.diagnose(f, super::database::SECOND_CLOSE.into());
        }
        if self.is_image_family(class) && self.is_image_value(f, v) {
            self.forget_client_image(f, v.data);
        }
        if matches!(kind, 0x08 | 0x09) {
            // Built-in /atom/Del deletes each item in contents as though del()
            // were called on it (running each child's Del()).
            let mut tried = std::collections::HashSet::new();
            loop {
                let next = f.world.contents.borrow().get(v.data).iter().copied()
                    .find(|child| !tried.contains(child));
                let Some(child) = next else { break };
                tried.insert(child);
                self.delete_object(f, Val::object(child), depth + 1)?;
            }
            if !f.heap().exists(v.data) {
                return Ok(());
            }
            // Any child whose Del() omitted ..() without relocating is detached.
            let remaining: Vec<u32> = f.world.contents.borrow().get(v.data).to_vec();
            for child in remaining {
                set_loc(f, child, Val::null());
            }
            self.remove_from_client_screens(f, v.data);
            f.world.note_mutation(MapMutation::Deleted(v.data));
            let mut dead = self.expire_owner_views(v.data, class, kind);
            dead.extend(self.forget_object(v.data));
            self.image_loc_deleted(f, v.data);
            set_loc(f, v.data, Val::null());
            f.heap().tombstone(v.data);
            f.world.light_deleted(v.data);
            dead.push(v);
            self.scrub_deleted_refs(&dead);
        } else if kind == 0x0B {
            if let Some(tiles) = self.world.tiles.as_deref() {
                tiles.clear_area(v.data);
            }
            let mut tried = std::collections::HashSet::new();
            loop {
                let next = f.world.contents.borrow().get(v.data).iter().copied()
                    .find(|&child| f.heap().kind_of(child) != 0x0A && !tried.contains(&child));
                let Some(child) = next else { break };
                tried.insert(child);
                self.delete_object(f, Val::object(child), depth + 1)?;
            }
            if !f.heap().exists(v.data) {
                return Ok(());
            }
            let remaining: Vec<u32> = f.world.contents.borrow().get(v.data).to_vec();
            for child in remaining {
                set_loc(f, child, Val::null());
            }
            f.world.grid.borrow_mut().positions.remove(&v.data);
            let mut dead = self.expire_owner_views(v.data, class, kind);
            dead.extend(self.forget_object(v.data));
            self.image_loc_deleted(f, v.data);
            f.heap().tombstone(v.data);
            dead.push(v);
            self.scrub_deleted_refs(&dead);
        } else {
            let mut dead = self.expire_owner_views(v.data, class, kind);
            dead.extend(self.forget_datum(v.data, class));
            f.heap().tombstone(v.data);
            dead.push(v);
            self.scrub_deleted_refs(&dead);
        }
        Ok(())
    }

    pub(crate) fn remove_from_client_screens(&self, f: &Frame, id: u32) {
        let client_ids: smallvec::SmallVec<[u32; 8]> = {
            let clients = self.vm_clients.borrow();
            if clients.is_empty() {
                return;
            }
            clients.iter().copied().collect()
        };
        let target = Val::object(id);
        let lists = f.lists();
        for client in client_ids {
            if let Some(screen) = self.field_by_name(Val::object(client), "screen")
                && screen.tag == 0x28
                && lists.last_position(screen.data, target).is_some()
            {
                lists.subtract_items(screen.data, &[target]);
            }
        }
    }

    /// Expire owner-bound special list views (`vars`, `overlays`, `underlays`,
    /// `verbs`) on explicit deletion (`del()` or client disconnect). `filters`
    /// deliberately stays alive in stock BYOND (delrefs T27).
    pub(crate) fn expire_owner_views(&self, id: u32, class: u32, kind: u8) -> smallvec::SmallVec<[Val; 4]> {
        let mut expired = smallvec::SmallVec::new();
        // 1. vars proxy view(s)
        let vars_views = {
            let proxies = self.world.vars_proxies.borrow();
            self.world.ref_counts.borrow_mut().take_vars_views(id, &proxies)
        };
        if !vars_views.is_empty() {
            {
                let mut proxies = self.world.vars_proxies.borrow_mut();
                for &list_id in &vars_views {
                    proxies.remove(&list_id);
                }
            }
            for list_id in vars_views {
                if !self.lists().is_dead(list_id) {
                    self.lists().kill(list_id);
                }
                expired.push(Val { tag: 0x28, data: list_id });
            }
        }
        // 2. overlays / underlays registered special views
        let mut overlay_views = smallvec::SmallVec::<[u32; 2]>::new();
        self.appearances.borrow_mut().detach_owner_views(id, |list_id| {
            overlay_views.push(list_id);
        });
        for list_id in overlay_views {
            self.world.ref_counts.borrow_mut().unpin_list(list_id);
            if !self.lists().is_dead(list_id) {
                self.lists().kill(list_id);
            }
            expired.push(Val { tag: 0x28, data: list_id });
        }
        // 3. private verbs list on atoms and clients (never kill a shared class default)
        let is_client = self.class_is_client(class);
        if matches!(kind, 0x08..=0x0B) || is_client {
            let verbs_ids = self.string_ids("verbs");
            for vid in verbs_ids {
                if let Some(v) = self.heap().own(id, vid)
                    && v.tag == 0x28
                {
                    let shared_default = (!is_client).then(|| {
                        class_default_value(
                            &self.world.class_defaults,
                            &self.world.class_tags,
                            class,
                            vid,
                        )
                    }).flatten();
                    let owned_by_other_client = is_client
                        && self.verb_list_owners.borrow().get(&v.data).is_some_and(|&owner| owner != id);
                    if shared_default != Some(v) && !owned_by_other_client {
                        self.verb_list_owners.borrow_mut().remove(&v.data);
                        if !self.lists().is_dead(v.data) {
                            self.lists().kill(v.data);
                        }
                        if !expired.contains(&v) {
                            expired.push(v);
                        }
                    }
                }
            }
        }
        expired
    }

    /// Eagerly null every surviving DM reference to `dead` (objects, killed
    /// lists, expired views). Live-object reads pay zero per-read overhead;
    /// stored containers are scrubbed via the reverse holder index in O(actual
    /// holders), falling back to a filtered scan only for overflowed values.
    pub(crate) fn scrub_deleted_refs(&self, dead: &[Val]) {
        if dead.is_empty() {
            return;
        }
        self.exec.record_hard_deletes(dead);
        if let Some(v) = self.exec.pending_throw.get() && dead.contains(&v) {
            self.exec.pending_throw.set(Some(Val::null()));
        }
        if let Some(v) = self.exec.move_obstacle.get() && dead.contains(&v) {
            self.exec.move_obstacle.set(Some(Val::null()));
        }
        if let Ok(mut roots) = self.exec.host_roots.try_borrow_mut() {
            for slot in roots.iter_mut() {
                if dead.contains(slot) {
                    *slot = Val::null();
                }
            }
        }
        if let Ok(mut roots) = self.exec.counted_roots.try_borrow_mut() {
            for slot in roots.iter_mut() {
                if dead.contains(slot) {
                    *slot = Val::null();
                }
            }
        }
        self.lifecycle.scrub_hook_results(dead);
        self.scrub_proc_refs_matching(|v| dead.contains(&v));
        if let Ok(mut world_fields) = self.world.dynamic_fields.try_borrow_mut() {
            for val in world_fields.values_mut() {
                if dead.contains(val) {
                    *val = Val::null();
                }
            }
        }
        if let Ok(mut pending) = self.pending.try_borrow_mut() {
            pending.for_each_mut(|task| {
                for cont in &mut task.frames {
                    scrub_cont(cont, dead);
                }
                if let Some(prompt) = &mut task.prompt {
                    for choice in &mut prompt.choices {
                        if dead.contains(choice) {
                            *choice = Val::null();
                        }
                    }
                }
            });
        }

        let mut active: smallvec::SmallVec<[Val; 4]> = {
            let counts = self.world.ref_counts.borrow();
            dead.iter()
                .copied()
                .filter(|&v| counts.stored_count(v) > 0)
                .collect()
        };
        if active.is_empty() {
            self.world.ref_counts.borrow_mut().forget_holders(dead);
            return;
        }

        let log_this = hard_delete_log_enabled();
        let initial_counts: smallvec::SmallVec<[(Val, u32); 4]> = if log_this {
            let counts = self.world.ref_counts.borrow();
            active.iter().map(|&v| (v, counts.stored_count(v))).collect()
        } else {
            smallvec::SmallVec::new()
        };
        let mut diag_hits: Vec<String> = Vec::new();

        // 1. World globals (cheapest: small flat Vec, independent of world size).
        {
            let mut globals = self.world.globals.borrow_mut();
            for (slot, val) in globals.iter_mut().enumerate() {
                if active.contains(val) {
                    let old = std::mem::replace(val, Val::null());
                    super::refcount::RefCounts::guard_dirty_global(&self.world.ref_counts, slot);
                    super::refcount::counted::track_remove(&self.world.ref_counts, old);
                    if log_this {
                        let name = self.global_name(slot);
                        diag_hits.push(format!("global[{slot}:{name}]"));
                    }
                }
            }
        }
        {
            let counts = self.world.ref_counts.borrow();
            active.retain(|v| counts.stored_count(*v) > 0);
        }
        if active.is_empty() {
            if log_this {
                self.emit_hard_delete_log(&initial_counts, &diag_hits, false, false);
            }
            self.world.ref_counts.borrow_mut().forget_holders(dead);
            return;
        }

        // 2. Reverse-indexed exact holders (O(actual holders), zero turf scaling).
        let mut holder_set = self.world.ref_counts.borrow().holders_for(&active);
        let had_overflow = !holder_set.overflow.is_empty();
        let overflow_tiles = holder_set.overflow_tiles;

        if !holder_set.lists.is_empty() {
            let list_hits = self
                .lists()
                .scrub_deleted_ids(&holder_set.lists, &active, |list_id| {
                    self.world.contents.borrow().vis.is_locs_view(list_id)
                });
            if log_this {
                for (id, assoc) in list_hits {
                    let kind = if assoc { "assoc" } else { "items" };
                    let len = self.lists().len(id);
                    let owners = self.describe_list_owners(id);
                    diag_hits.push(format!("list#{id}({kind},len={len}{owners})"));
                }
            }
        }
        if !holder_set.objects.is_empty() {
            let mut field_hits = Vec::new();
            let heap = self.heap();
            for &owner in &holder_set.objects {
                heap.find_fields_on(owner, &active, &mut field_hits);
            }
            for (owner, field) in field_hits {
                if log_this {
                    diag_hits.push(self.describe_field_holder(owner, field));
                }
                heap.set(owner, field, Val::null());
            }
        }
        if !holder_set.images.is_empty()
            && let Some(tiles) = self.world.tiles.as_deref()
        {
            tiles.scrub_image_rows_at(&holder_set.images, &active);
            if log_this {
                for &idx in &holder_set.images {
                    diag_hits.push(format!("tile_image#{idx}"));
                }
            }
        }

        // 3. Overflow fallback (only for values held in >64 distinct containers).
        // Even here, tiles and tile bound columns are skipped unless a tile ever
        // held one of the overflowed targets.
        if !holder_set.overflow.is_empty() {
            {
                let counts = self.world.ref_counts.borrow();
                holder_set.overflow.retain(|v| counts.stored_count(*v) > 0);
            }
            if !holder_set.overflow.is_empty() {
                self.lists().scrub_deleted(&mut holder_set.overflow, |list_id| {
                    self.world.contents.borrow().vis.is_locs_view(list_id)
                });
            }
            if !holder_set.overflow.is_empty() {
                let mut holders = Vec::new();
                let heap = self.heap();
                heap.find_field_holders_filtered(
                    &holder_set.overflow,
                    holder_set.overflow_tiles,
                    &mut holders,
                );
                for (owner, field) in holders {
                    if log_this {
                        diag_hits.push(self.describe_field_holder(owner, field));
                    }
                    heap.set(owner, field, Val::null());
                }
                let counts = self.world.ref_counts.borrow();
                holder_set.overflow.retain(|v| counts.stored_count(*v) > 0);
            }
            if !holder_set.overflow.is_empty()
                && holder_set.overflow_tiles
                && let Some(tiles) = self.world.tiles.as_deref()
            {
                tiles.scrub_image_rows(&holder_set.overflow);
            }
        }

        if log_this {
            self.emit_hard_delete_log(&initial_counts, &diag_hits, had_overflow, overflow_tiles);
        }
        self.world.ref_counts.borrow_mut().forget_holders(dead);
    }

    /// Scrub untracked values matching `pred` (such as shrunk `TileMap` tiles
    /// or deleted `/icon` handles) from every root set, global, live list/alist,
    /// arena object field, bound column, live tile field, and tile image row.
    pub(crate) fn scrub_untracked_refs(&self, pred: impl Fn(Val) -> bool + Copy) {
        if let Some(v) = self.exec.pending_throw.get() && pred(v) {
            self.exec.pending_throw.set(Some(Val::null()));
        }
        if let Some(v) = self.exec.move_obstacle.get() && pred(v) {
            self.exec.move_obstacle.set(Some(Val::null()));
        }
        if let Ok(mut roots) = self.exec.host_roots.try_borrow_mut() {
            for slot in roots.iter_mut() {
                if pred(*slot) {
                    *slot = Val::null();
                }
            }
        }
        if let Ok(mut roots) = self.exec.counted_roots.try_borrow_mut() {
            for slot in roots.iter_mut() {
                if pred(*slot) {
                    *slot = Val::null();
                }
            }
        }
        self.lifecycle.scrub_hook_results_matching(pred);
        self.scrub_proc_refs_matching(pred);
        if let Ok(mut world_fields) = self.world.dynamic_fields.try_borrow_mut() {
            for val in world_fields.values_mut() {
                if pred(*val) {
                    *val = Val::null();
                }
            }
        }
        if let Ok(mut pending) = self.pending.try_borrow_mut() {
            pending.for_each_mut(|task| {
                for cont in &mut task.frames {
                    scrub_cont_matching(cont, pred);
                }
                if let Some(prompt) = &mut task.prompt {
                    for choice in &mut prompt.choices {
                        if pred(*choice) {
                            *choice = Val::null();
                        }
                    }
                }
            });
        }
        {
            let mut globals = self.world.globals.borrow_mut();
            for (slot, val) in globals.iter_mut().enumerate() {
                if pred(*val) {
                    let old = std::mem::replace(val, Val::null());
                    super::refcount::RefCounts::guard_dirty_global(&self.world.ref_counts, slot);
                    super::refcount::counted::track_remove(&self.world.ref_counts, old);
                }
            }
        }
        self.lists().scrub_matching(pred, |list_id| {
            self.world.contents.borrow().vis.is_locs_view(list_id)
        });
        {
            let mut holders = Vec::new();
            let heap = self.heap();
            heap.find_field_holders_matching(pred, true, &mut holders);
            for (owner, field) in holders {
                heap.set(owner, field, Val::null());
            }
        }
        if let Some(tiles) = self.world.tiles.as_deref() {
            tiles.scrub_image_rows_matching(pred);
        }
    }

    fn scrub_proc_refs_matching(&self, pred: impl Fn(Val) -> bool) {
        if let Ok(refs) = self.proc_refs.try_borrow() {
            for weak in refs.iter() {
                if let Some(proc_ref) = weak.upgrade() {
                    if pred(proc_ref.usr.get()) {
                        proc_ref.usr.set(Val::null());
                    }
                    if pred(proc_ref.src.get()) {
                        proc_ref.src.set(Val { tag: 0x22, data: 0 });
                    }
                }
            }
        }
    }

    fn describe_field_holder(&self, owner: u32, field: u32) -> String {
        let field_name = self
            .world
            .strings
            .get(field as usize)
            .map_or("?", String::as_str);
        let class_name = self
            .heap()
            .class_of(owner)
            .and_then(|c| self.class_paths.get(c as usize))
            .map_or("<unknown>", String::as_str);
        let prefix = if crate::engine::tiles::is_tile(owner) {
            "tile"
        } else {
            "obj"
        };
        format!("{prefix}#{owner}({class_name}.{field_name})")
    }

    fn describe_list_owners(&self, list_id: u32) -> String {
        let list_val = Val { tag: 0x28, data: list_id };
        let set = self.world.ref_counts.borrow().holders_for(&[list_val]);
        let mut parts = Vec::new();
        for &owner in set.objects.iter().take(3) {
            let class_name = self
                .heap()
                .class_of(owner)
                .and_then(|c| self.class_paths.get(c as usize))
                .map_or("<unknown>", String::as_str);
            parts.push(format!("{class_name}#{owner}"));
        }
        for &parent in set.lists.iter().take(3) {
            parts.push(format!("list#{parent}"));
        }
        if !set.overflow.is_empty() {
            parts.push("overflow".to_owned());
        }
        if parts.is_empty() {
            let globals = self.world.globals.borrow();
            for (slot, val) in globals.iter().enumerate() {
                if *val == list_val {
                    let name = self.global_name(slot);
                    parts.push(format!("global:{name}"));
                    if parts.len() >= 3 {
                        break;
                    }
                }
            }
        }
        if parts.is_empty() {
            String::new()
        } else {
            format!(",in=[{}]", parts.join(","))
        }
    }

    fn global_name(&self, slot: usize) -> &str {
        self.world
            .global_vars
            .entries
            .iter()
            .find(|&&(_, s, _)| s == slot)
            .and_then(|&(name_id, _, _)| self.world.strings.get(name_id as usize))
            .map_or("<unnamed>", String::as_str)
    }

    fn emit_hard_delete_log(
        &self,
        initial: &[(Val, u32)],
        hits: &[String],
        overflow: bool,
        overflow_tiles: bool,
    ) {
        let counts = self.world.ref_counts.borrow();
        let targets: Vec<String> = initial
            .iter()
            .map(|&(v, before)| {
                let after = counts.stored_count(v);
                let kind = counts.describe_value(v);
                format!("{kind}#{}({before}->{after})", v.data)
            })
            .collect();
        eprintln!(
            "[hard-delete] targets=[{}] overflow={overflow}(tiles={overflow_tiles}) hits=[{}]",
            targets.join(", "),
            hits.join(", ")
        );
    }

    /// Batch deletion for map shrink (`world.maxx`/`maxy`/`maxz`), avoiding
    /// per-turf full-heap scans while scrubbing deleted movables and shrunk tiles.
    fn delete_shrunk_turfs(&self, f: &Frame, turfs: &[u32]) {
        if turfs.is_empty() {
            return;
        }
        let mut dead = Vec::new();
        for &turf in turfs {
            f.world.note_mutation(MapMutation::Deleted(turf));
            let mut pending = vec![turf];
            while let Some(id) = pending.pop() {
                pending.extend_from_slice(f.world.contents.borrow().get(id));
                let is_tile_id = crate::engine::tiles::is_tile(id);
                if let Some(class) = f.heap().class_of(id) {
                    let kind = f.world.class_tags.get(class as usize).copied().unwrap_or(0x20);
                    if !is_tile_id && matches!(kind, 0x08 | 0x09) {
                        self.remove_from_client_screens(f, id);
                    }
                    dead.extend(self.expire_owner_views(id, class, kind));
                }
                dead.extend(self.forget_object(id));
                self.image_loc_deleted(f, id);
                set_loc(f, id, Val::null());
                f.heap().tombstone(id);
                f.world.light_deleted(id);
                if !is_tile_id {
                    dead.push(Val::object(id));
                }
            }
        }
        if !dead.is_empty() {
            self.scrub_deleted_refs(&dead);
        }
    }

    /// Drops the side tables keyed by an object id that is being deleted,
    /// returning any expired `vis_contents`, `vis_locs`, or `contents` views.
    pub(crate) fn forget_object(&self, id: u32) -> smallvec::SmallVec<[Val; 4]> {
        self.appearances.borrow_mut().forget_snapshot(id);
        if matches!(self.heap().kind_of(id), 0x08 | 0x09) && self.world.ref_counts.borrow().object(id) != 0 {
            let mut members = self.world.range_members.borrow_mut();
            if let Some(at) = members.iter().position(|&member| member == id) {
                members.swap_remove(at);
                self.world.ref_counts.borrow_mut().remove(Val::object(id));
            }
        }
        self.forget_animation_target(id);
        self.forget_owned_filters(id);
        if !self.lifecycle.walks.borrow().is_empty() {
            self.lifecycle.walks.borrow_mut().retain(|&mover, walk| mover != id && walk.target != Val::object(id));
        }
        self.world.dir_set.forget_object(id);
        self.forget_wire_image(id);
        self.world.light_deleted(id);
        self.world.ref_counts.borrow_mut().forget_finalizer(id);
        self.world.filters.forget_object(id);
        let mut expired = smallvec::SmallVec::new();
        expired.extend(self.vis_forget(id));
        if let Some(view) = self.contents_view_forget(id) {
            expired.push(view);
        }
        self.regex_store.remove(id);
        self.database_store.forget(id);
        self.builtin_types.borrow_mut().remove(&id);
        self.savefiles.borrow_mut().remove(&id, &self.world.ref_counts);
        expired
    }

    /// Sparse equivalent of `forget_object` + vis/dir_set scrub across a tile
    /// rectangle being replaced. Tile ids never inhabit arena-only stores
    /// (range_members, wire_images, filters proxy owners, regex/db/savefile/builtin),
    /// and lighting for `rect` is already cleared by `light_replace_region`.
    pub(crate) fn forget_tile_rect(&self, rect: crate::engine::level::Rect) {
        self.appearances.borrow_mut().forget_snapshots_in(rect);
        self.forget_animation_targets_in(rect);
        self.forget_owned_filters_in(rect);
        if !self.lifecycle.walks.borrow().is_empty() {
            self.lifecycle.walks.borrow_mut().retain(|&mover, walk| {
                !rect.contains(mover) && !(walk.target.tag == 0x29 && rect.contains(walk.target.data))
            });
        }
        self.world.dir_set.forget_rect(rect);
        self.world.ref_counts.borrow_mut().forget_finalizers_in(rect);
        let vis_ids = self.world.contents.borrow().vis.ids_in(rect);
        for id in vis_ids {
            self.vis_forget(id);
        }
        let view_ids: Vec<u32> = self.world.contents.borrow().atom_view_owners().filter(|&id| rect.contains(id)).collect();
        for id in view_ids {
            self.contents_view_forget(id);
        }
    }

    pub(crate) fn contents_view_forget(&self, id: u32) -> Option<Val> {
        let view = self.world.contents.borrow_mut().forget_view(id)?;
        self.lists().expire_empty_view(view);
        let val = Val { tag: 0x28, data: view };
        super::refcount::counted::track_remove(&self.world.ref_counts, val);
        super::refcount::RefCounts::guard_dirty(&self.world.ref_counts, true, id);
        Some(val)
    }

    pub(crate) fn delete_movable(&self, f: &Frame, id: u32) {
        f.world.note_mutation(MapMutation::Deleted(id));
        let mut pending = vec![id];
        while let Some(id) = pending.pop() {
            pending.extend_from_slice(f.world.contents.borrow().get(id));
            self.forget_object(id);
            self.image_loc_deleted(f, id);
            set_loc(f, id, Val::null());
            f.heap().tombstone(id);
            f.world.light_deleted(id);
        }
    }

    /// Fast bulk deletion for an `/obj` already verified by `MovableSchema::instance_eligible`
    /// to have empty contents, no vis/contents_view, no range_members, no walks, no filters,
    /// and no attached images.
    pub(crate) fn delete_simple_movable_bulk(&self, f: &Frame, id: u32) {
        f.world.note_mutation(MapMutation::Deleted(id));
        self.appearances.borrow_mut().forget_snapshot(id);
        self.forget_animation_target(id);
        self.world.dir_set.forget_object(id);
        self.world.ref_counts.borrow_mut().forget_finalizer(id);
        set_loc(f, id, Val::null());
        f.heap().tombstone(id);
        f.world.light_deleted(id);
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

    #[test]
    fn hard_delete_scrubs_globals_lists_alists_and_object_fields() {
        use super::*;
        crate::runtime::with_test_vm(|vm| {
            let f = vm.standalone_frame(Val::null(), 0);
            let mob = Val::object(vm.heap().alloc(10, &[]));
            let obj = Val::object(vm.heap().alloc(4, &[]));
            let holder = Val::object(vm.heap().alloc(0, &[]));
            let field = vm.alloc_name("target");
            let keep_null = Val { tag: 0x06, data: vm.alloc_name("keep_null") };
            let key_k = Val { tag: 0x06, data: vm.alloc_name("k") };
            let key_keep = Val { tag: 0x06, data: vm.alloc_name("keep") };
            let val_m = Val { tag: 0x06, data: vm.alloc_name("v_m") };
            let val_keep = Val { tag: 0x06, data: vm.alloc_name("ok") };

            // Global holder (slot 0)
            {
                let mut globals = vm.world.globals.borrow_mut();
                if globals.is_empty() { globals.push(Val::null()); }
                globals[0] = mob;
                super::super::refcount::counted::track_add(&vm.world.ref_counts, mob);
            }
            // Object field holder
            vm.heap().set(holder.data, field, mob);

            // Plain list
            let plain = vm.lists().create(vec![mob, key_keep, obj], false);
            // Associative /list with existing null key
            let assoc = vm.lists().create(Vec::new(), false);
            vm.lists().set(assoc, Val::null(), keep_null);
            vm.lists().set(assoc, mob, val_m);
            vm.lists().set(assoc, key_k, obj);
            // Strict /alist
            let alist = vm.lists().create(Vec::new(), true);
            vm.lists().set(alist, mob, val_m);
            vm.lists().set(alist, key_k, obj);
            vm.lists().set(alist, key_keep, val_keep);

            vm.delete_object(&f, mob, 0).unwrap();
            vm.delete_object(&f, obj, 0).unwrap();

            assert_eq!(vm.world.globals.borrow()[0], Val::null());
            assert_eq!(vm.heap().own(holder.data, field), Some(Val::null()));
            assert_eq!(vm.lists().len(plain), 3);
            assert_eq!(vm.lists().positional_items(plain), vec![Val::null(), key_keep, Val::null()]);
            assert_eq!(vm.lists().len(assoc), 3);
            assert_eq!(vm.lists().get(assoc, Val::null()), Some(keep_null));
            assert_eq!(vm.lists().get(assoc, key_k), Some(Val::null()));
            assert_eq!(vm.lists().positional_items(assoc), vec![Val::null(), Val::null(), key_k]);
            assert_eq!(vm.lists().len(alist), 2);
            assert_eq!(vm.lists().get(alist, key_k), Some(Val::null()));
            assert_eq!(vm.lists().get(alist, key_keep), Some(val_keep));
            assert_eq!(vm.world.ref_counts.borrow().object(mob.data), 0);
            assert_eq!(vm.world.ref_counts.borrow().object(obj.data), 0);
        });
    }

    #[test]
    fn hard_delete_scrubs_active_and_sleeping_frames_and_aborts_dead_src() {
        use super::*;
        use crate::bytecode::{AM_DOT, AM_LOCAL, AM_SRC};
        crate::runtime::with_test_vm(|vm| {
            // Case 1: active frame deleting a local alias scrubs local & stack.
            let mut f = vm.standalone_frame(Val::null(), 0);
            let victim = Val::object(vm.heap().alloc(10, &[]));
            f.locals = vec![victim, victim];
            f.dot = victim;
            f.set_cache(victim);
            // Push local[0], Del (0x0c), Push local[1], Ret (0x12)
            let words = [0x33, AM_LOCAL, 0, 0x0c, 0x33, AM_LOCAL, 1, 0x12];
            let mut stack = vec![victim];
            let out = vm.exec(&words, &mut f, 0, &mut stack, 0).unwrap();
            assert!(matches!(out, Outcome::Done(v) if v == Val::null()));
            assert_eq!(f.locals, vec![Val::null(), Val::null()]);
            assert_eq!(f.dot, Val::null());
            assert_eq!(f.cache.get(), Val::null());
            assert_eq!(stack, vec![Val::null()]);

            // Case 2: deleting `src` mid-proc aborts before subsequent statements run.
            let self_mob = Val::object(vm.heap().alloc(10, &[]));
            let mut f2 = vm.standalone_frame(self_mob, 0);
            // Push src, Del (0x0c), PushInt 99, SetVar dot, End (0x00)
            let words2 = [0x33, AM_SRC, 0x0c, 0x50, 99, 0x34, AM_DOT, 0x00];
            let mut stack2 = Vec::new();
            let out2 = vm.exec(&words2, &mut f2, 0, &mut stack2, 0).unwrap();
            assert!(matches!(out2, Outcome::Done(v) if v == Val::null()));
            assert_eq!(f2.dot, Val::null());

            // Case 3: sleeping continuation in pending gets locals/stack/PushConst
            // scrubbed while keeping f.src intact for resume-time abort.
            let target = Val::object(vm.heap().alloc(4, &[]));
            let mut sleeper = vm.standalone_frame(target, 0);
            sleeper.locals = vec![target];
            sleeper.args = std::rc::Rc::new(vec![target]);
            vm.pending.borrow_mut().push(TaskState {
                frames: vec![Cont {
                    code: CodeRef::Owned(std::rc::Rc::from([0x00u32])),
                    pc: 0,
                    stack: vec![target],
                    f: sleeper,
                    proc: 0,
                    action: ResumeAction::PushConst(target),
                    hook: None,
                    stat_cycle: None,
                }],
                wake: 10,
                winget: None,
                prompt: Some(PromptWait { id: 1, choices: vec![target] }),
            });
            let caller = vm.standalone_frame(Val::null(), 0);
            vm.delete_object(&caller, target, 0).unwrap();
            let q = vm.pending.borrow();
            let task = q.iter().next().unwrap();
            assert_eq!(task.frames[0].f.locals, vec![Val::null()]);
            assert_eq!(*task.frames[0].f.args, vec![Val::null()]);
            assert_eq!(task.frames[0].stack, vec![Val::null()]);
            assert!(matches!(task.frames[0].action, ResumeAction::PushConst(v) if v == Val::null()));
            assert_eq!(task.prompt.as_ref().unwrap().choices, vec![Val::null()]);
            // f.src stays set to target so resume_chain_return aborts it on wake.
            assert_eq!(task.frames[0].f.src, target);
        });
    }

    #[test]
    fn hard_delete_expires_owner_views_and_removes_from_client_screen() {
        use super::*;
        crate::runtime::with_test_vm(|vm| {
            let mut f = vm.standalone_frame(Val::null(), 0);
            let mob = Val::object(vm.heap().alloc(10, &[]));
            let holder = Val::object(vm.heap().alloc(4, &[]));
            let img = Val::object(vm.heap().alloc(7, &[]));
            vm.heap().set(img.data, vm.world.loc_id_spatial, mob);

            // Connected client with `mob` on its `screen`
            let client = Val::object(vm.heap().alloc(BUILTIN_CLIENT_CLASS, &[]));
            vm.vm_clients.borrow_mut().push(client.data);
            vm.init_client_builtin_fields(client);
            let screen = vm.field_by_name(client, "screen").unwrap();
            vm.lists().append(screen.data, &[mob], &[]);
            assert_eq!(vm.lists().len(screen.data), 1);

            // Realize vars, contents, overlays, underlays, verbs, filters, vis_contents, vis_locs
            f.set_cache(mob);
            let v_vars = vm.read_var(&f, &Var::Field(vm.world.vars_id)).unwrap();
            let v_contents = vm.read_var(&f, &Var::Field(vm.world.contents_id)).unwrap();
            let ids = vm.special_list_ids();
            vm.ensure_overlay_list(&f, &Var::Field(ids[0]));
            vm.ensure_overlay_list(&f, &Var::Field(ids[1]));
            vm.ensure_overlay_list(&f, &Var::Field(ids[2]));
            vm.ensure_overlay_list(&f, &Var::Field(ids[3]));
            let v_over = vm.heap().own(mob.data, ids[0]).unwrap();
            let v_under = vm.heap().own(mob.data, ids[1]).unwrap();
            let v_verbs = vm.heap().own(mob.data, ids[2]).unwrap();
            let v_filters = vm.heap().own(mob.data, ids[3]).unwrap();
            let vis_c = vm.alloc_name("vis_contents");
            let vis_l = vm.alloc_name("vis_locs");
            vm.ensure_vis_field(&f, vis_c);
            vm.ensure_vis_field(&f, vis_l);
            let v_visc = vm.heap().own(mob.data, vis_c).unwrap();
            let v_visl = vm.heap().own(mob.data, vis_l).unwrap();
            vm.vis_add_value(vm.heap().own(holder.data, vis_c).unwrap_or_else(|| {
                f.set_cache(holder);
                vm.ensure_vis_field(&f, vis_c);
                vm.heap().own(holder.data, vis_c).unwrap()
            }), mob);

            let views = [v_vars, v_contents, v_over, v_under, v_verbs, v_visc, v_visl, v_filters];
            let view_list = vm.lists().create(views.to_vec(), false);

            vm.delete_object(&f, mob, 0).unwrap();

            // Client screen shrinks without a null hole; image.loc becomes null.
            assert_eq!(vm.lists().len(screen.data), 0);
            assert_eq!(vm.heap().own(img.data, vm.world.loc_id_spatial), Some(Val::null()));
            assert!(vm.heap().exists(img.data));

            // All 7 owner-bound views are dead & nulled; filters (index 7) stays alive!
            let after = vm.lists().positional_items(view_list);
            for (i, item) in after[..7].iter().enumerate() {
                assert_eq!(*item, Val::null(), "view index {i} should be nulled");
                assert!(vm.lists().is_dead(views[i].data), "view index {i} should be dead");
            }
            assert_eq!(after[7], v_filters);
            assert!(!vm.lists().is_dead(v_filters.data));
        });
    }

    #[test]
    fn tombstoned_handle_cold_fallback_matches_null_error_texts() {
        use super::*;
        crate::runtime::with_test_vm(|vm| {
            let mut f = vm.standalone_frame(Val::null(), 0);
            let dead = Val::object(vm.heap().alloc(10, &[]));
            vm.heap().tombstone(dead.data);
            let name_id = vm.alloc_name("name");
            let ping_id = vm.alloc_name("ping");

            f.set_cache(dead);
            assert_eq!(vm.read_var(&f, &Var::Field(name_id)), Err("Cannot read null.name".into()));
            assert_eq!(vm.assign(&mut f, Var::Field(name_id), Val::num(1.0), 0), Err("Cannot modify null.name.".into()));
            assert_eq!(
                vm.invoke(Var::DynamicProc(ping_id), CallArgs::from_slice(&[]), &f, 0, None, Some(dead)),
                Err("Cannot execute null.ping().".into())
            );
            assert_eq!(vm.dispatch_classes(dead), None);
            assert_eq!(vm.missing_call_selector(&f, dead), "Cannot execute null.().");
            // ListGet (0x7b) on null or dead handle: "bad index" for string key,
            // "cannot read from list" for numeric key.
            let mut stack = vec![Val::null(), Val { tag: 0x06, data: name_id }];
            assert_eq!(vm.exec(&[0x7b, 0x00], &mut f, 0, &mut stack, 0).err(), Some("bad index".into()));
            let mut stack = vec![Val::null(), Val::num(1.0)];
            assert_eq!(vm.exec(&[0x7b, 0x00], &mut f, 0, &mut stack, 0).err(), Some("cannot read from list".into()));
            let mut stack = vec![dead, Val { tag: 0x06, data: name_id }];
            assert_eq!(vm.exec(&[0x7b, 0x00], &mut f, 0, &mut stack, 0).err(), Some("bad index".into()));
        });
    }

    #[test]
    fn delete_list_client_area_and_turf_match_stock_semantics() {
        use super::*;
        crate::runtime::with_test_vm(|vm| {
            let mut f = vm.standalone_frame(Val::null(), 0);
            // 1. del(ordinary_list) scrubs references in globals and locals.
            let lst = Val { tag: 0x28, data: vm.lists().create(vec![Val::num(1.0)], false) };
            {
                let mut globals = vm.world.globals.borrow_mut();
                if globals.is_empty() { globals.push(Val::null()); }
                globals[0] = lst;
                super::super::refcount::counted::track_add(&vm.world.ref_counts, lst);
            }
            let mut stack = vec![lst];
            f.locals = vec![lst];
            let _ = vm.exec(&[0x0c, 0x00], &mut f, 0, &mut stack, 0).unwrap();
            assert_eq!(vm.world.globals.borrow()[0], Val::null());
            assert_eq!(f.locals[0], Val::null());
            assert!(vm.lists().is_dead(lst.data));

            // 2. client_gone scrubs references to the disconnected client.
            let client = Val::object(vm.heap().alloc(BUILTIN_CLIENT_CLASS, &[]));
            vm.vm_clients.borrow_mut().push(client.data);
            vm.init_client_builtin_fields(client);
            {
                let mut globals = vm.world.globals.borrow_mut();
                globals[0] = client;
                super::super::refcount::counted::track_add(&vm.world.ref_counts, client);
            }
            vm.client_gone(client.data);
            assert_eq!(vm.world.globals.borrow()[0], Val::null());
            assert!(!vm.heap().exists(client.data));

            // 3. delete_area detaches turfs and scrubs global references.
            let area = Val::object(vm.heap().alloc(6, &[]));
            let turf = Val::object(vm.heap().alloc(5, &[]));
            vm.world.grid.borrow_mut().positions.insert(turf.data, (1, 1, 1));
            vm.world.grid.borrow_mut().positions.insert(area.data, (1, 1, 1));
            set_loc(&f, turf.data, area);
            {
                let mut globals = vm.world.globals.borrow_mut();
                globals[0] = area;
                super::super::refcount::counted::track_add(&vm.world.ref_counts, area);
            }
            vm.delete_object(&f, area, 0).unwrap();
            assert!(!vm.heap().exists(area.data));
            assert_eq!(vm.world.globals.borrow()[0], Val::null());
            assert!(vm.heap().exists(turf.data));
            assert_eq!(vm.heap().loc_of(turf.data), None);

            // 4. delete_turf replaces in-place with world.default_turf and keeps movables.
            let mover = Val::object(vm.heap().alloc(4, &[]));
            set_loc(&f, mover.data, turf);
            {
                let mut globals = vm.world.globals.borrow_mut();
                globals[0] = turf;
                super::super::refcount::counted::track_add(&vm.world.ref_counts, turf);
            }
            vm.delete_object(&f, turf, 0).unwrap();
            assert_eq!(vm.heap().class_of(turf.data), Some(vm.world.default_turf));
            assert_eq!(vm.world.globals.borrow()[0], turf);
            assert!(vm.heap().exists(mover.data));
            assert_eq!(vm.heap().loc_of(mover.data), Some(turf.data));
        });
    }

    #[test]
    fn direct_datum_del_and_sole_reference_del_boundary_match_stock() {
        use super::*;
        crate::runtime::with_test_vm(|vm| {
            let f = vm.standalone_frame(Val::null(), 0);
            // Direct d.Del() on a plain /datum with no override destroys it and scrubs globals.
            let d = Val::object(vm.heap().alloc(0, &[]));
            {
                let mut globals = vm.world.globals.borrow_mut();
                if globals.is_empty() { globals.push(Val::null()); }
                globals[0] = d;
                super::super::refcount::counted::track_add(&vm.world.ref_counts, d);
            }
            let del_id = vm.alloc_name("Del");
            assert_eq!(
                vm.invoke(Var::DynamicProc(del_id), CallArgs::from_slice(&[]), &f, 0, None, Some(d)),
                Ok(Val::null())
            );
            assert!(!vm.heap().exists(d.data));
            assert_eq!(vm.world.globals.borrow()[0], Val::null());

            // Sole-reference del(x) biases refcount via soft_dels so an override omitting ..()
            // is not re-dispatched automatically, while an aliased del(x) leaves it unbiased.
            let sole = Val::object(vm.heap().alloc(0, &[]));
            vm.prepare_datum_del(&f, sole);
            assert!(vm.refcount(&f, &[], sole) >= 0x7000_0000);
            vm.finish_delete(&f, sole, 0).unwrap();
            assert!(!vm.heap().exists(sole.data));

            let aliased = Val::object(vm.heap().alloc(0, &[]));
            {
                let mut globals = vm.world.globals.borrow_mut();
                globals[0] = aliased;
                super::super::refcount::counted::track_add(&vm.world.ref_counts, aliased);
            }
            vm.prepare_datum_del(&f, aliased);
            assert_eq!(vm.refcount(&f, &[], aliased), 1);
            vm.finish_delete(&f, aliased, 0).unwrap();
            assert_eq!(vm.world.globals.borrow()[0], Val::null());
        });
    }

    #[test]
    fn hard_delete_scrubs_indexed_and_overflowed_holders_across_all_containers() {
        use super::*;
        crate::runtime::with_test_vm(|vm| {
            let f = vm.standalone_frame(Val::null(), 0);
            let field = vm.alloc_name("held");

            // 1. Exact reverse-indexed path: object var, positional list, assoc list, alist.
            let target = Val::object(vm.heap().alloc(0, &[]));
            let holder_obj = vm.heap().alloc(0, &[]);
            vm.heap().set(holder_obj, field, target);
            let pos_list = vm.lists().create(vec![target, Val::num(1.0)], false);
            let assoc_list = vm.lists().create(vec![], false);
            vm.lists().set(assoc_list, target, Val::num(42.0));
            let val_list = vm.lists().create(vec![], false);
            vm.lists().set(val_list, Val::num(7.0), target);
            let alist_k = vm.lists().create(vec![], true);
            vm.lists().set(alist_k, target, Val::num(9.0));
            let alist_v = vm.lists().create(vec![], true);
            vm.lists().set(alist_v, Val::num(8.0), target);

            let set = vm.world.ref_counts.borrow().holders_for(&[target]);
            assert!(set.overflow.is_empty());
            assert_eq!(set.objects, vec![holder_obj]);
            assert_eq!(set.lists.len(), 5);

            vm.delete_object(&f, target, 0).unwrap();
            assert_eq!(vm.heap().get(holder_obj, field), Some(Val::null()));
            assert_eq!(vm.lists().items(pos_list), vec![Val::null(), Val::num(1.0)]);
            assert!(vm.lists().get(assoc_list, target).is_none());
            assert_eq!(vm.lists().get(val_list, Val::num(7.0)), Some(Val::null()));
            assert!(vm.lists().get(alist_k, target).is_none());
            assert_eq!(vm.lists().get(alist_v, Val::num(8.0)), Some(Val::null()));
            assert_eq!(vm.world.ref_counts.borrow().stored_count(target), 0);

            // 2. Overflow path (>128 distinct live holders) without any tile holders.
            let popular = Val::object(vm.heap().alloc(0, &[]));
            let mut owners = Vec::new();
            for _ in 0..130 {
                let o = vm.heap().alloc(0, &[]);
                vm.heap().set(o, field, popular);
                owners.push(o);
            }
            let set = vm.world.ref_counts.borrow().holders_for(&[popular]);
            assert_eq!(set.overflow.as_slice(), &[popular]);
            assert!(!set.overflow_tiles);

            vm.delete_object(&f, popular, 0).unwrap();
            for o in owners {
                assert_eq!(vm.heap().get(o, field), Some(Val::null()));
            }
            assert_eq!(vm.world.ref_counts.borrow().stored_count(popular), 0);
        });
    }

    #[test]
    fn client_screen_images_eye_mob_statobj_and_disconnect_scrub_cleanly() {
        use super::*;
        crate::runtime::with_test_vm(|vm| {
            let f = vm.standalone_frame(Val::null(), 0);
            let field = vm.alloc_name("held");
            let loc_id = vm.alloc_name("loc");
            let client = Val::object(vm.heap().alloc(BUILTIN_CLIENT_CLASS, &[]));
            vm.vm_clients.borrow_mut().push(client.data);
            vm.init_client_builtin_fields(client);

            let screen_id = vm.field_by_name(client, "screen").expect("client.screen").data;
            let images_id = vm.field_by_name(client, "images").expect("client.images").data;
            let movable = Val::object(vm.heap().alloc(4, &[]));
            let datum = Val::object(vm.heap().alloc(0, &[]));
            let mob = Val::object(vm.heap().alloc(4, &[]));
            let img = Val::object(vm.heap().alloc(0, &[(loc_id, movable)]));
            let holder_obj = vm.heap().alloc(0, &[]);
            let holder_list = vm.lists().create(vec![client], false);

            vm.lists().append(screen_id, &[movable, datum], &[]);
            vm.lists().append(images_id, &[img], &[]);
            vm.set_field_by_name(client, "mob", mob);
            vm.set_field_by_name(client, "eye", mob);
            vm.set_field_by_name(client, "statobj", mob);
            vm.set_field_by_name(mob, "client", client);
            vm.heap().set(holder_obj, field, client);
            {
                let mut globals = vm.world.globals.borrow_mut();
                if globals.is_empty() { globals.push(Val::null()); }
                globals[0] = client;
                super::super::refcount::counted::track_add(&vm.world.ref_counts, client);
            }

            // Deleting a movable removes it from client.screen and scrubs image.loc.
            vm.delete_object(&f, movable, 0).unwrap();
            assert_eq!(vm.lists().items(screen_id), vec![datum]);
            assert_eq!(vm.heap().own(img.data, loc_id), Some(Val::null()));

            // Deleting a non-movable datum in client.screen scrubs its slot to null.
            vm.delete_object(&f, datum, 0).unwrap();
            assert_eq!(vm.lists().items(screen_id), vec![Val::null()]);

            // Deleting client's mob nulls client.mob, client.eye, and client.statobj.
            vm.delete_object(&f, mob, 0).unwrap();
            assert_eq!(vm.field_by_name(client, "mob"), Some(Val::null()));
            assert_eq!(vm.field_by_name(client, "eye"), Some(Val::null()));
            assert_eq!(vm.field_by_name(client, "statobj"), Some(Val::null()));

            // Disconnecting the client scrubs all surviving references to it.
            vm.client_gone(client.data);
            assert!(!vm.heap().exists(client.data));
            assert_eq!(vm.world.globals.borrow()[0], Val::null());
            assert_eq!(vm.heap().get(holder_obj, field), Some(Val::null()));
            assert_eq!(vm.lists().items(holder_list), vec![Val::null()]);
        });
    }

    #[test]
    fn untracked_shrunk_tile_scrub_clears_image_loc_lists_globals_and_pending() {
        use super::*;
        crate::runtime::with_test_vm(|vm| {
            let loc_id = vm.alloc_name("loc");
            let field = vm.alloc_name("held");
            let shrunk = Val::object(tile_id(15, 15, 2));
            let kept = Val::object(tile_id(3, 3, 1));

            let img = vm.heap().alloc(0, &[(loc_id, shrunk)]);
            let holder = vm.heap().alloc(0, &[(field, shrunk)]);
            let keep_holder = vm.heap().alloc(0, &[(field, kept)]);
            let lst = vm.lists().create(vec![shrunk, kept], false);
            let al = vm.lists().create(vec![], true);
            vm.lists().set(al, shrunk, Val::num(1.0));
            vm.lists().set(al, Val::num(2.0), shrunk);
            vm.lists().set(al, kept, kept);
            {
                let mut globals = vm.world.globals.borrow_mut();
                if globals.is_empty() { globals.push(Val::null()); }
                globals[0] = shrunk;
            }
            let mut parked = vm.standalone_frame(Val::null(), 0);
            parked.locals = vec![shrunk, kept];
            vm.pending.borrow_mut().push(TaskState {
                frames: vec![Cont {
                    code: CodeRef::Owned(std::rc::Rc::from([0x00u32])),
                    pc: 0,
                    stack: vec![shrunk],
                    f: parked,
                    proc: 0,
                    action: ResumeAction::PushConst(shrunk),
                    hook: None,
                    stat_cycle: None,
                }],
                wake: 0,
                winget: None,
                prompt: None,
            });

            let keep = (10, 10, 1);
            vm.scrub_untracked_refs(|v| is_tile_outside(v, keep));

            assert_eq!(vm.heap().own(img, loc_id), Some(Val::null()));
            assert_eq!(vm.heap().own(holder, field), Some(Val::null()));
            assert_eq!(vm.heap().own(keep_holder, field), Some(kept));
            assert_eq!(vm.world.globals.borrow()[0], Val::null());
            assert_eq!(vm.lists().items(lst), vec![Val::null(), kept]);
            assert!(vm.lists().get(al, shrunk).is_none());
            assert_eq!(vm.lists().get(al, Val::num(2.0)), Some(Val::null()));
            assert_eq!(vm.lists().get(al, kept), Some(kept));
            let task = vm.pending.borrow_mut().pop_due(0).expect("parked task");
            assert_eq!(task.frames[0].f.locals, vec![Val::null(), kept]);
            assert_eq!(task.frames[0].stack, vec![Val::null()]);
            assert!(matches!(task.frames[0].action, ResumeAction::PushConst(v) if v == Val::null()));
        });
    }

    #[test]
    fn delete_area_with_contents_view_releases_without_underflow() {
        use super::*;
        crate::runtime::with_test_vm(|vm| {
            let before_underflows = super::super::refcount::underflows();
            let area_class = vm
                .world
                .class_tags
                .iter()
                .position(|&tag| tag == 0x0b)
                .expect("area class") as u32;
            let area_id = vm.heap().alloc(area_class, &[]);
            let area = Val::object(area_id);
            let f = vm.standalone_frame(area, 0);

            // Reading area.contents creates the area's live contents view with refcount 1 (unpinned).
            let view = super::super::state::atom_contents(&f, area_id, 0x0b);
            assert_eq!(view.tag, 0x28);
            assert_eq!(vm.world.ref_counts.borrow().list(view.data), 1);
            assert!(!vm.world.ref_counts.borrow().is_pinned(view.data));

            // Keep a stored alias in a list to verify hard-delete scrubs it without underflow.
            let holder_list = vm.lists().create(vec![view], false);
            assert_eq!(vm.world.ref_counts.borrow().list(view.data), 2);

            vm.delete_object(&f, area, 0).unwrap();
            assert!(vm.lists().is_dead(view.data));
            assert_eq!(vm.world.ref_counts.borrow().list(view.data), 0);
            assert_eq!(vm.lists().items(holder_list), vec![Val::null()]);
            assert_eq!(super::super::refcount::underflows(), before_underflows);
        });
    }
}
