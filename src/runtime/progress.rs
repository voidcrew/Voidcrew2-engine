use super::state::{Frame, Val, Vm, object_field, object_field_from};
use serde_json::{Value, json};
use std::cell::Cell;
use std::time::{Duration, Instant};

pub(crate) struct BootProgress {
    started: Instant,
    next_sample: Cell<Instant>,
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
        (max_rss.is_some() || deadline.is_some() || skip_ship || args.iter().any(|arg| arg == "--boot-progress"))
            .then(|| Self { started, next_sample: Cell::new(started), max_rss, deadline, skip_ship })
    }

    pub(crate) fn report(&self, phase: &str, force: bool, counters: impl FnOnce() -> Value) {
        if let Some(reason) = self.sample(phase, force, counters) {
            let _ = reason;
            std::process::exit(75);
        }
    }

    /// Like `report`, but returns the guard that tripped instead of exiting.
    pub(crate) fn sample(&self, phase: &str, force: bool, counters: impl FnOnce() -> Value) -> Option<&'static str> {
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
            "vm": counters(),
        }));
        reason
    }
}

impl Vm<'_> {
    pub(crate) fn boot_progress(&self, phase: &str, force: bool, pc: Option<usize>) {
        let Some(progress) = self.boot_progress else { return };
        if self.master_completed.get().is_some() && !force {
            return;
        }
        let tripped = progress.sample(phase, force, || {
            let objects = self.objects.borrow();
            let lists = self.dmlists.borrow();
            let assoc = self.assoc.borrow();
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
                "contents_index_entries": self.contents.borrow().entry_count(),
                "object_slots": objects.len(),
                "live_objects": objects.iter().filter(|o| (o.class_id as usize) < self.class_paths.len()).count(),
                "object_fields": objects.iter().map(|o| o.fields.len()).sum::<usize>(),
                "lists": lists.len(), "list_elements": lists.iter().map(Vec::len).sum::<usize>(),
                "assoc_entries": assoc.iter().map(crate::runtime::Assoc::len).sum::<usize>(),
                "interned_string_bytes": self.intern.borrow().keys().map(String::len).sum::<usize>(),
                "dynamic_string_bytes": self.dyn_strings.borrow().iter().map(String::len).sum::<usize>(),
                "icons": icons, "decoded_icon_bytes": decoded, "dynamic_resource_bytes": resources,
                "pending_tasks": pending.len(), "pending_frames": pending.iter().map(|t| t.frames.len()).sum::<usize>(),
                "audit": self.boot_audit.as_ref().map(|audit| audit.borrow().retained()),
            })
        });
        if tripped.is_some() {
            self.print_error_sites();
            std::process::exit(75);
        }
    }

    fn is_ship_loader(&self, proc: usize) -> bool {
        self.proc_paths.get(proc).is_some_and(|path| {
            path == "/datum/controller/subsystem/shuttle/proc/create_ship_impl"
        })
    }

    pub(crate) fn report_boot_ship(&self, proc: usize, frame: &Frame, result: Option<Val>) {
        if self.boot_progress.is_none() {
            return;
        }
        if let Some(path) = self.proc_paths.get(proc).filter(|path| {
            path.starts_with("/obj/modular_map_root/") &&
                (path.ends_with("/New") || path.ends_with("/load_map"))
        }) {
            let loc = self.objects.borrow().get(frame.src.data as usize)
                .and_then(|obj| object_field(frame, obj, self.loc_id_spatial));
            eprintln!("BOOT-SHIP-MARKER {}", json!({
                "proc": path, "tick": self.now.get(), "id": frame.src.data,
                "stage": if result.is_some() { "return" } else { "entry" },
                "loc": loc.filter(|value| value.tag == 0x29).map(|value| value.data),
            }));
            return;
        }
        if self.proc_paths.get(proc).is_some_and(|path| {
            path == "/datum/controller/subsystem/mapping/proc/request_turf_block_reservation"
        }) {
            eprintln!("BOOT-SHIP-RESERVATION {}", json!({
                "tick": self.now.get(), "world_time": self.world.time.get(),
                "stage": if result.is_some() { "return" } else { "entry" },
                "width": frame.argument(0).as_f32(), "height": frame.argument(1).as_f32(),
                "result_object": result.filter(|value| value.tag == 0x29).map(|value| value.data),
            }));
            return;
        }
        if self.proc_paths.get(proc).is_some_and(|path| path == "/datum/map_template/proc/preload_size") {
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
        if !self.is_ship_loader(proc) {
            return;
        }
        let objects = self.objects.borrow();
        let class_name = |value: Val| {
            let class = if value.tag == 0x29 {
                objects.get(value.data as usize).map(|object| object.class_id)
            } else if matches!(value.tag, 0x08..=0x0b | 0x20) {
                Some(value.data)
            } else {
                None
            };
            class.and_then(|id| self.class_paths.get(id as usize))
        };
        let field = |id: u32, field_id: u32| {
            object_field_from(
                objects.get(id as usize)?,
                field_id,
                &self.class_defaults,
                self.class_tags_rc.as_slice(),
            )
            .filter(|value| value.tag == 0x29)
        };
        let placement = result.filter(|value| value.tag == 0x29).and_then(|ship| {
            let shuttle_id = self.strings.iter().position(|name| name == "shuttle")? as u32;
            let port = field(ship.data, shuttle_id)?;
            let turf = field(port.data, self.loc_id_spatial)?;
            let area = field(turf.data, self.loc_id_spatial)?;
            let coords = self.world.grid.borrow().positions.get(&turf.data).copied()?;
            Some(json!({
                "coords": coords, "turf": class_name(turf), "area": class_name(area),
                "area_turfs": self.contents.borrow().get(area.data).len(),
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

    pub(crate) fn diagnose_skip_ship(&self, proc: usize) -> Option<Val> {
        if self.boot_progress.is_some_and(|p| p.skip_ship) && self.is_ship_loader(proc) {
            self.boot_progress("comparison_skip_ship_loader", true, None);
            return Some(Val::null());
        }
        None
    }
}

#[cfg(windows)]
pub(super) fn process_memory() -> (Option<u64>, Option<u64>, Option<u64>) {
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
pub(super) fn process_memory() -> (Option<u64>, Option<u64>, Option<u64>) {
    let rss = std::fs::read_to_string("/proc/self/status").ok().and_then(|status| {
        status.lines().find_map(|line| {
            line.strip_prefix("VmRSS:")?.split_whitespace().next()?.parse::<u64>().ok()
        })
    });
    (rss.map(|kib| kib * 1024), None, None)
}
