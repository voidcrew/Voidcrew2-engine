//! Resolve the worker's dictionaries against the current VM before the atomic install.
use super::spec::emit::GeneratedLevel;
use crate::engine::bridge::{self as api, BridgeCx};
use crate::engine::level::{Cell, ColumnData, LevelData, LookKey, bridge::table};
use crate::engine::vars::ColKind;
use crate::runtime::Val;
use std::collections::BTreeMap;

fn palette_bytes(
    indices: impl ExactSizeIterator<Item = u16>,
    kind: ColKind,
    dictionary: &[Val],
) -> Result<Vec<u8>, String> {
    let put = |buf: &mut Vec<u8>, v: Val| {
        buf.push(v.tag);
        buf.extend_from_slice(&v.data.to_le_bytes());
    };
    let mut out = Vec::with_capacity(indices.len() + dictionary.len() * 5);
    for i in indices {
        match kind {
            ColKind::Palette8 => {
                out.push(u8::try_from(i).map_err(|_| "planet dictionary exceeds palette8")?)
            }
            ColKind::Palette16 => out.extend_from_slice(&i.to_le_bytes()),
            ColKind::Val => put(&mut out, dictionary[usize::from(i)]),
            _ => return Err(format!("expected a palette or val binding, got {kind:?}")),
        }
    }
    if kind != ColKind::Val {
        for &v in dictionary {
            put(&mut out, v);
        }
    }
    Ok(out)
}

fn columns(cx: &BridgeCx, src: &GeneratedLevel) -> Result<Vec<ColumnData>, String> {
    let tiles = cx
        .vm
        .world
        .tiles
        .as_deref()
        .ok_or("planet commit requires tiles")?;
    let mut columns = vec![];
    for col in &src.data.columns {
        let Some(id) = tiles.bindings.column(col.name) else {
            continue;
        };
        let kind = tiles.bindings.kind(id);
        let bytes = match col.name {
            "generating_biome" => {
                let dictionary = src
                    .biome_keys
                    .iter()
                    .map(|&data| {
                        let path = Val { tag: 0x20, data };
                        table(cx.vm, "SSmapping", "biomes", path)
                            .filter(|v| {
                                v.tag == 0x29 && cx.vm.heap().class_of(v.data) == Some(data)
                            })
                            .ok_or_else(|| {
                                format!("missing live biome {}", cx.vm.class_paths[data as usize])
                            })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                palette_bytes(col.bytes.iter().copied().map(u16::from), kind, &dictionary)?
            }
            "mineralType" | "turf_type" | "scan_state" => {
                // The worker reserves zero for a missing roll. Paths and text are
                // engine independent on the worker, and become DM values here.
                let mut dictionary = vec![Val::null()];
                match col.name {
                    "mineralType" => dictionary.extend(
                        src.mineral_types
                            .iter()
                            .map(|&data| Val { tag: 0x09, data }),
                    ),
                    "turf_type" => dictionary.extend(
                        src.mineral_floors
                            .iter()
                            .map(|&data| Val { tag: 0x0a, data }),
                    ),
                    _ => dictionary.extend(src.scan_states.iter().map(|s| api::make_text(cx, s))),
                }
                // Special veins encode their ore in the final turf class instead
                // of rolling a mineral. A null ordinary roll must preserve it.
                let mut defaults = vec![0; src.data.classes.len()];
                if col.name == "mineralType" {
                    for (i, &class) in src.data.classes.iter().enumerate() {
                        if let Some(v) =
                            crate::engine::level::bridge::class_field(cx.vm, class, col.name)
                                .filter(|v| v.tag == 0x09)
                        {
                            let index = dictionary
                                .iter()
                                .position(|&item| item == v)
                                .unwrap_or_else(|| {
                                    dictionary.push(v);
                                    dictionary.len() - 1
                                });
                            defaults[i] = u16::try_from(index)
                                .map_err(|_| "planet ore dictionary exceeds u16")?;
                        }
                    }
                }
                let indices = col
                    .bytes
                    .chunks_exact(2)
                    .zip(&src.data.cells)
                    .map(|(b, cell)| {
                        let index = u16::from_le_bytes([b[0], b[1]]);
                        if index == 0 {
                            defaults[usize::from(cell.class)]
                        } else {
                            index
                        }
                    });
                palette_bytes(indices, kind, &dictionary)?
            }
            "turf_flags" if kind == ColKind::U32 => col.bytes.clone(),
            "planet_river" if kind == ColKind::Bit => col.bytes.clone(),
            "mineralAmt" | "smoothing_junction" if kind == ColKind::U8 => col.bytes.clone(),
            "air" | "atmos_adjacent_turfs" => continue, // Shared air comes from the image. Adjacency is a DM list.
            _ => return Err(format!("incompatible {kind:?} binding for {}", col.name)),
        };
        columns.push(ColumnData {
            name: col.name,
            bytes,
        });
    }
    Ok(columns)
}

pub(super) fn convert(cx: &BridgeCx, src: &GeneratedLevel) -> Result<LevelData, String> {
    let d = &src.data;
    let mut looks = Vec::new();
    let mut indices = BTreeMap::new();
    let mut cells = Vec::with_capacity(d.cells.len());
    let tiles = cx.vm.world.tiles.as_deref().ok_or("planet commit requires tiles")?;
    let mut variants = BTreeMap::new();
    let mut eager = src.plans.eager.iter().peekable();
    for (i, c) in d.cells.iter().enumerate() {
        let look = d.looks[usize::from(c.look)];
        let deferred = eager.next_if(|e| e.0 as usize == i).is_some()
            && !(src.image_candidates[i] && tiles.image_version(look.image) >= 3);
        let wall = crate::engine::level::bridge::mineral(&cx.vm.class_paths[look.class as usize]);
        let width = usize::from(d.width);
        let edge = i < width || i + width >= d.cells.len() || i % width == 0 || i % width == width - 1;
        // A neighbouring tenant can change a perimeter wall?s smoothing junction.
        let image = if deferred || look.image == 0 || (wall && edge) { 0 } else if wall {
            if let Some(&id) = variants.get(&c.look) { id } else {
                let field = cx.vm.alloc_string("icon_state".into());
                let state = api::make_text(cx, &src.icon_states[usize::from(c.look)]);
                let image = tiles.specialize_image(look.image, &[(field, state)])?;
                variants.insert(c.look, image);
                image
            }
        } else { look.image };
        // Repeated weighted tickets and deferred cells can share their actual
        // look. A deferred cell never inherits a nonzero image via its palette.
        let key = LookKey {
            class: look.class,
            image,
            junction: look.junction,
            variant: image,
        };
        let index = match indices.entry(key) {
            std::collections::btree_map::Entry::Occupied(e) => *e.get(),
            std::collections::btree_map::Entry::Vacant(e) => {
                let index = u16::try_from(looks.len()).map_err(|_| "too many planet looks")?;
                looks.push(key);
                *e.insert(index)
            }
        };
        cells.push(Cell {
            class: c.class,
            area: c.area,
            image,
            look: index,
            flags: c.flags,
        });
    }
    Ok(LevelData {
        width: d.width,
        height: d.height,
        classes: d.classes.clone(),
        area_keys: d.area_keys.clone(),
        looks,
        cells,
        columns: columns(cx, src)?,
    })
}
