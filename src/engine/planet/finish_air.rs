//! Validate a caller's initialized batch against the immutable worker output and the
//! latest successful placement. Only publish after reading every candidate.
use super::*;
use crate::engine::level::stack::{Plane, traversable_planes};
use crate::engine::level::vertical::{self, Vertical};
use crate::engine::level::{bridge, reciprocal};
use crate::runtime::Vm;

const SHAFT: &str = "/turf/open/openspace/planet_stack";

fn simple_open(path: &str) -> bool {
    (bridge::reviewed(path) && !bridge::mineral(path))
        || matches!(
            path,
            SHAFT
                | "/turf/open/lava/smooth/lava_land_surface/planetary"
                | "/turf/open/lava/plasma/planetary"
                | "/turf/open/misc/ice"
                | "/turf/open/water/beach/planet"
                | "/turf/open/water/beach/deep/planet"
        )
}

// Only the upper turf can open this boundary. An unrecognized aperture must
// be handled by SSair even when the worker selected the same coordinates.
fn vertical_edge(upper: &str, here: Val, linked: Option<Val>) -> Option<bool> {
    if upper == SHAFT {
        return (linked == Some(here)).then_some(true);
    }
    if upper.starts_with("/turf/open/openspace")
        || upper == "/turf/open/space"
        || upper.starts_with("/turf/open/space/")
    {
        return None;
    }
    Some(false)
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
    planes: Vec<Option<Val>>,
    gas: HashMap<(u32, u32), bool>,
    endpoints: HashMap<u32, Option<Val>>,
    adjacency_signal: Val,
}

impl<'a, 'vm> AirCheck<'a, 'vm> {
    fn new(
        vm: &'a Vm<'vm>,
        tiles: &'a TileMap,
        installed: &'a Installed,
        level: &'a LevelOutput,
    ) -> Result<Self, String> {
        let data = &level.level.data;
        let column = |name| {
            data.columns
                .iter()
                .find(|c| c.name == name)
                .map(|c| c.bytes.as_slice())
                .ok_or("missing planet column")
        };
        let open = vm.text_to_path("/turf/open");
        let open_proc = vm.class_method(open.data as usize, "can_atmos_pass");
        let shaft = vm.text_to_path("/turf/open/openspace");
        let classes = data
            .classes
            .iter()
            .map(|&id| {
                let path = vm.class_paths[id as usize].as_str();
                let vertical = tiles.vertical.get(id);
                let aperture = vertical.map_or(path == SHAFT, |v| v == Vertical::Open);
                let base = if aperture { shaft } else { open };
                (simple_open(path) || aperture)
                    && base.tag == 0x0a
                    && vm.class_method(id as usize, "can_atmos_pass") == open_proc
                    && ["zAirIn", "zAirOut"].iter().all(|name| {
                        vm.class_method(id as usize, name)
                            == vm.class_method(base.data as usize, name)
                    })
            })
            .collect();
        Ok(Self {
            vm,
            tiles,
            installed,
            data,
            planes: data
                .classes
                .iter()
                .map(|&class| {
                    installed
                        .plane?
                        .shifted(vm, bridge::class_field(vm, class, "plane")?)
                })
                .collect(),
            masks: column("atmos_adjacent_turfs")?,
            classes,
            gas_indices: column("air")?,
            gas_strings: &level.level.gas_strings,
            gas: HashMap::new(),
            endpoints: HashMap::new(),
            adjacency_signal: Val {
                tag: 6,
                data: vm.alloc_name("turf_calculated_adjacent_atmos"),
            },
        })
    }

    fn endpoint(&mut self, id: u32) -> Option<Val> {
        if let Some(&gas) = self.endpoints.get(&id) {
            return gas;
        }
        let gas = self.check_endpoint(id);
        self.endpoints.insert(id, gas);
        gas
    }

    fn check_endpoint(&mut self, id: u32) -> Option<Val> {
        let i = self.installed.current(self.tiles, self.data, id)?;
        let cell = self.data.cells[i];
        if cell.flags & 1 != 0
            || !self.classes[usize::from(cell.class)]
            || !self.vm.world.contents.borrow().get(id).is_empty()
        {
            return None;
        }
        let field = |s| self.vm.field_by_name(Val::object(id), s);
        if field("flags_1")?.as_f32() as u32 & 32 == 0
            || field("density").is_some_and(|v| v.truthy())
            || field("blocks_air").is_some_and(|v| v.truthy())
            || field("requires_activation").is_some_and(|v| v.truthy())
            || !field("planetary_atmos")?.truthy()
            || !matches!(field("can_atmos_pass")?.as_f32(), 1. | -1.)
            || field("_listen_lookup").is_some_and(|v| {
                v.truthy()
                    && (v.tag != 0x28
                        || self
                            .vm
                            .lists()
                            .get(v.data, self.adjacency_signal)
                            .is_some_and(|listeners| listeners.truthy()))
            })
            || field("atmos_supeconductivity").is_some_and(|v| v.truthy())
        {
            return None;
        }
        if field("plane") != Some(self.planes[usize::from(cell.class)]?) {
            return None;
        }
        let list = field("atmos_adjacent_turfs").unwrap_or_else(Val::null);
        if list.tag != 0
            && (list.tag != 0x28
                || !self.vm.lists().is_live(list.data)
                || self.vm.lists().is_alist(list.data))
        {
            return None;
        }
        let gas = field("initial_gas_mix")?;
        let air = field("air")?;
        let row = self.gas_indices.get(i * 2..i * 2 + 2)?;
        let index = usize::from(u16::from_le_bytes([row[0], row[1]])).checked_sub(1)?;
        if gas.tag != 6
            || air.tag != 0x29
            || self.gas_strings.get(index)? != &self.vm.string_of(gas.data)
        {
            return None;
        }
        self.gas
            .entry((gas.data, air.data))
            .or_insert_with(|| bridge::shared_air(self.vm, gas, air))
            .then_some(air)
    }

    fn neighbours(&mut self, id: u32, portals: &HashMap<(u32, u32), Val>) -> Option<Vec<u32>> {
        let gas = self.endpoint(id)?;
        let (x, y, z) = tile_xyz(id);
        let r = self.installed.rect;
        // DM owns the full boundary recalculation, including outside occupants.
        if x == r.x || y == r.y || x + 1 == r.x + r.w || y + 1 == r.y + r.h {
            return None;
        }
        let i = self.installed.offset(id)?;
        let mut adjacent = Vec::new();
        for (dir, (nx, ny)) in [(x, y + 1), (x, y - 1), (x + 1, y), (x - 1, y)]
            .into_iter()
            .enumerate()
        {
            let other = tile_id(nx, ny, z);
            let j = self.installed.current(self.tiles, self.data, other)?;
            let class = self.data.classes[usize::from(self.data.cells[j].class)];
            if self.masks[i] & (1 << dir) == 0 {
                if !self.vm.class_paths[class as usize].starts_with("/turf/closed/")
                    || self
                        .vm
                        .field_by_name(Val::object(other), "density")
                        .is_none_or(|v| !v.truthy())
                {
                    return None;
                }
                continue;
            }
            if !reciprocal(self.masks[i], self.masks[j], dir) || self.endpoint(other) != Some(gas) {
                return None;
            }
            adjacent.push(other);
        }
        let plane = self.installed.plane?;
        for nz in [plane.above, plane.below].into_iter().flatten() {
            let other = tile_id(x, y, nz);
            let upper = if nz > z { other } else { id };
            let upper_class = self.tiles.class_of(upper)?;
            let path = self.vm.class_paths[upper_class as usize].as_str();
            let edge = match self.tiles.vertical.get(upper_class) {
                Some(Vertical::Open) => (portals.get(&(id, other)) == Some(&gas)).then_some(true)?,
                Some(_) => false,
                None => vertical_edge(path, gas, portals.get(&(id, other)).copied())?,
            };
            if edge {
                adjacent.push(other);
            }
        }
        if let Some(list) = self
            .vm
            .field_by_name(Val::object(id), "atmos_adjacent_turfs")
            .filter(|v| v.tag == 0x28)
            && self
                .vm
                .lists()
                .items(list.data)
                .iter()
                .any(|v| v.tag != 0x29 || !adjacent.contains(&v.data))
        {
            return None;
        }
        Some(adjacent)
    }
}

pub(crate) fn finish_air(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let job = job(cx, args[0])?;
    let depth = usize::from(word(args[1], "level")?)
        .checked_sub(1)
        .ok_or("levels start at one")?;
    let origin = (
        word(args[2], "z")?,
        word(args[3], "x")?,
        word(args[4], "y")?,
    );
    let inputs = api::list_items(cx, args[5])?;
    if inputs.iter().any(|v| v.tag != 0x29) {
        return Err("expected a list of turfs".into());
    }
    let vm = cx.vm;
    vm.engine.jobs.with_output(job, |out: &Output| {
        let level = out.levels.get(depth).ok_or("missing level")?;
        let guard = level.installed.borrow();
        let c = guard.as_ref().ok_or("level has not been committed")?;
        let tiles = vm.world.tiles.as_deref().ok_or("air requires tiles")?;
        if c.ordinary_air || origin != (c.rect.z, c.rect.x, c.rect.y) {
            return Ok(BridgeOut::Value(api::make_list(cx, &inputs)));
        }
        let Some(plane) = c.plane.filter(|p| Some(*p) == Plane::read(vm, c.rect.z)) else {
            return Ok(BridgeOut::Value(api::make_list(cx, &inputs)));
        };
        if plane.stacked() && tiles.vertical.active() {
            for value in &inputs {
                if c.current(tiles, &level.level.data, value.data).is_some() {
                    vertical::replaced(vm, tiles, value.data);
                }
            }
        }
        let mut portals = HashMap::new();
        for (other_depth, nz) in [
            (depth.checked_sub(1), plane.above),
            (depth.checked_add(1), plane.below),
        ] {
            let Some((other_depth, nz)) = other_depth.zip(nz) else {
                continue;
            };
            if !traversable_planes(vm, c.rect.z, nz) {
                continue;
            }
            let Some(other) = out.levels.get(other_depth) else {
                continue;
            };
            let other_guard = other.installed.borrow();
            let Some(placement) = other_guard.as_ref() else {
                continue;
            };
            if placement.rect != (InstalledRect { z: nz, ..c.rect })
                || placement.plane != Plane::read(vm, nz)
                || placement.plane.is_none()
            {
                continue;
            }
            let mut check = AirCheck::new(vm, tiles, placement, other)?;
            // A declared shaft need not occur in the worker's legacy sparse
            // landing list. Validate its opposite endpoint in the live placement.
            for value in &inputs {
                if c.offset(value.data).is_none() { continue; }
                let (x, y, _) = tile_xyz(value.data);
                let other_id = tile_id(x, y, nz);
                let upper = if nz > c.rect.z { other_id } else { value.data };
                if tiles.class_of(upper).and_then(|class| tiles.vertical.get(class)) == Some(Vertical::Open)
                    && let Some(gas) = check.endpoint(other_id)
                {
                    portals.insert((value.data, other_id), gas);
                }
            }
            let links = &out.levels[depth.min(other_depth)].level.plans.links;
            for &(i, _) in links {
                let x = c.rect.x + (i % u32::from(c.rect.w)) as u16;
                let y = c.rect.y + (i / u32::from(c.rect.w)) as u16;
                let other_id = tile_id(x, y, nz);
                if let Some(gas) = check.endpoint(other_id) {
                    portals.insert((tile_id(x, y, c.rect.z), other_id), gas);
                }
            }
        }
        let mut check = AirCheck::new(vm, tiles, c, level)?;
        let mut rejected = Vec::new();
        let mut edges: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        for value in inputs {
            let id = value.data;
            let Some(neighbours) = check.neighbours(id, &portals) else {
                rejected.push(value);
                continue;
            };
            for other in neighbours {
                for (a, b) in [(id, other), (other, id)] {
                    let targets = edges.entry(a).or_default();
                    if !targets.contains(&b) {
                        targets.push(b);
                    }
                }
            }
        }
        publish(vm, edges);
        Ok(BridgeOut::Value(api::make_list(cx, &rejected)))
    })?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vertical_air_needs_both_a_live_shaft_and_a_validated_worker_link() {
        let gas = Val::object(10);
        assert_eq!(vertical_edge(SHAFT, gas, Some(gas)), Some(true));
        assert_eq!(vertical_edge(SHAFT, gas, None), None);
        assert_eq!(vertical_edge(SHAFT, gas, Some(Val::object(11))), None);
        assert_eq!(
            vertical_edge("/turf/open/openspace/other", gas, Some(gas)),
            None
        );
        assert_eq!(
            vertical_edge("/turf/open/misc/ice", gas, Some(gas)),
            Some(false)
        );
    }

    #[test]
    fn planet_sea_water_is_simple_open_but_shared_beach_water_is_not() {
        assert!(simple_open("/turf/open/water/beach/planet"));
        assert!(simple_open("/turf/open/water/beach/deep/planet"));
        assert!(!simple_open("/turf/open/water/beach"));
        assert!(!simple_open("/turf/open/water/beach/deep"));
    }
}

pub(crate) fn publish(vm: &Vm, edges: BTreeMap<u32, Vec<u32>>) {
    let field = vm.alloc_name("atmos_adjacent_turfs");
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
