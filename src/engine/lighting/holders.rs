//! A plan is private to one live packed turf generation. The immutable mask is
//! already published on the turf. No DM callback runs between checking the
//! serial, allocating the two real datums and attaching the holder.
use super::holder_appearance::{Installed, Template};
use super::*;
use crate::engine::bridge::{self as api, BridgeCx, BridgeOut, BridgeResult};
use crate::engine::level::bridge::global;
use crate::engine::tiles::{is_tile, tile_id, tile_slot, tile_xyz};
use crate::runtime::{MapMutation, Val};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Planned {
    birth: u32,
    class: u32,
    mask: Installed,
    template: Arc<Template>,
}

/// Compact 16x16 page for freshly installed dark lighting receivers sharing
/// one holder class and dark mask template. Promoted to `custom` only if
/// repainted to a lit/non-dark mask or mixed with another template on the chunk.
struct DarkPage {
    present: [u64; 4],
    count: u16,
    class: u32,
    template: Arc<Template>,
    births: Box<[u32; 256]>,
}

#[derive(Default)]
pub(super) struct Holders {
    dark_pages: HashMap<(u16, u16), DarkPage>,
    dark_count: usize,
    custom: HashMap<u32, Planned>,
    // Gen stamps, never references. The turf's ordinary field owns the datum.
    observed: BTreeMap<u32, u32>,
    reviewed: Option<(u32, bool)>,
    pub(super) paint: std::sync::OnceLock<super::holder_appearance::PaintFields>,
    holder_fields: Vec<u32>,
    accepted: usize,
    legacy_installed: usize,
    materialized: usize,
    dropped: usize,
    replaced: usize,
    disabled: usize,
    unsupported_class: usize,
    unsupported_template: usize,
    callers: BTreeMap<usize, usize>,
    plan_time: Duration,
    caller_time: BTreeMap<usize, Duration>,
}

pub(crate) fn available(vm: &Vm) -> bool {
    vm.world.tiles.is_some()
        && std::env::var("RUSTYOND_RENDERER_OWNED_HOLDERS").as_deref() != Ok("0")
}

fn chunk_rect_mask(x0: usize, y0: usize, x1: usize, y1: usize) -> [u64; 4] {
    let mut mask = [0u64; 4];
    if x0 >= x1 || y0 >= y1 {
        return mask;
    }
    let row = ((1u64 << (x1 - x0)) - 1) << x0;
    for dy in y0..y1 {
        mask[dy / 4] |= row << ((dy % 4) * 16);
    }
    mask
}

impl Holders {
    fn review(&mut self, vm: &Vm, class: u32) -> bool {
        if self.reviewed.is_none_or(|(c, _)| c != class) {
            self.reviewed = Some((class, super::holder_schema::reviewed(vm, class)));
            self.holder_fields = vm.string_ids(super::names::HOLDER);
        }
        self.reviewed == Some((class, true))
    }
    pub(super) fn reviewed_class(&self) -> Option<u32> {
        self.reviewed.and_then(|(class, valid)| valid.then_some(class))
    }

    pub(super) fn planned_len(&self) -> usize {
        self.dark_count + self.custom.len()
    }

    pub(super) fn is_planned(&self, id: u32) -> bool {
        if self.custom.contains_key(&id) {
            return true;
        }
        if self.dark_pages.is_empty() {
            return false;
        }
        let (_, _, z) = tile_xyz(id);
        let (chunk, idx) = tile_slot(id);
        self.dark_pages
            .get(&(z, chunk))
            .is_some_and(|p| p.present[idx / 64] & (1u64 << (idx % 64)) != 0)
    }

    fn get_planned(&self, id: u32) -> Option<(u32, u32, Installed, Arc<Template>)> {
        if let Some(p) = self.custom.get(&id) {
            return Some((p.birth, p.class, p.mask, p.template.clone()));
        }
        if self.dark_pages.is_empty() {
            return None;
        }
        let (_, _, z) = tile_xyz(id);
        let (chunk, idx) = tile_slot(id);
        let p = self.dark_pages.get(&(z, chunk))?;
        if p.present[idx / 64] & (1u64 << (idx % 64)) == 0 {
            return None;
        }
        Some((
            p.births[idx],
            p.class,
            Installed::dark_from_template(&p.template),
            p.template.clone(),
        ))
    }

    fn remove_planned(&mut self, id: u32) -> Option<Planned> {
        if let Some(p) = self.custom.remove(&id) {
            return Some(p);
        }
        if self.dark_pages.is_empty() {
            return None;
        }
        let (_, _, z) = tile_xyz(id);
        let (chunk, idx) = tile_slot(id);
        let key = (z, chunk);
        let (birth, class, template, empty) = {
            let p = self.dark_pages.get_mut(&key)?;
            let word = &mut p.present[idx / 64];
            let bit = 1u64 << (idx % 64);
            if *word & bit == 0 {
                return None;
            }
            *word &= !bit;
            p.count -= 1;
            self.dark_count -= 1;
            (p.births[idx], p.class, p.template.clone(), p.count == 0)
        };
        if empty {
            self.dark_pages.remove(&key);
        }
        Some(Planned {
            birth,
            class,
            mask: Installed::dark_from_template(&template),
            template,
        })
    }

    fn insert_planned(&mut self, id: u32, birth: u32, class: u32, mask: Installed, template: &Arc<Template>) {
        self.remove_planned(id);
        if mask.is_dark(template) {
            let (_, _, z) = tile_xyz(id);
            let (chunk, idx) = tile_slot(id);
            let key = (z, chunk);
            match self.dark_pages.get_mut(&key) {
                Some(page) if page.class == class && page.template.same_dark(template) => {
                    page.present[idx / 64] |= 1u64 << (idx % 64);
                    page.births[idx] = birth;
                    page.count += 1;
                    self.dark_count += 1;
                    return;
                }
                None => {
                    let mut present = [0u64; 4];
                    present[idx / 64] = 1u64 << (idx % 64);
                    let mut births = Box::new([0u32; 256]);
                    births[idx] = birth;
                    self.dark_pages.insert(
                        key,
                        DarkPage {
                            present,
                            count: 1,
                            class,
                            template: template.clone(),
                            births,
                        },
                    );
                    self.dark_count += 1;
                    return;
                }
                Some(_) => {}
            }
        }
        self.custom.insert(
            id,
            Planned {
                birth,
                class,
                mask,
                template: template.clone(),
            },
        );
    }

    fn insert_dark_batch(&mut self, z: u16, class: u32, template: &Arc<Template>, entries: &[(u32, u32)]) {
        let mut cur_chunk = u16::MAX;
        let mut cur_page: Option<DarkPage> = None;
        for &(id, birth) in entries {
            let (chunk, idx) = tile_slot(id);
            if chunk != cur_chunk {
                if let Some(p) = cur_page.take() {
                    self.dark_pages.insert((z, cur_chunk), p);
                }
                cur_chunk = chunk;
                match self.dark_pages.remove(&(z, chunk)) {
                    Some(p) if p.class == class && p.template.same_dark(template) => {
                        cur_page = Some(p);
                    }
                    Some(other) => {
                        self.dark_pages.insert((z, chunk), other);
                        cur_page = None;
                    }
                    None => {
                        cur_page = Some(DarkPage {
                            present: [0; 4],
                            count: 0,
                            class,
                            template: template.clone(),
                            births: Box::new([0; 256]),
                        });
                    }
                }
            }
            if let Some(page) = cur_page.as_mut() {
                let word = &mut page.present[idx / 64];
                let bit = 1u64 << (idx % 64);
                if *word & bit == 0 {
                    *word |= bit;
                    page.count += 1;
                    self.dark_count += 1;
                }
                page.births[idx] = birth;
            } else {
                self.custom.insert(
                    id,
                    Planned {
                        birth,
                        class,
                        mask: Installed::dark_from_template(template),
                        template: template.clone(),
                    },
                );
            }
        }
        if let Some(p) = cur_page {
            self.dark_pages.insert((z, cur_chunk), p);
        }
    }

    fn holder(&self, vm: &Vm, id: u32) -> Val {
        self.holder_fields
            .iter()
            .find_map(|&field| vm.heap().get(id, field).filter(|v| v.tag != 0))
            .unwrap_or_else(Val::null)
    }

    pub(super) fn forget_replaced(&mut self, turf: u32) -> bool {
        self.observed.remove(&turf);
        let removed = self.remove_planned(turf).is_some();
        self.replaced += usize::from(removed);
        removed
    }

    pub(super) fn resize(&mut self, dims: Coords) {
        let inside = |id| {
            let (x, y, z) = tile_xyz(id);
            i32::from(x) <= dims.0 && i32::from(y) <= dims.1 && i32::from(z) <= dims.2
        };
        let old = self.planned_len();
        self.custom.retain(|&id, _| inside(id));
        if !self.dark_pages.is_empty() {
            let mut dark_count = self.dark_count;
            self.dark_pages.retain(|&(z, chunk), page| {
                let cx = i32::from(chunk % 64);
                let cy = i32::from(chunk / 64);
                if i32::from(z) > dims.2 || cx * 16 + 1 > dims.0 || cy * 16 + 1 > dims.1 {
                    dark_count -= usize::from(page.count);
                    return false;
                }
                if cx * 16 + 16 <= dims.0 && cy * 16 + 16 <= dims.1 {
                    return true;
                }
                let kx = (dims.0 - cx * 16).clamp(0, 16) as usize;
                let ky = (dims.1 - cy * 16).clamp(0, 16) as usize;
                let keep = chunk_rect_mask(0, 0, kx, ky);
                let mut kept = 0u16;
                for w in 0..4 {
                    page.present[w] &= keep[w];
                    kept += page.present[w].count_ones() as u16;
                }
                dark_count -= usize::from(page.count - kept);
                page.count = kept;
                kept != 0
            });
            self.dark_count = dark_count;
        }
        self.observed.retain(|&id, _| inside(id));
        self.replaced += old - self.planned_len();
    }

    pub(super) fn release(&mut self, r: Rect) {
        if self.planned_len() == 0 && self.observed.is_empty() {
            return;
        }
        let area = usize::from(r.w) * usize::from(r.h);
        if !self.dark_pages.is_empty() {
            let (left, bottom) = (r.x - 1, r.y - 1);
            let (right, top) = (left + r.w, bottom + r.h);
            let (cx0, cx1) = (left / 16, right.div_ceil(16));
            let (cy0, cy1) = (bottom / 16, top.div_ceil(16));
            for cy in cy0..cy1 {
                let y0 = usize::from(bottom.saturating_sub(cy * 16));
                let y1 = usize::from((top - cy * 16).min(16));
                for cx in cx0..cx1 {
                    let x0 = usize::from(left.saturating_sub(cx * 16));
                    let x1 = usize::from((right - cx * 16).min(16));
                    let key = (r.z, cy * 64 + cx);
                    if x0 == 0 && x1 == 16 && y0 == 0 && y1 == 16 {
                        if let Some(page) = self.dark_pages.remove(&key) {
                            let c = usize::from(page.count);
                            self.dark_count -= c;
                            self.dropped += c;
                        }
                    } else if let Some(page) = self.dark_pages.get_mut(&key) {
                        let clear = chunk_rect_mask(x0, y0, x1, y1);
                        let mut removed = 0u16;
                        for w in 0..4 {
                            let hit = page.present[w] & clear[w];
                            removed += hit.count_ones() as u16;
                            page.present[w] &= !clear[w];
                        }
                        if removed != 0 {
                            page.count -= removed;
                            self.dark_count -= usize::from(removed);
                            self.dropped += usize::from(removed);
                            if page.count == 0 {
                                self.dark_pages.remove(&key);
                            }
                        }
                    }
                }
            }
        }
        if !self.custom.is_empty() {
            if self.custom.len() < area {
                let before = self.custom.len();
                self.custom.retain(|&id, _| !r.contains(id));
                self.dropped += before - self.custom.len();
            } else {
                for id in r.ids() {
                    self.dropped += usize::from(self.custom.remove(&id).is_some());
                }
            }
        }
        if !self.observed.is_empty() {
            if self.observed.len() < area {
                self.observed.retain(|&id, _| !r.contains(id));
            } else {
                for id in r.ids() {
                    self.observed.remove(&id);
                }
            }
        }
    }
}

pub(crate) fn materialize_holder(vm: &Vm, id: u32) {
    let Some(reg) = vm.world.lighting.get() else {
        return;
    };
    let planned = reg
        .borrow()
        .holders
        .get_planned(id)
        .map(|(birth, class, mask, _)| (birth, class, mask));
    let Some((birth, class, mask)) = planned else {
        return;
    };
    if vm.heap().created_seq(id) != birth {
        reg.borrow_mut().holders.forget_replaced(id);
        return;
    }
    // These are heap operations only. Leaving the plan in place until both
    // allocations have succeeded keeps the renderer responsible on failure.
    let start = Instant::now();
    let mutable = mask.materialize_mask(vm, id);
    vm.allocate_lighting_holder(class, id, mutable);
    let holders = &mut reg.borrow_mut().holders;
    holders.remove_planned(id);
    holders.observed.insert(id, birth);
    holders.materialized += 1;
    let proc = vm.exec.current_proc();
    *holders.callers.entry(proc).or_default() += 1;
    *holders.caller_time.entry(proc).or_default() += start.elapsed();
}

/// Releases on older band APIs also honor a holder observed after the game's
/// last teardown check. A user write detaching the real datum releases the tile.
pub(crate) fn release_obligations(vm: &Vm, rect: Rect) -> Vec<u32> {
    let Some(reg) = vm.world.lighting.get() else {
        return vec![];
    };
    let lights = reg.borrow();
    let h = &lights.holders;
    if h.observed.is_empty() {
        return vec![];
    }
    let mut ids = Vec::new();
    for y in rect.y..rect.y + rect.h {
        let first = tile_id(rect.x, y, rect.z);
        for (&id, &birth) in h.observed.range(first..=first + u32::from(rect.w - 1)) {
            if birth == vm.heap().created_seq(id) && h.holder(vm, id).truthy() {
                ids.push(id);
            }
        }
    }
    ids
}

pub(super) fn plan(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let acknowledge_dark = a.get(7).is_some_and(Val::truthy);
    let r = crate::engine::level::bridge::rect(cx, a)?;
    let class = api::arg_class(cx, a, 5)?;
    plan_ids(
        cx,
        r.z,
        class,
        a.get(6).copied(),
        acknowledge_dark,
        usize::from(r.w) * usize::from(r.h),
        r.ids(),
    )
}

/// A tile inside `r` only needs neighbor wake-up callbacks when an adjacent tile
/// exists outside `r`. Physical world edges (`1` / `max_x` / `max_y`) have no
/// exterior neighbors, so whole-level planets need no border fallback holders.
fn is_light_interior(r: Rect, x: u16, y: u16, z: u16, max_x: u16, max_y: u16) -> bool {
    let high_x = r.x + r.w - 1;
    let high_y = r.y + r.h - 1;
    z == r.z
        && x >= r.x
        && y >= r.y
        && x <= high_x
        && y <= high_y
        && (r.x == 1 || x > r.x)
        && (high_x == max_x || x < high_x)
        && (r.y == 1 || y > r.y)
        && (high_y == max_y || y < high_y)
}

/// A cursor batch can cross many cave runs. Validate the complete live batch before
/// installing any mask. An internal border, custom policy, or special turf keeps
/// the original DM runs and their callback order for the entire batch.
pub(super) fn terrain_batch(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let vm = cx.vm;
    let r = crate::engine::level::bridge::rect(cx, a)?;
    let class = api::arg_class(cx, a, 5)?;
    let batch = api::list_items(cx, a[7])?;
    if batch.len() > 255 || a[8].tag != 0x28 {
        return Err("invalid terrain batch".into());
    }
    let fallback = || Ok(BridgeOut::Value(Val::null()));
    let Some(tiles) = vm.world.tiles.as_deref() else {
        return fallback();
    };
    let (max_x, max_y, _) = tiles.dims();
    let mut methods = HashMap::new();
    let mut area_modes = HashMap::new();
    let mut ids = Vec::with_capacity(batch.len());
    for tile in batch {
        if tile.tag != 0x29 || !crate::engine::tiles::is_tile(tile.data) {
            return fallback();
        }
        let id = tile.data;
        let (x, y, z) = tile_xyz(id);
        if !is_light_interior(r, x, y, z, max_x, max_y) {
            return fallback();
        }
        let Some(owner) = tiles.area_of(id) else {
            return fallback();
        };
        let Some(kind) = tiles.class_of(id) else {
            return fallback();
        };
        if !*methods.entry(kind).or_insert_with(|| {
            [
                "rd_wants_light_receiver",
                "skips_lighting_object",
                "rd_dirty_overlay_cell",
            ]
            .iter()
            .into_iter()
            .find(|name| {
                !vm.class_method(kind as usize, name).is_some_and(|i| {
                    vm.proc_paths[i] == format!("/turf/proc/{name}")
                        && vm.previous_proc[i].is_none()
                })
            })
            .map(|name| {
                crate::engine::report::fallback(vm, "lighting.terrain_batch", u64::from(kind), || {
                    format!("{} overrides {name}", vm.class_paths[kind as usize])
                });
            })
            .is_none()
        }) {
            return fallback();
        }
        let area = Val::object(owner);
        let (static_light, ambient, wash) = *area_modes.entry(owner).or_insert_with(|| {
            let flag = |s| vm.field_by_name(area, s).is_some_and(|v| vm.truthy(&v));
            (
                flag("static_lighting"),
                flag("ambient_lighting"),
                flag("base_lighting_alpha"),
            )
        });
        let field = |s| vm.field_by_name(tile, s).unwrap_or_else(Val::null);
        if !vm.lists().get(a[8].data, area).is_some_and(|v| v.truthy())
            || field("flags_1").as_f32() as u32 & 32 == 0
            || field("space_lit").truthy()
            || field("rd_explicit_light_links").truthy()
            || field("turf_flags").as_f32() as u32 & 4 != 0
            || field("_status_traits").truthy()
        {
            return fallback();
        }
        let range = field("light_range");
        if !static_light && (!ambient || (wash && (!range.truthy() || range == a[9]))) {
            return fallback();
        }
        ids.push(id);
    }
    if a[10].truthy() {
        return plan_ids(cx, r.z, class, Some(a[6]), true, ids.len(), ids.into_iter());
    }
    // The legacy renderer uses real holders immediately. Its committed-interior
    // constructor has no neighboring callbacks until a corner exists. Keep those
    // and any externally observed underlays on the ordinary DM constructor.
    if !bridge::registry(cx).borrow_mut().holders.review(vm, class) {
        return fallback();
    }
    let Some(template) = Template::from_mask(vm, cx.frame, a[6]) else {
        return fallback();
    };
    let mut rejected = Vec::new();
    let mut legacy_installed = 0;
    for id in ids {
        let tile = Val::object(id);
        if ["lighting_corner_NE", "lighting_corner_SE", "lighting_corner_SW", "lighting_corner_NW", super::names::HOLDER]
            .iter().any(|s| vm.field_by_name(tile, s).is_some_and(|v| v.truthy()))
            || vm.world.ref_counts.borrow().vars_memo(id).is_some()
        {
            rejected.push(tile);
            continue;
        }
        let Some((installed, changed)) = Installed::install(vm, id, &template) else {
            rejected.push(tile);
            continue;
        };
        let mask = installed.materialize_mask(vm, id);
        vm.allocate_lighting_holder(class, id, mask);
        legacy_installed += 1;
        if changed { luminosity_changed(vm, id); }
    }
    bridge::registry(cx).borrow_mut().holders.legacy_installed += legacy_installed;
    Ok(BridgeOut::Value(api::make_assoc(cx, &[
        ("legacy_installed", Val::num(legacy_installed as f32)),
        ("visibility_changed", api::make_list(cx, &[])),
        ("rejected", api::make_list(cx, &rejected)),
    ])))
}

enum WatcherCells {
    None,
    Cells(HashSet<u32>),
    All,
}

fn scan_overlay_watchers(vm: &Vm, watchers: Val, z: u16, all: &mut bool, cells: &mut HashSet<u32>) {
    if !watchers.truthy() {
        return;
    }
    let lists = vm.lists();
    if watchers.tag != 0x28 || !lists.is_live(watchers.data) {
        *all = true;
        return;
    }
    if lists.is_alist(watchers.data) {
        let ok = lists.all_entries(watchers.data, |v| {
            if !v.truthy() {
                true
            } else if v.tag == 0x29 && is_tile(v.data) {
                if tile_xyz(v.data).2 == z {
                    cells.insert(v.data);
                }
                true
            } else {
                false
            }
        });
        if !ok {
            *all = true;
        }
    } else {
        lists.with_positions(watchers.data, |items| {
            for &v in items {
                if !v.truthy() {
                    continue;
                }
                if v.tag == 0x29 && is_tile(v.data) {
                    if tile_xyz(v.data).2 == z {
                        cells.insert(v.data);
                    }
                } else {
                    *all = true;
                    break;
                }
            }
        });
    }
}

fn collect_overlay_watchers(vm: &Vm, z: u16) -> WatcherCells {
    let mut cells = HashSet::new();
    let mut all = false;
    if let Some(ss) = global(vm, "SSlighting")
        && let Some(w) = vm.field_by_name(ss, "rd_overlay_watchers")
    {
        scan_overlay_watchers(vm, w, z, &mut all, &mut cells);
    }
    if !all
        && let Some(w) = global(vm, "rd_overlay_watchers")
    {
        scan_overlay_watchers(vm, w, z, &mut all, &mut cells);
    }
    if all {
        WatcherCells::All
    } else if cells.is_empty() {
        WatcherCells::None
    } else {
        WatcherCells::Cells(cells)
    }
}

#[derive(Clone, Copy)]
struct CleanTileMeta {
    flags_ok: bool,
    wants_bypass: bool,
    underlays_ok: bool,
    light_range: Val,
    default_lum: Option<Val>,
}

fn field_ids(vm: &Vm, name: &str) -> Vec<u32> {
    let ids = vm.string_ids(name);
    if ids.is_empty() {
        vec![vm.alloc_name(name)]
    } else {
        ids
    }
}

#[inline]
fn get_field_ids(vm: &Vm, id: u32, ids: &[u32]) -> Val {
    ids.iter()
        .find_map(|&f| vm.heap().get(id, f))
        .unwrap_or_else(Val::null)
}

/// Bulk-install renderer-owned dark receivers directly from a committed planet
/// job's lighting cursor in bounded time slices.
/// Args: `(job, depth, z, x, y, w, h, holder_class, mask, areas, bleed_range[, budget_us])`
pub(super) fn install_level(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let start = Instant::now();
    let vm = cx.vm;
    let handle = crate::engine::planet::bridge::job(cx, a[0])?;
    let depth_1 = api::arg_int(cx, a, 1)?;
    if depth_1 < 1 {
        return Err("depth must be positive".into());
    }
    let depth_index = (depth_1 - 1) as usize;
    let r = crate::engine::level::bridge::rect(cx, &a[2..7])?;
    let class = api::arg_class(cx, a, 7)?;
    let mask = a[8];
    let areas = a[9];
    let bleed_range = a[10];
    if areas.tag != 0x28 || !vm.lists().is_live(areas.data) {
        return Err("areas must be a live list".into());
    }
    let budget_us = if a.get(11).is_some() {
        u64::try_from(api::arg_int(cx, a, 11)?).map_err(|_| "negative budget")?
    } else {
        2000
    };
    let budget = (budget_us > 0).then(|| Duration::from_micros(budget_us));
    let fallback_null = || Ok(BridgeOut::Value(Val::null()));
    if !available(vm) {
        return fallback_null();
    }
    let Some(tiles) = vm.world.tiles.as_deref() else {
        return fallback_null();
    };
    let reg = bridge::registry(cx);
    let template = {
        let mut lights = reg.borrow_mut();
        if !lights.holders.review(vm, class) {
            return fallback_null();
        }
        let Some(t) = Template::from_mask(vm, cx.frame, mask) else {
            return fallback_null();
        };
        Arc::new(t)
    };
    let (under_field, lum_field, _dark_app, dark_list) = template.dark_fields();
    let (max_x, max_y, _) = tiles.dims();

    let f_flags_1 = field_ids(vm, "flags_1");
    let f_space_lit = field_ids(vm, "space_lit");
    let f_explicit_links = field_ids(vm, "rd_explicit_light_links");
    let f_turf_flags = field_ids(vm, "turf_flags");
    let f_status_traits = field_ids(vm, "_status_traits");
    let f_light_range = field_ids(vm, "light_range");
    let f_holder = field_ids(vm, super::names::HOLDER);

    let mut watcher_cells = collect_overlay_watchers(vm, r.z);
    let mut methods: HashMap<u32, bool> = HashMap::new();
    let mut area_modes: HashMap<u32, (bool, bool, bool, bool, bool)> = HashMap::new();
    let mut clean_meta: HashMap<(u32, u16), CleanTileMeta> = HashMap::new();

    let mut raw_ids = Vec::with_capacity(1024);
    let mut meta_rows = Vec::with_capacity(1024);
    let mut accepted_tiles: Vec<(u32, bool, bool)> = Vec::with_capacity(1024);
    let mut accepted_births: Vec<(u32, u32)> = Vec::with_capacity(1024);
    let mut accepted_coords: Vec<Coords> = Vec::with_capacity(1024);
    let mut visibility: Vec<Val> = Vec::new();
    let mut fallback_interior: Vec<Val> = Vec::new();
    let mut fallback_border: Vec<Val> = Vec::new();
    let mut total_accepted = 0usize;
    let mut total_processed = 0usize;
    let mut done = false;
    let mut chunks_run = 0usize;

    let mut slice_min_x = u16::MAX;
    let mut slice_min_y = u16::MAX;
    let mut slice_max_x = 0u16;
    let mut slice_max_y = 0u16;

    loop {
        if chunks_run > 0 && budget.is_some_and(|lim| start.elapsed() >= lim) {
            break;
        }
        let (advanced, next_cursor, reached_end) =
            crate::engine::planet::bridge::v2::peek_lighting_batch(cx, handle, depth_index, 1024, &mut raw_ids)?;
        chunks_run += 1;
        total_processed += advanced;
        done = reached_end;
        if advanced == 0 {
            break;
        }

        tiles.lighting_tile_meta(r.z, &raw_ids, &mut meta_rows);
        accepted_tiles.clear();
        accepted_births.clear();
        accepted_coords.clear();

        {
            let lights = reg.borrow();
            let topo_empty = lights.topology.tiles.is_empty();
            let counts = vm.world.ref_counts.borrow();
            for &(id, kind, owner, image_id, has_sparse) in &meta_rows {
                let (x, y, z) = tile_xyz(id);
                let p = (i32::from(x), i32::from(y), i32::from(z));
                if lights.receivers.has(p) {
                    continue;
                }
                let (in_areas, static_light, ambient, wash, area_lit) =
                    *area_modes.entry(owner).or_insert_with(|| {
                        let area_val = Val::object(owner);
                        let in_a = vm.lists().get(areas.data, area_val).is_some_and(|v| v.truthy());
                        let flag = |s| vm.field_by_name(area_val, s).is_some_and(|v| vm.truthy(&v));
                        (
                            in_a,
                            flag("static_lighting"),
                            flag("ambient_lighting"),
                            flag("base_lighting_alpha"),
                            flag("area_has_base_lighting"),
                        )
                    });
                if !in_areas {
                    continue;
                }
                let method_ok = *methods.entry(kind).or_insert_with(|| {
                    [
                        "rd_wants_light_receiver",
                        "skips_lighting_object",
                        "rd_dirty_overlay_cell",
                    ]
                    .iter()
                    .all(|name| {
                        vm.class_method(kind as usize, name).is_some_and(|i| {
                            vm.proc_paths[i] == format!("/turf/proc/{name}")
                                && vm.previous_proc[i].is_none()
                        })
                    })
                });
                let (initialized, space_lit, explicit_links, status_traits, has_holder, underlays_ok, range, cur_lum) =
                    if !has_sparse {
                        let cm = *clean_meta.entry((kind, image_id)).or_insert_with(|| {
                            let f1 = get_field_ids(vm, id, &f_flags_1).as_f32() as u32;
                            let sl = get_field_ids(vm, id, &f_space_lit).truthy();
                            let el = get_field_ids(vm, id, &f_explicit_links).truthy();
                            let st = get_field_ids(vm, id, &f_status_traits).truthy();
                            let hd = get_field_ids(vm, id, &f_holder).truthy();
                            let u_ok = !(vm.heap().own(id, under_field).is_some_and(|v| v.tag != 0)
                                || vm.heap().get(id, under_field).is_some_and(|v| {
                                    v.tag != 0 && (v.tag != 0x28 || vm.lists().len(v.data) != 0)
                                }));
                            let lr = get_field_ids(vm, id, &f_light_range);
                            let lum = vm.heap().get(id, lum_field);
                            CleanTileMeta {
                                flags_ok: (f1 & 32 != 0) && !sl && !hd,
                                wants_bypass: el || st,
                                underlays_ok: u_ok,
                                light_range: lr,
                                default_lum: lum,
                            }
                        });
                        if !cm.flags_ok {
                            continue;
                        }
                        (true, false, cm.wants_bypass, false, false, cm.underlays_ok, cm.light_range, cm.default_lum)
                    } else {
                        let hd = get_field_ids(vm, id, &f_holder).truthy();
                        if hd {
                            continue;
                        }
                        let f1 = get_field_ids(vm, id, &f_flags_1).as_f32() as u32;
                        let sl = get_field_ids(vm, id, &f_space_lit).truthy();
                        let el = get_field_ids(vm, id, &f_explicit_links).truthy();
                        let st = get_field_ids(vm, id, &f_status_traits).truthy();
                        let u_ok = !(vm.heap().own(id, under_field).is_some_and(|v| v.tag != 0)
                            || vm.heap().get(id, under_field).is_some_and(|v| {
                                v.tag != 0 && (v.tag != 0x28 || vm.lists().len(v.data) != 0)
                            }));
                        let lr = get_field_ids(vm, id, &f_light_range);
                        let lum = vm.heap().get(id, lum_field);
                        (f1 & 32 != 0, sl, el, st, hd, u_ok, lr, lum)
                    };
                if !initialized || space_lit || has_holder {
                    continue;
                }
                if !method_ok {
                    if is_light_interior(r, x, y, z, max_x, max_y) {
                        fallback_interior.push(Val::object(id));
                    } else {
                        fallback_border.push(Val::object(id));
                    }
                    continue;
                }
                if !static_light && (!ambient || (wash && (!range.truthy() || range == bleed_range))) {
                    continue;
                }
                if !is_light_interior(r, x, y, z, max_x, max_y) {
                    fallback_border.push(Val::object(id));
                    continue;
                }
                let tf = get_field_ids(vm, id, &f_turf_flags).as_f32() as u32;
                let birth = tiles.created_seq(id);
                if birth == 0
                    || explicit_links
                    || status_traits
                    || (tf & 4 != 0)
                    || !underlays_ok
                    || (!topo_empty && lights.topology.tiles.contains_key(&p))
                    || counts.vars_memo(id).is_some()
                {
                    fallback_interior.push(Val::object(id));
                    continue;
                }
                let target_lum = Val::num(u8::from(area_lit) as f32);
                let lum_changed = cur_lum != Some(target_lum);
                accepted_tiles.push((id, area_lit, lum_changed));
                accepted_births.push((id, birth));
                accepted_coords.push(p);
                slice_min_x = slice_min_x.min(x);
                slice_min_y = slice_min_y.min(y);
                slice_max_x = slice_max_x.max(x);
                slice_max_y = slice_max_y.max(y);
            }
        }

        if !accepted_tiles.is_empty() {
            if !tiles.install_dark_receivers(r.z, under_field, dark_list, lum_field, &accepted_tiles) {
                for &(id, _, _) in &accepted_tiles {
                    let _ = Installed::install(vm, id, &template);
                }
            }
            let mut lights = reg.borrow_mut();
            lights.holders.insert_dark_batch(r.z, class, &template, &accepted_births);
            lights.holders.accepted += accepted_births.len();
            lights.receivers.set_batch_on(accepted_coords.iter().copied());
            let z_i32 = i32::from(r.z);
            let has_z_pages = lights.pages.keys().any(|k| k.2 == z_i32);
            if has_z_pages {
                for &p in &accepted_coords {
                    if corners(p).iter().any(|&c| display(lights.raw(c)).1) {
                        lights.dirty.set(p, true);
                    }
                }
            }
            let has_z_watchers = !lights.sources.is_empty()
                && lights.watchers.keys().any(|k| k.2 == z_i32);
            if has_z_watchers {
                let mut inv_pages: HashSet<PageKey> = HashSet::new();
                for (&(id, _, lum_changed), &p) in accepted_tiles.iter().zip(accepted_coords.iter()) {
                    if lum_changed {
                        let _ = id;
                        inv_pages.insert(page(p));
                    }
                }
                for pg in inv_pages {
                    lights.invalidate(pg);
                }
            }
            drop(lights);

            vm.world.has_planned_light_holders.set(true);
            match &mut watcher_cells {
                WatcherCells::None => {}
                WatcherCells::All => {
                    for &(id, _, lum_changed) in &accepted_tiles {
                        if lum_changed {
                            visibility.push(Val::object(id));
                        }
                    }
                }
                WatcherCells::Cells(set) => {
                    for &(id, _, lum_changed) in &accepted_tiles {
                        if !lum_changed {
                            continue;
                        }
                        let (x, y, z) = tile_xyz(id);
                        let cell = tile_id(((x - 1) / 17) * 17 + 1, ((y - 1) / 17) * 17 + 1, z);
                        if set.remove(&cell) {
                            visibility.push(Val::object(id));
                            if set.is_empty() {
                                break;
                            }
                        }
                    }
                }
            }
            total_accepted += accepted_tiles.len();
        }

        crate::engine::planet::bridge::v2::advance_lighting_cursor(cx, handle, depth_index, next_cursor)?;
        if done {
            break;
        }
    }

    if total_accepted != 0 {
        vm.world.note_mutation(MapMutation::TilesReplaced {
            z: r.z,
            x: slice_min_x,
            y: slice_min_y,
            w: slice_max_x - slice_min_x + 1,
            h: slice_max_y - slice_min_y + 1,
        });
    }
    reg.borrow_mut().holders.plan_time += start.elapsed();
    Ok(BridgeOut::Value(api::make_assoc(
        cx,
        &[
            ("done", Val::num(u8::from(done) as f32)),
            ("processed", Val::num(total_processed as f32)),
            ("accepted", Val::num(total_accepted as f32)),
            ("visibility_changed", api::make_list(cx, &visibility)),
            ("fallback_interior", api::make_list(cx, &fallback_interior)),
            ("fallback_border", api::make_list(cx, &fallback_border)),
        ],
    )))
}

fn plan_ids(
    cx: &BridgeCx,
    z: u16,
    class: u32,
    mask: Option<Val>,
    acknowledge_dark: bool,
    count: usize,
    ids: impl Iterator<Item = u32>,
) -> BridgeResult {
    let start = Instant::now();
    let vm = cx.vm;
    let reg = bridge::registry(cx);
    let mut lights = reg.borrow_mut();
    let h = &mut lights.holders;
    let reviewed = h.review(vm, class);
    let template = if available(vm) && reviewed {
        match mask {
            Some(mask) => Template::from_mask(vm, cx.frame, mask),
            None => Template::read(vm, cx.frame, i32::from(z)),
        }
    } else {
        None
    };
    let template = template.map(Arc::new);
    if h.reviewed != Some((class, true)) {
        h.unsupported_class += count;
        if available(vm) {
            crate::engine::report::switch_off(vm, "lighting.holders", crate::engine::report::Cause::Game, || {
                super::holder_schema::check(vm, class).err().unwrap_or_default()
            });
        }
    } else if template.is_none() {
        h.unsupported_template += count;
        if available(vm) {
            crate::engine::report::fallback(vm, "lighting.holders", u64::from(z), || {
                format!("no readable holder template on z {z}")
            });
        }
    }
    let mut rejected = Vec::new();
    let mut visibility = Vec::new();
    let mut accepted = 0;
    let mut newly_planned = Vec::new();
    for id in ids {
        let (x, y, z) = tile_xyz(id);
        let p = (i32::from(x), i32::from(y), i32::from(z));
        let birth = vm.heap().created_seq(id);
        // A duplicate submission on the same generation is idempotent.
        if template.is_some()
            && lights
                .holders
                .get_planned(id)
                .is_some_and(|(old_birth, old_class, _, _)| old_birth == birth && old_class == class)
        {
            if lights.receivers.set(p, true) {
                lights.dirty.set(p, true);
                vm.world.tiles.as_ref().unwrap().band_watch.write(id);
            }
            accepted += 1;
            continue;
        }
        let eligible = template.is_some()
            && birth != 0
            && !lights.receivers.has(p)
            // Declared vertical aperture rows come from class metadata; only explicit
            // per-tile link overrides (e.g. shifted reservations or custom traits) stay on DM.
            && !lights.topology.tiles.get(&p).is_some_and(|row| !row.declared)
            && !lights.holders.holder(vm, id).truthy()
            && vm.world.ref_counts.borrow().vars_memo(id).is_none();
        if let Some(template) = template.as_ref().filter(|_| eligible)
            && let Some((mask, changed)) = Installed::install(vm, id, template)
        {
            lights.holders.insert_planned(id, birth, class, mask, template);
            newly_planned.push(p);
            if changed {
                visibility.push(Val::object(id));
            }
            accepted += 1;
        } else {
            rejected.push(Val::object(id));
        }
    }
    lights.holders.accepted += newly_planned.len();
    if !newly_planned.is_empty() {
        vm.world.has_planned_light_holders.set(true);
    }
    for p in newly_planned {
        lights.receivers.set(p, true);
        // The freshly installed mask already displays darkness. New emitters
        // still mark these corners dirty when their first generation lands.
        if !acknowledge_dark || corners(p).iter().any(|&c| display(lights.raw(c)).1) {
            lights.dirty.set(p, true);
        }
    }
    drop(lights);
    for tile in &visibility {
        luminosity_changed(vm, tile.data);
    }
    reg.borrow_mut().holders.plan_time += start.elapsed();
    Ok(BridgeOut::Value(api::make_assoc(
        cx,
        &[
            ("accepted", Val::num(accepted as f32)),
            ("rejected", api::make_list(cx, &rejected)),
            ("visibility_changed", api::make_list(cx, &visibility)),
        ],
    )))
}

fn luminosity_changed(vm: &Vm, id: u32) {
    vm.world
        .light_field_changed(id, 0x0a, vm.alloc_name("luminosity"));
}

pub(super) enum RenderTemplate {
    Supplied,
    Level(Template),
    Unsupported,
}

impl RenderTemplate {
    pub(super) fn for_level(cx: &BridgeCx, z: i32) -> Self {
        match Template::level_mask(cx.vm, z) {
            None => Self::Supplied,
            Some(mask) => {
                Template::from_mask(cx.vm, cx.frame, mask).map_or(Self::Unsupported, Self::Level)
            }
        }
    }
}

pub(super) fn render(
    cx: &BridgeCx,
    id: u32,
    tile: Option<&TileLight>,
    template: &RenderTemplate,
) -> bool {
    let vm = cx.vm;
    let reg = vm.world.lighting.get().unwrap();
    let mut lights = reg.borrow_mut();
    let h = &mut lights.holders;
    if let Some(p) = h.custom.get_mut(&id) {
        if p.birth != vm.heap().created_seq(id) {
            h.forget_replaced(id);
            return false;
        }
        let changed = match (tile, template) {
            (None, _) => {
                let changed = p.mask.remove(vm, id);
                h.custom.remove(&id);
                h.disabled += 1;
                changed
            }
            (Some(light), RenderTemplate::Level(t)) => p.mask.render(vm, cx.frame, id, t, light),
            (Some(light), RenderTemplate::Supplied) => {
                p.mask.render(vm, cx.frame, id, &p.template, light)
            }
            (Some(_), RenderTemplate::Unsupported) => {
                drop(lights);
                let z = tile_xyz(id).2;
                crate::engine::report::fallback(vm, "lighting.holders", u64::from(z), || {
                    format!("unsupported per-z holder prototype on z {z}")
                });
                materialize_holder(vm, id);
                return false;
            }
        };
        drop(lights);
        if changed {
            luminosity_changed(vm, id);
        }
        return true;
    }
    let Some((birth, class, mut mask, tpl)) = h.get_planned(id) else {
        return false;
    };
    if birth != vm.heap().created_seq(id) {
        h.forget_replaced(id);
        return false;
    }
    let changed = match (tile, template) {
        (None, _) => {
            let changed = mask.remove(vm, id);
            h.remove_planned(id);
            h.disabled += 1;
            changed
        }
        (Some(light), RenderTemplate::Level(t)) => {
            let changed = mask.render(vm, cx.frame, id, t, light);
            if !mask.is_dark(&tpl) {
                h.remove_planned(id);
                h.custom.insert(id, Planned { birth, class, mask, template: tpl });
            }
            changed
        }
        (Some(light), RenderTemplate::Supplied) => {
            let changed = mask.render(vm, cx.frame, id, &tpl, light);
            if !mask.is_dark(&tpl) {
                h.remove_planned(id);
                h.custom.insert(id, Planned { birth, class, mask, template: tpl });
            }
            changed
        }
        (Some(_), RenderTemplate::Unsupported) => {
            // A game changed the per-z prototype to an unsupported appearance.
            drop(lights);
            let z = tile_xyz(id).2;
            crate::engine::report::fallback(vm, "lighting.holders", u64::from(z), || {
                format!("unsupported per-z holder prototype on z {z}")
            });
            materialize_holder(vm, id);
            return false;
        }
    };
    drop(lights);
    if changed {
        luminosity_changed(vm, id);
    }
    true
}

/// An admitted raw replacement would otherwise observe the old mask and
/// convert it into a DM holder just as the old turf's fields are discarded.
/// Withdraw only the still-private plan belonging to the caller's receipt.
pub(super) fn retire_plan(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let vm = cx.vm;
    let pos = bridge::turf(cx, args, 0)?;
    let id = args[0].data;
    let serial = api::arg_text(cx, args, 1)?;
    let birth = u32::from_str_radix(&serial, 16)
        .ok().filter(|_| serial.len() == 8 && serial.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("expected an eight-digit turf creation serial")?;
    let unchanged = BridgeOut::Value(Val::num(0.));
    let Some(reg) = vm.world.lighting.get() else { return Ok(unchanged) };
    let mut lights = reg.borrow_mut();
    if !lights.holders.get_planned(id).is_some_and(|(b, _, _, _)| b == birth)
        || vm.heap().created_seq(id) != birth || lights.holders.holder(vm, id).truthy()
    {
        return Ok(unchanged);
    }
    let plan = lights.holders.remove_planned(id).unwrap();
    lights.holders.dropped += 1;
    lights.receivers.set(pos, false);
    lights.dirty.set(pos, false);
    drop(lights);
    if let Some(tiles) = &vm.world.tiles {
        tiles.band_watch.write(id);
    }
    if plan.mask.remove(vm, id) {
        luminosity_changed(vm, id);
    }
    if let Some(trace) = &vm.engine.bridge.light_trace {
        trace.event(vm, id, "retire_private_plan", None);
    }
    Ok(BridgeOut::Value(Val::num(1.)))
}

pub(super) fn dm_holder(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let id = api::arg_object(cx, a, 0)?;
    if cx.vm.heap().kind_of(id) != 0x0a {
        return Err("expected a turf".into());
    }
    // Ordinary holders can predate the first plan. During a full release the
    // compiled field ids have already been resolved for this world.
    if let Some(reg) = cx.vm.world.lighting.get() {
        let lights = reg.borrow();
        if !lights.holders.holder_fields.is_empty() {
            return Ok(BridgeOut::Value(lights.holders.holder(cx.vm, id)));
        }
    }
    let holder = cx
        .vm
        .string_ids(super::names::HOLDER)
        .into_iter()
        .find_map(|f| cx.vm.heap().get(id, f).filter(|v| v.tag != 0));
    Ok(BridgeOut::Value(holder.unwrap_or_else(Val::null)))
}

pub(super) fn stats(cx: &BridgeCx, _: &[Val]) -> BridgeResult {
    let registry = bridge::registry(cx).borrow();
    let h = &registry.holders;
    let callers = api::make_list(cx, &[]);
    let caller_ms = api::make_list(cx, &[]);
    for (&proc, &count) in &h.callers {
        let name = cx
            .vm
            .proc_paths
            .get(proc)
            .map_or("<runtime>", String::as_str);
        let key = api::make_text(cx, name);
        cx.vm.lists().set(callers.data, key, Val::num(count as f32));
        cx.vm.lists().set(caller_ms.data, key,
            Val::num(h.caller_time[&proc].as_secs_f32() * 1000.));
    }
    Ok(BridgeOut::Value(api::make_assoc(
        cx,
        &[
            ("accepted", Val::num(h.accepted as f32)),
            ("legacy_installed", Val::num(h.legacy_installed as f32)),
            ("anonymous", Val::num(h.planned_len() as f32)),
            ("materialized", Val::num(h.materialized as f32)),
            ("dropped", Val::num(h.dropped as f32)),
            ("replaced", Val::num(h.replaced as f32)),
            ("disabled", Val::num(h.disabled as f32)),
            ("unsupported_class", Val::num(h.unsupported_class as f32)),
            (
                "unsupported_template",
                Val::num(h.unsupported_template as f32),
            ),
            ("callers", callers),
            ("caller_ms", caller_ms),
            ("plan_ms", Val::num(h.plan_time.as_secs_f32() * 1000.)),
        ],
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{test_light_call, with_lighting_fixture};

    #[test]
    fn retiring_the_private_birth_prevents_raw_swap_from_republishing_the_old_receiver() {
        with_lighting_fixture(0, |vm, _| {
            for name in ["lighting_object", "affected_turf", "current_underlay", "underlays"] {
                vm.alloc_name(name);
            }
            let class = |path: &str| vm.class_paths.iter().position(|p| p == path).unwrap() as u32;
            let holder = Val { tag: 0x20, data: class("/datum/lighting_object") };
            let mask = Val::object(vm.heap().alloc(class("/mutable_appearance"), &[]));
            let mut args = [1., 1., 1., 2., 1.].map(Val::num).to_vec();
            args.extend([holder, mask]);
            test_light_call(vm, "rd_light_receiver_plan", &args).unwrap();
            let turf = |x| Val::object(vm.turf_at(x, 1, 1).unwrap());
            let (unobserved, observed) = (turf(1), turf(2));
            let retire = |t: Val, n: u32| {
                let serial = Val { tag: 6, data: vm.alloc_string(format!("{n:08x}")) };
                test_light_call(vm, "rd_light_retire_plan", &[t, serial]).unwrap()
            };
            let birth = vm.heap().created_seq(unobserved.data);
            assert_eq!(retire(unobserved, birth + 1), Val::num(0.));
            materialize_holder(vm, observed.data);
            let real = test_light_call(vm, "rd_light_dm_holder", &[observed]).unwrap();
            assert!(real.truthy());
            assert_eq!(retire(observed, vm.heap().created_seq(observed.data)), Val::num(0.));
            assert_eq!(test_light_call(vm, "rd_light_dm_holder", &[observed]).unwrap(), real);

            assert_eq!(retire(unobserved, birth), Val::num(1.));
            assert_eq!(retire(unobserved, birth), Val::num(0.));
            // The new opcode performs these steps on the two sides of raw replacement.
            materialize_holder(vm, unobserved.data);
            vm.world.light_turf_replaced(unobserved.data);
            let lights = vm.world.lighting.get().unwrap().borrow();
            assert!(!lights.receiver_at(unobserved.data));
            assert!(!lights.dirty.has((1, 1, 1)));
            assert!(lights.receiver_at(observed.data));
            assert!(lights.dirty.has((2, 1, 1)));
        });
    }

    #[test]
    fn acknowledging_the_initial_dark_mask_keeps_preexisting_lit_rows() {
        with_lighting_fixture(0, |vm, _| {
            for name in ["lighting_object", "affected_turf", "current_underlay", "underlays"] {
                vm.alloc_name(name);
            }
            let class = |path: &str| vm.class_paths.iter().position(|p| p == path).unwrap() as u32;
            let holder = Val { tag: 0x20, data: class("/datum/lighting_object") };
            let mask = Val::object(vm.heap().alloc(class("/mutable_appearance"), &[]));
            let lamp = Val::object(vm.turf_at(1, 1, 1).unwrap());
            test_light_call(vm, "rd_light_set", &[lamp, Val::num(3.), Val::num(1.), Val::null()]).unwrap();
            vm.advance_tick();
            let plan = |x, acknowledge| {
                let mut args = [1., x, 1., 1., 1.].map(Val::num).to_vec();
                args.extend([holder, mask, Val::num(acknowledge)]);
                let result = test_light_call(vm, "rd_light_receiver_plan", &args).unwrap();
                let accepted = Val { tag: 6, data: vm.alloc_name("accepted") };
                assert_eq!(vm.lists().index_get(result.data, accepted), Val::num(1.));
            };
            plan(1., 1.);
            plan(18., 1.);
            plan(20., 0.);
            let lights = vm.world.lighting.get().unwrap().borrow();
            assert!(lights.dirty.has((1, 1, 1)));
            assert!(!lights.dirty.has((18, 1, 1)));
            assert!(lights.dirty.has((20, 1, 1)));
        });
    }

    #[test]
    fn world_edge_borders_are_light_interior_while_internal_footprint_borders_are_not() {
        let whole = Rect { z: 3, x: 1, y: 1, w: 255, h: 255 };
        for (x, y) in [(1, 1), (255, 1), (1, 255), (255, 255), (1, 100), (255, 100), (100, 1), (100, 255), (100, 100)] {
            assert!(is_light_interior(whole, x, y, 3, 255, 255), "whole-level ({x},{y}) should be light_interior");
        }
        assert!(!is_light_interior(whole, 100, 100, 2, 255, 255));

        let packed = Rect { z: 3, x: 3, y: 3, w: 123, h: 123 };
        for (x, y) in [(3, 3), (3, 50), (125, 50), (50, 3), (50, 125), (125, 125), (2, 50), (126, 50)] {
            assert!(!is_light_interior(packed, x, y, 3, 255, 255), "packed border ({x},{y}) must fall back");
        }
        assert!(is_light_interior(packed, 4, 4, 3, 255, 255));
        assert!(is_light_interior(packed, 124, 124, 3, 255, 255));

        let flush_west = Rect { z: 3, x: 1, y: 3, w: 125, h: 123 };
        assert!(is_light_interior(flush_west, 1, 50, 3, 255, 255));
        assert!(!is_light_interior(flush_west, 1, 3, 3, 255, 255));
        assert!(!is_light_interior(flush_west, 125, 50, 3, 255, 255));
    }

    #[test]
    fn declared_aperture_links_accept_planned_holders_while_explicit_links_reject() {
        with_lighting_fixture(0, |vm, proto| {
            for name in ["lighting_object", "affected_turf", "current_underlay", "underlays"] {
                vm.alloc_name(name);
            }
            let tiles = vm.world.tiles.as_ref().unwrap();
            tiles
                .vertical
                .register(proto.class, crate::engine::level::vertical::Vertical::Open)
                .unwrap();
            tiles.see_through.register(proto.class, true);
            test_light_call(vm, "rd_light_stack", &[1., 1., 0., 2.].map(Val::num)).unwrap();
            test_light_call(vm, "rd_light_stack", &[2., 1., 1., 0.].map(Val::num)).unwrap();

            let declared_id = vm.turf_at(1, 1, 2).unwrap();
            let explicit_id = vm.turf_at(2, 1, 2).unwrap();
            let below_declared = vm.turf_at(1, 1, 1).unwrap();
            let below_explicit = vm.turf_at(2, 1, 1).unwrap();

            // Override (2, 1, 2) with an explicit DM link row (declared = false).
            test_light_call(
                vm,
                "rd_light_links",
                &[
                    Val::object(explicit_id),
                    Val::num(1.),
                    Val::object(below_explicit),
                    Val::null(),
                ],
            )
            .unwrap();
            {
                let lights = vm.world.lighting.get().unwrap().borrow();
                assert!(lights.topology.tiles.get(&(1, 1, 2)).is_some_and(|r| r.declared && r.transparent));
                assert!(lights.topology.tiles.get(&(2, 1, 2)).is_some_and(|r| !r.declared && r.transparent));
            }

            let class = |path: &str| vm.class_paths.iter().position(|p| p == path).unwrap() as u32;
            let holder = Val { tag: 0x20, data: class("/datum/lighting_object") };
            let mask = Val::object(vm.heap().alloc(class("/mutable_appearance"), &[]));
            let mut args = [2., 1., 1., 2., 1.].map(Val::num).to_vec();
            args.extend([holder, mask, Val::num(1.)]);
            let plan = test_light_call(vm, "rd_light_receiver_plan", &args).unwrap();
            let accepted = Val { tag: 6, data: vm.alloc_name("accepted") };
            let rejected = Val { tag: 6, data: vm.alloc_name("rejected") };
            assert_eq!(vm.lists().index_get(plan.data, accepted), Val::num(1.));
            let rejected_list = vm.lists().index_get(plan.data, rejected);
            assert_eq!(vm.lists().items(rejected_list.data), vec![Val::object(explicit_id)]);

            assert_eq!(
                test_light_call(vm, "rd_light_dm_holder", &[Val::object(declared_id)]).unwrap(),
                Val::null()
            );
            {
                let lights = vm.world.lighting.get().unwrap().borrow();
                assert!(lights.holders.is_planned(declared_id));
                assert!(lights.receivers.has((1, 1, 2)));
                assert!(!lights.dirty.has((1, 1, 2)));
                assert!(!lights.holders.is_planned(explicit_id));
            }

            // A light emitter directly below propagates up through the declared aperture
            // onto the anonymous planned holder without materializing a DM datum.
            test_light_call(
                vm,
                "rd_light_set",
                &[Val::object(below_declared), Val::num(3.), Val::num(1.), Val::null()],
            )
            .unwrap();
            vm.advance_tick();
            {
                let lights = vm.world.lighting.get().unwrap().borrow();
                assert!(lights.dirty.has((1, 1, 2)), "vertical light from z=1 must dirty planned aperture on z=2");
            }
            assert_eq!(
                test_light_call(vm, "rd_light_dm_holder", &[Val::object(declared_id)]).unwrap(),
                Val::null()
            );
        });
    }

    #[test]
    fn dark_pages_plan_materialize_render_and_partial_release_stay_exact() {
        with_lighting_fixture(0, |vm, _| {
            for name in ["lighting_object", "affected_turf", "current_underlay", "underlays"] {
                vm.alloc_name(name);
            }
            let class = |path: &str| vm.class_paths.iter().position(|p| p == path).unwrap() as u32;
            let holder = Val { tag: 0x20, data: class("/datum/lighting_object") };
            let mask = Val::object(vm.heap().alloc(class("/mutable_appearance"), &[]));
            // Plan an 18x9 rectangle spanning two 16x16 dark pages.
            let mut args = [1., 1., 1., 18., 9.].map(Val::num).to_vec();
            args.extend([holder, mask, Val::num(1.)]);
            let res = test_light_call(vm, "rd_light_receiver_plan", &args).unwrap();
            let accepted = Val { tag: 6, data: vm.alloc_name("accepted") };
            assert_eq!(vm.lists().index_get(res.data, accepted), Val::num(162.));
            {
                let lights = vm.world.lighting.get().unwrap().borrow();
                assert_eq!(lights.holders.planned_len(), 162);
                assert_eq!(lights.holders.dark_count, 162);
                assert_eq!(lights.holders.custom.len(), 0);
                assert!(lights.holders.dark_pages.len() >= 2);
            }
            // Lighting (2,2,1) promotes lit tiles to custom while keeping dark ones in dark_pages.
            let lamp = Val::object(vm.turf_at(2, 2, 1).unwrap());
            test_light_call(vm, "rd_light_set", &[lamp, Val::num(2.), Val::num(1.), Val::null()]).unwrap();
            vm.advance_tick();
            test_light_call(vm, "rd_light_drain", &[Val::num(64.), Val::num(1.)]).unwrap();
            {
                let lights = vm.world.lighting.get().unwrap().borrow();
                assert!(lights.holders.custom.len() > 0);
                assert_eq!(lights.holders.planned_len(), 162);
            }
            // Materialize a tile still in dark_pages (17, 5, 1) on page 2.
            let far = vm.turf_at(17, 5, 1).unwrap();
            materialize_holder(vm, far);
            let real = test_light_call(vm, "rd_light_dm_holder", &[Val::object(far)]).unwrap();
            assert!(real.truthy());
            assert_eq!(vm.world.lighting.get().unwrap().borrow().holders.planned_len(), 161);

            // Partial release across page boundary (x=10..=18, y=1..=9 -> 9x9 = 81 tiles, 1 already materialized).
            vm.world.lighting.get().unwrap().borrow_mut().holders.release(Rect { z: 1, x: 10, y: 1, w: 9, h: 9 });
            {
                let lights = vm.world.lighting.get().unwrap().borrow();
                assert_eq!(lights.holders.planned_len(), 81);
                assert!(!lights.holders.is_planned(vm.turf_at(10, 1, 1).unwrap()));
                assert!(!lights.holders.is_planned(vm.turf_at(18, 9, 1).unwrap()));
                assert!(lights.holders.is_planned(vm.turf_at(9, 9, 1).unwrap()));
            }
        });
    }
}
