//! Surface-first stacks. Plan both ends before population, smoothing or encoding.
use super::super::{GenCx, check_cancelled, r#gen, noise};
use super::emit::{self, CARDINAL, Grid, PlanetResultV2, Random, Rect};
use super::*;
use crate::engine::jobs::NoCx;
use std::collections::VecDeque;
use std::ops::Range;
use std::sync::Mutex;
use std::time::Instant;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct LevelSpec {
    pub cave_only: bool,
    pub initial_closed_chance: u8,
    pub rivers: bool,
    /// None inherits the planet's dock strip.
    pub dock_strip_rows: Option<u16>,
    pub landing_turf: Option<TypeId>,
    /// The remaining settings describe the pair starting on this level.
    pub links_down: u8,
    pub link_spacing: u16,
    pub link_type: Option<TypeId>,
}

pub(crate) fn level_seed(seed: u64, depth: usize) -> u64 {
    if depth == 0 {
        seed
    } else {
        noise::stream(seed, 80 + depth as u64)
    }
}

pub(crate) fn default_links() -> [LevelSpec; 3] {
    std::array::from_fn(|depth| LevelSpec {
        cave_only: depth > 0,
        initial_closed_chance: 0,
        rivers: depth == 0,
        dock_strip_rows: (depth > 0).then_some(0),
        landing_turf: None,
        links_down: 2,
        link_spacing: 12,
        link_type: None,
    })
}

pub(crate) fn defaults(terrain: &PlanetSpec) -> [LevelSpec; 3] {
    let mut specs = default_links();
    for (depth, spec) in specs.iter_mut().enumerate() {
        spec.initial_closed_chance = (terrain.ca.initial_closed_chance + 5 * depth as u8).min(100);
    }
    specs
}

impl LevelSpec {
    pub(crate) fn validate<'a>(&self, spec: impl Into<ClassicView<'a>>) -> Result<(), String> {
        let spec = spec.into();
        if self.initial_closed_chance > 100
            || !(1..=64).contains(&self.links_down)
            || self.link_spacing == 0
        {
            return Err("invalid level_specs density, link count or spacing".into());
        }
        if let Some(id) = self.landing_turf
            && (spec.tile_classes.get(&id).is_none_or(|t| t.dense)
                || spec.rivers.is_some_and(|r| r.turf_type == id))
        {
            return Err(
                "landing_turf needs a non-dense tile_classes entry distinct from the river turf"
                    .into(),
            );
        }
        Ok(())
    }
}

// A stack lends whole levels to the existing pool. Within a loan each level's
// chunks run serially, preserving cancellation without nested pool loans.
struct LayerCx<'a>(&'a dyn GenCx);
impl GenCx for LayerCx<'_> {
    fn record_stage(&self, stage: &'static str, elapsed: std::time::Duration) {
        self.0.record_stage(stage, elapsed)
    }
    fn seed(&self) -> u64 {
        self.0.seed()
    }
    fn cancelled(&self) -> bool {
        self.0.cancelled()
    }
    fn set_progress(&self, _: u8) {}
    fn par_for(&self, n: usize, chunk: usize, f: &(dyn Fn(usize, Range<usize>) + Sync)) {
        NoCx(self.seed()).par_for(n, chunk, f)
    }
}

pub(crate) fn by_level<T: Send>(
    cx: &dyn GenCx,
    n: usize,
    run: impl Fn(usize, &dyn GenCx) -> Result<T, String> + Sync,
) -> Result<Vec<T>, String> {
    let slots: Vec<_> = (0..n).map(|_| Mutex::new(None)).collect();
    cx.par_for(n, 1, &|i, _| {
        *slots[i].lock().unwrap() = Some(run(i, &LayerCx(cx)));
    });
    check_cancelled(cx)?;
    slots
        .into_iter()
        .map(|slot| slot.into_inner().unwrap().expect("completed level chunk"))
        .collect()
}

fn dry(grid: &Grid, c: usize) -> bool {
    !grid.class(c).dense && !grid.river[c]
}

pub(crate) fn excavate<'a>(
    grid: &mut Grid,
    c: usize,
    spec: impl Into<ClassicView<'a>>,
    settings: &LevelSpec,
    landing: bool,
) -> Result<(), String> {
    let spec = spec.into();
    let custom = landing.then_some(settings.landing_turf).flatten();
    if custom.is_none() && dry(grid, c) {
        return Ok(());
    }
    let biome = &spec.biomes[usize::from(grid.level.biome[c])];
    let floor = custom
        .or_else(|| {
            biome.open.iter().map(|t| t.0).find(|&id| {
                !grid.dense_type(id) && !spec.rivers.is_some_and(|r| r.turf_type == id)
            })
        })
        .or(settings.landing_turf)
        .ok_or_else(|| format!("biome {} needs a walkable floor for level links", biome.key))?;
    grid.replace(c, floor);
    grid.river[c] = false;
    Ok(())
}

/// Shuffle within each preference class. Preserve existing dry ground on both
/// ends when possible, avoiding the dock and an existing middle-level landing.
pub(crate) fn choose_sites(
    upper: &Grid,
    lower: &Grid,
    settings: &LevelSpec,
    seed: u64,
    cx: &dyn GenCx,
) -> Result<Vec<usize>, String> {
    let w = usize::from(upper.level.width);
    let mut buckets: [Vec<usize>; 12] = Default::default();
    for c in 0..upper.level.turf.len() {
        if c % 1024 == 0 {
            check_cancelled(cx)?;
        }
        if upper.ruins[c] || lower.ruins[c] {
            continue;
        }
        let used = upper.landings[c] || lower.landings[c];
        let reserved = (upper.flags[c] | lower.flags[c]) & NO_RUINS != 0;
        let cost = usize::from(!dry(upper, c)) + usize::from(!dry(lower, c));
        buckets[6 * usize::from(used) + 3 * usize::from(reserved) + cost].push(c);
    }
    let mut rng = Random::new(seed, 70);
    let mut sites = Vec::<usize>::new();
    for (rank, mut bucket) in buckets.into_iter().enumerate() {
        // Reuse an endpoint only when the footprint admits no separate pair.
        if rank >= 6 && !sites.is_empty() {
            break;
        }
        while !bucket.is_empty() {
            if bucket.len() % 1024 == 0 {
                check_cancelled(cx)?;
            }
            let c = rng.take(&mut bucket);
            if sites.iter().all(|&s| {
                (s % w).abs_diff(c % w).max((s / w).abs_diff(c / w))
                    >= usize::from(settings.link_spacing)
            }) {
                sites.push(c);
                if sites.len() == usize::from(settings.links_down) {
                    return Ok(sites);
                }
            }
        }
    }
    if sites.is_empty() {
        return Err("no level link site outside reserved ruins".into());
    }
    Ok(sites)
}

/// A 0-1 flood gives a parent tree rooted at a landing. Dry floor costs zero,
/// each wall or wet cell one. Materialize only branches needed by existing
/// open space. Attach river pockets and provide dry routes between landings and
/// dry rooms. Each parent chain is marked and carved at most once.
pub(crate) fn connect<'a>(
    grid: &mut Grid,
    spec: impl Into<ClassicView<'a>>,
    settings: &LevelSpec,
    cx: &dyn GenCx,
    exterior: bool,
) -> Result<(), String> {
    let spec = spec.into();
    let root = grid
        .landings
        .iter()
        .position(|&b| b)
        .ok_or("level has no landing")?;
    let n = grid.landings.len();
    // Cache terrain tags outside the inner flood loop.
    let cost: Vec<_> = (0..n).map(|c| u32::from(!dry(grid, c))).collect();
    let mut parent = vec![usize::MAX; n];
    let mut dist = vec![u32::MAX; n];
    let mut queue = VecDeque::from([root]);
    dist[root] = 0;
    let mut visits = 0;
    while let Some(c) = queue.pop_front() {
        if visits % 1024 == 0 {
            check_cancelled(cx)?;
        }
        visits += 1;
        for dir in CARDINAL {
            let Some(next) = grid.step(c, dir) else {
                continue;
            };
            if grid.ruins[next] && (exterior || cost[next] != 0) {
                continue;
            }
            let d = dist[c] + cost[next];
            if d < dist[next] {
                dist[next] = d;
                parent[next] = c;
                if cost[next] == 0 {
                    queue.push_front(next);
                } else {
                    queue.push_back(next);
                }
            }
        }
    }
    // Keep the union of paths to all original open cells, including river pockets.
    let mut needed = vec![false; n];
    needed[root] = true;
    for start in 0..n {
        if start % 1024 == 0 {
            check_cancelled(cx)?;
        }
        if grid.class(start).dense || (exterior && grid.ruins[start]) {
            continue;
        }
        let mut c = start;
        while !needed[c] {
            if parent[c] == usize::MAX {
                return Err(crate::engine::error_codes::tagged(
                    crate::engine::error_codes::RUINS_ISOLATE,
                    "reserved ruins isolate open space from level links",
                ));
            }
            needed[c] = true;
            c = parent[c];
        }
    }
    // Every original dry cell and every wall opened to join a wet pocket gets
    // a dry route home. Terminal river branches can stay wet.
    let mut joined = vec![false; n];
    joined[root] = true;
    for start in 0..n {
        if start % 1024 == 0 {
            check_cancelled(cx)?;
        }
        if !needed[start] || (grid.river[start] && !grid.class(start).dense) {
            continue;
        }
        let mut c = start;
        while !joined[c] {
            if cost[c] != 0 {
                excavate(grid, c, spec, settings, false)?;
            }
            joined[c] = true;
            c = parent[c];
        }
    }
    Ok(())
}

// Keep the previous corridors for seeds whose exterior already survives a
// stamp. A wet pocket need only have a walkable route, but every dry floor
// must also be reachable without crossing a river.
pub(crate) fn exterior_connected(grid: &Grid, cx: &dyn GenCx) -> Result<bool, String> {
    let root = grid
        .landings
        .iter()
        .position(|&b| b)
        .ok_or("level has no landing")?;
    for dry_only in [true, false] {
        let pass =
            |i: usize| !grid.ruins[i] && !grid.class(i).dense && (!dry_only || !grid.river[i]);
        let mut seen = vec![false; grid.ruins.len()];
        let mut queue = vec![root];
        seen[root] = true;
        let mut head = 0;
        while head < queue.len() {
            if head % 1024 == 0 {
                check_cancelled(cx)?;
            }
            let c = queue[head];
            head += 1;
            for n in CARDINAL.into_iter().filter_map(|d| grid.step(c, d)) {
                if !seen[n] && pass(n) {
                    seen[n] = true;
                    queue.push(n);
                }
            }
        }
        if (0..seen.len()).any(|i| !seen[i] && pass(i)) {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) fn place_links<'a>(
    grids: &mut [&mut Grid],
    spec: impl Into<ClassicView<'a>>,
    level_specs: &[LevelSpec; 3],
    seed: u64,
    cx: &dyn GenCx,
) -> Result<Vec<Vec<(u32, Option<TypeId>)>>, String> {
    let spec = spec.into();
    let n = grids.len();
    for grid in grids.iter_mut() {
        grid.prepare_landings(spec);
    }
    let mut links = vec![Vec::new(); n];
    for i in 0..n - 1 {
        let (above, below) = grids.split_at_mut(i + 1);
        let (upper, lower) = (&mut *above[i], &mut *below[0]);
        let lv_seed = level_seed(seed, i);
        for c in choose_sites(upper, lower, &level_specs[i], lv_seed, cx)? {
            for (g, depth) in [(&mut *upper, i), (&mut *lower, i + 1)] {
                excavate(g, c, spec, &level_specs[depth], true)?;
                g.landings[c] = true;
                g.flags[c] |= NO_RUINS;
            }
            links[i].push((c as u32, level_specs[i].link_type));
        }
    }
    Ok(links)
}

pub(crate) fn connect_level<'a>(
    grid: &mut Grid,
    spec: impl Into<ClassicView<'a>>,
    settings: &LevelSpec,
    cx: &dyn GenCx,
) -> Result<(), String> {
    let spec = spec.into();
    connect(grid, spec, settings, cx, false)?;
    if grid.ruins.iter().any(|&reserved| reserved) && !exterior_connected(grid, cx)? {
        connect(grid, spec, settings, cx, true)?;
    }
    Ok(())
}

pub(crate) fn link_and_connect<'a>(
    grids: &mut [Option<Grid>],
    spec: impl Into<ClassicView<'a>>,
    level_specs: &[LevelSpec; 3],
    seed: u64,
    cx: &dyn GenCx,
) -> Result<Vec<Vec<(u32, Option<TypeId>)>>, String> {
    let spec = spec.into();
    let n = grids.len();
    let links_started = Instant::now();
    let links = {
        let mut refs: Vec<&mut Grid> = grids
            .iter_mut()
            .map(|slot| slot.as_mut().ok_or("level_links requires terrain on every level"))
            .collect::<Result<_, _>>()?;
        place_links(&mut refs, spec, level_specs, seed, cx)?
    };
    cx.set_progress(60);
    cx.record_stage("level_links", links_started.elapsed());
    let mut slots: Vec<Mutex<Grid>> = grids
        .iter_mut()
        .map(|slot| Mutex::new(slot.take().unwrap()))
        .collect();
    let connected = by_level(cx, n, |i, inner| {
        let mut g = slots[i].lock().unwrap();
        let corridors_started = Instant::now();
        connect_level(&mut g, spec, &level_specs[i], inner)?;
        inner.record_stage("corridors", corridors_started.elapsed());
        Ok(())
    });
    for (dst, slot) in grids.iter_mut().zip(slots.drain(..)) {
        *dst = Some(slot.into_inner().unwrap());
    }
    connected?;
    Ok(links)
}

pub(crate) fn stack_hash(
    levels: &[emit::GeneratedLevel],
    cx: &dyn GenCx,
) -> Result<u64, String> {
    if levels.len() == 1 {
        return Ok(emit::hash_level(&levels[0]));
    }
    // Each canonical per-level digest includes its outgoing links in plan order.
    let mut hash = noise::stream(levels.len() as u64, 90);
    for level in levels {
        check_cancelled(cx)?;
        hash = noise::stream(hash, emit::hash_level(level));
    }
    Ok(hash)
}

#[cfg(test)]
pub(crate) fn stack_hash_by_path<'a, L: std::borrow::Borrow<emit::GeneratedLevel>>(
    levels: &[L],
    path_of: &(dyn Fn(TypeId) -> &'a str + 'a),
) -> u64 {
    if levels.len() == 1 {
        return emit::hash_level_by_path(levels[0].borrow(), path_of);
    }
    let mut hash = noise::stream(levels.len() as u64, 90);
    for level in levels {
        hash = noise::stream(hash, emit::hash_level_by_path(level.borrow(), path_of));
    }
    hash
}

pub(super) fn generate_stack(
    spec: &PlanetSpecV2,
    p: &GenParams,
    cx: &dyn GenCx,
    ruins: &[Rect],
    start: Instant,
) -> Result<PlanetResultV2, String> {
    if !(2..=3).contains(&p.levels) {
        return Err("stack requires 2 or 3 levels".into());
    }
    let n = usize::from(p.levels);
    let params: Vec<_> = (0..n)
        .map(|i| GenParams {
            levels: 1,
            seed: level_seed(p.seed, i),
            ..p.clone()
        })
        .collect();
    let prepared = by_level(cx, n, |i, inner| {
        let settings = &spec.level_specs[i];
        let mut terrain = r#gen::TerrainConfig::from_spec(&spec.terrain);
        terrain.ca.initial_closed_chance = settings.initial_closed_chance;
        terrain.cave_only = settings.cave_only;
        emit::prepare_grid(
            spec,
            &terrain,
            &params[i],
            inner,
            settings.dock_strip_rows.unwrap_or(spec.dock_strip_rows),
            (i == 0).then_some(ruins),
            settings.rivers,
            true,
        )
    })?;
    let ruin_plan_micros = prepared[0].ruin_plan_micros;
    cx.set_progress(55);
    let mut grid_slots: Vec<Option<Grid>> = Vec::with_capacity(n);
    let mut placements_by_level = Vec::with_capacity(n);
    for p in prepared {
        grid_slots.push(Some(p.grid));
        placements_by_level.push(p.placements);
    }
    let links = link_and_connect(&mut grid_slots, spec, &spec.level_specs, p.seed, cx)?;
    let slots: Vec<_> = grid_slots
        .into_iter()
        .zip(placements_by_level)
        .map(|(grid, placements)| Mutex::new((grid.unwrap(), placements)))
        .collect();
    let levels = by_level(cx, n, |i, inner| {
        let mut guard = slots[i].lock().unwrap();
        let (grid, placements) = &mut *guard;
        let population_started = Instant::now();
        let mut plans = populate::plan(grid, spec, &params[i], inner)?;
        inner.record_stage("population", population_started.elapsed());
        plans.ruins = std::mem::take(placements);
        plans.links.clone_from(&links[i]);
        emit::encode(grid, spec, params[i].seed, plans, inner)
    })?;
    cx.set_progress(95);
    let hash = stack_hash(&levels, cx)?;
    check_cancelled(cx)?;
    cx.set_progress(100);
    Ok(PlanetResultV2 {
        levels,
        hash,
        gen_micros: start.elapsed().as_micros() as u64,
        ruin_plan_micros,
    })
}
