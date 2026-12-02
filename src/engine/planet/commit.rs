//! Resolve the worker's dictionaries against the current VM before the atomic install.
use super::spec::emit::GeneratedLevel;
use crate::engine::bridge::{self as api, BridgeCx};
use crate::engine::level::{Cell, ColumnData, LevelData, LookKey, bridge::table};
use crate::engine::level_cols::ColKind;
use crate::runtime::Val;
use std::collections::BTreeMap;

fn palette_bytes(
    bytes: &[u8],
    narrow: bool,
    kind: ColKind,
    dictionary: &[Val],
) -> Result<Vec<u8>, String> {
    let put = |buf: &mut Vec<u8>, v: Val| {
        buf.push(v.tag);
        buf.extend_from_slice(&v.data.to_le_bytes());
    };
    let mut out = Vec::with_capacity(bytes.len() + dictionary.len() * 5);
    for part in bytes.chunks_exact(if narrow { 1 } else { 2 }) {
        let i = if narrow {
            u16::from(part[0])
        } else {
            u16::from_le_bytes([part[0], part[1]])
        };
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
                palette_bytes(&col.bytes, true, kind, &dictionary)?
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
                palette_bytes(&col.bytes, false, kind, &dictionary)?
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
    let mut eager = src.plans.eager.iter().peekable();
    for (i, c) in d.cells.iter().enumerate() {
        let look = d.looks[usize::from(c.look)];
        let deferred = eager.next_if(|e| e.0 as usize == i).is_some();
        let image = if deferred { 0 } else { look.image };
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
