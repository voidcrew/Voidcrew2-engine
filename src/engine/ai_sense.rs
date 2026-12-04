//! AI sensing at the point DM asks for a target. Each query is one physical
//! level. Workers share a read-only world until the complete result is joined.
use super::bridge::{self, BridgeCx, BridgeEntry, BridgeOut, BridgeResult};
use super::jobs::frozen::FrozenCx;
use super::world_read::WorldRead;
use crate::runtime::{Coords, Val, WORLD_CONTENTS, vision::Los};
use std::cell::Cell;
use std::ops::Range;
use std::sync::OnceLock;
use std::thread;

const MAX_RADIUS: i32 = 16;
const MAX_TARGETS: usize = 512;

#[derive(Default)]
pub(crate) struct State {
    scans: Cell<u64>,
    closest: Cell<u64>,
    declined: Cell<u64>,
    chunks: Cell<u64>,
    worker_chunks: Cell<u64>,
    occupied_tiles: Cell<u64>,
    hearers: Cell<u64>,
}

pub(super) fn entries() -> &'static [BridgeEntry] {
    &[
        BridgeEntry {
            name: "rd_ai_hearers",
            system: "level_sense",
            min_args: 2,
            max_args: 2,
            call: hearers,
        },
        BridgeEntry {
            name: "rd_ai_closest",
            system: "level_sense",
            min_args: 2,
            max_args: 2,
            call: closest,
        },
        BridgeEntry {
            name: "rd_ai_sense_stats",
            system: "level_sense",
            min_args: 0,
            max_args: 0,
            call: stats,
        },
    ]
}

fn kind(read: &WorldRead, id: u32) -> Option<u8> {
    read.classes()
        .tags
        .get(read.class_of(id)? as usize)
        .copied()
}

/// Results are always drained by input ordinal. The submitting VM can help,
/// so count chunks that actually ran on another thread separately.
fn ordered<T: Send + Sync>(
    workers: &FrozenCx,
    len: usize,
    chunk: usize,
    work: impl Fn(Range<usize>) -> T + Sync,
) -> (Vec<T>, u64) {
    let vm_thread = thread::current().id();
    let results: Vec<_> = (0..len.div_ceil(chunk)).map(|_| OnceLock::new()).collect();
    workers.par_for(len, chunk, |ordinal, range, _| {
        results[ordinal].get_or_init(|| (work(range), thread::current().id() != vm_thread));
    });
    let mut worker_chunks = 0;
    let values = results
        .into_iter()
        .map(|slot| {
            let (value, on_worker) = slot.into_inner().expect("joined sensing chunk");
            worker_chunks += u64::from(on_worker);
            value
        })
        .collect();
    (values, worker_chunks)
}

/// Numeric hearers() uses exactly this padded square. Beyond it the serial
/// LOS routine reads opaque, even on an otherwise open map. Memoize cells
/// shared by overlapping LOS calculations without repeated object walks.
struct Opacity {
    origin: Coords,
    side: i32,
    cells: Vec<OnceLock<bool>>,
    field: u32,
}

impl Opacity {
    fn new((x, y, z): Coords, radius: i32, field: u32) -> Self {
        let side = 2 * radius + 3;
        Self {
            origin: (x - radius - 1, y - radius - 1, z),
            side,
            cells: (0..side * side).map(|_| OnceLock::new()).collect(),
            field,
        }
    }

    fn at(&self, read: &WorldRead, x: i32, y: i32) -> bool {
        let (dx, dy) = (x - self.origin.0, y - self.origin.1);
        if !(0..self.side).contains(&dx) || !(0..self.side).contains(&dy) {
            return true;
        }
        *self.cells[(dy * self.side + dx) as usize].get_or_init(|| {
            let opaque = |id| read.field(id, self.field).is_some_and(|v| v.truthy());
            read.turf_at(x, y, self.origin.2)
                .is_none_or(|tile| opaque(tile) || read.contents(tile).iter().copied().any(opaque))
        })
    }
}

struct Seen {
    ids: Vec<Val>,
    occupied_tiles: usize,
}

fn level_scan(
    read: &WorldRead,
    workers: &FrozenCx,
    center: u32,
    radius: i32,
    field: u32,
) -> Option<(Vec<Seen>, u64)> {
    if kind(read, center)? != 0x0a {
        return None;
    }
    let (cx, cy, z) = read.coordinates(center)?;
    let (width, height, _) = read.dimensions();
    let radius = radius.min(width.max(height));
    let opacity = Opacity::new((cx, cy, z), radius, field);
    let first = (cx - radius).max(1);
    let last = (cx + radius).min(width);
    Some(ordered(
        workers,
        (last - first + 1) as usize,
        2,
        |columns| {
            let mut seen = Seen {
                ids: Vec::new(),
                occupied_tiles: 0,
            };
            for column in columns {
                let x = first + column as i32;
                for y in (cy - radius).max(1)..=(cy + radius).min(height) {
                    let Some(tile) = read.turf_at(x, y, z) else {
                        continue;
                    };
                    let mut mobs = read
                        .contents(tile)
                        .iter()
                        .copied()
                        .filter(|&id| kind(read, id) == Some(0x08));
                    let Some(first_mob) = mobs.next() else {
                        continue;
                    };
                    seen.occupied_tiles += 1;
                    let (dx, dy) = (cx - x, cy - y);
                    let los = Los::compute(
                        dx.abs().max(dy.abs()),
                        |_, _| true,
                        |a, b| opacity.at(read, x + a, y + b),
                    );
                    if los.visible(dx, dy) {
                        seen.ids.push(Val::object(first_mob));
                        seen.ids.extend(mobs.map(Val::object));
                    }
                }
            }
            seen
        },
    ))
}

impl State {
    fn decline(&self) -> BridgeResult {
        self.declined.set(self.declined.get() + 1);
        Ok(BridgeOut::Value(Val::null()))
    }

    fn count(&self, total: usize, workers: u64) {
        self.chunks.set(self.chunks.get() + total as u64);
        self.worker_chunks.set(self.worker_chunks.get() + workers);
    }
}

fn hearers(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let state = &cx.vm.engine.ai_sense;
    let (center, depth) = (args[0], args[1]);
    let radius = depth.as_f32();
    if center.tag != 0x29 || depth.tag != 0x2a || !(0.0..=MAX_RADIUS as f32).contains(&radius) {
        return state.decline();
    }
    let field = cx.vm.opacity_id;
    let result = cx
        .vm
        .engine
        .jobs
        .with_frozen_world(cx.vm.world.shared(), |read, workers| {
            level_scan(read, workers, center.data, radius as i32, field)
        });
    let Some((columns, worker_chunks)) = result else {
        return state.decline();
    };
    // No VM code, callbacks or sleeps between snapshot and publication. The
    // frozen reservation kept every observed location and identity live.
    state.scans.set(state.scans.get() + 1);
    state.count(columns.len(), worker_chunks);
    let mut ids = Vec::new();
    for seen in columns {
        state
            .occupied_tiles
            .set(state.occupied_tiles.get() + seen.occupied_tiles as u64);
        ids.extend(seen.ids);
    }
    state.hearers.set(state.hearers.get() + ids.len() as u64);
    Ok(BridgeOut::Value(bridge::make_list(cx, &ids)))
}

/// The normal nearest-target helpers accept atoms inside containers, areas
/// and targets on other levels. Let them handle those cases serially.
fn distance(read: &WorldRead, center: u32, (x, y, z): Coords, item: Val) -> Option<i32> {
    if item.tag != 0x29 {
        return None;
    }
    let turf = match kind(read, item.data)? {
        0x0a => item.data,
        0x08 | 0x09 => read.loc(item.data)?,
        _ => return None,
    };
    if kind(read, turf)? != 0x0a {
        return None;
    }
    let (tx, ty, tz) = read.coordinates(turf)?;
    (z == tz).then_some(if item.data == center {
        -1
    } else {
        (x - tx).abs().max((y - ty).abs())
    })
}

fn closest(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let state = &cx.vm.engine.ai_sense;
    let (center, list) = (args[0], args[1]);
    if center.tag != 0x29
        || list.tag != 0x28
        || list == WORLD_CONTENTS
        || !cx.frame.lists().is_live(list.data)
        || cx.frame.lists().len(list.data) > MAX_TARGETS
        || cx.vm.world.vars_proxies.borrow().contains_key(&list.data)
        || cx
            .vm
            .world
            .contents
            .borrow()
            .atom_of_view(list.data)
            .is_some()
    {
        return state.decline();
    }
    // Use the VM list iterator, including its ordinary assoc-key order.
    let items = bridge::list_items(cx, list)?;
    if items.is_empty() || items.len() > MAX_TARGETS {
        return state.decline();
    }
    let result = cx
        .vm
        .engine
        .jobs
        .with_frozen_world(cx.vm.world.shared(), |read, workers| {
            if kind(read, center.data)? != 0x0a {
                return None;
            }
            let coords = read.coordinates(center.data)?;
            let (chunks, worker_chunks) = ordered(workers, items.len(), 1, |range| {
                let i = range.start;
                distance(read, center.data, coords, items[i]).map(|dist| (dist, i))
            });
            // One unsupported entry makes the whole reduction ineligible. Resolve
            // ties by the first occurrence, including duplicate targets.
            let best = chunks
                .into_iter()
                .collect::<Option<Vec<_>>>()?
                .into_iter()
                .min()?;
            Some((items[best.1], worker_chunks))
        });
    let Some((value, worker_chunks)) = result else {
        return state.decline();
    };
    state.closest.set(state.closest.get() + 1);
    state.count(items.len(), worker_chunks);
    Ok(BridgeOut::Value(value))
}

fn stats(cx: &BridgeCx, _: &[Val]) -> BridgeResult {
    let state = &cx.vm.engine.ai_sense;
    let fields = [
        ("scans", state.scans.get()),
        ("closest", state.closest.get()),
        ("declined", state.declined.get()),
        ("chunks", state.chunks.get()),
        ("worker_chunks", state.worker_chunks.get()),
        ("occupied_tiles", state.occupied_tiles.get()),
        ("hearers", state.hearers.get()),
    ]
    .map(|(k, n)| (k, bridge::make_num(n as f64)));
    Ok(BridgeOut::Value(bridge::make_assoc(cx, &fields)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::lighting::{test_light_call as call, with_lighting_fixture};
    use crate::runtime::set_loc;

    #[test]
    fn scans_match_serial_order_across_workers_moves_and_opacity_changes() {
        for workers in [0, 1, 8] {
            with_lighting_fixture(workers, |vm, _| {
                let frame = vm.standalone_frame(Val::null(), 0);
                let tile = |x, y, z| Val::object(vm.turf_at(x, y, z).unwrap());
                let center = tile(5, 4, 1);
                let class = vm.class_paths.iter().position(|p| p == "/mob").unwrap() as u32;
                let mob = |loc| {
                    let id = vm.heap().alloc(class, &[]);
                    set_loc(&frame, id, loc);
                    Val::object(id)
                };
                let far = mob(tile(8, 4, 1));
                let stacked_a = mob(tile(4, 4, 1));
                let stacked_b = mob(tile(4, 4, 1));
                let near = mob(tile(5, 3, 1));
                let other_level = mob(tile(4, 4, 2));
                let contained = mob(stacked_b);
                let scan = |position| {
                    let radius = Val::num(7.);
                    let actual = call(vm, "rd_ai_hearers", &[position, radius]).unwrap();
                    assert_eq!(actual.tag, 0x28);
                    let actual = frame.list_keys(actual.data);
                    let serial = vm
                        .viewers_of(&frame, radius, position, false, true)
                        .unwrap();
                    assert_eq!(actual, serial);
                    actual
                };
                assert_eq!(scan(center), vec![stacked_a, stacked_b, near, far]);
                for y in 1..=9 {
                    vm.heap()
                        .set(tile(6, y, 1).data, vm.opacity_id, Val::num(1.));
                }
                assert_eq!(scan(center), vec![stacked_a, stacked_b, near]);
                vm.heap()
                    .set(tile(6, 4, 1).data, vm.opacity_id, Val::num(0.));
                assert_eq!(scan(center), vec![stacked_a, stacked_b, near, far]);
                set_loc(&frame, stacked_a.data, tile(5, 4, 2));
                set_loc(&frame, contained.data, tile(4, 4, 1));
                assert_eq!(scan(center), vec![stacked_b, contained, near, far]);
                assert_eq!(scan(tile(5, 4, 2)), vec![other_level, stacked_a]);
                assert_eq!(
                    call(vm, "rd_ai_hearers", &[center, Val::num(200.)]).unwrap(),
                    Val::null()
                );
                if workers == 0 {
                    assert_eq!(vm.engine.ai_sense.worker_chunks.get(), 0);
                }
            });
        }
    }

    #[test]
    fn closest_includes_first_tie_and_declines_the_whole_mixed_query() {
        for workers in [0, 1, 8] {
            with_lighting_fixture(workers, |vm, _| {
                let frame = vm.standalone_frame(Val::null(), 0);
                let tile = |x, y, z| Val::object(vm.turf_at(x, y, z).unwrap());
                let center = tile(5, 4, 1);
                let a = tile(4, 4, 1);
                let b = tile(6, 5, 1);
                let select = |items: &[Val]| {
                    let list = Val {
                        tag: 0x28,
                        data: vm.lists().create(items.to_vec(), false),
                    };
                    call(vm, "rd_ai_closest", &[center, list]).unwrap()
                };
                for items in [vec![a, b, a], vec![b, a, b], vec![a, center, b]] {
                    let expected = items
                        .iter()
                        .min_by(|&&left, &&right| {
                            vm.dist_between(&frame, center, left)
                                .total_cmp(&vm.dist_between(&frame, center, right))
                        })
                        .unwrap();
                    assert_eq!(select(&items), *expected);
                }
                assert_eq!(select(&[a, tile(6, 5, 2), b]), Val::null());
                assert_eq!(select(&[a, Val::null(), b]), Val::null());
            });
        }
    }
}
