//! Bounded lighting ownership diagnostics for a named benchmark window.
use super::{Val, Vm};
use crate::engine::level::Rect;
use crate::engine::tiles::{tile_id, tile_xyz};
use std::cell::Cell;

pub(crate) struct LightTrace {
    start: String,
    end: String,
    active: Cell<bool>,
    points: Vec<(u32, Cell<u16>)>,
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
            active: Cell::new(false), points: targets })
    }

    pub(crate) fn marker(&self, vm: &Vm, phase: &str) {
        if phase == self.start {
            self.active.set(true);
            for (id, count) in &self.points {
                count.set(0);
                self.event(vm, *id, "window_start", None);
            }
        } else if phase == self.end {
            for &(id, _) in &self.points {
                self.event(vm, id, "window_end", None);
            }
            self.active.set(false);
        }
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
        let holder = vm.string_ids("lighting_object").into_iter()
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
