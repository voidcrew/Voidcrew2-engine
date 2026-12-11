//! The immutable per-cell work is done alongside generation. Begin resolves one
//! representative of each distinct row against the live VM and its area palette.
use super::spec::emit::GeneratedLevel;
use crate::engine::bridge::{self as api, BridgeCx};
use crate::engine::level::{
    Cell, LevelData, LookKey,
    bands::{ColumnValues, Layout},
    bridge::table,
};
use crate::engine::recipe_bridge::perimeter::Perimeter;
use crate::engine::vars::ColKind;
use crate::runtime::Val;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

pub(super) struct Prepared {
    pub layout: Layout,
    representatives: Vec<(usize, bool, bool, u8)>,
    columns: Vec<(&'static str, Packed)>,
    mineral_defaults_used: Vec<bool>,
}

enum Packed {
    Numbers(Arc<[Val]>, ColKind),
    Indices(Arc<[u16]>, u16),
}

impl Prepared {
    pub(super) fn new(src: &GeneratedLevel) -> Result<Self, String> {
        let d = &src.data;
        let n = d.cells.len();
        let width = usize::from(d.width);
        if width == 0
            || n == 0
            || n != width * usize::from(d.height)
            || src.image_candidates.len() != n
            || src
                .junction_classes
                .as_ref()
                .is_some_and(|c| c.len() != d.classes.len())
        {
            return Err("invalid planet dimensions".into());
        }
        let mut eager = src.plans.eager.iter().peekable();
        let mut seen = HashMap::new();
        let mut representatives = Vec::new();
        let mut indices = Vec::with_capacity(n);
        for (i, c) in d.cells.iter().enumerate() {
            let pending = eager.next_if(|e| e.0 as usize == i).is_some();
            let candidate = pending && src.image_candidates[i];
            let edge_mask = u8::from(i < width)
                | (u8::from(i + width >= n) << 1)
                | (u8::from(i % width == 0) << 2)
                | (u8::from(i % width == width - 1) << 3);
            // Before a recipe owns a footprint, two identical edge looks may
            // still acquire different junctions from its eventual neighbors.
            let rim_cell = (edge_mask != 0 && src.plans.recipe.is_some() && c.image != 0).then_some(i);
            let key = (c.class, c.area, c.look, c.flags, pending, candidate, edge_mask, rim_cell);
            let index = *seen.entry(key).or_insert_with(|| {
                representatives.push((i, pending, candidate, edge_mask));
                (representatives.len() - 1) as u32
            });
            indices.push(index);
        }
        if eager.peek().is_some() || src.icon_states.len() != d.looks.len() {
            return Err("invalid planet look or eager plan".into());
        }
        for &(i, _, _, _) in &representatives {
            let c = d.cells[i];
            let look = d
                .looks
                .get(usize::from(c.look))
                .ok_or("invalid planet look index")?;
            if d.classes.get(usize::from(c.class)) != Some(&look.class)
                || c.image != look.image
                || usize::from(c.area) >= d.area_keys.len()
                || c.flags & !3 != 0
            {
                return Err("inconsistent planet cell".into());
            }
        }
        let mut columns = Vec::new();
        let mut masks = None;
        let mut mineral_defaults_used = vec![false; d.classes.len()];
        for c in &d.columns {
            let b = &c.bytes;
            let col = match c.name {
                "atmos_adjacent_turfs" if b.len() == n => {
                    masks = Some(b.clone());
                    continue;
                }
                "air" => continue,
                "turf_flags" if b.len() == n * 4 => Packed::Numbers(
                    b.chunks_exact(4)
                        .map(|s| Val::num(u32::from_le_bytes(s.try_into().unwrap()) as f32))
                        .collect(),
                    ColKind::U32,
                ),
                "planet_river" if b.len() == n.div_ceil(8) => Packed::Numbers(
                    (0..n)
                        .map(|i| Val::num(((b[i / 8] >> (i % 8)) & 1) as f32))
                        .collect(),
                    ColKind::Bit,
                ),
                "mineralAmt" | "smoothing_junction" if b.len() == n => {
                    Packed::Numbers(b.iter().map(|&v| Val::num(v as f32)).collect(), ColKind::U8)
                }
                "generating_biome" | "mineralType" | "turf_type" | "scan_state" => {
                    let (limit, indices): (_, Arc<[u16]>) = match c.name {
                        "generating_biome" if b.len() == n => (
                            src.biome_keys.len(),
                            b.iter().map(|&v| u16::from(v)).collect(),
                        ),
                        _ if b.len() == n * 2 => {
                            let len = match c.name {
                                "mineralType" => src.mineral_types.len(),
                                "turf_type" => src.mineral_floors.len(),
                                "scan_state" => src.scan_states.len(),
                                _ => return Err("invalid biome indices".into()),
                            };
                            (
                                len + 1,
                                b.chunks_exact(2)
                                    .map(|p| u16::from_le_bytes([p[0], p[1]]))
                                    .collect(),
                            )
                        }
                        _ => return Err(format!("invalid {} column", c.name)),
                    };
                    let max = indices.iter().copied().max().unwrap_or(0);
                    if usize::from(max) >= limit {
                        return Err(format!("invalid {} dictionary index", c.name));
                    }
                    if c.name == "mineralType" {
                        for (cell, &index) in d.cells.iter().zip(indices.iter()) {
                            if index == 0 {
                                mineral_defaults_used[usize::from(cell.class)] = true;
                            }
                        }
                    }
                    Packed::Indices(indices, max)
                }
                _ => return Err(format!("unexpected planet column {}", c.name)),
            };
            columns.push((c.name, col));
        }
        Ok(Self {
            layout: Layout::new(
                indices,
                width,
                Some(masks.ok_or("missing worker cardinal masks")?),
            ),
            representatives,
            columns,
            mineral_defaults_used,
        })
    }

    pub(super) fn resolve(
        &self,
        cx: &BridgeCx,
        src: &GeneratedLevel,
        perimeter: Option<&Perimeter>,
        rect: crate::engine::level::Rect,
        edge_smooth: bool,
    ) -> Result<(LevelData, Vec<(&'static str, ColumnValues)>), String> {
        let d = &src.data;
        let tiles = cx
            .vm
            .world
            .tiles
            .as_deref()
            .ok_or("planet commit requires tiles")?;
        let mut columns = Vec::new();
        for (name, col) in &self.columns {
            let Some(id) = tiles.bindings.column(name) else {
                continue;
            };
            let kind = tiles.bindings.kind(id);
            let values = match col {
                Packed::Numbers(nums, wanted) if kind == *wanted => ColumnValues::Direct {
                    values: nums.clone(),
                    classes: if *name == "smoothing_junction" {
                        src.junction_classes.clone()
                    } else {
                        None
                    },
                },
                Packed::Indices(indices, max)
                    if matches!(kind, ColKind::Palette8 | ColKind::Palette16 | ColKind::Val) =>
                {
                    let mut dict = vec![Val::null()];
                    let mut defaults = vec![Val::null(); d.classes.len()];
                    match *name {
                        "generating_biome" => {
                            dict.clear();
                            for &data in &src.biome_keys {
                                dict.push(
                                    table(cx.vm, "SSmapping", "biomes", Val { tag: 0x20, data })
                                        .filter(|v| {
                                            v.tag == 0x29
                                                && cx.vm.heap().class_of(v.data) == Some(data)
                                        })
                                        .ok_or_else(|| {
                                            format!(
                                                "missing live biome {}",
                                                cx.vm.class_paths[data as usize]
                                            )
                                        })?,
                                );
                            }
                            defaults.fill(dict[0]);
                        }
                        "mineralType" => {
                            dict.extend(src.mineral_types.iter().map(|&data| Val { tag: 9, data }));
                            for (i, &c) in d.classes.iter().enumerate() {
                                if let Some(v) =
                                    crate::engine::level::bridge::class_field(cx.vm, c, name)
                                        .filter(|v| v.tag == 9)
                                {
                                    let index = dict
                                        .iter()
                                        .position(|&item| item == v)
                                        .unwrap_or_else(|| {
                                            dict.push(v);
                                            dict.len() - 1
                                        });
                                    u16::try_from(index)
                                        .map_err(|_| "planet ore dictionary exceeds u16")?;
                                    if kind == ColKind::Palette8
                                        && index > 255
                                        && self.mineral_defaults_used[i]
                                    {
                                        return Err("planet dictionary exceeds palette8".into());
                                    }
                                    defaults[i] = v;
                                }
                            }
                        }
                        "turf_type" => dict
                            .extend(src.mineral_floors.iter().map(|&data| Val { tag: 10, data })),
                        "scan_state" => {
                            dict.extend(src.scan_states.iter().map(|s| api::make_text(cx, s)))
                        }
                        _ => unreachable!(),
                    }
                    if kind == ColKind::Palette8 && *max > 255 {
                        return Err("planet dictionary exceeds palette8".into());
                    }
                    ColumnValues::Indexed {
                        indices: indices.clone(),
                        dictionary: dict,
                        defaults,
                    }
                }
                _ => return Err(format!("incompatible {kind:?} binding for {name}")),
            };
            columns.push((*name, values));
        }
        let (world_w, world_h, _) = tiles.dims();
        let exposed_mask = exposed_edge_mask(rect, world_w, world_h);
        let mut looks = Vec::new();
        let mut indices = BTreeMap::new();
        let mut variants = BTreeMap::new();
        let mut cells = Vec::with_capacity(self.representatives.len());
        for &(i, pending, candidate, edge_mask) in &self.representatives {
            let edge = if edge_smooth {
                (edge_mask & exposed_mask) != 0
            } else {
                edge_mask != 0
            };
            let c = d.cells[i];
            let look = d.looks[usize::from(c.look)];
            let path = &cx.vm.class_paths[look.class as usize];
            let wall = crate::engine::level::bridge::mineral(path);
            let smoothed = tiles.certified.is_smoothed(path);
            let edge_look = if smoothed && edge {
                perimeter.and_then(|p| p.look(d, i))
            } else {
                None
            };
            let junction = edge_look.as_ref().map_or(look.junction, |(n, _)| *n);
            let worker_state = wall || smoothed;
            let image = if look.image == 0
                || (pending && !(candidate && tiles.image_version(look.image) >= 3))
                || (smoothed && src.plans.recipe.is_some() && perimeter.is_none())
                || (edge && worker_state && edge_look.is_none())
            {
                0
            } else if !worker_state {
                look.image
            } else if let Some(&id) = variants.get(&(c.look, junction)) {
                id
            } else {
                let field = cx.vm.alloc_name("icon_state");
                let state = edge_look.as_ref().map_or(src.icon_states[usize::from(c.look)].as_str(), |(_, s)| s);
                let state = api::make_text(cx, state);
                let mut fields = vec![(field, state)];
                if smoothed {
                    let field = cx.vm.alloc_name("smoothing_junction");
                    fields.push((field, Val::num(f32::from(junction))));
                }
                let id = tiles.specialize_image(look.image, &fields)?;
                variants.insert((c.look, junction), id);
                id
            };
            let key = LookKey {
                class: look.class,
                image,
                junction,
                variant: image,
            };
            let index = if let Some(&index) = indices.get(&key) {
                index
            } else {
                let index = u16::try_from(looks.len()).map_err(|_| "too many planet looks")?;
                looks.push(key);
                indices.insert(key, index);
                index
            };
            cells.push(Cell {
                class: c.class,
                area: c.area,
                image,
                look: index,
                flags: c.flags,
            });
        }
        Ok((
            LevelData {
                width: d.width,
                height: d.height,
                classes: d.classes.clone(),
                area_keys: d.area_keys.clone(),
                looks,
                cells,
                columns: vec![],
            },
            columns,
        ))
    }
}

fn exposed_edge_mask(rect: crate::engine::level::Rect, world_w: u16, world_h: u16) -> u8 {
    u8::from(rect.y > 1)
        | (u8::from(rect.y.saturating_add(rect.h).saturating_sub(1) < world_h) << 1)
        | (u8::from(rect.x > 1) << 2)
        | (u8::from(rect.x.saturating_add(rect.w).saturating_sub(1) < world_w) << 3)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::level::Rect;

    #[test]
    fn world_flush_edges_have_zero_exposed_mask_while_packed_edges_stay_exposed() {
        let whole = Rect { z: 1, x: 1, y: 1, w: 510, h: 510 };
        assert_eq!(exposed_edge_mask(whole, 510, 510), 0);

        // Flush on south and west, exposed on north and east.
        let sw_corner = Rect { z: 1, x: 1, y: 1, w: 123, h: 123 };
        let mask = exposed_edge_mask(sw_corner, 255, 255);
        assert_eq!(mask, (1 << 1) | (1 << 3));
        // South-only rim cell is flush with world south (not exposed).
        assert_eq!(1 & mask, 0);
        // West-only rim cell is flush with world west (not exposed).
        assert_eq!((1 << 2) & mask, 0);
        // SE corner cell touches east (exposed) and south (flush) -> stays exposed.
        assert_ne!((1 | (1 << 3)) & mask, 0);
        // Interior packed footprint has all four sides exposed.
        let inner = Rect { z: 1, x: 10, y: 10, w: 50, h: 50 };
        assert_eq!(exposed_edge_mask(inner, 255, 255), 0x0f);
    }
}
