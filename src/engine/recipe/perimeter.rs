//! A recipe can be prewarmed before it owns any live z-level. Resolve its
//! boundary at commit, once DM has checked the real neighboring turfs.
use super::{BridgeCx, Details, Val, api, planet};
use crate::engine::planet::spec::{TileClass, TypeId, emit::LevelData, smooth};
use std::collections::BTreeMap;

pub(crate) struct Perimeter<'a> {
    interior: &'a BTreeMap<TypeId, TileClass>,
    exterior: BTreeMap<TypeId, TileClass>,
    ring: Vec<Option<TypeId>>,
    pub image_multiz: bool,
}

pub(crate) fn parse_commit_options<'a>(
    cx: &BridgeCx,
    interior: &'a BTreeMap<TypeId, TileClass>,
    data: &LevelData,
    options: Val,
) -> Result<(Option<Perimeter<'a>>, bool), String> {
    let (_, mut fields) = planet::record_with_options(
        cx, options, [], &["ring", "classes", "image_multiz", "ordinary_air"],
    )?;
    let air_option = fields.remove("ordinary_air");
    let ordinary_air = air_option
        .map(|v| planet::uint(v, "ordinary_air", 0, 1))
        .transpose()?.unwrap_or(0) != 0;
    if fields.is_empty() && air_option.is_some() {
        return Ok((None, ordinary_air));
    }
    let ring = fields.remove("ring").ok_or("missing perimeter ring")?;
    let classes = fields.remove("classes").ok_or("missing perimeter classes")?;
    let multiz = fields.remove("image_multiz").ok_or("missing image_multiz")?;
    let mut exterior = BTreeMap::new();
    for (key, value) in api::assoc_items(cx, classes)? {
        let id = planet::class(cx, key, 10, "perimeter turf")?;
        exterior.insert(id, planet::v2::tile_class(cx, id, value)?);
    }
    let ring = api::list_items(cx, ring)?;
    let count = 2 * (usize::from(data.width) + usize::from(data.height)) + 4;
    if ring.len() != count {
        return Err(format!("expected {count} perimeter cells"));
    }
    let ring = ring
        .into_iter()
        .map(|v| {
            if v.tag == 0 {
                return Ok(None);
            }
            let id = planet::class(cx, v, 10, "perimeter turf")?;
            if !exterior.contains_key(&id) {
                return Err("perimeter references an undeclared turf".to_owned());
            }
            Ok(Some(id))
        })
        .collect::<Result<_, _>>()?;
    Ok((Some(Perimeter {
        interior,
        exterior,
        ring,
        image_multiz: planet::uint(multiz, "image_multiz", 0, 1)? != 0,
    }), ordinary_air))
}

impl Details {
    pub(crate) fn commit_options(
        &self,
        cx: &BridgeCx,
        depth: usize,
        data: &LevelData,
        options: Val,
    ) -> Result<(Option<Perimeter<'_>>, bool), String> {
        parse_commit_options(cx, &self.definition.levels[depth].classes, data, options)
    }
}

impl Perimeter<'_> {
    /// The compact ring contains both full end rows plus the west/east cell
    /// of each intervening row. A missing neighbor is a physical world edge.
    fn neighbor(&self, data: &LevelData, x: i32, y: i32) -> Option<&TileClass> {
        let w = i32::from(data.width);
        let h = i32::from(data.height);
        let index = if y < 0 {
            x + 1
        } else if y == h {
            w + 2 + 2 * h + x + 1
        } else if x < 0 || x == w {
            w + 2 + 2 * y + i32::from(x == w)
        } else {
            let cell = data.cells[(y * w + x) as usize];
            return self.interior.get(&data.classes[usize::from(cell.class)]);
        };
        self.ring[index as usize].and_then(|id| self.exterior.get(&id))
    }

    pub(crate) fn look(&self, data: &LevelData, i: usize) -> Option<(u8, String)> {
        let w = usize::from(data.width);
        let (x, y) = ((i % w) as i32, (i / w) as i32);
        let class = self.interior.get(&data.classes[usize::from(data.cells[i].class)])?;
        let junction = smooth::junction_for(class, |(dx, dy)| self.neighbor(data, x + dx, y + dy))?;
        let state = smooth::icon_state(
            class,
            smooth::Visual {
                junction,
                ..Default::default()
            },
        );
        Some((junction, state))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::planet::spec::emit::Cell;

    #[test]
    fn one_row_recipe_distinguishes_cordons_from_world_edges() {
        let loam = TileClass {
            base_icon_state: "loam".into(),
            smoothing_flags: 9,
            smoothing_groups: vec![1],
            can_smooth_with: vec![1, 2],
            ..Default::default()
        };
        let wall = TileClass {
            smoothing_groups: vec![2],
            ..Default::default()
        };
        let classes = [(1, loam), (2, wall)].into();
        let tile = Cell {
            class: 0,
            area: 0,
            image: 7,
            look: 0,
            flags: 0,
        };
        let data = LevelData {
            width: 2,
            height: 1,
            classes: vec![1, 2],
            area_keys: vec![0],
            looks: vec![],
            cells: vec![tile, Cell { class: 1, ..tile }],
            columns: vec![],
        };
        let perimeter = Perimeter {
            interior: &classes,
            exterior: [(3, TileClass::default())].into(),
            ring: vec![
                Some(3),
                Some(3),
                Some(3),
                Some(3),
                Some(3),
                Some(3),
                None,
                None,
                None,
                None,
            ],
            image_multiz: true,
        };
        // N matches the physical border, E the wall, and NE their shared corner.
        assert_eq!(perimeter.look(&data, 0), Some((21, "loam-21".into())));
        assert_eq!(perimeter.look(&data, 1), Some((0, String::new())));
    }

    #[test]
    fn look_returns_none_when_interior_class_missing() {
        let classes = BTreeMap::new();
        let tile = Cell {
            class: 0,
            area: 0,
            image: 7,
            look: 0,
            flags: 0,
        };
        let data = LevelData {
            width: 1,
            height: 1,
            classes: vec![99],
            area_keys: vec![0],
            looks: vec![],
            cells: vec![tile],
            columns: vec![],
        };
        let perimeter = Perimeter {
            interior: &classes,
            exterior: BTreeMap::new(),
            ring: vec![None; 8],
            image_multiz: false,
        };
        assert_eq!(perimeter.look(&data, 0), None);
    }
}
