//! Validate a caller's initialized batch against the immutable worker output and the
//! latest successful placement. Only publish after reading every candidate.
use super::*;
use crate::engine::level::{bridge, reciprocal};
use crate::runtime::Vm;

fn simple_open(path: &str) -> bool {
    (bridge::reviewed(path) && !bridge::mineral(path)) || matches!(path,
        "/turf/open/lava/smooth/lava_land_surface/planetary" |
        "/turf/open/lava/plasma/planetary" | "/turf/open/misc/ice")
}

struct AirCheck<'a, 'vm> {
    vm: &'a Vm<'vm>,
    tiles: &'a TileMap,
    installed: &'a Installed,
    data: &'a emit::LevelData,
    masks: &'a [u8],
    gas_indices: &'a [u8],
    gas_strings: &'a [String],
    classes: Vec<bool>,
    gas: HashMap<(u32,u32), bool>,
    endpoints: HashMap<u32, Option<Val>>,
}

impl AirCheck<'_, '_> {
    fn endpoint(&mut self, id: u32) -> Option<Val> {
        if let Some(&gas) = self.endpoints.get(&id) { return gas }
        let gas = self.check_endpoint(id);
        self.endpoints.insert(id, gas);
        gas
    }

    fn check_endpoint(&mut self, id: u32) -> Option<Val> {
        let i = self.installed.current(self.tiles, self.data, id)?;
        let cell = self.data.cells[i];
        if cell.flags & 1 != 0 || !self.classes[usize::from(cell.class)]
            || !self.vm.world.contents.borrow().get(id).is_empty() { return None }
        let field = |s| self.vm.field_by_name(Val::object(id), s);
        if field("flags_1")?.as_f32() as u32 & 32 == 0
            || field("density").is_some_and(|v| v.truthy())
            || field("blocks_air").is_some_and(|v| v.truthy())
            || !field("planetary_atmos")?.truthy()
            || !matches!(field("can_atmos_pass")?.as_f32(), 1. | -1.)
            || field("_listen_lookup").is_some_and(|v| v.truthy())
            || field("atmos_supeconductivity").is_some_and(|v| v.truthy()) { return None }
        let list = field("atmos_adjacent_turfs").unwrap_or_else(Val::null);
        if list.tag != 0 && (list.tag != 0x28 || !self.vm.lists().is_live(list.data)
            || self.vm.lists().is_alist(list.data)) { return None }
        let gas = field("initial_gas_mix")?;
        let air = field("air")?;
        let row = self.gas_indices.get(i*2..i*2+2)?;
        let index = usize::from(u16::from_le_bytes([row[0],row[1]])).checked_sub(1)?;
        if gas.tag != 6 || air.tag != 0x29 || self.gas_strings.get(index)? != &self.vm.string_of(gas.data) { return None }
        self.gas.entry((gas.data, air.data)).or_insert_with(|| bridge::shared_air(self.vm, gas, air))
            .then_some(air)
    }

    fn neighbours(&mut self, id: u32) -> Option<Vec<u32>> {
        let gas = self.endpoint(id)?;
        let (x,y,z) = tile_xyz(id);
        let r = self.installed.rect;
        // DM owns the full boundary recalculation, including outside occupants.
        if x == r.x || y == r.y || x + 1 == r.x + r.w || y + 1 == r.y + r.h { return None }
        let i = self.installed.offset(id)?;
        let mut adjacent = Vec::new();
        for (dir, (nx,ny)) in [(x,y+1),(x,y-1),(x+1,y),(x-1,y)].into_iter().enumerate() {
            let other = tile_id(nx,ny,z);
            let j = self.installed.current(self.tiles, self.data, other)?;
            let class = self.data.classes[usize::from(self.data.cells[j].class)];
            if self.masks[i] & (1 << dir) == 0 {
                if !self.vm.class_paths[class as usize].starts_with("/turf/closed/")
                    || self.vm.field_by_name(Val::object(other), "density").is_none_or(|v| !v.truthy()) {
                    return None
                }
                continue
            }
            if !reciprocal(self.masks[i], self.masks[j], dir) || self.endpoint(other) != Some(gas) { return None }
            adjacent.push(other);
        }
        if let Some(list) = self.vm.field_by_name(Val::object(id), "atmos_adjacent_turfs").filter(|v| v.tag == 0x28)
            && self.vm.lists().items(list.data).iter().any(|v| v.tag != 0x29 || !adjacent.contains(&v.data)) {
            return None
        }
        Some(adjacent)
    }
}

pub(crate) fn finish_air(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let job = job(cx, args[0])?;
    let level = usize::from(word(args[1], "level")?).checked_sub(1).ok_or("levels start at one")?;
    let origin = (word(args[2], "z")?, word(args[3], "x")?, word(args[4], "y")?);
    let inputs = api::list_items(cx, args[5])?;
    let vm = cx.vm;
    vm.engine.jobs.with_output(job, |out: &Output| {
        let level = out.levels.get(level).ok_or("missing level")?;
        let guard = level.installed.borrow();
        let c = guard.as_ref().ok_or("level has not been committed")?;
        let tiles = vm.world.tiles.as_deref().ok_or("air requires tiles")?;
        if origin != (c.rect.z, c.rect.x, c.rect.y) { return Err("different commit origin".into()) }
        if bridge::stacked(vm, c.rect.z) { return Ok(BridgeOut::Value(api::make_list(cx,&inputs))) }
        let data = &level.level.data;
        let masks = &data.columns.iter().find(|c| c.name == "atmos_adjacent_turfs").ok_or("missing masks")?.bytes;
        let open = vm.text_to_path("/turf/open");
        let open_proc = vm.class_method(open.data as usize, "can_atmos_pass");
        let classes = data.classes.iter().map(|&id| simple_open(&vm.class_paths[id as usize])
            && vm.class_method(id as usize, "can_atmos_pass") == open_proc).collect();
        let gas_indices = &data.columns.iter().find(|c| c.name == "air").ok_or("missing gas indices")?.bytes;
        let mut check = AirCheck { vm, tiles, installed: c, data, masks, classes, gas_indices,
            gas_strings: &level.level.gas_strings, gas: HashMap::new(), endpoints: HashMap::new() };
        let mut rejected = Vec::new();
        let mut edges: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        for value in inputs {
            if value.tag != 0x29 { return Err("expected a list of turfs".into()) }
            let id = value.data;
            let Some(neighbours) = check.neighbours(id) else { rejected.push(value); continue };
            for other in neighbours {
                for (a,b) in [(id,other),(other,id)] {
                    let targets = edges.entry(a).or_default();
                    if !targets.contains(&b) { targets.push(b); }
                }
            }
        }
        publish(vm, edges);
        Ok(BridgeOut::Value(api::make_list(cx, &rejected)))
    })?
}

pub(crate) fn publish(vm: &Vm, edges: BTreeMap<u32, Vec<u32>>) {
    let field = vm.alloc_string("atmos_adjacent_turfs".into());
    for (id, additions) in edges {
        // Mutate a privately owned list in place. Shared lists need a copy
        // so writing one endpoint cannot alter a third turf's neighbours.
        let private = vm
            .heap()
            .own(id, field)
            .filter(|v| v.tag == 0x28 && vm.world.ref_counts.borrow().list(v.data) == 1);
        if let Some(list) = private {
            for other in additions {
                vm.lists().set(list.data, Val::object(other), Val::num(1.));
            }
            continue;
        }
        // Copy the old entries to retain unrelated neighbours, even if DM
        // supplied a list shared by two turfs. Heap writes own the new list.
        let old = vm.heap().get(id, field);
        let lists = vm.lists();
        let list = old
            .filter(|v| v.tag == 0x28)
            .map_or_else(|| lists.create(vec![], false), |v| lists.copy(v.data, None));
        for other in additions {
            lists.set(list, Val::object(other), Val::num(1.));
        }
        vm.heap().set(
            id,
            field,
            Val {
                tag: 0x28,
                data: list,
            },
        );
    }
}
