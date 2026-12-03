use super::super::{GenCx, check_cancelled, filled, noise};
use super::emit::{CARDINAL, DIAGONAL};
use super::*;
use std::sync::Mutex;

const BITMASK: u8 = 1;
const CARDINALS_ONLY: u8 = 2;
const DIAGONAL_CORNERS: u8 = 4;
const BORDER: u8 = 8;
const OBJ: u8 = 32;
const BORDER_OBJECT: u8 = 64;
const PROC_FILTER: u8 = 128;

#[derive(Clone, Copy, Default)]
pub(crate) struct Visual {
    pub junction: u8,
    pub deferred: bool,
    pub adjacent: u8,
    pub variant: u16,
    pub bleed: bool,
}

pub(crate) struct Surface<'a> {
    pub level: &'a LevelResult,
    pub classes: &'a BTreeMap<TypeId, TileClass>,
}

impl Surface<'_> {
    fn class(&self, cell: usize) -> &TileClass {
        &self.classes[&self.level.turf[cell]]
    }

    fn step(&self, cell: usize, (dx, dy): (i32, i32)) -> Option<usize> {
        let w = usize::from(self.level.width);
        let x = (cell % w).checked_add_signed(dx as isize)?;
        let y = (cell / w).checked_add_signed(dy as isize)?;
        (x < w && y < usize::from(self.level.height)).then(|| y * w + x)
    }
}

fn junction(grid: &Surface, smooth_areas: &[Option<Vec<u8>>], c: usize) -> Option<u8> {
    let class = grid.class(c);
    let home = usize::from(grid.level.area[c]);
    junction_for(class, |dir| {
        grid.step(c, dir)
            .filter(|&n| smooth_areas.get(home).and_then(Option::as_ref)
                .is_none_or(|areas| areas.contains(&grid.level.area[n])))
            .map(|n| grid.class(n))
    })
}

pub(crate) fn junction_for<'a>(class: &TileClass, neighbor_at: impl Fn((i32, i32)) -> Option<&'a TileClass>) -> Option<u8> {
    let flags = class.smoothing_flags;
    if flags & (BITMASK | CARDINALS_ONLY) == 0 {
        return Some(0);
    }
    if flags & (OBJ | BORDER_OBJECT | PROC_FILTER) != 0 {
        return None;
    }
    let matches = |dir| -> Option<bool> {
        let Some(neighbor) = neighbor_at(dir) else {
            return Some(flags & BORDER != 0);
        };
        let matched = class
            .can_smooth_with
            .iter()
            .any(|g| neighbor.smoothing_groups.contains(g));
        if matched && neighbor.smoothing_flags & PROC_FILTER != 0 {
            return None;
        }
        Some(matched)
    };
    let mut mask = 0;
    for (i, d) in CARDINAL.into_iter().enumerate() {
        if matches(d)? {
            mask |= 1 << i;
        }
    }
    if flags & CARDINALS_ONLY == 0 {
        // NE, SE, SW, NW use independent bits only with both flanking cardinals.
        for (i, (d, sides)) in DIAGONAL.into_iter().zip([5, 6, 10, 9]).enumerate() {
            if mask & sides == sides && matches(d)? {
                mask |= 16 << i;
            }
        }
    }
    Some(mask)
}

pub(crate) fn corner(class: &TileClass, junction: u8) -> bool {
    class.dense
        && class.smoothing_flags & DIAGONAL_CORNERS != 0
        && matches!(junction, 5 | 6 | 10 | 9 | 21 | 38 | 74 | 137)
}

pub(crate) fn icon_state(class: &TileClass, v: Visual) -> String {
    let base = if v.variant == 0 {
        &class.base_icon_state
    } else {
        &class.icon_variants[usize::from(v.variant) - 1].1
    };
    if class.smoothing_flags & (OBJ | BORDER_OBJECT | PROC_FILTER) != 0
        || class.smoothing_flags & (BITMASK | CARDINALS_ONLY) == 0
    {
        return base.clone();
    }
    let suffix = if corner(class, v.junction) { "-d" } else { "" };
    format!("{base}-{}{suffix}", v.junction)
}

pub(crate) fn bake(
    grid: &Surface,
    smooth_areas: &[Option<Vec<u8>>],
    classic_bleed: bool,
    seed: u64,
    cx: &dyn GenCx,
) -> Result<Vec<Visual>, String> {
    let seed = noise::stream(seed, 14);
    let n = grid.level.turf.len();
    let mut visuals = filled(n, Visual::default())?;
    const CHUNK: usize = 1024;
    let chunks: Vec<_> = visuals.chunks_mut(CHUNK).map(Mutex::new).collect();
    cx.par_for(n, CHUNK, &|chunk, range| {
        if cx.cancelled() {
            return;
        }
        let mut out = chunks[chunk].lock().unwrap();
        for (slot, c) in out.iter_mut().zip(range) {
            let class = grid.class(c);
            let junction = junction(grid, smooth_areas, c);
            let mut adjacent = 0;
            if !class.dense && class.gas.is_some() {
                for (i, dir) in CARDINAL.into_iter().enumerate() {
                    if let Some(n) = grid.step(c, dir)
                        && !grid.class(n).dense
                        && grid.class(n).gas.is_some()
                    {
                        adjacent |= 1 << i;
                    }
                }
            }
            let bleed = classic_bleed
                && grid.level.area[c] == AREA_SURFACE
                && CARDINAL
                    .into_iter()
                    .chain(DIAGONAL)
                    .filter_map(|dir| grid.step(c, dir))
                    .any(|n| grid.level.area[n] == AREA_CAVE);
            let variants = class.icon_variants.len();
            let variant = if variants == 0 {
                0
            } else {
                1 + noise::draw(seed, c as u64, variants as u64) as u16
            };
            *slot = Visual {
                junction: junction.unwrap_or(0),
                deferred: junction.is_none(),
                adjacent,
                variant,
                bleed,
            };
        }
    });
    check_cancelled(cx)?;
    Ok(visuals)
}
