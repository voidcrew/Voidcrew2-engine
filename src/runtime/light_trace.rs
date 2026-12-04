//! Bounded lighting ownership diagnostics for a named benchmark window.
use super::{Val, Vm};
use crate::engine::level::Rect;
use crate::engine::tiles::{tile_id, tile_xyz};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::panic::Location;
use std::rc::Rc;

struct Write {
    id: u32,
    event: &'static str,
    site: &'static Location<'static>,
    field: Option<u32>,
    value: Option<Val>,
    time: Option<f64>,
    stack: Vec<usize>,
}

// A fresh window for each unload. Keep independent allowances for noisy
// preparatory writes and first writes which can actually cause a band skip.
#[derive(Default)]
struct Window {
    points: HashMap<u32, u16>,
    accepted: BTreeSet<u32>,
    obligations: BTreeSet<u32>,
    writes: Vec<Write>,
    completed: Vec<Rect>,
}


pub(crate) struct LightTrace {
    start: String,
    end: String,
    active: Cell<bool>,
    points: Vec<(u32, Cell<u16>)>,
    window: RefCell<Window>,
}

impl LightTrace {
    pub(crate) fn from_env() -> Option<Self> {
        let points = std::env::var("RUSTYOND_TRACE_LIGHT_TURFS").ok()?;
        let phase = std::env::var("RUSTYOND_TRACE_LIGHT_PHASE").unwrap_or_default();
        match Self::parse(&points, &phase) {
            Some(trace) => Some(trace),
            None => {
                eprintln!("LIGHT-WRITER requires a phase name and one to eight x,y,z coordinates separated by semicolons");
                None
            }
        }
    }

    fn parse(points: &str, phase: &str) -> Option<Self> {
        if phase.is_empty() {
            return None;
        }
        let mut targets = Vec::new();
        for point in points.split(';') {
            let mut coords = point.split(',').map(|v| v.trim().parse::<u16>().ok());
            let (x, y, z) = (coords.next()??, coords.next()??, coords.next()??);
            if coords.next().is_some() || !(1..=1024).contains(&x) || !(1..=1024).contains(&y)
                || !(1..=2048).contains(&z) || targets.len() == 8 {
                return None;
            }
            let id = tile_id(x, y, z);
            if !targets.iter().any(|&(existing, _)| existing == id) {
                targets.push((id, Cell::new(0)));
            }
        }
        Some(Self { start: format!("{phase}_start"), end: format!("{phase}_end"),
            active: Cell::new(false), points: targets, window: RefCell::default() })
    }

    pub(crate) fn marker(self: &Rc<Self>, vm: &Vm, phase: &str) {
        if phase == self.start {
            self.active.set(true);
            self.window.replace(Window::default());
            if let Some(tiles) = &vm.world.tiles {
                tiles.band_watch.trace.get_or_init(|| Rc::clone(self));
            }
            for (id, count) in &self.points {
                count.set(0);
                self.event(vm, *id, "window_start", None);
            }
        } else if phase == self.end {
            for &(id, _) in &self.points {
                self.event(vm, id, "window_end", None);
            }
            self.flush(vm);
            self.active.set(false);
        }
    }

    fn relevant_depth(&self, id: u32) -> bool {
        self.active.get() && self.points.iter().any(|&(target, _)| tile_xyz(target).2 == tile_xyz(id).2)
    }

    // This is called inside mutable tile and lighting borrows. Record plain
    // values and proc indices only. Resolve names later from the live VM.
    #[track_caller]
    pub(crate) fn write(&self, id: u32, event: &'static str, field: Option<u32>,
        value: Option<Val>, first_checked: bool,
    ) {
        if !self.relevant_depth(id) {
            return;
        }
        let mut window = self.window.borrow_mut();
        if window.completed.iter().any(|r| r.contains(id)) {
            return;
        }
        let named = self.points.iter().any(|&(p, _)| p == id);
        if first_checked {
            if (!named && window.accepted.len() >= 64) || !window.accepted.insert(id) {
                return;
            }
        } else if event == "first_cursor_skip" || event == "first_write_behind_cursor" {
            if !named && !window.accepted.contains(&id) {
                return;
            }
        } else {
            if !named && !(event == "private_mask_repaint" && window.accepted.contains(&id)) {
                return;
            }
            let n = window.points.entry(id).or_default();
            if *n >= 96 {
                return;
            }
            *n += 1;
        }
        let ctx = super::exec_ctx::ExecCtx::try_current();
        let time = ctx.as_ref().and_then(|c| c.world()).map(|w| w.time.get());
        let stack = ctx.as_ref().and_then(|c| c.call_stack.try_borrow().ok())
            .map(|s| s.iter().rev().copied().take(16).collect()).unwrap_or_default();
        window.writes.push(Write { id, event, site: Location::caller(), field, value, time, stack });
    }

    fn flush(&self, vm: &Vm) {
        for row in self.window.borrow_mut().writes.drain(..) {
            let stack: Vec<_> = row.stack.iter().filter_map(|&p| vm.proc_paths.get(p)).collect();
            eprintln!("RELEASE-WRITER {}", serde_json::json!({
                "event": row.event, "xyz": tile_xyz(row.id), "world_time": row.time,
                "native": format!("{}:{}", row.site.file(), row.site.line()),
                "field": row.field.map(|f| vm.string_of(f)),
                "value": row.value.map(|v| [u32::from(v.tag), v.data]),
                "number": row.value.filter(|v| v.tag == Val::num(0.).tag).map(|v| v.as_f32()), "stack": stack,
            }));
        }
    }

    pub(crate) fn sample_obligation(&self, id: u32) -> bool {
        if !self.relevant_depth(id) {
            return false;
        }
        let mut w = self.window.borrow_mut();
        !w.completed.iter().any(|r| r.contains(id))
            && (self.watches(id) || w.obligations.len() < 64) && w.obligations.insert(id)
    }

    pub(crate) fn certificate(&self, vm: &Vm, rect: Rect, flags: &std::collections::BTreeMap<u32, u32>) {
        if !self.active.get() || !self.points.iter().any(|&(id, _)| rect.contains(id)) {
            return;
        }
        let mut w = self.window.borrow_mut();
        if w.completed.contains(&rect) {
            return;
        }
        w.completed.push(rect);
        drop(w);
        self.flush(vm);
        let exceptions: Vec<_> = flags.iter().take(64).map(|(&id, &reason)| (tile_xyz(id), reason)).collect();
        eprintln!("RELEASE-WRITER {}", serde_json::json!({
            "event": "first_certificate", "world_time": vm.world.time.get(), "z": rect.z,
            "checked": usize::from(rect.w) * usize::from(rect.h), "exceptions": flags.len(), "rows": exceptions,
        }));
    }

    pub(crate) fn region(&self, vm: &Vm, rect: Rect, event: &str) {
        if self.active.get() {
            for &(id, _) in &self.points {
                if rect.contains(id) {
                    self.event(vm, id, event, None);
                }
            }
        }
    }

    pub(crate) fn watches(&self, id: u32) -> bool {
        self.active.get() && self.points.iter().any(|&(target, _)| target == id)
    }

    pub(crate) fn event(&self, vm: &Vm, id: u32, event: &str, value: Option<Val>) {
        if !self.active.get() {
            return;
        }
        let Some((_, count)) = self.points.iter().find(|&&(target, _)| target == id) else { return };
        if count.get() == 64 {
            return;
        }
        count.set(count.get() + 1);
        // Read raw fields. Reading turf.lighting_object through DM would
        // materialize the holder and change the lifecycle being measured.
        let holder = vm.string_ids(crate::engine::lighting::names::HOLDER).into_iter()
            .find_map(|f| vm.heap().get(id, f).filter(|v| v.tag == 0x29));
        let receiver = vm.world.lighting.get().and_then(|r| r.try_borrow().ok().map(|r| r.receiver_at(id)));
        let stack: Vec<_> = vm.exec.call_stack.borrow().iter().rev().take(16)
            .filter_map(|&p| vm.proc_paths.get(p)).collect();
        eprintln!("LIGHT-WRITER {}", serde_json::json!({
            "tick": vm.now.get(), "xyz": tile_xyz(id), "event": event,
            "value": value.map(|v| [u32::from(v.tag), v.data]),
            "birth": vm.heap().created_seq(id), "holder": holder.map(|v| v.data),
            "receiver": receiver, "stack": stack,
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checked_watch_keeps_first_causes_after_preparation_and_sampling_limits() {
        use crate::engine::lighting::{test_light_call, with_lighting_fixture};
        with_lighting_fixture(0, |vm, proto| {
            let trace = Rc::new(LightTrace::parse("17,2,1;18,8,1", "release").unwrap());
            let named = tile_id(17, 2, 1);
            let last = tile_id(18, 8, 1);
            let watch = &vm.world.tiles.as_ref().unwrap().band_watch;
            trace.marker(vm, "release_start");

            // Retiring row one clears the surviving half of this air edge in
            // row two. The real band mutes its own field write during scrub.
            let air = vm.alloc_string("atmos_adjacent_turfs".into());
            let edge = vm.lists().create(vec![Val::object(tile_id(17, 1, 1))], false);
            vm.heap().set(named, air, Val { tag: 0x28, data: edge });
            for _ in 0..100 { watch.write(last); }

            let mut args = [1., 1., 1., 22., 9.].map(Val::num).to_vec();
            args.extend([Val { tag: 0x0a, data: proto.class }, Val::object(proto.area)]);
            let handle = (0..1024).find_map(|_| {
                let h = test_light_call(vm, "rd_level_release_checked_begin", &args).unwrap();
                h.truthy().then_some(h)
            }).expect("checked operation admitted");
            let ready = Val { tag: 6, data: vm.alloc_string("ready".into()) };
            assert!((0..1024).any(|_| {
                let step = test_light_call(vm, "rd_level_band", &[handle, Val::num(1.)]).unwrap();
                vm.lists().get(step.data, ready).is_some_and(|v| v.truthy())
            }));
            assert!(trace.window.borrow().writes.iter().any(|w| {
                w.id == named && w.event == "band_muted_write" && w.field == Some(air)
            }));

            // 88 unsampled coordinates fill the 64 first-writer slots.
            watch.checked_region(1, 1, 3, 22, 4);
            watch.write_field(named, Some(air), Some(Val::null()));
            watch.checked_region(1, 18, 8, 1, 1);
            watch.write(last);
            let window = trace.window.borrow();
            assert_eq!(window.accepted.len(), 66);
            assert_eq!(window.points[&last], 96);
            assert!(window.writes.iter().any(|w| w.id == named && w.event == "ordinary_write"));
            let first = |id| window.writes.iter().filter(|w| w.id == id && w.event.starts_with("first_checked"))
                .map(|w| w.event).collect::<Vec<_>>();
            assert_eq!(first(named), ["first_checked_write"]);
            assert_eq!(first(last), ["first_checked_region_write"]);
        });
    }

    #[test]
    fn validates_coordinate_limits_and_bounds_the_watch_list() {
        let trace = LightTrace::parse("42,12,5;62,11,5;42,12,5;1024,1024,2048", "release").unwrap();
        assert_eq!(trace.points.len(), 3);
        assert!(!trace.watches(tile_id(42, 12, 5)));
        for input in ["", "0,1,1", "1,1,2049", "1,2", "1,2,3,4"] {
            assert!(LightTrace::parse(input, "release").is_none());
        }
        assert!(LightTrace::parse("1,1,1;2,1,1;3,1,1;4,1,1;5,1,1;6,1,1;7,1,1;8,1,1;9,1,1", "release").is_none());
    }
}
