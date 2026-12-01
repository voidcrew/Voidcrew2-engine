//! Single-thread observation of scheduler candidates. All handles in this module
//! are numeric labels: they never root a DM object or call back into the VM.
use super::exec_ctx::ExecCtx;
use super::state::*;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::time::{Duration, Instant};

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
    Callback,
    Client,
    Begin,
    End,
    Rect,
}

fn kind(path: &str) -> Kind {
    let name = path.rsplit('/').next().unwrap_or("");
    match name {
        "fire" if path.starts_with("/datum/controller/subsystem/") => Kind::Fire,
        "process" | "Life" => Kind::Object,
        "Invoke" | "InvokeAsync" if path.starts_with("/datum/callback/") => Kind::Callback,
        "Topic" => Kind::Client,
        _ if path.contains("/verb/") => Kind::Client,
        _ => Kind::Other,
    }
}

#[derive(Clone, Copy, Default, Hash, Eq, PartialEq)]
struct Position {
    proc: usize,
    file: u32,
    line: u32,
}

#[derive(Clone, Copy, Hash, Eq, PartialEq)]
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
    kinds: Vec<Kind>,
    rects: RefCell<Vec<[i32; 6]>>,
    owners: RefCell<HashMap<u32, Owner>>,
    sites: RefCell<HashMap<Fault, usize>>,
    out: RefCell<BufWriter<File>>,
    tick: Cell<(u64, f64)>,
    busy: Cell<Duration>,
}

impl RegionProfile {
    pub(crate) fn open(paths: &[String]) -> Option<Box<Self>> {
        let path = std::env::var_os("RUSTYOND_REGION_PROFILE")?;
        let begin = std::env::var("RUSTYOND_REGION_BEGIN").ok();
        let end = std::env::var("RUSTYOND_REGION_END").ok();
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
                    kind(p)
                }
            })
            .collect();
        let mut out = BufWriter::new(File::create(path).expect("open RUSTYOND_REGION_PROFILE"));
        writeln!(out, "REGION\t1").unwrap();
        Some(Box::new(Self {
            enabled: Cell::new(begin.is_none()),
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
        let Some(turf) = (if area { Some(id) } else { atom_turf(f, id) }) else {
            return Region::default();
        };
        let grid = f.world.grid.borrow();
        let Some(&(x, y, z)) = grid.positions.get(&turf) else {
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
        if global && !write {
            return;
        }
        let fault = Fault {
            pos: exec.region.pos.get(),
            owner: owner.class,
            var: owner.var,
            op,
            global,
        };
        let i = usize::from(write);
        if global || owner.region.z != unit.home.z {
            unit.faults[i].get_or_insert(fault);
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
        if !self.enabled.get() {
            return;
        }
        let (receiver, member) = match *var {
            Var::Field(id) if f.cache.get().tag != 0 => (f.cache.get(), id),
            Var::Global(slot) => {
                if !write && value.tag != 0x28 {
                    return;
                }
                let name = f
                    .global_vars
                    .entries
                    .iter()
                    .find(|e| e.1 == slot)
                    .map_or(NO_NAME, |e| e.0);
                (Val::null(), name)
            }
            Var::CacheIndex if f.cache.get().tag == 0x28 => {
                let list = f.cache.get().data;
                let proxy = f.vars_proxies.borrow().get(&list).copied();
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
        if self.enabled.get() {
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
            f.objects
                .borrow()
                .get(receiver.data as usize)
                .map_or(SHARED, |o| o.class_id)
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
        if self.enabled.get() && v.tag == 0x29 {
            let class = f
                .objects
                .borrow()
                .get(v.data as usize)
                .map_or(SHARED, |o| o.class_id);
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
        if self.enabled.get() && value.tag == 0x28 {
            let parent = self.owners.borrow().get(&id).copied();
            if let Some(owner) = parent {
                self.remember(value, owner);
            }
        }
    }

    pub(crate) fn list(&self, id: u32, write: bool, op: &'static str) {
        if self.enabled.get()
            && let Some(owner) = self.owners.borrow().get(&id).copied()
        {
            self.charge(owner, write, op);
        }
    }

    pub(crate) fn line(&self, f: &Frame) {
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
            Kind::Object | Kind::Callback => parent
                .is_none_or(|p| !matches!(p.kind, Kind::Object | Kind::Callback | Kind::Client)),
            Kind::Client => parent.is_none_or(|p| p.kind != Kind::Client),
            _ => parent.is_none(),
        };
        if !split {
            return false;
        }
        let subsystem = if kind == Kind::Fire {
            f.objects
                .borrow()
                .get(f.src.data as usize)
                .map(|o| o.class_id)
        } else {
            parent.and_then(|p| p.subsystem)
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
            _ => Region::default(),
        };
        let now = Instant::now();
        if let Some(parent) = units.last_mut() {
            parent.time += now.duration_since(parent.since);
        }
        units.push(Unit {
            proc,
            subsystem,
            kind,
            home,
            src: f.src,
            since: now,
            time: Duration::ZERO,
            faults: [None; 4],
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
            let ids = unit.faults.map(|f| self.site_id(vm, f));
            let (tick, _) = self.tick.get();
            let ss = unit
                .subsystem
                .and_then(|id| vm.class_paths.get(id as usize))
                .map_or("-", String::as_str);
            let proc = vm.proc_paths.get(unit.proc).map_or("?", String::as_str);
            writeln!(
                self.out.borrow_mut(),
                "U\t{tick}\t{ss}\t{:?}\t{proc}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                unit.kind,
                unit.home.z,
                unit.home.site,
                unit.time.as_nanos(),
                ids[0],
                ids[1],
                ids[2],
                ids[3]
            )
            .unwrap();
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
