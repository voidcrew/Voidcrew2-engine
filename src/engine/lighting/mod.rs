//! Shared half-tile corners. The VM publishes one complete lighting generation
//! at the tick boundary. Lighting workers read the previous generation,
//! then map workers can borrow the newly published one.
use crate::engine::jobs::frozen::FrozenCx;
use crate::engine::level::Rect;
use crate::engine::world_read::WorldRead;
use crate::runtime::{Coords, Vm, WorldState};
use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::OnceLock;

pub(crate) mod bridge;
mod publication;
mod holder_appearance;
mod holder_schema;
pub(crate) mod names;
mod holders;
pub(crate) use holders::{materialize_holder, release_obligations};
pub(crate) use holders::available as holders_available;
mod source;
mod neighbors;
pub(crate) use neighbors::NeighborFields;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::{call as test_light_call, fixture as with_lighting_fixture, test_receiver_looks};
mod tracking;

/// Boot rows for `engine::report`: what each lighting shortcut needs from the game.
pub(crate) fn boot_rows(vm: &Vm, off: Option<String>) -> Vec<(String, crate::engine::report::State, String)> {
    use crate::engine::report::{all, class, declares, row, standard};
    let holders_off = off.clone().or_else(|| {
        (std::env::var("RUSTYOND_RENDERER_OWNED_HOLDERS").as_deref() == Ok("0"))
            .then(|| "RUSTYOND_RENDERER_OWNED_HOLDERS=0".to_string())
    });
    let turf = |name: &str| standard(vm, "/turf", name, &format!("/turf/proc/{name}"));
    let mut holders = row(vm, "lighting.holders", "lighting", holders_off, || {
        holder_schema::check(vm, class(vm, "/datum/lighting_object")? as u32)
    });
    // A reviewed build variant (the unit-test build) is on; the table names it.
    if holders.1 == crate::engine::report::State::On
        && let Ok(c) = class(vm, "/datum/lighting_object")
    {
        holders.2 = holder_schema::variants(vm, c as u32).join("; ");
    }
    vec![
        holders,
        row(vm, "lighting.terrain_batch", "lighting", off.clone(), || {
            // The batch reads these by name and treats a missing one as "no flag".
            all(["rd_wants_light_receiver", "skips_lighting_object", "rd_dirty_overlay_cell"].map(turf).into_iter()
                .chain(["flags_1", "space_lit", "rd_explicit_light_links", "turf_flags", "_status_traits", "light_range"]
                    .map(|v| declares(vm, "/turf", v)))
                .chain(["static_lighting", "ambient_lighting", "base_lighting_alpha"].map(|v| declares(vm, "/area", v))))
        }),
        row(vm, "lighting.ambient_neighbors", "lighting", off.clone(), || {
            all([
                turf("enable_ambient_bleed"),
                turf("update_ambient_bleed"),
                turf("ambient_bleed_area"),
                turf("disable_ambient_bleed"),
                turf("rd_light_receiver"),
                standard(vm, "/turf/open/space", "enable_starlight", "/turf/open/space/proc/enable_starlight"),
            ])
        }),
        row(vm, "lighting.publication", "lighting", off.clone(), || turf("rd_light_colors")),
        // The interpreter watches these by name (names.rs); a rename would leave turfs dark silently.
        row(vm, "lighting.var_names", "lighting", off, || {
            all(names::DECLARED.map(|(class, var)| crate::engine::report::declares(vm, class, var)))
        }),
    ]
}

use source::{Effect, Fields, Source, Topology};
pub(crate) type Registry = OnceCell<RefCell<Lighting>>;
type Rgb = [f32; 3];
type PageKey = Coords;
const SIDE: i32 = 16;
const CELLS: usize = (SIDE * SIDE) as usize;

fn page((x, y, z): Coords) -> PageKey {
    (x.div_euclid(SIDE), y.div_euclid(SIDE), z)
}
fn slot((x, y, _): Coords) -> usize {
    (y.rem_euclid(SIDE) * SIDE + x.rem_euclid(SIDE)) as usize
}
fn position((x, y, z): PageKey, slot: usize) -> Coords {
    (
        x * SIDE + slot as i32 % SIDE,
        y * SIDE + slot as i32 / SIDE,
        z,
    )
}
fn corners((x, y, z): Coords) -> [Coords; 4] {
    [(x - 1, y - 1, z), (x, y - 1, z), (x - 1, y, z), (x, y, z)]
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Mask([u64; 4]);

impl Mask {
    fn union(&mut self, other: Self) {
        for (word, bits) in self.0.iter_mut().zip(other.0) {
            *word |= bits;
        }
    }

    fn set(&mut self, index: usize, enabled: bool) -> bool {
        let word = &mut self.0[index / 64];
        let bit = 1u64 << (index % 64);
        let previous = *word;
        if enabled {
            *word |= bit
        } else {
            *word &= !bit
        }
        previous != *word
    }

    fn indices(self) -> impl Iterator<Item = usize> {
        self.0.into_iter().enumerate().flat_map(|(i, mut bits)| {
            std::iter::from_fn(move || {
                if bits == 0 {
                    return None;
                }
                let shift = bits.trailing_zeros();
                bits &= bits - 1;
                Some(i * 64 + shift as usize)
            })
        })
    }
}

#[derive(Default)]
struct TileSet(BTreeMap<PageKey, Mask>);

impl TileSet {
    fn has(&self, p: Coords) -> bool {
        self.0
            .get(&page(p))
            .is_some_and(|m| m.0[slot(p) / 64] & (1 << (slot(p) % 64)) != 0)
    }
    fn set(&mut self, p: Coords, on: bool) -> bool {
        if on {
            return self.0.entry(page(p)).or_default().set(slot(p), true);
        }
        let key = page(p);
        let Some(mask) = self.0.get_mut(&key) else {
            return false;
        };
        let changed = mask.set(slot(p), false);
        if *mask == Mask::default() {
            self.0.remove(&key);
        }
        changed
    }
    fn set_batch_on(&mut self, coords: impl IntoIterator<Item = Coords>) {
        let mut last_key: Option<PageKey> = None;
        let mut cur_mask = Mask::default();
        for p in coords {
            let key = page(p);
            if last_key != Some(key) {
                if let Some(prev) = last_key {
                    self.0.insert(prev, cur_mask);
                }
                cur_mask = self.0.get(&key).copied().unwrap_or_default();
                last_key = Some(key);
            }
            cur_mask.set(slot(p), true);
        }
        if let Some(prev) = last_key {
            self.0.insert(prev, cur_mask);
        }
    }
    /// Modify one receiver rectangle a page at a time. Report only transitions.
    fn rectangle(
        &mut self,
        (x, y, z): Coords,
        right: i32,
        top: i32,
        on: bool,
        mut changed: impl FnMut(PageKey, Mask),
    ) {
        for py in y / SIDE..=top / SIDE {
            for px in x / SIDE..=right / SIDE {
                let key = (px, py, z);
                let lo = (x - px * SIDE).max(0);
                let hi = (right - px * SIDE).min(SIDE - 1);
                let row = ((1u64 << (hi - lo + 1)) - 1) << lo;
                let mut mask = self.0.get(&key).copied().unwrap_or_default();
                let old = mask;
                for i in (y - py * SIDE).max(0)..=(top - py * SIDE).min(SIDE - 1) {
                    let bit = (i * SIDE) as usize;
                    let bits = row << (bit % 64);
                    if on {
                        mask.0[bit / 64] |= bits;
                    } else {
                        mask.0[bit / 64] &= !bits;
                    }
                }
                if mask != old {
                    changed(key, Mask(std::array::from_fn(|i| old.0[i] ^ mask.0[i])));
                    if mask == Mask::default() {
                        self.0.remove(&key);
                    } else {
                        self.0.insert(key, mask);
                    }
                }
            }
        }
    }

    fn take(&mut self, limit: usize) -> Vec<Coords> {
        let batch: Vec<_> = self
            .0
            .iter()
            .flat_map(|(&key, mask)| mask.indices().map(move |i| position(key, i)))
            .take(limit)
            .collect();
        for &p in &batch {
            self.set(p, false);
        }
        batch
    }
}

fn round64(v: f32) -> f32 {
    (v * 64.0 + 0.5).floor() / 64.0
}

fn display(raw: Rgb) -> (Rgb, bool) {
    let peak = raw.into_iter().fold(f32::NEG_INFINITY, f32::max);
    let factor = 1.0 / peak.max(1.0);
    (raw.map(|v| round64(v * factor)), round64(peak) > 1e-6)
}

#[derive(PartialEq, Debug)]
struct TileLight {
    colors: [Rgb; 4],
    lit: bool,
}

impl TileLight {
    fn from_corners(raw: [Rgb; 4]) -> Self {
        let displayed = raw.map(display);
        Self {
            colors: displayed.map(|c| c.0),
            lit: displayed.iter().any(|c| c.1),
        }
    }
}

struct CornerPage {
    sources: BTreeSet<u32>,
    sums: Box<[Rgb; CELLS]>,
}

pub(crate) struct Lighting {
    fields: Fields,
    topology: Topology,
    sources: BTreeMap<u32, Source>,
    pending: BTreeSet<u32>,
    effects: HashMap<u32, Effect>,
    // Sources watching these pages, excluding ones already queued by a point
    // change there. Effects retain their complete footprint until publication.
    watchers: HashMap<PageKey, BTreeSet<u32>>,
    pages: BTreeMap<PageKey, CornerPage>,
    receivers: TileSet,
    dirty: TileSet,
    holders: holders::Holders,
    dimensions: Coords,
    last_publication_ms: f32,
}

impl Lighting {
    fn new(vm: &Vm) -> Self {
        Self {
            fields: Fields::new(vm),
            dimensions: vm.world.grid.borrow().dimensions,
            last_publication_ms: 0.,
            topology: Default::default(),
            sources: Default::default(),
            pending: Default::default(),
            effects: Default::default(),
            watchers: Default::default(),
            pages: Default::default(),
            receivers: Default::default(),
            dirty: Default::default(),
            holders: Default::default(),
        }
    }
    fn set(&mut self, id: u32, src: Source) {
        if self.sources.get(&id) != Some(&src) {
            self.sources.insert(id, src);
            self.pending.insert(id);
        }
    }
    fn remove(&mut self, id: u32) {
        if self.sources.remove(&id).is_some() {
            self.pending.insert(id);
        }
    }
    fn invalidate(&mut self, key: PageKey) {
        if let Some(ids) = self.watchers.remove(&key) {
            self.pending.extend(ids);
        }
    }
    fn unwatch(&mut self, key: PageKey, id: u32) {
        if let Some(ids) = self.watchers.get_mut(&key) {
            ids.remove(&id);
            if ids.is_empty() {
                self.watchers.remove(&key);
            }
        }
    }
    fn region(&mut self, origin: Coords, right: i32, top: i32, enabled: bool) {
        self.receivers
            .rectangle(origin, right, top, enabled, |key, mask| {
                self.dirty.0.entry(key).or_default().union(mask);
            });
    }
    fn raw(&self, p: Coords) -> Rgb {
        self.pages
            .get(&page(p))
            .map_or([0.; 3], |c| c.sums[slot(p)])
    }
    fn tile(&self, p: Coords) -> Option<TileLight> {
        if !self.receivers.has(p) {
            return None;
        }
        Some(TileLight::from_corners(corners(p).map(|c| self.raw(c))))
    }
    fn lum(&self, p: Coords, min: f32, max: f32, dynamic: f32) -> Result<f32, String> {
        if !self.receivers.has(p) {
            return Ok(1.0);
        }
        if max == min {
            return Err("Division by zero".into());
        }
        let c = corners(p);
        let raw = [c[3], c[1], c[0], c[2]].into_iter().fold(0., |sum, p| {
            let [r, g, b] = self.raw(p);
            sum + (r + b + g)
        });
        Ok(((raw / 12.0 - min) / (max - min) + dynamic).clamp(0., 1.))
    }
}

// Each worker has a private result slot. The page reducer can read any slot
// only after every source's calculation has joined.
fn parallel_map<T: Send + Sync>(
    cx: &FrozenCx,
    len: usize,
    f: impl Fn(usize) -> T + Sync,
) -> Vec<T> {
    let slots: Vec<_> = (0..len).map(|_| OnceLock::new()).collect();
    cx.par_for(len, 1, |i, _, _| {
        slots[i].get_or_init(|| f(i));
    });
    slots.into_iter().map(|s| s.into_inner().unwrap()).collect()
}

struct Publication {
    effects: BTreeMap<u32, Effect>,
    pages: Vec<(PageKey, Option<CornerPage>, TileSet)>,
}

impl Lighting {
    fn compute(&self, world: &WorldRead, cx: &FrozenCx, ids: &[u32]) -> Publication {
        let cache = source::Samples::new(world.dimensions());
        let effects: BTreeMap<_, _> = parallel_map(cx, ids.len(), |i| {
            let id = ids[i];
            let effect = self.sources.get(&id).map_or_else(Effect::default, |s| {
                s.cast(id, world, &self.fields, &self.topology, &cache)
            });
            (id, effect)
        })
        .into_iter()
        .collect();
        // Transpose the changed sources by page. The serial work here is per
        // source/page pair; all per-corner accumulation runs on the pool.
        let mut changes: BTreeMap<PageKey, Vec<u32>> = BTreeMap::new();
        for (&id, new) in &effects {
            if let Some(old) = self.effects.get(&id) {
                for &key in old.pages.keys() {
                    changes.entry(key).or_default().push(id);
                }
            }
            for &key in new.pages.keys() {
                let ids = changes.entry(key).or_default();
                if ids.last() != Some(&id) {
                    ids.push(id);
                }
            }
        }
        let changes: Vec<_> = changes.into_iter().collect();
        let pages = parallel_map(cx, changes.len(), |i| {
            let (key, changed) = &changes[i];
            let old = self.pages.get(key);
            let mut ids = old.map_or_else(BTreeSet::new, |p| p.sources.clone());
            for id in changed {
                if effects[id].pages.contains_key(key) {
                    ids.insert(*id);
                } else {
                    ids.remove(id);
                }
            }
            let mut sums = Box::new([[0.; 3]; CELLS]);
            for id in &ids {
                let effect = effects.get(id).unwrap_or_else(|| &self.effects[id]);
                for &(index, strength) in &effect.pages[key] {
                    for (sum, channel) in sums[index as usize].iter_mut().zip(effect.rgb) {
                        *sum += strength * channel;
                    }
                }
            }
            let mut dirty = TileSet::default();
            for (i, &sum) in sums.iter().enumerate() {
                let before = old.map_or([0.; 3], |p| p.sums[i]);
                if before != sum && display(before) != display(sum) {
                    let (x, y, z) = position(*key, i);
                    for p in [(x, y, z), (x + 1, y, z), (x, y + 1, z), (x + 1, y + 1, z)] {
                        if self.receivers.has(p) {
                            dirty.set(p, true);
                        }
                    }
                }
            }
            (
                *key,
                (!ids.is_empty()).then_some(CornerPage { sources: ids, sums }),
                dirty,
            )
        });
        Publication { effects, pages }
    }

    fn publish(&mut self, publication: Publication) {
        if publication.effects.len() == self.pending.len() {
            self.pending.clear();
        } else {
            for id in publication.effects.keys() {
                self.pending.remove(id);
            }
        }
        for (id, effect) in publication.effects {
            if let Some(old) = self.effects.remove(&id) {
                for key in old.watched {
                    self.unwatch(key, id);
                }
            }
            if self.sources.contains_key(&id) {
                for &key in &effect.watched {
                    self.watchers.entry(key).or_default().insert(id);
                }
                self.effects.insert(id, effect);
            }
        }
        for (key, page, dirty) in publication.pages {
            if let Some(page) = page {
                self.pages.insert(key, page);
            } else {
                self.pages.remove(&key);
            }
            for (key, mask) in dirty.0 {
                self.dirty.0.entry(key).or_default().union(mask);
            }
        }
    }
}

impl Vm<'_> {
    /// Headless ticks pass no links. The lighting guard stays on the VM thread;
    /// workers only borrow the completed generation until the send batch joins.
    pub(crate) fn run_tick_window(
        &self,
        connections: &[u64],
        send: impl Fn(usize, Option<&Lighting>) + Sync,
    ) {
        self.run_link_window(&Default::default(), connections, send);
    }

    pub(crate) fn run_link_window(
        &self,
        workers: &crate::engine::jobs::LinkWorkers,
        connections: &[u64],
        send: impl Fn(usize, Option<&Lighting>) + Sync,
    ) {
        let jobs = &self.engine.jobs;
        let registry = self.world.lighting.get();
        if let Some(reg) = registry {
            reg.borrow_mut().last_publication_ms = 0.;
        }
        let liquid_reg = self.world.liquids.get();
        let step_liquids = if let Some(reg) = liquid_reg {
            let mut liq = reg.borrow_mut();
            liq.reset_tick_timings();
            liq.should_step_this_tick()
        } else {
            false
        };
        if connections.is_empty()
            && !jobs.has_pending_frozen()
            && registry.is_none_or(|r| r.borrow().pending.is_empty())
            && !step_liquids
        {
            return;
        }

        let mut guard = registry.map(RefCell::borrow_mut);
        let lights = guard.as_deref_mut();
        let mut liq_guard = step_liquids.then(|| liquid_reg.unwrap().borrow_mut());
        let liquids = liq_guard.as_deref_mut();
        jobs.run_window(
            self.world.shared(),
            connections,
            workers,
            move |read, cx| {
                if let Some(liquids) = liquids {
                    liquids.step_frozen(read, cx);
                }
                lights.map(|lights| {
                    if !lights.pending.is_empty() {
                        let start = std::time::Instant::now();
                        let ids: Vec<_> = lights.pending.iter().copied().collect();
                        let publication = lights.compute(read, cx, &ids);
                        lights.publish(publication);
                        lights.last_publication_ms = start.elapsed().as_secs_f32() * 1000.;
                    }
                    &*lights
                })
            },
            |i, published| send(i, *published),
        );
    }
}
