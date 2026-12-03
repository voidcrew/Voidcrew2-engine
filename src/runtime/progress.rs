use super::state::{Frame, Val, Vm};
use serde_json::{Value, json};
use std::cell::Cell;
use std::time::{Duration, Instant};

/// Classify the handful of named VM lifecycle hooks once when loading the DMB.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum BootProc {
    #[default]
    Other,
    Genesis,
    MasterInit,
    InitSubsystem,
    ShipLoader,
    ModularMap,
    Reservation,
    Preload,
}

impl BootProc {
    pub(crate) fn from_path(path: &str) -> Self {
        match path {
            "/world/proc/Genesis" | "/world/Genesis" => Self::Genesis,
            "/datum/controller/master/Initialize" => Self::MasterInit,
            "/datum/controller/master/proc/init_subsystem" => Self::InitSubsystem,
            "/datum/controller/subsystem/shuttle/proc/create_ship_impl" => Self::ShipLoader,
            "/datum/controller/subsystem/mapping/proc/request_turf_block_reservation" => Self::Reservation,
            "/datum/map_template/proc/preload_size" => Self::Preload,
            path if path.starts_with("/obj/modular_map_root/")
                && (path.ends_with("/New") || path.ends_with("/load_map")) => Self::ModularMap,
            _ => Self::Other,
        }
    }

    pub(super) fn reports_ship(self) -> bool {
        matches!(self, Self::ShipLoader | Self::ModularMap | Self::Reservation | Self::Preload)
    }
}

pub(crate) struct BootProgress {
    started: Instant,
    next_sample: Cell<Instant>,
    next_census: Cell<Instant>,
    detailed: bool,
    max_rss: Option<u64>,
    deadline: Option<Duration>,
    pub(crate) skip_ship: bool,
}

impl BootProgress {
    pub(crate) fn from_args(args: &[String], started: Instant) -> Option<Self> {
        let number = |flag: &str| {
            args.iter().position(|arg| arg == flag).map(|i| {
                args.get(i + 1).and_then(|value| value.parse::<u64>().ok())
                    .filter(|&value| value > 0)
                    .unwrap_or_else(|| panic!("{flag} requires a positive integer"))
            })
        };
        let max_rss = number("--boot-max-rss-mib").map(|mib| mib.saturating_mul(1024 * 1024));
        let deadline = number("--boot-wall-limit").map(Duration::from_secs);
        let skip_ship = args.iter().any(|arg| arg == "--diagnose-skip-ship-loader");
        let detailed = args.iter().any(|arg| arg == "--boot-progress");
        (max_rss.is_some() || deadline.is_some() || skip_ship || detailed)
            .then(|| Self { started, next_sample: Cell::new(started), next_census: Cell::new(started),
                detailed, max_rss, deadline, skip_ship })
    }

    pub(crate) fn report(&self, phase: &str, force: bool, counters: impl FnOnce() -> Value) {
        if let Some(reason) = self.sample(phase, force, false, |_| counters()) {
            crate::exit_world(75, &format!("guard tripped: {reason}"));
        }
    }

    fn take_census(&self, now: Instant, phase: &str, tripped: bool, live_world: bool) -> bool {
        // Keep the memory and wall checks on live z allocation. Walking every
        // list and object during a player survey is reserved for a diagnostic
        // request or a tripped guard.
        if live_world && phase == "z_allocated" && !tripped && !self.detailed {
            return false;
        }
        let frequent = matches!(phase, "subsystem_init" | "tick" | "proc" | "bytecode");
        if !self.detailed && !tripped && frequent && now < self.next_census.get() {
            return false;
        }
        self.next_census.set(now + Duration::from_secs(15));
        true
    }

    /// Like `report`, but returns the guard that tripped instead of exiting.
    fn sample(&self, phase: &str, force: bool, live_world: bool, counters: impl FnOnce(bool) -> Value) -> Option<&'static str> {
        let now = Instant::now();
        if !force && now < self.next_sample.get() {
            return None;
        }
        let (rss, private, faults) = process_memory();
        let elapsed = now.duration_since(self.started);
        let reason = if self.max_rss.zip(rss).is_some_and(|(limit, rss)| rss >= limit) {
            Some("rss")
        } else if self.deadline.is_some_and(|limit| elapsed >= limit) {
            Some("wall deadline")
        } else {
            None
        };
        self.next_sample.set(now + Duration::from_secs(15));
        eprintln!("BOOT-PROGRESS {}", json!({
            "phase": phase, "wall_seconds": elapsed.as_secs_f64(), "rss_bytes": rss,
            "private_bytes": private, "page_faults": faults, "guard": reason,
            "vm": counters(self.take_census(now, phase, reason.is_some(), live_world)),
        }));
        reason
    }
}

impl Vm<'_> {
    /// The same unrounded blackbox tally used by the game's benchmark harness.
    /// Read it once at MC completion so a stock game image needs no benchmark DM.
    pub(crate) fn subsystem_init_total_ms(&self) -> Option<f64> {
        let subsystem = crate::engine::level::bridge::global(self, "SSblackbox")?;
        let entry = |list: Val, name: &str| {
            if list.tag != 0x28 { return None }
            self.string_ids(name).iter().find_map(|&id| self.lists().get(list.data, Val { tag: 0x06, data: id }))
        };
        let feedback = self.field_by_name(subsystem, "feedback_list")?;
        let tally = entry(feedback, "subsystem_initialize")?;
        let data = entry(self.field_by_name(tally, "json")?, "data")?;
        if data.tag != 0x28 { return None }
        let entries = self.lists().values_of(data.data);
        if entries.is_empty() || entries.iter().any(|(_, value)| value.tag != 0x2a) { return None }
        Some(entries.iter().map(|(_, value)| f64::from(value.as_f32())).sum())
    }

    pub(crate) fn boot_progress(&self, phase: &str, force: bool, pc: Option<usize>) {
        let Some(progress) = self.boot_progress else { return };
        let live_world = self.master_completed.get().is_some();
        if live_world && !force {
            return;
        }
        let tripped = progress.sample(phase, force, live_world, |census| {
            if !census && phase == "z_allocated" {
                let grid = self.world.grid.borrow();
                let (maxx, maxy, maxz) = grid.dimensions;
                return json!({
                    "tick": self.now.get(), "world_time": self.world.time.get(), "pc": pc,
                    "proc": self.proc_paths.get(self.exec.cur_proc.get()), "proc_calls": self.proc_calls.get(),
                    "grid": {"maxx": maxx, "maxy": maxy, "maxz": maxz, "cells": grid.turfs.len(), "positions": grid.positions.len()},
                    "object_slots": self.heap().arena_len(), "lists": self.world.dmlists.borrow().len(),
                    "full_census": false,
                });
            }
            if !census {
                return json!({ "tick": self.now.get(), "world_time": self.world.time.get(), "pc": pc,
                    "proc": self.proc_paths.get(self.exec.cur_proc.get()), "proc_calls": self.proc_calls.get() });
            }
            let heap = self.heap();
            let objects = heap.memory_sample(self.class_paths.len());
            let lists = self.world.dmlists.borrow();
            let assoc = self.world.assoc.borrow();
            let pending = self.pending.borrow();
            let grid = self.world.grid.borrow();
            let (maxx, maxy, maxz) = grid.dimensions;
            let plane = (maxx as usize).saturating_mul(maxy as usize).max(1);
            let turfs_by_z: Vec<_> = grid.turfs.chunks(plane)
                .map(|cells| cells.iter().filter(|&&id| id != u32::MAX).count()).collect();
            let (icons, decoded, resources) = self.icon_store.retained_bytes();
            json!({
                "tick": self.now.get(), "world_time": self.world.time.get(), "pc": pc,
                "proc": self.proc_paths.get(self.exec.cur_proc.get()),
                "chain": self.exec.call_stack.borrow().iter().rev().take(12).rev()
                    .filter_map(|&id| self.proc_paths.get(id)).collect::<Vec<_>>(),
                "proc_calls": self.proc_calls.get(),
                "grid": {"maxx": maxx, "maxy": maxy, "maxz": maxz,
                    "cells": grid.turfs.len(), "positions": grid.positions.len(), "turfs_by_z": turfs_by_z},
                "contents_index_entries": self.world.contents.borrow().entry_count(),
                "object_slots": heap.arena_len(),
                "live_objects": objects.known_class_objects,
                "object_fields": objects.fields,
                "lists": lists.len(), "list_elements": lists.iter().map(|v| v.len()).sum::<usize>(),
                "assoc_entries": assoc.iter().map(crate::runtime::Assoc::len).sum::<usize>(),
                "interned_string_bytes": self.world.intern.borrow().keys().map(String::len).sum::<usize>(),
                "dynamic_string_bytes": self.world.dyn_strings.borrow().iter().map(String::len).sum::<usize>(),
                "icons": icons, "decoded_icon_bytes": decoded, "dynamic_resource_bytes": resources,
                "pending_tasks": pending.len(), "pending_frames": pending.iter().map(|t| t.frames.len()).sum::<usize>(),
                "audit": self.boot_audit.as_ref().map(|audit| audit.borrow().retained()),
            })
        });
        if let Some(reason) = tripped {
            self.print_error_sites();
            crate::exit_world(75, &format!("guard tripped: {reason}"));
        }
    }

    pub(crate) fn report_boot_ship(&self, proc: usize, frame: &Frame, result: Option<Val>) {
        if self.boot_progress.is_none() {
            return;
        }
        let kind = self.procs.get(proc).map_or(BootProc::Other, |info| info.boot);
        if kind == BootProc::ModularMap {
            let path = &self.proc_paths[proc];
            let loc = frame.heap().allocated_get(frame.src.data, self.world.loc_id_spatial);
            eprintln!("BOOT-SHIP-MARKER {}", json!({
                "proc": path, "tick": self.now.get(), "id": frame.src.data,
                "stage": if result.is_some() { "return" } else { "entry" },
                "loc": loc.filter(|value| value.tag == 0x29).map(|value| value.data),
            }));
            return;
        }
        if kind == BootProc::Reservation {
            eprintln!("BOOT-SHIP-RESERVATION {}", json!({
                "tick": self.now.get(), "world_time": self.world.time.get(),
                "stage": if result.is_some() { "return" } else { "entry" },
                "width": frame.argument(0).as_f32(), "height": frame.argument(1).as_f32(),
                "result_object": result.filter(|value| value.tag == 0x29).map(|value| value.data),
            }));
            return;
        }
        if kind == BootProc::Preload {
            let path = self.render_val(&frame.argument(0));
            if path.starts_with("_maps/voidcrew/ships/") {
                let bounds = result.filter(|v| v.tag == 0x28).map(|v| {
                    frame.list_items(v.data).iter().map(Val::as_f32).collect::<Vec<_>>()
                });
                eprintln!("BOOT-SHIP-SIZE {}", json!({
                    "tick": self.now.get(), "path": path,
                    "stage": if result.is_some() { "return" } else { "entry" },
                    "file_bytes": std::fs::metadata(self.resolve_path(&path)).ok().map(|file| file.len()),
                    "bounds": bounds,
                }));
            }
            return;
        }
        if kind != BootProc::ShipLoader {
            return;
        }
        let heap = self.heap();
        let class_name = |value: Val| {
            let class = if value.tag == 0x29 {
                heap.allocated_class(value.data)
            } else if matches!(value.tag, 0x08..=0x0b | 0x20) {
                Some(value.data)
            } else {
                None
            };
            class.and_then(|id| self.class_paths.get(id as usize))
        };
        let field = |id: u32, field_id: u32| {
            heap.allocated_get(id, field_id).filter(|value| value.tag == 0x29)
        };
        let placement = result.filter(|value| value.tag == 0x29).and_then(|ship| {
            let shuttle_id = self.strings.iter().position(|name| name == "shuttle")? as u32;
            let port = field(ship.data, shuttle_id)?;
            let turf = field(port.data, self.world.loc_id_spatial)?;
            let area = field(turf.data, self.world.loc_id_spatial)?;
            let coords = self.world.grid.borrow().positions.get(&turf.data).copied()?;
            Some(json!({
                "coords": coords, "turf": class_name(turf), "area": class_name(area),
                "area_turfs": self.world.contents.borrow().get(area.data).len(),
            }))
        });
        let args: Vec<_> = (0..4).map(|index| {
            let value = frame.argument(index);
            json!({"tag": value.tag, "data": value.data, "class": class_name(value)})
        }).collect();
        eprintln!("BOOT-SHIP {}", json!({
            "tick": self.now.get(), "world_time": self.world.time.get(),
            "stage": if result.is_some() { "return" } else { "entry" },
            "args": args, "result_class": result.and_then(class_name), "placement": placement,
        }));
    }

    pub(crate) fn diagnose_skip_ship(&self, kind: BootProc) -> Option<Val> {
        if self.boot_progress.is_some_and(|p| p.skip_ship) && kind == BootProc::ShipLoader {
            self.boot_progress("comparison_skip_ship_loader", true, None);
            return Some(Val::null());
        }
        None
    }
}

#[cfg(windows)]
pub(crate) fn process_memory() -> (Option<u64>, Option<u64>, Option<u64>) {
    #[repr(C)]
    struct Counters {
        size: u32,
        faults: u32,
        peak_working_set: usize,
        working_set: usize,
        peak_paged_pool: usize,
        paged_pool: usize,
        peak_nonpaged_pool: usize,
        nonpaged_pool: usize,
        pagefile: usize,
        peak_pagefile: usize,
        private: usize,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn K32GetProcessMemoryInfo(process: isize, counters: *mut Counters, size: u32) -> i32;
    }
    let mut counters: Counters = unsafe { std::mem::zeroed() };
    counters.size = std::mem::size_of::<Counters>() as u32;
    // The process pseudo-handle and struct are valid for the duration of this call.
    if unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.size) } != 0 {
        return (Some(counters.working_set as u64), Some(counters.private as u64), Some(counters.faults.into()));
    }
    (None, None, None)
}

#[cfg(not(windows))]
pub(crate) fn process_memory() -> (Option<u64>, Option<u64>, Option<u64>) {
    let rss = std::fs::read_to_string("/proc/self/status").ok().and_then(|status| {
        status.lines().find_map(|line| {
            line.strip_prefix("VmRSS:")?.split_whitespace().next()?.parse::<u64>().ok()
        })
    });
    (rss.map(|kib| kib * 1024), None, None)
}

#[cfg(test)]
#[test]
fn guard_checks_keep_full_censuses_on_deadlines_and_milestones() {
    let start = Instant::now();
    let guard = BootProgress::from_args(&["--boot-wall-limit".into(), "60".into()], start).unwrap();
    assert!(guard.take_census(start, "tick", false, false));
    assert!(!guard.take_census(start, "subsystem_init", false, false));
    assert!(guard.take_census(start + Duration::from_secs(15), "tick", false, false));
    assert!(guard.take_census(start + Duration::from_secs(16), "proc", true, false));
    assert!(guard.take_census(start + Duration::from_secs(17), "master_ready", false, false));
    assert!(guard.take_census(start, "z_allocated", false, false));
    assert!(!guard.take_census(start, "z_allocated", false, true));
    assert!(guard.take_census(start, "z_allocated", true, true));
    let explicit = BootProgress::from_args(&["--boot-progress".into()], start).unwrap();
    assert!(explicit.take_census(start, "tick", false, false));
    assert!(explicit.take_census(start, "subsystem_init", false, false));
    assert!(explicit.take_census(start, "z_allocated", false, true));
}

#[test]
fn live_z_growth_respects_guard_and_diagnostic_modes() {
    let start = Instant::now();
    let guard = BootProgress::from_args(&["--boot-max-rss-mib".into(), "1048576".into()], start).unwrap();
    let observed = Cell::new(true);
    let capture = |census| { observed.set(census); Value::Null };
    assert_eq!(guard.sample("z_allocated", true, true, capture), None);
    assert!(!observed.get());
    assert_eq!(guard.sample("z_allocated", true, false, capture), None);
    assert!(observed.get());
    let explicit = BootProgress::from_args(&["--boot-progress".into()], start).unwrap();
    assert_eq!(explicit.sample("z_allocated", true, true, capture), None);
    assert!(observed.get());
    let expired = BootProgress::from_args(&["--boot-wall-limit".into(), "1".into()], start - Duration::from_secs(2)).unwrap();
    assert_eq!(expired.sample("z_allocated", true, true, capture), Some("wall deadline"));
    assert!(observed.get());
}
