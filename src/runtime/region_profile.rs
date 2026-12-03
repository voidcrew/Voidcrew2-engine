//! Single-thread observation of scheduler candidates. All handles in this module
//! are numeric labels: they never root a DM object or call back into the VM.
use super::exec_ctx::ExecCtx;
use super::state::*;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::time::{Duration, Instant};
#[cfg(feature = "level-check")]
mod check;
#[cfg(feature = "level-check")]
pub(crate) use check::Checker;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Region {
    z: i32,
    // Positive registered site, negative area id minus one, zero for unregistered ground.
    site: i64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Other,
    Fire,
    Object,
    // Work on behalf of a particular atom, e.g. a path search's starting turf.
    Subject(&'static str),
    Callback,
    Client,
    Begin,
    End,
    Rect,
}

fn kind(path: &str, detailed: bool) -> Kind {
    let name = path.rsplit('/').next().unwrap_or("");
    if detailed {
        // These are the actual per-element calls made by the subsystem loops.
        // The datum's fields are still shared; this only chooses the task's home.
        match name {
            "process" | "SelectBehaviors" | "planning_failed"
                if path.starts_with("/datum/ai_controller/") =>
            {
                return Kind::Subject("pawn");
            }
            "process" if path.starts_with("/datum/move_loop/") => return Kind::Subject("moving"),
            "tick" if path.starts_with("/datum/thrownthing/") => {
                return Kind::Subject("thrownthing");
            }
            "search_step" | "finished" | "early_exit" if path.starts_with("/datum/pathfind/") => {
                return Kind::Subject("start");
            }
            "process_cell"
            | "process_atmos"
            | "process_exposure"
            | "super_conduct"
            | "high_pressure_movements"
            | "immediate_calculate_adjacent_turfs" => return Kind::Object,
            _ => {}
        }
    }
    match name {
        "fire" if path.starts_with("/datum/controller/subsystem/") => Kind::Fire,
        "process" | "Life" => Kind::Object,
        "Invoke" | "InvokeAsync" if path.starts_with("/datum/callback/") => Kind::Callback,
        "Topic" => Kind::Client,
        _ if path.contains("/verb/") => Kind::Client,
        _ => Kind::Other,
    }
}

#[derive(Clone, Copy, Default, Hash, Eq, PartialEq, Ord, PartialOrd)]
struct Position {
    proc: usize,
    file: u32,
    line: u32,
}

#[derive(Clone, Copy, Hash, Eq, PartialEq, Ord, PartialOrd)]
struct Fault {
    pos: Position,
    // Receiver class or reserved label; var is an interned field name.
    owner: u32,
    var: u32,
    op: &'static str,
    global: bool,
}
const GLOBAL: u32 = u32::MAX;
const WORLD_OWNER: u32 = u32::MAX - 1;
const SHARED: u32 = u32::MAX - 2;
const NO_NAME: u32 = u32::MAX;

#[derive(Clone, Copy)]
struct Owner {
    region: Region,
    class: u32,
    var: u32,
}

struct Unit {
    proc: usize,
    subsystem: Option<u32>,
    kind: Kind,
    src: Val,
    home: Region,
    time: Duration,
    since: Instant,
    // First foreign read and first global/foreign write for each partition.
    faults: [Option<Fault>; 4],
    global_read: Option<Fault>,
    // Sorted keys keep site ID assignment independent of randomized map iteration.
    level_writes: BTreeMap<Fault, u64>,
    phase: u64,
    first_new_list: usize,
}

#[derive(Default)]
pub(super) struct RegionExec {
    units: RefCell<Vec<Unit>>,
    pos: Cell<Position>,
    // Native drain / world.Tick envelopes. Nested exec slices belong to these.
    envelope: Cell<Option<Instant>>,
}

pub(crate) struct RegionProfile {
    enabled: Cell<bool>,
    #[cfg(feature = "level-check")]
    pub(crate) checker: Option<Checker>,
    trace: bool,
    all_writes: bool,
    next_phase: Cell<u64>,
    global_names: OnceCell<HashMap<usize, u32>>,
    kinds: Vec<Kind>,
    rects: RefCell<Vec<[i32; 6]>>,
    owners: RefCell<HashMap<u32, Owner>>,
    sites: RefCell<HashMap<Fault, usize>>,
    out: RefCell<BufWriter<Box<dyn Write>>>,
    tick: Cell<(u64, f64)>,
    busy: Cell<Duration>,
}

impl RegionProfile {
    pub(crate) fn assert_idle(&self) {
        #[cfg(feature = "level-check")]
        if let Some(check) = &self.checker { check.assert_idle(); }
        drop(self.rects.borrow_mut());
        drop(self.owners.borrow_mut());
        drop(self.sites.borrow_mut());
        drop(self.out.borrow_mut());
    }

    pub(crate) fn open(paths: &[String], _classes: &[String], _strings: &[String]) -> Option<Box<Self>> {
        let path = std::env::var_os("RUSTYOND_REGION_PROFILE");
        let check = cfg!(feature = "level-check") && std::env::var("RUSTYOND_LEVEL_CHECK").as_deref() == Ok("1");
        let trace = path.is_some();
        if !trace && !check { return None; }
        let begin = std::env::var("RUSTYOND_REGION_BEGIN").ok()
            .or_else(|| check.then(|| "/proc/rdprof_begin_sample".into()));
        let end = std::env::var("RUSTYOND_REGION_END").ok()
            .or_else(|| check.then(|| "/proc/rdprof_end_sample".into()));
        let all_writes = std::env::var("RUSTYOND_REGION_ALL_WRITES").as_deref() == Ok("1");
        let kinds = paths
            .iter()
            .map(|p| {
                if begin.as_ref() == Some(p) {
                    Kind::Begin
                } else if end.as_ref() == Some(p) {
                    Kind::End
                } else if p == "/proc/rdprof_region_rect" {
                    Kind::Rect
                } else {
                    kind(p, all_writes || check)
                }
            })
            .collect();
        let dest: Box<dyn Write> = match path {
            Some(path) => Box::new(File::create(path).expect("open RUSTYOND_REGION_PROFILE")),
            None => Box::new(std::io::sink()),
        };
        let mut out = BufWriter::new(dest);
        writeln!(out, "REGION\t{}", if all_writes { 2 } else { 1 }).unwrap();
        Some(Box::new(Self {
            enabled: Cell::new(begin.is_none()),
            #[cfg(feature = "level-check")]
            checker: check.then(|| Checker::new(_classes, _strings)),
            trace,
            all_writes,
            next_phase: Cell::new(1),
            global_names: OnceCell::new(),
            kinds,
            rects: Default::default(),
            owners: Default::default(),
            sites: Default::default(),
            out: RefCell::new(out),
            tick: Default::default(),
            busy: Default::default(),
        }))
    }

    fn region(&self, f: &Frame, value: Val) -> Region {
        if value.tag != 0x29 {
            return Region::default();
        }
        let id = value.data;
        let area = object_tag(f, id) == 0x0b;
        // Multi-level areas have only a representative coordinate. It does
        // not establish exclusive ownership of their vars or contents.
        if (self.all_writes || !self.trace) && area {
            return Region::default();
        }
        let Some(turf) = (if area { Some(id) } else { atom_turf(f, id) }) else {
            return Region::default();
        };
        let grid = f.world.grid.borrow();
        let Some((x, y, z)) = grid.positions.coords(turf) else {
            return Region::default();
        };
        let rects = self.rects.borrow();
        let site = if rects.is_empty() {
            let area_id = if area { Some(id) } else { object_loc(f, turf) };
            area_id.map_or(0, |a| -1 - i64::from(a))
        } else {
            rects
                .iter()
                .rev()
                .find(|&&[_, rz, lx, ly, hx, hy]| {
                    rz == z && (lx..=hx).contains(&x) && (ly..=hy).contains(&y)
                })
                .map_or(0, |r| i64::from(r[0]))
        };
        Region { z, site }
    }

    fn charge(&self, owner: Owner, write: bool, op: &'static str) {
        let exec = ExecCtx::current();
        let mut units = exec.region.units.borrow_mut();
        let Some(unit) = units.last_mut() else { return };
        let global = owner.region.z == 0;
        let fault = Fault {
            pos: exec.region.pos.get(),
            owner: owner.class,
            var: owner.var,
            op,
            global,
        };
        if global && !write {
            if self.all_writes {
                unit.global_read.get_or_insert(fault);
            }
            return;
        }
        let i = usize::from(write);
        if global || owner.region.z != unit.home.z {
            unit.faults[i].get_or_insert(fault);
            if self.all_writes && write {
                *unit.level_writes.entry(fault).or_default() += 1;
            }
        }
        if global || owner.region != unit.home {
            unit.faults[i + 2].get_or_insert(fault);
        }
    }

    fn remember(&self, value: Val, owner: Owner) {
        if value.tag != 0x28 || value == WORLD_CONTENTS {
            return;
        }
        self.owners
            .borrow_mut()
            .entry(value.data)
            .and_modify(|old| {
                if old.region != owner.region {
                    *old = Owner {
                        region: Region::default(),
                        class: SHARED,
                        var: NO_NAME,
                    };
                }
            })
            .or_insert(owner);
    }

    pub(crate) fn var(&self, f: &Frame, var: &Var, value: Val, write: bool) {
        #[cfg(feature = "level-check")]
        if let Some(check) = &self.checker { check.variable(f, var, value, write); }
        if !self.trace || !self.enabled.get() {
            return;
        }
        let (receiver, member) = match *var {
            Var::Field(id) if f.cache.get().tag != 0 => (f.cache.get(), id),
            // A bare field in set_var/get_var resolves through field_target
            // to src when there is no cached receiver. Explicit null member
            // accesses are rejected by read_on_receiver/write_receiver first.
            Var::Field(id) if self.all_writes && f.src.tag == 0x29 => (f.src, id),
            Var::Global(slot) => {
                if !self.all_writes && !write && value.tag != 0x28 {
                    return;
                }
                let names = self.global_names.get_or_init(|| {
                    let mut names = HashMap::new();
                    for &(name, slot, _) in &f.world.global_vars.entries {
                        names.entry(slot).or_insert(name);
                    }
                    names
                });
                let name = names.get(&slot).copied().unwrap_or(NO_NAME);
                (Val::null(), name)
            }
            Var::CacheIndex if f.cache.get().tag == 0x28 => {
                let list = f.cache.get().data;
                let proxy = f.world.vars_proxies.borrow().get(&list).copied();
                match proxy {
                    Some(VarProxy::Obj(id)) => (Val::object(id), f.cache_key.get().data),
                    Some(VarProxy::World) => (WORLD, f.cache_key.get().data),
                    Some(VarProxy::Global) => (Val::null(), f.cache_key.get().data),
                    None => {
                        self.list_child(list, value);
                        return;
                    }
                }
            }
            _ => return,
        };
        self.field(f, receiver, member, value, write);
    }

    pub(crate) fn proxy(&self, f: &Frame, proxy: VarProxy, member: u32, value: Val, write: bool) {
        #[cfg(feature = "level-check")]
        if let Some(check) = &self.checker { check.resume_or_error("aliased_index_or_proxy"); }
        if self.trace && self.enabled.get() {
            let receiver = match proxy {
                VarProxy::Obj(id) => Val::object(id),
                VarProxy::Global => Val::null(),
                VarProxy::World => WORLD,
            };
            self.field(f, receiver, member, value, write);
        }
    }

    fn field(&self, f: &Frame, receiver: Val, member: u32, value: Val, write: bool) {
        let class = if receiver == WORLD {
            WORLD_OWNER
        } else if receiver.tag == 0x29 {
            f.heap().allocated_class(receiver.data).unwrap_or(SHARED)
        } else if receiver.tag == 0 {
            GLOBAL
        } else {
            return;
        };
        let owner = Owner {
            class,
            var: member,
            region: self.region(f, receiver),
        };
        self.charge(owner, write, "field");
        self.remember(value, owner);
    }

    pub(crate) fn object(&self, f: &Frame, v: Val, write: bool, op: &'static str) {
        #[cfg(feature = "level-check")]
        if let Some(check) = &self.checker { check.object(f, v); }
        if self.trace && self.enabled.get() && v.tag == 0x29 {
            let class = f.heap().allocated_class(v.data).unwrap_or(SHARED);
            self.charge(
                Owner {
                    class,
                    region: self.region(f, v),
                    var: NO_NAME,
                },
                write,
                op,
            );
        }
    }

    pub(crate) fn list_child(&self, id: u32, value: Val) {
        if self.trace && self.enabled.get() && value.tag == 0x28 {
            let parent = self.owners.borrow().get(&id).copied();
            if let Some(owner) = parent {
                self.remember(value, owner);
            }
        }
    }

    pub(crate) fn list(&self, id: u32, write: bool, op: &'static str) {
        #[cfg(feature = "level-check")]
        if let Some(check) = &self.checker { check.list(id, write); }
        if !self.trace || !self.enabled.get() {
            return;
        }
        if let Some(owner) = self.owners.borrow().get(&id).copied() {
            self.charge(owner, write, op);
        } else if self.all_writes
            && ExecCtx::current()
                .region
                .units
                .borrow()
                .last()
                .is_some_and(|unit| (id as usize) < unit.first_new_list)
        {
            // A pre-existing list passed in by an alias has no proof of local
            // ownership. Only unbound temporaries created in this slice get a pass.
            self.charge(
                Owner {
                    region: Region::default(),
                    class: SHARED,
                    var: NO_NAME,
                },
                write,
                op,
            );
        }
    }

    pub(crate) fn line(&self, f: &Frame) {
        if !self.trace { return; }
        ExecCtx::current().region.pos.set(Position {
            proc: f.proc_index,
            file: f.dbg_file,
            line: f.dbg_line,
        });
    }

    fn start_unit(&self, vm: &Vm, f: &Frame, proc: usize, kind: Kind) -> bool {
        let mut units = vm.exec.region.units.borrow_mut();
        let parent = units.last();
        let split = match kind {
            Kind::Fire => parent.is_none_or(|p| p.kind != Kind::Fire || p.src != f.src),
            Kind::Object | Kind::Subject(_) | Kind::Callback => parent.is_none_or(|p| {
                !matches!(
                    p.kind,
                    Kind::Object | Kind::Subject(_) | Kind::Callback | Kind::Client
                )
            }),
            Kind::Client => parent.is_none_or(|p| p.kind != Kind::Client),
            _ => parent.is_none(),
        };
        if !split {
            return false;
        }
        let subsystem = if kind == Kind::Fire {
            f.heap().allocated_class(f.src.data)
        } else {
            parent.and_then(|p| p.subsystem)
        };
        let phase = if kind == Kind::Fire && self.all_writes {
            let phase = self.next_phase.get();
            self.next_phase.set(phase + 1);
            phase
        } else {
            parent.map_or(0, |unit| unit.phase)
        };
        let home = match kind {
            Kind::Callback => self.region(
                f,
                vm.field_by_name(f.src, "object").unwrap_or_else(Val::null),
            ),
            Kind::Client => {
                let user = self.region(f, f.usr);
                if user.z != 0 {
                    user
                } else {
                    self.region(f, f.src)
                }
            }
            Kind::Object => self.region(f, f.src),
            Kind::Subject(field) => {
                self.region(f, vm.field_by_name(f.src, field).unwrap_or_else(Val::null))
            }
            _ => Region::default(),
        };
        let now = Instant::now();
        if let Some(parent) = units.last_mut() {
            parent.time += now.duration_since(parent.since);
        }
        #[cfg(feature = "level-check")]
        if let Some(check) = &self.checker { check.push(f, kind); }
        units.push(Unit {
            proc,
            subsystem,
            kind,
            home,
            src: f.src,
            since: now,
            time: Duration::ZERO,
            faults: [None; 4],
            global_read: None,
            level_writes: BTreeMap::new(),
            phase,
            first_new_list: if self.all_writes {
                f.lists().slot_count()
            } else {
                0
            },
        });
        true
    }

    pub(crate) fn enter<'a, 'data>(
        &'a self,
        vm: &'a Vm<'data>,
        f: &Frame,
        proc: usize,
    ) -> Option<Scope<'a, 'data>> {
        let kind = self.kinds.get(proc).copied().unwrap_or(Kind::Other);
        if kind == Kind::Rect && f.args.len() >= 6 {
            let rect: [i32; 6] = std::array::from_fn(|i| f.args[i].as_f32() as i32);
            if rect[0] > 0 && rect[1] > 0 && rect[2] <= rect[4] && rect[3] <= rect[5] {
                self.rects.borrow_mut().push(rect);
                writeln!(
                    self.out.borrow_mut(),
                    "B\t{}\t{}\t{}\t{}\t{}\t{}",
                    rect[0],
                    rect[1],
                    rect[2],
                    rect[3],
                    rect[4],
                    rect[5]
                )
                .unwrap();
            }
        }
        if kind == Kind::Begin && !self.enabled.replace(true) {
            self.busy.set(Duration::ZERO);
            #[cfg(feature = "level-check")]
            if let Some(check) = &self.checker { check.begin(); }
            // Measurement starts midway through a drain.
            vm.exec.region.envelope.set(Some(Instant::now()));
            writeln!(
                self.out.borrow_mut(),
                "M\tbegin\t{}\t{}",
                vm.now.get(),
                f.world.time.get()
            )
            .unwrap();
        }
        if kind == Kind::End && self.enabled.replace(false) {
            self.end_envelope();
            self.flush_tick();
            #[cfg(feature = "level-check")]
            if let Some(check) = &self.checker { check.end(); }
            let mut out = self.out.borrow_mut();
            writeln!(out, "M\tend\t{}\t{}", vm.now.get(), f.world.time.get()).unwrap();
            out.flush().unwrap();
        }
        if !self.enabled.get() {
            return None;
        }
        let own_envelope = vm.exec.region.envelope.get().is_none();
        if own_envelope {
            vm.exec.region.envelope.set(Some(Instant::now()));
        }
        let prev = vm.exec.region.pos.get();
        self.line(f);
        let unit = self.start_unit(vm, f, proc, kind);
        Some(Scope {
            profile: self,
            vm,
            unit,
            prev,
            own_envelope,
        })
    }

    fn site_id(&self, vm: &Vm, f: Option<Fault>) -> usize {
        let Some(f) = f else { return 0 };
        let mut sites = self.sites.borrow_mut();
        let next = sites.len() + 1;
        *sites.entry(f).or_insert_with(|| {
            let owner = match f.owner {
                GLOBAL => "global",
                WORLD_OWNER => "world",
                SHARED => "shared",
                id => vm.class_paths.get(id as usize).map_or("?", String::as_str),
            };
            let member = if f.var == NO_NAME {
                String::new()
            } else {
                vm.string_of(f.var)
            };
            let file = vm
                .strings
                .get(f.pos.file as usize)
                .map_or("?", String::as_str);
            let proc = vm.proc_paths.get(f.pos.proc).map_or("?", String::as_str);
            writeln!(
                self.out.borrow_mut(),
                "S\t{next}\t{proc}\t{file}\t{}\t{owner}\t{member}\t{}\t{}",
                f.pos.line,
                f.op,
                if f.global { "global" } else { "foreign" }
            )
            .unwrap();
            next
        })
    }

    fn finish(&self, vm: &Vm) {
        let mut units = vm.exec.region.units.borrow_mut();
        let mut unit = units.pop().unwrap();
        if self.enabled.get() {
            unit.time += unit.since.elapsed();
        }
        #[cfg(feature = "level-check")]
        if let Some(check) = &self.checker {
            check.pop(unit.time.as_nanos(), unit.home.z != 0, self.enabled.get());
        }
        if self.trace && self.enabled.get() {
            let ids = unit.faults.map(|f| self.site_id(vm, f));
            let global_read = self.site_id(vm, unit.global_read);
            let writes: Vec<_> = unit
                .level_writes
                .into_iter()
                .map(|(fault, count)| (self.site_id(vm, Some(fault)), count))
                .collect();
            let (tick, _) = self.tick.get();
            let ss = unit
                .subsystem
                .and_then(|id| vm.class_paths.get(id as usize))
                .map_or("-", String::as_str);
            let proc = vm.proc_paths.get(unit.proc).map_or("?", String::as_str);
            let mut out = self.out.borrow_mut();
            write!(
                out,
                "U\t{tick}\t{ss}\t{:?}\t{proc}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                if matches!(unit.kind, Kind::Subject(_)) {
                    Kind::Object
                } else {
                    unit.kind
                },
                unit.home.z,
                unit.home.site,
                unit.time.as_nanos(),
                ids[0],
                ids[1],
                ids[2],
                ids[3]
            )
            .unwrap();
            if self.all_writes {
                write!(out, "\t{global_read}\t").unwrap();
                for (i, (id, count)) in writes.iter().enumerate() {
                    if i != 0 {
                        write!(out, ",").unwrap();
                    }
                    write!(out, "{id}:{count}").unwrap();
                }
                write!(out, "\t{}", unit.phase).unwrap();
            }
            writeln!(out).unwrap();
        }
        if let Some(parent) = units.last_mut() {
            parent.since = Instant::now();
        }
    }

    pub(crate) fn envelope(&self) -> Envelope<'_> {
        let exec = ExecCtx::current();
        let outer = exec.region.envelope.get().is_none();
        if outer && self.enabled.get() {
            exec.region.envelope.set(Some(Instant::now()));
        }
        Envelope {
            profile: self,
            outer,
        }
    }

    fn end_envelope(&self) {
        if let Some(start) = ExecCtx::current().region.envelope.take() {
            self.busy.set(self.busy.get() + start.elapsed());
        }
    }

    fn flush_tick(&self) {
        let (tick, wt) = self.tick.get();
        let busy = self.busy.take().as_nanos();
        #[cfg(feature = "level-check")]
        if let Some(check) = &self.checker { check.busy(busy); }
        let mut out = self.out.borrow_mut();
        writeln!(out, "T\t{tick}\t{wt}\t{busy}").unwrap();
        out.flush().unwrap();
    }

    pub(crate) fn tick(&self, tick: u64, wt: f64) {
        if self.enabled.get() {
            self.flush_tick();
        }
        self.tick.set((tick, wt));
    }
}

pub(crate) struct Scope<'a, 'data> {
    profile: &'a RegionProfile,
    vm: &'a Vm<'data>,
    unit: bool,
    prev: Position,
    own_envelope: bool,
}
impl Drop for Scope<'_, '_> {
    fn drop(&mut self) {
        if self.unit {
            self.profile.finish(self.vm);
        }
        if self.own_envelope {
            self.profile.end_envelope();
        }
        self.vm.exec.region.pos.set(self.prev);
    }
}

pub(crate) struct Envelope<'a> {
    profile: &'a RegionProfile,
    outer: bool,
}
impl Drop for Envelope<'_> {
    fn drop(&mut self) {
        if self.outer {
            self.profile.end_envelope();
        }
    }
}

pub(crate) struct ResumeScopes<'a, 'data>(pub(crate) Vec<(usize, Option<Scope<'a, 'data>>)>);
impl Drop for ResumeScopes<'_, '_> {
    fn drop(&mut self) {
        while self.0.pop().is_some() {}
    }
}

impl Drop for RegionProfile {
    fn drop(&mut self) {
        if self.enabled.get() && !self.busy.get().is_zero() {
            self.flush_tick();
        }
    }
}
