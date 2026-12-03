use super::*;
use crate::engine::tiles::F_OPAQUE;
use crate::runtime::vision::{Los, SPREAD, UNLIT, view_light};
use std::cell::Cell;

pub(super) struct Fields {
    pub opacity: Vec<u32>,
    pub luminosity: Vec<u32>,
    pub invisibility: Vec<u32>,
    pub directional: Vec<u32>,
    pub flags: Vec<u32>,
    pub dir: Vec<u32>,
    pub ambient: Vec<u32>,
    pub static_lighting: Vec<u32>,
    pub base_alpha: Vec<u32>,
    pub light_on: Vec<u32>,
    pub space: crate::runtime::Val,
    pub enable_starlight: Option<usize>,
}

impl Fields {
    pub fn new(vm: &Vm) -> Self {
        let space = vm.text_to_path("/turf/open/space");
        let enable_starlight = vm.class_method(space.data as usize, "enable_starlight").filter(|&i| {
            space.tag == 0x0a
                && vm.proc_paths[i] == "/turf/open/space/proc/enable_starlight"
                && vm.previous_proc[i].is_none()
        });
        Self {
            opacity: vm.string_ids("opacity"),
            luminosity: vm.string_ids("luminosity"),
            invisibility: vm.string_ids("invisibility"),
            directional: vm.string_ids("directional_opacity"),
            flags: vm.string_ids("flags_1"),
            dir: vm.string_ids("dir"),
            ambient: vm.string_ids("ambient_lighting"),
            static_lighting: vm.string_ids("static_lighting"),
            base_alpha: vm.string_ids("base_lighting_alpha"),
            light_on: vm.string_ids("light_on"),
            space,
            enable_starlight,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Source {
    pub range: f32,
    pub power: f32,
    pub rgb: Rgb,
    pub height: f32,
    pub angle: f32,
    pub dir: i32,
    pub offset: [f32; 2],
}

#[derive(Default)]
pub(super) struct Effect {
    pub pages: BTreeMap<PageKey, Vec<(u8, f32)>>,
    pub watched: BTreeSet<PageKey>,
    origin_reach: Option<(Coords, i32)>,
    shafts: TileSet,
    pub rgb: Rgb,
}

impl Effect {
    pub(super) fn watches(&self, p: Coords) -> bool {
        self.origin_reach.is_some_and(|((x, y, z), reach)| {
            z == p.2 && (p.0 - x).abs().max((p.1 - y).abs()) <= reach
        }) || self.shafts.has(p)
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
pub(super) struct Links {
    pub transparent: bool,
    pub below: Option<Coords>,
    pub above: Option<Coords>,
}

#[derive(Default)]
pub(super) struct Topology {
    // GET_LOWEST_STACK_OFFSET is a source-level gate. This is distinct from
    // whether a particular reservation tile has a vertical neighbour.
    pub levels: HashMap<i32, (bool, i32, i32)>,
    pub tiles: HashMap<Coords, Links>,
    pub incoming: HashMap<Coords, usize>,
}

impl Topology {
    fn count(incoming: &mut HashMap<Coords, usize>, row: Links, add: bool) {
        for target in [row.above, row.below].into_iter().flatten() {
            if add {
                *incoming.entry(target).or_default() += 1;
            } else {
                let n = incoming.get_mut(&target).expect("indexed light link");
                *n -= 1;
                if *n == 0 {
                    incoming.remove(&target);
                }
            }
        }
    }
    pub(super) fn set_links(&mut self, p: Coords, row: Option<Links>) -> bool {
        let old = self.tiles.get(&p).copied();
        if old == row {
            return false;
        }
        if let Some(old) = old {
            Self::count(&mut self.incoming, old, false);
        }
        if let Some(row) = row {
            self.tiles.insert(p, row);
            Self::count(&mut self.incoming, row, true);
        } else {
            self.tiles.remove(&p);
        }
        true
    }
    pub(super) fn retain_links(&mut self, mut keep: impl FnMut(Coords, &mut Links) -> bool) {
        self.tiles.retain(|&p, row| {
            let old = *row;
            let retain = keep(p, row);
            if !retain || old != *row {
                Self::count(&mut self.incoming, old, false);
                if retain {
                    Self::count(&mut self.incoming, *row, true);
                }
            }
            retain
        });
    }
    fn links(&self, p: Coords) -> Links {
        self.tiles.get(&p).copied().unwrap_or_else(|| {
            let (_, below, above) = self.levels.get(&p.2).copied().unwrap_or_default();
            Links {
                transparent: false,
                below: (below > 0).then_some((p.0, p.1, below)),
                above: (above > 0).then_some((p.0, p.1, above)),
            }
        })
    }
}

#[derive(Clone, Copy)]
struct Sample {
    blocked: bool,
    skip_corners: bool,
    invisible: bool,
    area_lit: bool,
    lum: f32,
    contents_lum: f32,
}

impl Sample {
    const ABSENT: Self = Self {
        blocked: true, skip_corners: true, invisible: true, area_lit: true,
        lum: 0., contents_lum: f32::NEG_INFINITY,
    };

    fn read(read: &WorldRead, f: &Fields, p: Coords) -> Self {
        let Some(turf) = read.turf_at(p.0, p.1, p.2) else {
            return Self::ABSENT;
        };
        let number = |id, ids: &[u32]| {
            ids.iter()
                .find_map(|&key| read.field(id, key))
                .filter(|v| v.tag == 0x2a)
                .map(|v| v.as_f32())
        };
        let opaque = read.tile(turf).map_or_else(
            || number(turf, &f.opacity).unwrap_or_default() != 0.,
            |t| t.flags & F_OPAQUE != 0,
        );
        let mut mask = if opaque { 15 } else { 0 };
        let mut blocked = opaque;
        let mut contents_lum = f32::NEG_INFINITY;
        for &id in read.contents(turf) {
            contents_lum = contents_lum.max(number(id, &f.luminosity).unwrap_or_default());
            if number(id, &f.opacity).unwrap_or_default() != 0. {
                blocked = true;
                if mask != 15 {
                    mask |= if number(id, &f.flags).unwrap_or_default() as i32 & 2 != 0 {
                        number(id, &f.dir).unwrap_or(2.) as i32
                    } else {
                        15
                    };
                }
            }
        }
        Self {
            blocked,
            skip_corners: number(turf, &f.directional).map_or(mask == 15, |d| d == 15.),
            invisible: number(turf, &f.invisibility).unwrap_or_default() > 100.,
            area_lit: read
                .loc(turf)
                .and_then(|a| number(a, &f.luminosity))
                .unwrap_or_default()
                > 0.,
            lum: number(turf, &f.luminosity).unwrap_or_default().max(contents_lum),
            contents_lum,
        }
    }
}

// Overlapping casts and both passes of the darkness flood read the same
// frozen cells. No sampled state survives the world reservation.
pub(super) struct Samples {
    dimensions: Coords,
    across: usize,
    down: usize,
    pages: Vec<OnceLock<Box<[OnceLock<Sample>; CELLS]>>>,
}

impl Samples {
    pub(super) fn new(dimensions: Coords) -> Self {
        let (w, h, d) = dimensions;
        let across = w.max(0) as usize / SIDE as usize + 1;
        let down = h.max(0) as usize / SIDE as usize + 1;
        let count = across.saturating_mul(down).saturating_mul(d.max(0) as usize);
        // Keep the optimization bounded even for a sparse, unusually large world.
        let pages = (0..if count <= 65536 { count } else { 0 }).map(|_| OnceLock::new()).collect();
        Self { dimensions, across, down, pages }
    }

    fn get(&self, read: &WorldRead, f: &Fields, p: Coords) -> Sample {
        let (x, y, z) = p;
        let (w, h, d) = self.dimensions;
        if x < 1 || y < 1 || z < 1 || x > w || y > h || z > d {
            return Sample::ABSENT;
        }
        if self.pages.is_empty() {
            return Sample::read(read, f, p);
        }
        let (px, py, _) = page(p);
        let index = ((z - 1) as usize * self.down + py as usize) * self.across + px as usize;
        let cells = self.pages[index].get_or_init(|| Box::new(std::array::from_fn(|_| OnceLock::new())));
        *cells[slot(p)].get_or_init(|| Sample::read(read, f, p))
    }
}

impl Source {
    fn strength(&self, x: f32, y: f32, z: f32) -> f32 {
        let x = x + self.offset[0];
        let y = y + self.offset[1];
        let distance = (x * x + y * y + z * z + self.height).sqrt();
        let mut value = 1. - (distance / self.range.max(1.)).clamp(0., 1.);
        if self.angle > 0. && self.angle < 360. {
            let angle = if y == 0. {
                if x >= 0. { 90. } else { 270. }
            } else {
                x.atan2(y).to_degrees().rem_euclid(360.)
            };
            let center = match self.dir {
                5 => 45.,
                4 => 90.,
                6 => 135.,
                2 => 180.,
                10 => 225.,
                8 => 270.,
                9 => 315.,
                _ => 0.,
            };
            let delta = (angle - center).abs();
            let delta = delta.min(360. - delta);
            value = (value * (1. - (delta - self.angle / 2.).max(0.) / 30.)).max(0.);
        }
        value * self.power
    }

    pub(super) fn origin(read: &WorldRead, id: u32) -> Option<Coords> {
        let kind = |id| {
            read.classes()
                .tags
                .get(read.class_of(id)? as usize)
                .copied()
        };
        let mut top = id;
        if let Some(loc) = read.loc(id)
            && matches!(kind(loc), Some(0x08 | 0x09))
        {
            top = loc;
        }
        let turf = if kind(top) == Some(0x0a) {
            top
        } else {
            read.loc(top)?
        };
        if kind(turf) != Some(0x0a) {
            return None;
        }
        read.coordinates(turf)
    }

    pub fn cast(&self, id: u32, read: &WorldRead, f: &Fields, topology: &Topology, cache: &Samples) -> Effect {
        let mut effect = Effect {
            rgb: self.rgb,
            ..Default::default()
        };
        let Some((cx, cy, z)) = Self::origin(read, id) else {
            return effect;
        };
        let (w, h, _) = read.dimensions();
        let visual = self.offset[0].abs().max(self.offset[1].abs()).ceil();
        let working = (self.range + visual).ceil();
        if working < 0. {
            return effect;
        }
        let r = (working as i32).min(w.max(h));
        let side = 2 * r + 1;
        let index = |x, y| ((y + r) * side + x + r) as usize;
        let samples: Vec<_> = (0..side * side)
            .map(|i| {
                let (x, y) = (i % side - r, i / side - r);
                let mut cell = cache.get(read, f, (cx + x, cy + y, z));
                if (x, y) == (0, 0) {
                    cell.lum = working.min(127.).max(cell.contents_lum);
                }
                cell
            })
            .collect();
        let reach = Cell::new(r);
        let sample = |x: i32, y: i32| {
            let dist = x.abs().max(y.abs());
            if dist <= r {
                return samples[index(x, y)];
            }
            reach.set(reach.get().max(dist));
            cache.get(read, f, (cx + x, cy + y, z))
        };
        let los = Los::compute(r, |_, _| true, |x, y| sample(x, y).blocked);
        let lit = view_light(
            r,
            |x, y| sample(x, y).area_lit,
            |x, y| sample(x, y).lum,
            |x, y| sample(x, y).blocked,
        );
        let watch = reach.get();
        effect.origin_reach = Some(((cx, cy, z), watch));
        for px in (cx - watch).max(1) / SIDE..=(cx + watch).min(w) / SIDE {
            for py in (cy - watch).max(1) / SIDE..=(cy + watch).min(h) / SIDE {
                effect.watched.insert((px, py, z));
            }
        }
        let multiz = topology.levels.get(&z).is_some_and(|level| level.0);
        let mut hit = TileSet::default();
        for (i, t) in samples.iter().enumerate() {
            let (x, y) = (i as i32 % side - r, i as i32 / side - r);
            if t.invisible || t.skip_corners || !los.visible(x, y) || lit[i] == UNLIT {
                continue;
            }
            // A partial border can enter view as an opaque face while still
            // passing the game's subsequent IS_OPAQUE_TURF test.
            if t.blocked && lit[i] == SPREAD {
                let front = [(x - 1, y), (x + 1, y), (x, y - 1), (x, y + 1)]
                    .into_iter()
                    .any(|(a, b)| {
                        a.abs() + b.abs() == x.abs() + y.abs() - 1
                            && ((a, b) == (0, 0)
                                || (los.visible(a, b)
                                    && !sample(a, b).blocked
                                    && lit[index(a, b)] != UNLIT))
                    });
                if !front {
                    continue;
                }
            }
            let p = (cx + x, cy + y, z);
            for c in corners(p) {
                hit.set(c, true);
            }
            if multiz {
                for up in [false, true] {
                    let mut prev = p;
                    let mut visited = BTreeSet::from([p]);
                    loop {
                        let link = topology.links(prev);
                        if !up && !link.transparent {
                            break;
                        }
                        let Some(next) = (if up { link.above } else { link.below }) else {
                            break;
                        };
                        effect.watched.insert(page(next));
                        effect.shafts.set(next, true);
                        if !visited.insert(next)
                            || (up && !topology.links(next).transparent)
                            || cache.get(read, f, next).skip_corners
                        {
                            break;
                        }
                        for c in corners(next) {
                            hit.set(c, true);
                        }
                        prev = next;
                    }
                }
            }
        }
        for (key, mask) in hit.0 {
            let mut contributions = Vec::new();
            for i in mask.indices() {
                let (x, y, cz) = position(key, i);
                let strength = self.strength(
                    (x - cx) as f32 + 0.5,
                    (y - cy) as f32 + 0.5,
                    (cz - z) as f32,
                );
                if strength != 0. {
                    contributions.push((i as u8, strength));
                }
            }
            if !contributions.is_empty() {
                effect.pages.insert(key, contributions);
            }
        }
        effect
    }
}
