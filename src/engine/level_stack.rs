//! Voidcrew stacks are consecutive world z levels, in surface-first order.
use super::*;
use crate::runtime::WORLD;

pub(crate) fn plane_blacklisted(vm: &Vm, plane: Val) -> bool {
    if plane.tag != 0x2a {
        return false;
    }
    let base = plane.as_f32();
    if !base.is_finite() {
        return false;
    }
    let normalized = if base == 0. { 0. } else { base };
    bridge::table(
        vm,
        "SSmapping",
        "plane_offset_blacklist",
        Val {
            tag: 6,
            data: vm.alloc_string(normalized.to_string()),
        },
    )
    .is_some_and(|v| v.truthy())
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Plane {
    pub offset: u16,
    pub above: Option<u16>,
    pub below: Option<u16>,
}

impl Plane {
    fn flat() -> Self {
        Self {
            offset: 0,
            above: None,
            below: None,
        }
    }
    pub fn stacked(self) -> bool {
        self.above.is_some() || self.below.is_some()
    }

    pub fn read(vm: &Vm, z: u16) -> Option<Self> {
        let Some(mapping) = bridge::global(vm, "SSmapping") else {
            return Some(Self::flat());
        };
        let at = |s| {
            vm.field_by_name(mapping, s)
                .filter(|v| v.tag == 0x28)
                .map(|v| vm.lists().index_get(v.data, Val::num(f32::from(z))))
        };
        let stack = at("z_level_to_stack");
        let offset = at("z_level_to_plane_offset");
        if !stack.is_some_and(|v| v.tag == 0x28) {
            return (!offset.is_some_and(|v| v.truthy())).then(Self::flat);
        }
        let levels = vm.lists().items(stack?.data);
        Self::from_levels(z, offset?, &levels)
    }

    fn from_levels(z: u16, offset: Val, levels: &[Val]) -> Option<Self> {
        let i = levels.iter().position(|v| *v == Val::num(f32::from(z)))?;
        if offset != Val::num(i as f32)
            || levels.iter().enumerate().any(|(j, v)| {
                *v != Val::num(f32::from(z) + i as f32 - j as f32)
                    || !(1.0..=2048.0).contains(&v.as_f32())
            })
        {
            return None;
        }
        Some(Self {
            offset: u16::try_from(i).ok()?,
            above: (i > 0).then_some(z + 1),
            below: (i + 1 < levels.len()).then_some(z - 1),
        })
    }

    pub fn shifted(self, vm: &Vm, plane: Val) -> Option<Val> {
        if plane.tag != 0x2a {
            return None;
        }
        let base = plane.as_f32();
        if !base.is_finite() {
            return None;
        }
        let normalized = if base == 0. { 0. } else { base };
        Some(if self.offset != 0 && plane_blacklisted(vm, plane) {
            Val::num(normalized)
        } else {
            Val::num(normalized - 100. * f32::from(self.offset))
        })
    }

    // A live registration can observe multiz_turf_new, and an existing shaft
    // can own transparency state. These sites need the ordinary DM notifications.
    pub fn live_above_or_below(self, vm: &Vm, tiles: &TileMap, id: u32, listener_fields: &[u32]) -> bool {
        let (x, y, _) = tile_xyz(id);
        [self.above, self.below].into_iter().flatten().any(|z| {
            let other = tile_id(x, y, z);
            tiles.class_of(other).is_some_and(|class| {
                !tiles.see_through.is_class(class)
                    && tiles.vertical.get(class).map_or_else(
                        || vm.class_paths[class as usize].starts_with("/turf/open/openspace"),
                        vertical::Vertical::transparent,
                    )
            }) || listener_fields.iter().find_map(|&field| vm.heap().allocated_get(other,field))
                .is_some_and(|v| v.truthy())
        })
    }
}

pub(crate) fn traversable_planes(vm: &Vm, z: u16, other: u16) -> bool {
    let Some(levels) = bridge::global(vm, "SSmapping")
        .and_then(|m| vm.field_by_name(m, "multiz_levels"))
        .filter(|v| v.tag == 0x28)
    else {
        return false;
    };
    let permits = |z: u16, direction| {
        let traits = vm.lists().index_get(levels.data, Val::num(f32::from(z)));
        traits.tag == 0x28
            && vm
                .lists()
                .index_get(traits.data, Val::num(direction))
                .truthy()
    };
    let (lower, upper) = (z.min(other), z.max(other));
    permits(lower, 1.) && permits(upper, 2.)
}

pub(super) fn resolve_rows(
    vm: &Vm,
    tiles: &TileMap,
    data: &mut LevelData,
    areas: &[u32],
    plane: &Plane,
) -> Result<(), String> {
    let frame = vm.standalone_frame(WORLD, 0);
    let plane_field = vm.alloc_name("plane");
    let plane_aliases: Vec<(u32, u32)> = vm
        .string_ids("plane")
        .into_iter()
        .filter(|&id| id != plane_field)
        .map(|id| (id, plane_field))
        .collect();
    let overlays = vm.special_list_ids()[0];
    let luminosity = vm.alloc_name("luminosity");
    let lum_aliases: Vec<(u32, u32)> = vm
        .string_ids("luminosity")
        .into_iter()
        .filter(|&id| id != luminosity)
        .map(|id| (id, luminosity))
        .collect();
    let mut variants = BTreeMap::new();
    let mut lists = BTreeMap::<Vec<u32>, Val>::new();
    let base_looks = data.looks.len();
    for cell in &mut data.cells {
        let index = usize::from(cell.look);
        if index >= base_looks {
            return Err("invalid stack look".into());
        }
        let base = data.looks[index];
        let class = *data
            .classes
            .get(usize::from(cell.class))
            .ok_or("invalid class")?;
        let area = *areas.get(usize::from(cell.area)).ok_or("invalid area")?;
        if base.class != class || base.image != cell.image {
            return Err("inconsistent stack cell".into());
        }
        if tiles.image_version(base.image) < 3 {
            continue;
        }
        let key = (cell.look, area);
        let (look, image) = if let Some(&pair) = variants.get(&key) {
            pair
        } else {
            let specialized = (|| -> Option<Result<u16, String>> {
                let shifted = plane.shifted(vm, bridge::class_field(vm, class, "plane")?)?;
                let mut fields = vec![(plane_field, shifted)];
                let mut aliases = plane_aliases.clone();
                let mut apps = Vec::new();
                if let Some(list) = tiles.image_value(base.image, overlays) {
                    for app in vm.lists().items(list.data) {
                        let app_plane = vm.appearance_field(app, plane_field);
                        if app_plane.tag != 0x2a || app_plane == Val::num(-32767.) {
                            apps.push(app);
                        } else {
                            let shifted_app = plane.shifted(vm, app_plane)?;
                            apps.push(vm.appearance_on_plane(&frame, app, shifted_app));
                        }
                    }
                }
                let area = Val::object(area);
                let effects = vm
                    .field_by_name(area, "lighting_effects")
                    .filter(|v| v.tag == 0x28);
                if let Some(effects) = effects {
                    // A single-depth area's wash is carried by the area at its
                    // own plane. DM sets its turfs' luminosity but adds no turf
                    // overlay for that one-element lighting_effects list.
                    let area_owned = vm.lists().len(effects.data) == 1
                        && vm.field_by_name(area, "base_lighting_plane_offset")
                            == Some(Val::num(f32::from(plane.offset)))
                        && vm.field_by_name(area, "area_has_base_lighting")
                            .is_some_and(|v| v.truthy());
                    let index = if area_owned { 1. } else { f32::from(plane.offset) + 1. };
                    let effect = vm.lists().index_get(effects.data, Val::num(index));
                    let app = match effect.tag {
                        crate::runtime::APPEARANCE => effect,
                        0x29 => {
                            let _site = crate::runtime::reclaim::Site::enter(crate::runtime::reclaim::SITE_LEVEL_STACK);
                            vm.read_appearance(&frame, effect)
                        }
                        _ => return None,
                    };
                    if vm.appearance_field(app, plane_field) != plane.shifted(vm, Val::num(10.))? {
                        return None;
                    }
                    if !area_owned {
                        apps.push(app);
                    }
                    fields.push((luminosity, Val::num(1.)));
                    aliases.extend_from_slice(&lum_aliases);
                } else if vm
                    .field_by_name(area, "area_has_base_lighting")
                    .is_some_and(|v| v.truthy())
                {
                    return None;
                }
                if !apps.is_empty() {
                    let key = apps.iter().map(|v| v.data).collect();
                    let value = *lists.entry(key).or_insert_with(|| {
                        tiles
                            .cached_image_value(overlays, |v| vm.lists().items(v.data) == apps)
                            .unwrap_or_else(|| Val {
                                tag: 0x28,
                                data: vm.lists().create(apps, false),
                            })
                    });
                    fields.push((overlays, value));
                }
                Some(tiles.specialize_image_with_aliases(base.image, &fields, &aliases))
            })()
            .transpose()?
            .unwrap_or(0);
            let look = u16::try_from(data.looks.len()).map_err(|_| "too many stacked looks")?;
            data.looks.push(LookKey {
                image: specialized,
                variant: specialized,
                ..base
            });
            variants.insert(key, (look, specialized));
            (look, specialized)
        };
        cell.image = image;
        cell.look = look;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stack_topology_checks_depth_and_rejects_noncontiguous_planes() {
        let levels = [5., 4., 3.].map(Val::num);
        let middle = Plane::from_levels(4, Val::num(1.), &levels).unwrap();
        assert_eq!((middle.above, middle.below), (Some(5), Some(3)));
        assert_eq!(
            Plane::from_levels(5, Val::num(0.), &levels).unwrap().above,
            None
        );
        assert_eq!(
            Plane::from_levels(3, Val::num(2.), &levels).unwrap().below,
            None
        );
        assert!(Plane::from_levels(3, Val::num(1.), &levels).is_none());
        assert!(Plane::from_levels(5, Val::num(0.), &[5., 3.].map(Val::num)).is_none());
    }
}
