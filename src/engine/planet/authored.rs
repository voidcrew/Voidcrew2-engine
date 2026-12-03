//! Smoothing and image selection for an already planned DM level. The outer
//! ring contains real neighboring turf classes. None denotes the world edge.
use super::*;

pub(crate) struct AuthoredGrid {
    pub width: u16,
    pub height: u16,
    pub padded: Vec<Option<TypeId>>,
    pub areas: Vec<u8>,
    pub classes: BTreeMap<TypeId, TileClass>,
    pub image_multiz: bool,
}

impl AuthoredGrid {
    pub(crate) fn encode(self, cx: &dyn GenCx) -> Result<PlanetResultV2, String> {
        let start = Instant::now();
        let width = usize::from(self.width);
        let stride = width + 2;
        let n = self.areas.len();
        let (mut classes, mut areas, mut looks, mut gases) = (
            Palette::new(),
            Palette::new(),
            Palette::new(),
            Palette::new(),
        );
        let mut cells = Vec::with_capacity(n);
        let mut icon_states = Vec::new();
        let mut plans = Plans::default();
        let mut adjacency = Vec::with_capacity(n);
        let mut air = Vec::with_capacity(2 * n);
        for (i, &area) in self.areas.iter().enumerate() {
            if i % 1024 == 0 {
                check_cancelled(cx)?;
            }
            let p = (1 + i / width) * stride + 1 + i % width;
            let id = self.padded[p].ok_or("missing interior turf")?;
            let tile = &self.classes[&id];
            let neighbor = |(dx, dy): (i32, i32)| {
                let at = (p as isize + dx as isize + dy as isize * stride as isize) as usize;
                self.padded[at].map(|t| &self.classes[&t])
            };
            let junction = smooth::junction_for(tile, neighbor);
            let visual = smooth::Visual {
                junction: junction.unwrap_or(0),
                ..Default::default()
            };
            // Random variants need the producer that owns their rolls. DM initializes
            // these and complex smoothers normally, even if a base row exists.
            let image = if junction.is_some()
                && tile.icon_variants.is_empty()
                && !smooth::corner(tile, visual.junction)
            {
                tile.image
            } else {
                0
            };
            let look = looks.index(LookKey {
                class: id,
                image,
                junction: visual.junction,
                variant: 0,
            })?;
            if usize::from(look) == icon_states.len() {
                icon_states.push(smooth::icon_state(tile, visual));
            }
            if image == 0 {
                plans.eager.push((i as u32, id));
            }
            cells.push(Cell {
                class: classes.index(id)?,
                area: areas.index(area)?,
                look,
                image,
                flags: u8::from(tile.dense) | (u8::from(tile.opaque) << 1),
            });
            let mut mask = 0;
            if !tile.dense && tile.gas.is_some() {
                for (bit, dir) in CARDINAL.into_iter().enumerate() {
                    if neighbor(dir).is_some_and(|t| !t.dense && t.gas.is_some()) {
                        mask |= 1 << bit;
                    }
                }
            }
            adjacency.push(mask);
            gases.write_optional(tile.gas.as_deref(), &mut air)?;
        }
        let level = GeneratedLevel {
            data: LevelData {
                width: self.width,
                height: self.height,
                classes: classes.values,
                area_keys: areas.values,
                looks: looks.values,
                cells,
                // The image look carries the worker junction. Eager turfs keep
                // their class default until DM smooths them; water and shafts
                // never smooth and their observable junction remains null.
                columns: vec![
                    ColumnData {
                        name: "atmos_adjacent_turfs",
                        bytes: adjacency,
                    },
                    ColumnData {
                        name: "air",
                        bytes: air,
                    },
                ],
            },
            has_smoothing_halo: true,
            image_multiz: self.image_multiz,
            plans,
            image_candidates: vec![false; n],
            biome_keys: vec![],
            gas_strings: gases.values.into_iter().map(str::to_owned).collect(),
            mineral_types: vec![],
            mineral_floors: vec![],
            scan_states: vec![],
            icon_states,
        };
        Ok(PlanetResultV2 {
            hash: hash_level(&level),
            levels: vec![level],
            gen_micros: start.elapsed().as_micros() as u64,
            ruin_plan_micros: 0,
        })
    }
}
