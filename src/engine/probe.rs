//! Observe one synchronous constructor on the VM thread. Captures contain IDs,
//! never roots. Only the final report takes DM references, after observation ends.
use super::bridge::{
    BridgeCx, BridgeEntry, BridgeOut, BridgeResult, arg_class, arg_int, arg_object, make_assoc,
    make_list, make_num, make_text,
};
use crate::engine::tiles::{is_tile, tile_xyz};
use crate::runtime::{DELETED_CLASS, Val, exec_ctx::ExecCtx};
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::rc::{Rc, Weak};

const MAX_EVENTS: usize = 65_536;

thread_local! {
    static ENABLED: Cell<bool> = const { Cell::new(false) };
    static NEXT: Cell<u32> = const { Cell::new(0) };
    static SESSION: RefCell<Option<Capture>> = const { RefCell::new(None) };
}

#[derive(Default)]
pub(crate) struct Probe {
    token: Cell<u32>,
}

impl Drop for Probe {
    fn drop(&mut self) {
        if self.token.get() != 0 {
            SESSION.with(|slot| {
                if slot
                    .borrow()
                    .as_ref()
                    .is_some_and(|s| s.token == self.token.get())
                {
                    ENABLED.set(false);
                    slot.take();
                }
            });
        }
    }
}

type Site = (usize, u32);
const UNKNOWN: Site = (usize::MAX, 0);

#[derive(Clone, Copy)]
enum Target {
    Object(u32, u32), // slot, class at time of write
    List(u32),
    Global,
    Observer,
}

#[derive(Clone, Copy)]
enum Member {
    Var(u32),
    Action(&'static str),
}

#[derive(Clone, Copy)]
struct Event(Target, Member, Site);

struct Capture {
    token: u32,
    owner: Weak<ExecCtx>,
    class: u32,
    subject: Option<u32>,
    /// Position of initial allocation. Earlier turf writes can be the old slot's teardown.
    start: usize,
    events: Vec<Event>,
    truncated: bool,
    first_list: u32,
    globals: Vec<Val>,
    tick: u64,
    tasks: usize,
    errors: u64,
}

impl Capture {
    fn event(&mut self, target: Target, member: Member, site: Site) {
        if self.events.len() < MAX_EVENTS {
            self.events.push(Event(target, member, site));
        } else {
            self.truncated = true;
        }
    }

    fn placement(&mut self, id: u32, class: u32, fields: &[(u32, Val)], site: Site) {
        let target = Target::Object(id, class);
        if self.subject.is_none() && self.class == class {
            self.subject = Some(id);
            self.start = self.events.len();
        } else {
            let what = if self.subject == Some(id) {
                "<replaced>"
            } else {
                "<new>"
            };
            self.event(target, Member::Action(what), site);
        }
        for &(field, _) in fields {
            self.event(target, Member::Var(field), site);
        }
    }
}

// The cold path consults the bound VM, to avoid attributing another VM's stores
// on this thread to the subject. Never inspect a borrowed arena or list here.
pub(crate) fn observing() -> bool {
    ENABLED.get()
}

#[inline]
fn observe(visit: impl FnOnce(&mut Capture, Site)) {
    if ENABLED.get() {
        observe_enabled(visit);
    }
}

#[cold]
#[inline(never)]
fn observe_enabled(visit: impl FnOnce(&mut Capture, Site)) {
    let Some(exec) = ExecCtx::try_current() else {
        return;
    };
    SESSION.with_borrow_mut(|slot| {
        if let Some(s) = slot.as_mut()
            && s.owner.as_ptr() == Rc::as_ptr(&exec)
        {
            visit(s, exec.probe_site());
        }
    });
}

#[inline]
pub(crate) fn field(id: u32, class: u32, field: u32) {
    observe(|s, site| s.event(Target::Object(id, class), Member::Var(field), site));
}

#[inline]
pub(crate) fn placement(id: u32, class: u32, fields: &[(u32, Val)]) {
    observe(|s, site| s.placement(id, class, fields, site));
}

#[inline]
pub(crate) fn lifecycle(id: u32, class: u32, action: &'static str) {
    observe(|s, site| s.event(Target::Object(id, class), Member::Action(action), site));
}

#[inline]
pub(crate) fn list(id: u32) {
    observe(|s, site| s.event(Target::List(id), Member::Action("list"), site));
}

pub(crate) fn bridge_entries() -> &'static [BridgeEntry] {
    &[
        BridgeEntry {
            name: "rd_probe_begin",
            system: "probe",
            min_args: 1,
            max_args: 1,
            call: begin,
        },
        BridgeEntry {
            name: "rd_probe_end",
            system: "probe",
            min_args: 1,
            max_args: 1,
            call: end,
        },
    ]
}

fn errors(cx: &BridgeCx) -> u64 {
    cx.vm
        .error_sites
        .borrow()
        .values()
        .map(|site| site.count)
        .sum()
}

fn begin(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    if ENABLED.get() {
        return Err("a probe is already open on this thread".into());
    }
    let (class, subject) = if args[0].tag == 0x29 {
        let id = arg_object(cx, args, 0)?;
        (
            cx.frame
                .heap()
                .class_of(id)
                .ok_or("subject no longer exists")?,
            Some(id),
        )
    } else {
        (arg_class(cx, args, 0)?, None)
    };
    // DM numbers are f32. Keep every token a positive exactly representable integer.
    let token = NEXT.get() % 16_777_215 + 1;
    NEXT.set(token);
    let capture = Capture {
        token,
        owner: Rc::downgrade(&cx.vm.exec),
        class,
        subject,
        start: 0,
        events: Vec::new(),
        truncated: false,
        first_list: cx.frame.world.dmlists.borrow().len() as u32,
        globals: cx.frame.world.globals.borrow().clone(),
        tick: cx.vm.now.get(),
        errors: errors(cx),
        tasks: cx.vm.pending.borrow().len(),
    };
    SESSION.set(Some(capture));
    cx.vm.engine.probe.token.set(token);
    ENABLED.set(true);
    Ok(BridgeOut::Value(make_num(token.into())))
}

fn end(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let token = arg_int(cx, args, 0)?;
    if token <= 0 || token != i64::from(cx.vm.engine.probe.token.get()) {
        return Err("invalid or expired probe token".into());
    }
    let mut s = SESSION.take().ok_or("probe is no longer active")?;
    ENABLED.set(false);
    cx.vm.engine.probe.token.set(0);

    let heap = cx.frame.heap();
    let live = s.subject.and_then(|id| heap.class_of(id)) == Some(s.class);
    let mut diagnostics = Vec::new();
    if !live {
        diagnostics.push("subject missing, deleted or retyped");
    }
    if s.truncated {
        diagnostics.push("capture exceeded store limit");
    }
    if cx.vm.now.get() != s.tick {
        diagnostics.push("capture crossed a scheduler tick");
    }
    if cx.vm.pending.borrow().len() != s.tasks {
        diagnostics.push("scheduler queue changed");
    }
    if errors(cx) != s.errors {
        diagnostics.push("runtime error during capture");
    }
    // Scalar global slots have their own backing vector, outside the heap/list API.
    // End-state changes are observable here; source review is needed for transient writes.
    let globals = cx.frame.world.globals.borrow();
    for (slot, (old, new)) in s.globals.iter().zip(globals.iter()).enumerate() {
        if old != new {
            let member = cx
                .frame
                .world.global_vars
                .entries
                .iter()
                .find(|&&(_, index, _)| index == slot)
                .map_or(Member::Action("<global slot>"), |&(field, _, _)| {
                    Member::Var(field)
                });
            s.events.push(Event(Target::Global, member, UNKNOWN));
        }
    }
    drop(globals);
    for msg in diagnostics {
        s.events
            .push(Event(Target::Observer, Member::Action(msg), UNKNOWN));
    }

    let row = make_list(cx, &[]);
    let mut self_fields = BTreeSet::new();
    let plane_ids = cx.vm.string_ids("plane");
    let mut plane_writers = Vec::new();
    let mut other = Vec::new();
    for (i, Event(target, member, (proc, line))) in s.events.into_iter().enumerate() {
        if let Target::Object(id, _) = target
            && s.subject == Some(id)
        {
            if i < s.start {
                continue; // old turf cleared before placement
            }
            if let Member::Var(field) = member {
                self_fields.insert(field);
                if plane_ids.contains(&field) {
                    let path = cx
                        .vm
                        .proc_paths
                        .get(proc)
                        .map_or("<unknown>", String::as_str);
                    plane_writers.push(make_text(cx, path));
                }
                continue;
            }
        }
        let target_type = match target {
            Target::Object(id, class) => {
                let class = if class == DELETED_CLASS {
                    heap.class_of(id)
                } else {
                    Some(class)
                };
                class
                    .and_then(|c| cx.vm.class_paths.get(c as usize))
                    .map_or("<deleted object>", String::as_str)
            }
            Target::List(id) if id < s.first_list => "/list",
            Target::List(_) => "/list (new)",
            Target::Global => "global",
            Target::Observer => "<probe>",
        };
        let member = match member {
            Member::Var(id) => make_text(cx, &cx.vm.string_of(id)),
            Member::Action(action) => make_text(cx, action),
        };
        let path = cx
            .vm
            .proc_paths
            .get(proc)
            .map_or("<unknown>", String::as_str);
        other.push(make_list(
            cx,
            &[
                make_text(cx, target_type),
                member,
                make_text(cx, path),
                make_num(line.into()),
            ],
        ));
    }
    if live && let Some(id) = s.subject {
        for field in self_fields {
            if let Some(value) = heap.own(id, field) {
                cx.frame
                    .lists()
                    .set(row.data, make_text(cx, &cx.vm.string_of(field)), value);
            }
        }
    }
    let mut report = vec![("self", row), ("other", make_list(cx, &other))];
    if live
        && let Some(id) = s.subject
        && !plane_writers.is_empty()
    {
        let value = plane_ids
            .iter()
            .find_map(|&field| heap.own(id, field))
            .unwrap_or_else(Val::null);
        let z = if is_tile(id) {
            Val::num(f32::from(tile_xyz(id).2))
        } else {
            Val::null()
        };
        let plane_write = make_assoc(
            cx,
            &[
                ("writers", make_list(cx, &plane_writers)),
                ("value", value),
                ("z", z),
            ],
        );
        report.push(("plane_write", plane_write));
    }
    Ok(BridgeOut::Value(make_assoc(cx, &report)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_binds_once_and_nested_vm_writes_stay_separate() {
        let exec = Rc::new(ExecCtx::new());
        let _bound = exec.bind();
        let lease = Probe {
            token: Cell::new(1),
        };
        SESSION.set(Some(Capture {
            token: 1,
            owner: Rc::downgrade(&exec),
            class: 42,
            subject: None,
            start: 0,
            events: Vec::new(),
            truncated: false,
            first_list: 10,
            globals: Vec::new(),
            tick: 0,
            tasks: 0,
            errors: 0,
        }));
        ENABLED.set(true);
        lifecycle(7, 1, "<clear>");
        placement(7, 42, &[(8, Val::null())]);
        {
            let unrelated = Rc::new(ExecCtx::new());
            let _inner = unrelated.bind();
            field(9, 12, 31);
        }
        list(9);
        placement(11, 42, &[]);
        placement(7, 68, &[]);
        SESSION.with_borrow(|slot| {
            let capture = slot.as_ref().unwrap();
            assert_eq!(capture.subject, Some(7));
            assert_eq!(capture.start, 1);
            assert!(matches!(
                capture.events.as_slice(),
                [
                    Event(Target::Object(7, 1), Member::Action("<clear>"), _),
                    Event(Target::Object(7, 42), Member::Var(8), _),
                    Event(Target::List(9), _, _),
                    Event(Target::Object(11, 42), Member::Action("<new>"), _),
                    Event(Target::Object(7, 68), Member::Action("<replaced>"), _)
                ]
            ));
        });
        drop(lease);
        assert!(!ENABLED.get());
        SESSION.with_borrow(|slot| assert!(slot.is_none()));
    }

    #[test]
    fn plane_write_records_writers_in_order_and_is_absent_when_untouched() {
        use crate::engine::tiles::{Proto, TileMap, tile_id};
        use crate::runtime::{TestClassDefault, WORLD, with_custom_classes_and_procs_vm};

        with_custom_classes_and_procs_vm(
            &[("/turf/open", "/turf"), ("/turf/open/sand", "/turf/open")],
            &[("/turf/open/sand", "plane", TestClassDefault::Num(-6.0))],
            &[("/turf", "Initialize"), ("/turf/open/sand", "Initialize")],
            |vm| {
                let area = vm.heap().alloc(vm.world.default_area, &[]);
                let sand = vm.text_to_path("/turf/open/sand").data;
                let proto = Proto { class: sand, area };
                {
                    let world = Rc::get_mut(&mut vm.world).unwrap();
                    let tiles = Rc::new(TileMap::new(
                        vm.type_field,
                        vm.density_id,
                        vm.opacity_id,
                        vec![],
                        world.ref_counts.clone(),
                        world.next_object_creation.clone(),
                    ));
                    tiles.resize_xy(4, 4);
                    tiles.grow_z(3, proto);
                    world.tiles = Some(tiles.clone());
                    world.bindings = tiles.bindings.clone();
                    let grid = world.grid.get_mut();
                    grid.dimensions = (4, 4, 3);
                    grid.positions.tiles = Some(tiles.clone());
                    grid.turfs.clear();
                    world.contents.get_mut().tiles = Some(tiles);
                }
                let _binding = vm.exec.bind_world(&vm.world);
                let frame = vm.standalone_frame(WORLD, 0);
                let cx = BridgeCx { vm, frame: &frame, depth: 0, func: "rd_probe_begin" };
                let tile = tile_id(2, 2, 2);
                let plane_id = vm.alloc_name("plane");
                let flags_id = vm.alloc_name("flags_1");
                let turf_init = vm.proc_paths.iter().position(|p| p == "/turf/Initialize").unwrap();
                let sand_init = vm.proc_paths.iter().position(|p| p == "/turf/open/sand/Initialize").unwrap();

                // 1. No plane write -> report has no plane_write entry.
                let BridgeOut::Value(tok) = begin(&cx, &[Val::object(tile)]).unwrap() else { panic!() };
                vm.exec.set_test_proc(turf_init);
                vm.heap().set(tile, flags_id, Val::num(32.0));
                let BridgeOut::Value(rep) = end(&cx, &[tok]).unwrap() else { panic!() };
                assert!(vm.lists().get(rep.data, make_text(&cx, "plane_write")).is_none());

                // 2. Single plane write from /turf/Initialize -> exact writer, value, z.
                let BridgeOut::Value(tok) = begin(&cx, &[Val::object(tile)]).unwrap() else { panic!() };
                vm.exec.set_test_proc(turf_init);
                vm.heap().set(tile, plane_id, Val::num(-106.0));
                let BridgeOut::Value(rep) = end(&cx, &[tok]).unwrap() else { panic!() };
                let pw = vm.lists().get(rep.data, make_text(&cx, "plane_write")).unwrap();
                let writers = vm.lists().get(pw.data, make_text(&cx, "writers")).unwrap();
                let writer_items: Vec<_> = vm.lists().items(writers.data).into_iter().map(|v| vm.string_of(v.data)).collect();
                assert_eq!(writer_items, vec!["/turf/Initialize"]);
                assert_eq!(vm.lists().get(pw.data, make_text(&cx, "value")), Some(Val::num(-106.0)));
                assert_eq!(vm.lists().get(pw.data, make_text(&cx, "z")), Some(Val::num(2.0)));

                // 3. Second plane write preserves both writers in order without deduplicating.
                let BridgeOut::Value(tok) = begin(&cx, &[Val::object(tile)]).unwrap() else { panic!() };
                vm.exec.set_test_proc(turf_init);
                vm.heap().set(tile, plane_id, Val::num(-106.0));
                vm.exec.set_test_proc(sand_init);
                vm.heap().set(tile, plane_id, Val::num(-106.0));
                let BridgeOut::Value(rep) = end(&cx, &[tok]).unwrap() else { panic!() };
                let pw = vm.lists().get(rep.data, make_text(&cx, "plane_write")).unwrap();
                let writers = vm.lists().get(pw.data, make_text(&cx, "writers")).unwrap();
                let writer_items: Vec<_> = vm.lists().items(writers.data).into_iter().map(|v| vm.string_of(v.data)).collect();
                assert_eq!(writer_items, vec!["/turf/Initialize", "/turf/open/sand/Initialize"]);
            },
        );
    }
}
