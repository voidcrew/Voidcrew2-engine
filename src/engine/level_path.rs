//! Speculative Voidcrew JPS searches. The workers see only a frozen world,
//! publish no DM writes, and never call DM passability methods. Each proposal
//! carries the exact version of the cells its search read on one physical z.
//! A stale proposal takes the original search_step at its normal queue turn.
mod scan;

use super::bridge::{self, BridgeCx, BridgeEntry, BridgeOut, BridgeResult};
use super::world_read::WorldRead;
use crate::runtime::{Val, Vm};
use scan::{Cell, Grid, Point, Search};
use std::cell::{OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

const CELL_LIMIT: usize = 768;
const REQUEST_LIMIT: usize = 128;

#[derive(Default)]
pub(super) struct State {
    schema: OnceCell<Option<Schema>>,
    batch: RefCell<Batch>,
}

#[derive(Default)]
struct Batch {
    pending: HashMap<u32, Proposal>,
    fires: u64,
    requests: u64,
    searched: u64,
    worker_searches: u64,
    proposals: u64,
    stale: u64,
    accepted: u64,
}

pub(super) fn entries() -> &'static [BridgeEntry] {
    &[
        BridgeEntry {
            name: "rd_path_prepare",
            system: "level_path",
            min_args: 2,
            max_args: 2,
            call: prepare,
        },
        BridgeEntry {
            name: "rd_path_take",
            system: "level_path",
            min_args: 2,
            max_args: 2,
            call: take,
        },
        BridgeEntry {
            name: "rd_path_stats",
            system: "level_path",
            min_args: 0,
            max_args: 0,
            call: stats,
        },
    ]
}

struct Schema {
    jps: u32,
    heap: u32,
    node: u32,
    safe_turf: Vec<bool>,
    border: Vec<bool>,
    max_distance: u32,
    near: u32,
    simulated: u32,
    avoid: u32,
    path: u32,
    previous: u32,
    distance: u32,
    jumps: u32,
    requester: u32,
    start: u32,
    end: u32,
    open: u32,
    found: u32,
    heap_list: u32,
    comparator: u32,
    weight_compare: u32,
    tile: u32,
    node_goal: u32,
    density: u32,
    method: u32,
    astar: u32,
}

/// Border types the search treats as directional blockers. A missing one is
/// passable, so the boot report checks every one of them.
const BORDERS: [&str; 4] = [
    "/obj/structure/window",
    "/obj/machinery/door/window",
    "/obj/structure/railing",
    "/obj/machinery/door/firedoor/border_only",
];

/// Boot rows for `engine::report`.
pub(crate) fn boot_rows(vm: &Vm, off: Option<String>) -> Vec<(String, super::report::State, String)> {
    use super::report::{all, class, row, standard};
    vec![row(vm, "level_path", "level_path", off, || {
        all(bind(vm).err().map(Err).into_iter()
            .chain(BORDERS.map(|b| class(vm, b).map(|_| ())))
            .chain([
                standard(vm, "/turf", "LinkBlockedWithAccess", "/turf/proc/LinkBlockedWithAccess"),
                standard(vm, "/turf", "is_blocked_turf", "/turf/proc/is_blocked_turf"),
            ]))
    })]
}

fn bind(vm: &Vm) -> Result<Schema, String> {
    let class = |path: &str| {
        vm.class_paths
            .iter()
            .position(|p| p == path)
            .map(|c| c as u32)
            .ok_or_else(|| format!("missing type {path}"))
    };
    let field = |name: &str| match vm.string_ids(name).as_slice() {
        [f] => Ok(*f),
        [] => Err(format!("missing var {name}")),
        _ => Err(format!("var name {name} is not one unique string")),
    };
    let borders: Vec<_> = BORDERS
    .into_iter()
    .filter_map(|b| class(b).ok())
    .map(|id| id as usize)
    .collect();
    let ordinary = |c, name: &str, path: &str| {
        vm.class_method(c, name)
            .is_some_and(|p| vm.proc_paths[p] == path && vm.previous_proc[p].is_none())
    };
    let mut safe_turf = vec![false; vm.class_paths.len()];
    let mut border = vec![false; vm.class_paths.len()];
    for (c, tag) in vm.world.class_tags.iter().enumerate() {
        match tag {
            0x0a => {
                safe_turf[c] = ordinary(
                    c,
                    "LinkBlockedWithAccess",
                    "/turf/proc/LinkBlockedWithAccess",
                ) && ordinary(c, "is_blocked_turf", "/turf/proc/is_blocked_turf")
            }
            0x09 => {
                let mut parent = c;
                while parent < vm.class_paths.len() && parent != 0xffff {
                    if borders.contains(&parent) {
                        border[c] = true;
                        break;
                    }
                    let next = vm.world.class_parents[parent] as usize;
                    if parent == next {
                        break;
                    }
                    parent = next;
                }
            }
            _ => {}
        }
    }
    Ok(Schema {
        jps: class("/datum/pathfind/jps")?,
        heap: class("/datum/heap")?,
        node: class("/datum/jps_node")?,
        safe_turf,
        border,
        max_distance: field("max_distance")?,
        near: field("mintargetdist")?,
        simulated: field("simulated_only")?,
        avoid: field("avoid")?,
        path: field("path")?,
        previous: field("previous_node")?,
        distance: field("number_tiles")?,
        jumps: field("jumps")?,
        requester: field("requester")?,
        start: field("start")?,
        end: field("end")?,
        open: field("open")?,
        found: field("found_turfs")?,
        heap_list: field("L")?,
        comparator: field("cmp")?,
        weight_compare: *vm.proc_index.get("/proc/HeapPathWeightCompare")
            .ok_or("missing proc /proc/HeapPathWeightCompare")? as u32,
        tile: field("tile")?,
        node_goal: field("node_goal")?,
        density: vm.density_id,
        method: field("pathing_pass_method")?,
        astar: field("can_astar_pass")?,
    })
}

fn object(v: Val) -> Option<u32> {
    (v.tag == 0x29).then_some(v.data)
}
fn integer(v: Val) -> Option<i32> {
    let n = v.as_f32();
    (v.tag == 0 || (v.tag == 0x2a && n.is_finite() && n.fract() == 0. && n.abs() <= 16_777_215.))
        .then_some(n as i32)
}

#[derive(Clone, PartialEq, Eq)]
struct Request {
    id: u32,
    requester: u32,
    z: i32,
    start: Point,
    goal: Point,
    max: i32,
    near: i32,
    simulated: bool,
    avoid: Option<u32>,
}

impl Schema {
    fn request(&self, r: &WorldRead, id: u32) -> Option<Request> {
        if r.class_of(id)? != self.jps {
            return None;
        }
        let get = |object, field| r.field(object, field).unwrap_or_else(Val::null);
        let src = object(get(id, self.start))?;
        let end = object(get(id, self.end))?;
        let (x, y, z) = r.coordinates(src)?;
        let (dx, dy, dz) = r.coordinates(end)?;
        let max = integer(get(id, self.max_distance))?;
        let near = integer(get(id, self.near))?;
        if z != dz
            || !(1..=64).contains(&max)
            || !(0..=64).contains(&near)
            || get(id, self.path).tag != 0
        {
            return None;
        }
        // An interrupted search has already exposed mutations at a TICK_CHECK.
        // Only a freshly seeded heap and closed set represent our start state.
        let open = object(get(id, self.open))?;
        if r.class_of(open)? != self.heap
            || get(open, self.comparator)
                != (Val {
                    tag: 0x26,
                    data: self.weight_compare,
                })
        {
            return None;
        }
        let [entry] = r.list_field(open, self.heap_list) else {
            return None;
        };
        let node = object(*entry)?;
        if r.class_of(node)? != self.node
            || object(get(node, self.tile))? != src
            || object(get(node, self.node_goal))? != end
            || get(node, self.previous).tag != 0
            || integer(get(node, self.distance))? != 0
            || integer(get(node, self.jumps))? != 0
        {
            return None;
        }
        let found = get(id, self.found);
        if found.tag != 0x28
            || r.lists().positions(found.data)? != [Val::object(src)]
            || !r
                .lists()
                .associations(found.data)?
                .any(|(k, v)| k == Val::object(src) && v.truthy())
        {
            return None;
        }
        let avoid = get(id, self.avoid);
        let avoid = if avoid.tag == 0 {
            None
        } else {
            Some(object(avoid)?)
        };
        Some(Request {
            id,
            requester: object(get(id, self.requester))?,
            z,
            start: (x, y),
            goal: (dx, dy),
            max,
            near,
            simulated: integer(get(id, self.simulated))? != 0,
            avoid,
        })
    }

    fn cell(
        &self,
        r: &WorldRead,
        space: &HashSet<u32>,
        z: i32,
        p: Point,
    ) -> Result<Option<Cell>, ()> {
        let Some(id) = r.turf_at(p.0, p.1, z) else {
            return Ok(None);
        };
        let class = r.class_of(id).ok_or(())?;
        if self.safe_turf.get(class as usize) != Some(&true) {
            return Err(());
        }
        let get = |id, field| r.field(id, field).unwrap_or_else(Val::null);
        let dense = get(id, self.density).truthy();
        let mut cell = Cell {
            id,
            dense,
            space: space.contains(&class),
            method: integer(get(id, self.method)).ok_or(())?,
            destination: Some(true),
            source: Some(true),
            blocked_for_diagonal_goal: dense,
        };
        for &member in r.contents(id) {
            let c = r.class_of(member).ok_or(())? as usize;
            let tag = r.classes().tags.get(c).ok_or(())?;
            if *tag == 0x08 {
                continue;
            } // Both LinkBlocked loops select /obj. is_blocked_turf excludes mobs.
            let dense = get(member, self.density).truthy();
            cell.blocked_for_diagonal_goal |= dense;
            if *tag != 0x09 {
                return Err(());
            }
            if dense || integer(get(member, self.astar)).ok_or(())? != 0 {
                cell.destination = None;
                if self.border[c] {
                    cell.source = None;
                }
            }
        }
        Ok(Some(cell))
    }
}

// Exact per-level content version. A new door, changed terrain, or a change
// to an off-path forced neighbor can invalidate a route. Keep absence too.
type Version = HashMap<Point, Option<Cell>>;
struct Projection<'a, 'w> {
    read: &'a WorldRead<'w>,
    schema: &'a Schema,
    space: &'a HashSet<u32>,
    z: i32,
    version: Version,
}
impl Grid for Projection<'_, '_> {
    fn cell(&mut self, p: Point) -> Result<Option<Cell>, ()> {
        if let Some(value) = self.version.get(&p) {
            return Ok(*value);
        }
        if self.version.len() >= CELL_LIMIT {
            return Err(());
        }
        let value = self.schema.cell(self.read, self.space, self.z, p)?;
        self.version.insert(p, value);
        Ok(value)
    }
}
struct Proposal {
    request: Request,
    version: Version,
    reversed: Vec<u32>,
    visited: Vec<u32>,
    insertions: Vec<(u32, Option<u32>)>,
}

fn space_classes(read: &WorldRead, list: Val) -> Option<HashSet<u32>> {
    if list.tag != 0x28 || read.vars_proxy(list.data).is_some() {
        return None;
    }
    Some(
        read.lists()
            .associations(list.data)?
            .filter(|(k, v)| k.tag == 0x0a && v.truthy())
            .map(|(k, _)| k.data)
            .collect(),
    )
}

fn prepare(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let vm = cx.vm;
    let state = &vm.engine.level_path;
    let mut batch = state.batch.borrow_mut();
    batch.pending.clear();
    batch.fires += 1;
    let Some(schema) = state.schema.get_or_init(|| {
        bind(vm).map_err(|why| super::report::switch_off(vm, "level_path", super::report::Cause::Game, || why)).ok()
    }).as_ref() else {
        return Ok(BridgeOut::Value(Val::null()));
    };
    let caller = std::thread::current().id();
    vm.engine
        .jobs
        .with_frozen_world(vm.world.shared(), |read, pool| {
            let Some(space) = space_classes(read, args[1]) else {
                return;
            };
            if args[0].tag != 0x28 {
                return;
            }
            let Some(queue) = read.lists().positions(args[0].data) else {
                return;
            };
            batch.requests += queue.len() as u64;
            let requests: Vec<_> = queue
                .iter()
                .rev()
                .take(REQUEST_LIMIT)
                .filter_map(|v| schema.request(read, object(*v)?))
                .collect();
            batch.searched += requests.len() as u64;
            let slots: Vec<_> = (0..requests.len()).map(|_| OnceLock::new()).collect();
            pool.par_for(requests.len(), 1, |i, _, _| {
                let req = &requests[i];
                let mut grid = Projection {
                    read,
                    schema,
                    space: &space,
                    z: req.z,
                    version: HashMap::new(),
                };
                let mut search = Search::new(
                    &mut grid,
                    req.start,
                    req.goal,
                    req.max,
                    req.near,
                    req.simulated,
                    req.avoid,
                );
                let path = search.solve().ok().flatten();
                let visited = search.visited;
                let insertions = search.insertions;
                let proposal = path.map(|reversed| Proposal {
                    request: req.clone(),
                    version: grid.version,
                    reversed,
                    visited,
                    insertions,
                });
                let _ = slots[i].set((std::thread::current().id() != caller, proposal));
            });
            for slot in slots {
                let (worker, proposal) = slot.into_inner().expect("joined path scan");
                batch.worker_searches += u64::from(worker);
                if let Some(p) = proposal {
                    batch.proposals += 1;
                    batch.pending.insert(p.request.id, p);
                }
            }
        });
    Ok(BridgeOut::Value(Val::null()))
}

fn take(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let vm = cx.vm;
    let state = &vm.engine.level_path;
    let mut batch = state.batch.borrow_mut();
    let Some(p) = object(args[0]).and_then(|id| batch.pending.remove(&id)) else {
        return Ok(BridgeOut::Value(Val::null()));
    };
    let schema = state
        .schema
        .get()
        .and_then(Option::as_ref)
        .expect("prepared schema");
    let valid = vm.world.shared().freeze(|_, read| {
        let Some(space) = space_classes(read, args[1]) else {
            return false;
        };
        schema.request(read, p.request.id).as_ref() == Some(&p.request)
            && p.version
                .iter()
                .all(|(&at, cell)| schema.cell(read, &space, p.request.z, at).as_ref() == Ok(cell))
    });
    if !valid {
        batch.stale += 1;
        return Ok(BridgeOut::Value(Val::null()));
    }
    batch.accepted += 1;
    let list = |ids: Vec<u32>| {
        bridge::make_list(cx, &ids.into_iter().map(Val::object).collect::<Vec<_>>())
    };
    let insertions: Vec<_> = p
        .insertions
        .into_iter()
        .flat_map(|(parent, child)| {
            [
                Val::object(parent),
                child.map_or_else(Val::null, Val::object),
            ]
        })
        .collect();
    Ok(BridgeOut::Value(bridge::make_list(
        cx,
        &[
            list(p.reversed),
            list(p.visited),
            bridge::make_list(cx, &insertions),
        ],
    )))
}

fn stats(cx: &BridgeCx, _: &[Val]) -> BridgeResult {
    let b = cx.vm.engine.level_path.batch.borrow();
    let counts = [
        ("fires", b.fires),
        ("requests", b.requests),
        ("searched", b.searched),
        ("worker_searches", b.worker_searches),
        ("proposals", b.proposals),
        ("stale", b.stale),
        ("accepted", b.accepted),
    ];
    let fields: Vec<_> = counts
        .into_iter()
        .map(|(k, n)| (k, bridge::make_num(n as f64)))
        .collect();
    Ok(BridgeOut::Value(bridge::make_assoc(cx, &fields)))
}
