//! Frozen isothermal turf-edge proposals. LINDA decides which edges actually
//! share. A resumed subsystem can observe entirely different gas lists.
use super::bridge::{self, BridgeCx, BridgeEntry, BridgeOut, BridgeResult};
use super::jobs::{
    JobHandle, JobStatus,
    frozen::{Access, FrozenCx, FrozenSpec, Store},
};
use super::world_read::WorldRead;
use crate::runtime::{Val, Vm};
use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::OnceLock;

#[derive(Default)]
pub(super) struct Air {
    schema: OnceCell<Arc<Fields>>,
    pending: std::cell::Cell<Option<JobHandle>>,
    batch: RefCell<Batch>,
}

struct Fields {
    air: Vec<u32>,
    neighbors: Vec<u32>,
    planetary: Vec<u32>,
    hotspot: Vec<u32>,
    gases: Vec<u32>,
    temp: Vec<u32>,
    archived_temp: Vec<u32>,
    last_share: Vec<u32>,
    volume: Vec<u32>,
    turf_mix: Val,
    species: [Val; 2],
}

impl Fields {
    fn new(vm: &Vm) -> Self {
        Self {
            air: vm.string_ids("air"),
            neighbors: vm.string_ids("atmos_adjacent_turfs"),
            planetary: vm.string_ids("planetary_atmos"),
            hotspot: vm.string_ids("active_hotspot"),
            gases: vm.string_ids("gases"),
            temp: vm.string_ids("temperature"),
            archived_temp: vm.string_ids("temperature_archived"),
            last_share: vm.string_ids("last_share"),
            volume: vm.string_ids("volume"),
            turf_mix: vm.text_to_path("/datum/gas_mixture/turf"),
            species: [
                vm.text_to_path("/datum/gas/oxygen"),
                vm.text_to_path("/datum/gas/nitrogen"),
            ],
        }
    }
}

#[derive(Clone, Copy)]
struct Cell {
    mix: u32,
    amounts: [f32; 2],
    temp: f32,
    coeff: f32,
}

#[derive(Clone, Copy)]
struct Edge {
    cells: [Cell; 2],
    delta: [f32; 2],
}

impl Edge {
    fn new(a: Cell, b: Cell, quantum: f32) -> Option<Self> {
        if a.temp != b.temp || a.mix == b.mix {
            return None;
        }
        let delta = std::array::from_fn(|i| {
            let diff = ((a.amounts[i] - b.amounts[i]) / quantum + 0.5).floor() * quantum;
            diff * if diff > 0.0 { a.coeff } else { b.coeff }
        });
        Some(Self {
            cells: [a, b],
            delta,
        })
    }

    /// Accept exactly LINDA's rounded f32 results only when they transfer
    /// exactly equal amounts. Bounded inputs make both f64 sums exact.
    fn applied(&self, current: [[f32; 2]; 2]) -> Option<[[f32; 2]; 2]> {
        let [mut a, mut b] = current;
        for i in 0..2 {
            let old = f64::from(a[i]) + f64::from(b[i]);
            a[i] -= self.delta[i];
            b[i] += self.delta[i];
            if !bounded(a[i]) || !bounded(b[i]) || f64::from(a[i]) + f64::from(b[i]) != old {
                return None;
            }
        }
        Some([a, b])
    }
}

fn bounded(n: f32) -> bool {
    (0.001..=4096.0).contains(&n)
}

type EdgeMap = HashMap<(u32, u32), Edge>;

#[derive(Default)]
struct Batch {
    edges: EdgeMap,
    planned: usize,
    window_ms: f32,
    applied: u32,
    moved: u32,
    min_wind: f32,
    gas_constant: f32,
}

fn field(read: &WorldRead, id: u32, names: &[u32]) -> Option<Val> {
    names.iter().find_map(|&name| read.field(id, name))
}

fn id_of(value: Option<Val>, tag: u8) -> Option<u32> {
    value.filter(|v| v.tag == tag).map(|v| v.data)
}

fn snapshot(read: &WorldRead, f: &Fields, tile: u32) -> Option<(Cell, u32)> {
    if field(read, tile, &f.planetary).is_some_and(|v| v.truthy())
        || field(read, tile, &f.hotspot).is_some_and(|v| v.truthy())
    {
        return None;
    }
    let mix = id_of(field(read, tile, &f.air), 0x29)?;
    if read.class_of(mix)? != f.turf_mix.data {
        return None;
    }
    let temp = field(read, mix, &f.temp)?.as_f32();
    if !(275.0..=310.0).contains(&temp) {
        return None;
    }
    let gases = id_of(field(read, mix, &f.gases), 0x28)?;
    let neighbors = id_of(field(read, tile, &f.neighbors), 0x28)?;
    let degree = read.lists().positions(neighbors)?.len();
    if !(1..=6).contains(&degree) || read.lists().positions(gases)?.len() != 2 {
        return None;
    }
    let mut amounts = [0.0; 2];
    for (species, row) in read.lists().associations(gases)? {
        let i = f.species.iter().position(|&id| id == species)?;
        let value = read.lists().positions(id_of(Some(row), 0x28)?)?.first()?;
        if value.tag != 0x2a {
            return None;
        }
        amounts[i] = value.as_f32();
    }
    if !amounts.into_iter().all(bounded) {
        return None;
    }
    Some((
        Cell {
            mix,
            amounts,
            temp,
            coeff: 1.0 / (degree + 1) as f32,
        },
        neighbors,
    ))
}

fn chunks<T: Send + Sync>(
    cx: &FrozenCx,
    len: usize,
    build: impl Fn(std::ops::Range<usize>) -> T + Sync,
) -> Vec<T> {
    const SIZE: usize = 16;
    let slots: Vec<_> = (0..len.div_ceil(SIZE)).map(|_| OnceLock::new()).collect();
    cx.par_for(len, SIZE, |i, range, _| {
        assert!(slots[i].set(build(range)).is_ok());
    });
    slots
        .into_iter()
        .map(|slot| slot.into_inner().unwrap())
        .collect()
}

fn prepare(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let active = bridge::list_items(cx, args[0])?;
    let quantum = bridge::arg_num(cx, args, 1)?;
    let min_wind = bridge::arg_num(cx, args, 2)?;
    let gas_constant = bridge::arg_num(cx, args, 3)?;
    if !quantum.is_finite()
        || quantum <= 0.0
        || !min_wind.is_finite()
        || min_wind < 0.0
        || !gas_constant.is_finite()
        || gas_constant <= 0.0
    {
        return Err("invalid gas transfer constants".into());
    }
    let air = &cx.vm.engine.air;
    let fields = Arc::clone(air.schema.get_or_init(|| Arc::new(Fields::new(cx.vm))));
    let jobs = &cx.vm.engine.jobs;
    if let Some(old) = air.pending.take() {
        let _ = jobs.free(old); // A paused run can be abandoned or its slot can expire.
    }
    let spec = FrozenSpec {
        system: "air",
        seed: 0,
        bytes_hint: active
            .len()
            .saturating_mul(6 * (std::mem::size_of::<Edge>() + 32)),
        access: Access::new(
            &[
                Store::Tiles,
                Store::Columns,
                Store::Classes,
                Store::Objects,
                Store::Lists,
            ],
            None,
        ),
        output_hash: |_| None,
        run: Box::new(move |read, workers| {
            let start = std::time::Instant::now();
            let edges: EdgeMap = chunks(workers, active.len(), |range| {
                let mut edges = Vec::new();
                for source in &active[range] {
                    if source.tag != 0x29 {
                        continue;
                    }
                    let Some((a, neighbors)) = snapshot(read, &fields, source.data) else {
                        continue;
                    };
                    for dest in read.lists().positions(neighbors).unwrap_or_default() {
                        if dest.tag == 0x29
                            && let Some((b, _)) = snapshot(read, &fields, dest.data)
                            && let Some(edge) = Edge::new(a, b, quantum)
                        {
                            edges.push(((source.data, dest.data), edge));
                        }
                    }
                }
                edges
            })
            .into_iter()
            .flatten()
            .collect();
            Ok(Box::new(Batch {
                planned: edges.len(),
                window_ms: start.elapsed().as_secs_f32() * 1000.0,
                edges,
                min_wind,
                gas_constant,
                ..Default::default()
            }))
        }),
    };
    air.pending.set(jobs.submit_frozen(cx.vm.now.get(), spec)?);
    Ok(BridgeOut::Value(Val::null()))
}

fn begin(cx: &BridgeCx, _: &[Val]) -> BridgeResult {
    let air = &cx.vm.engine.air;
    let jobs = &cx.vm.engine.jobs;
    let mut batch = Batch::default();
    if let Some(handle) = air.pending.take() {
        if jobs.status(handle) == Ok(JobStatus::Done) {
            batch = *jobs.take_output::<Batch>(handle)?;
            jobs.record_commit(cx.vm.now.get(), handle)?;
        }
        let _ = jobs.free(handle);
    }
    let count = batch.edges.len();
    *air.batch.borrow_mut() = batch;
    Ok(BridgeOut::Value(Val::num(count as f32)))
}

struct Live {
    rows: [u32; 2],
    metadata: [Val; 2],
    amounts: [f32; 2],
}

fn live(vm: &Vm, f: &Fields, tile: u32, neighbor: Val, cell: Cell) -> Option<Live> {
    let heap = vm.heap();
    let get = |obj, ids: &[u32]| ids.iter().find_map(|&id| heap.get(obj, id));
    if get(tile, &f.air)? != Val::object(cell.mix)
        || get(tile, &f.planetary).is_some_and(|v| v.truthy())
        || get(tile, &f.hotspot).is_some_and(|v| v.truthy())
        || heap.class_of(cell.mix)? != f.turf_mix.data
        || get(cell.mix, &f.temp)?.as_f32() != cell.temp
        || get(cell.mix, &f.archived_temp)?.as_f32() != cell.temp
    {
        return None;
    }
    let gases = id_of(get(cell.mix, &f.gases), 0x28)?;
    let adjacent = id_of(get(tile, &f.neighbors), 0x28)?;
    let lists = vm.lists();
    if lists.len(gases) != 2
        || !lists.with_positions(adjacent, |p| {
            p.contains(&neighbor) && cell.coeff == 1.0 / (p.len() + 1) as f32
        })
    {
        return None;
    }
    let mut result = Live {
        rows: [0; 2],
        amounts: [0.0; 2],
        metadata: [Val::null(); 2],
    };
    for (i, &species) in f.species.iter().enumerate() {
        let row = id_of(lists.get(gases, species), 0x28)?;
        let [moles, archive, meta] = lists.with_positions(row, |p| <[Val; 3]>::try_from(p).ok())?;
        if moles.tag != 0x2a || !bounded(moles.as_f32()) || archive != Val::num(cell.amounts[i]) {
            return None;
        }
        result.rows[i] = row;
        result.amounts[i] = moles.as_f32();
        result.metadata[i] = meta;
    }
    Some(result)
}

fn apply(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let air = &cx.vm.engine.air;
    let mut batch = air.batch.borrow_mut();
    let accepted = (|| {
        let fields = air.schema.get()?;
        let (a, b) = (id_of(Some(args[0]), 0x29)?, id_of(Some(args[1]), 0x29)?);
        let edge = batch.edges.remove(&(a, b))?;
        let [left, right] = edge.cells;
        if args[2] != Val::num(left.coeff) || args[3] != Val::num(right.coeff) {
            return None;
        }
        let x = live(cx.vm, fields, a, args[1], left)?;
        let y = live(cx.vm, fields, b, args[0], right)?;
        if x.metadata != y.metadata
            || x.rows[0] == x.rows[1]
            || y.rows[0] == y.rows[1]
            || x.rows.iter().any(|row| y.rows.contains(row))
        {
            return None;
        }
        let [next_x, next_y] = edge.applied([x.amounts, y.amounts])?;
        let heap = cx.vm.heap();
        let last = *fields
            .last_share
            .iter()
            .find(|&&id| heap.get(left.mix, id).is_some())?;
        let volume = fields
            .volume
            .iter()
            .find_map(|&id| heap.get(left.mix, id))?
            .as_f32();
        if !volume.is_finite() || volume <= 0.0 {
            return None;
        }
        let moved = edge.delta[0] + edge.delta[1];
        let magnitude = edge.delta[0].abs() + edge.delta[1].abs();
        let pressure = if moved.abs() > batch.min_wind {
            let before_x = (next_x[0] + next_x[1]) + moved;
            let before_y = (next_y[0] + next_y[1]) - moved;
            (left.temp * before_x - right.temp * before_y) * batch.gas_constant / volume
        } else {
            0.0
        };
        // Every read, type/alias check and fallible operation precedes the first write.
        let lists = cx.vm.lists();
        for i in 0..2 {
            if edge.delta[i] != 0.0 {
                lists.set_at(x.rows[i], 0, Val::num(next_x[i]));
                lists.set_at(y.rows[i], 0, Val::num(next_y[i]));
            }
        }
        heap.set(left.mix, last, Val::num(magnitude));
        batch.applied += 1;
        batch.moved += u32::from(magnitude > 0.0);
        Some(Val::num(pressure))
    })();
    Ok(BridgeOut::Value(accepted.unwrap_or_else(Val::null)))
}

fn counts(cx: &BridgeCx, _: &[Val]) -> BridgeResult {
    let batch = cx.vm.engine.air.batch.borrow();
    Ok(BridgeOut::Value(bridge::make_list(
        cx,
        &[
            Val::num(batch.applied as f32),
            Val::num(batch.moved as f32),
            Val::num(batch.planned as f32),
            Val::num(batch.window_ms),
        ],
    )))
}

pub(super) fn entries() -> &'static [BridgeEntry] {
    &[
        BridgeEntry {
            name: "rd_air_begin",
            system: "air",
            min_args: 0,
            max_args: 0,
            call: begin,
        },
        BridgeEntry {
            name: "rd_air_prepare",
            system: "air",
            min_args: 4,
            max_args: 4,
            call: prepare,
        },
        BridgeEntry {
            name: "rd_air_share",
            system: "air",
            min_args: 4,
            max_args: 4,
            call: apply,
        },
        BridgeEntry {
            name: "rd_air_counts",
            system: "air",
            min_args: 0,
            max_args: 0,
            call: counts,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::jobs::JobSystem;
    use crate::runtime::with_test_vm;

    fn cell(i: usize) -> Cell {
        Cell {
            mix: i as u32,
            amounts: if i % 2 == 0 {
                [24.0, 80.0]
            } else {
                [16.0, 100.0]
            },
            temp: 293.15,
            coeff: 0.25,
        }
    }

    #[test]
    fn closed_ring_conserves_each_species_and_thermal_energy_at_one_and_eight_workers() {
        let cells: Vec<_> = (0..127).map(cell).collect();
        let mut reference = None;
        for workers in [1, 8] {
            with_test_vm(|vm| {
                vm.engine.jobs = JobSystem::new(workers);
                let proposals = vm
                    .engine
                    .jobs
                    .with_frozen_world(vm.world.shared(), |_, cx| {
                        chunks(cx, cells.len(), |range| {
                            range
                                .map(|i| {
                                    Edge::new(cells[i], cells[(i + 1) % cells.len()], 0.0001)
                                        .unwrap()
                                })
                                .collect::<Vec<_>>()
                        })
                    });
                let mut gas: Vec<_> = cells.iter().map(|c| c.amounts).collect();
                let totals = |gas: &[[f32; 2]]| {
                    let mut n = [0.0_f64; 2];
                    let mut joules = 0.0;
                    for &[a, b] in gas {
                        n[0] += f64::from(a);
                        n[1] += f64::from(b);
                        joules +=
                            (f64::from(a) * 20.0 + f64::from(b) * 20.0) * f64::from(cells[0].temp);
                    }
                    (n, joules)
                };
                let before = totals(&gas);
                for (i, edge) in proposals.into_iter().flatten().enumerate() {
                    let j = (i + 1) % cells.len();
                    [gas[i], gas[j]] = edge.applied([gas[i], gas[j]]).unwrap();
                }
                assert_eq!(totals(&gas), before);
                assert_ne!(gas[0], cells[0].amounts);
                let bits: Vec<_> = gas.iter().map(|v| v.map(f32::to_bits)).collect();
                assert_eq!(reference.get_or_insert_with(|| bits.clone()), &bits);
            });
        }
    }

    #[test]
    fn refuses_unequal_temperature_and_unrepresentable_debits() {
        let x = cell(0);
        let mut y = cell(1);
        y.temp += 1.0;
        assert!(Edge::new(x, y, 0.0001).is_none());
        let edge = Edge {
            cells: [x, cell(1)],
            delta: [0.00001, 0.0],
        };
        assert!(edge.applied([[4095.0, 1.0], [1.0, 2.0]]).is_none());
    }
}
