use super::*;
use std::collections::BTreeMap;

/// Each install band contributes its final area membership and type count in
/// row-major order. A live edit invalidates the snapshot before publication.
struct AreaViews {
    counted_type: Val,
    class_matches: Vec<Option<bool>>,
    areas: Vec<AreaView>,
}

struct AreaView {
    area_id: u32,
    matched: usize,
    tiles: Vec<Val>,
}

impl AreaViews {
    fn new(counted_type: Val, install: &bands::Install) -> Self {
        let areas = install
            .areas
            .iter()
            .map(|&area_id| AreaView {
                area_id,
                matched: 0,
                tiles: Vec::new(),
            })
            .collect();
        Self {
            counted_type,
            class_matches: vec![None; install.classes_len()],
            areas,
        }
    }

    fn append(&mut self, cx: &BridgeCx, op: &bands::Operation, first: usize) -> Result<(), String> {
        let Some(install) = op.install.as_ref() else {
            return Ok(());
        };
        for i in first..op.cursor {
            let (ai, ci) = install.cell_area_class(i);
            let tile = Val::object(op.rect.id(i));
            let matched = *self.class_matches[ci].get_or_insert_with(|| {
                cx.vm.is_object_type(cx.frame, tile, self.counted_type)
            });
            let view = &mut self.areas[ai];
            view.tiles.push(tile);
            view.matched += usize::from(matched);
        }
        Ok(())
    }

    fn publish(self, cx: &BridgeCx, receipt: Val) {
        let members = api::make_list(cx, &[]);
        let counts = api::make_list(cx, &[]);
        for view in self.areas {
            if view.tiles.is_empty() {
                continue;
            }
            let list = api::make_list(cx, &view.tiles);
            cx.vm.lists().set(members.data, Val::object(view.area_id), list);
            cx.vm.lists().set(counts.data, Val::object(view.area_id), Val::num(view.matched as f32));
        }
        set(cx, receipt, "area_lists", members);
        set(cx, receipt, "area_type_counts", counts);
    }
}

pub(super) fn release_rect(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let mut session = prepare_release(cx, a)?;
    session.advance(cx, u16::MAX, None, true)?;
    session.publish(cx)
}

fn release_receipt(cx: &BridgeCx, stats: ReleaseStats) -> BridgeOut {
    BridgeOut::Value(api::make_assoc(
        cx,
        &[
            ("tiles", Val::num(stats.tiles as f32)),
            ("freed_bytes", Val::num(stats.freed_bytes as f32)),
            ("previous_areas", object_list(cx, stats.previous_areas)),
            ("ms", api::make_num(stats.ms)),
        ],
    ))
}

struct Receipt {
    air: Val,
    lighting: Val,
    sources: Val,
    image_multiz: Val,
    eager: Val,
    masks: Val,
}
impl Receipt {
    fn new(cx: &BridgeCx) -> Self {
        let empty = || api::make_list(cx, &[]);
        Self {
            air: empty(),
            lighting: empty(),
            sources: empty(),
            image_multiz: empty(),
            eager: empty(),
            masks: empty(),
        }
    }
    fn append(&self, cx: &BridgeCx, rect: Rect, p: &bands::Install) {
        let lists = cx.vm.lists();
        let append = |list: Val, items: Vec<Val>| {
            if !items.is_empty() {
                lists.insert_items(list.data, usize::MAX, &items);
            }
        };
        for (dst, src) in [
            (self.air, &p.stats.air_boundary),
            (self.lighting, &p.stats.lighting),
            (self.sources, &p.stats.sources),
            (self.image_multiz, &p.stats.image_multiz),
        ] {
            append(
                dst,
                src[lists.len(dst.data)..]
                    .iter()
                    .copied()
                    .map(Val::object)
                    .collect(),
            );
        }
        let new = &p.stats.eager[lists.len(self.eager.data)..];
        append(
            self.eager,
            new.iter()
                .map(|&(i, _)| Val::object(rect.id(i as usize)))
                .collect(),
        );
        if let Some(masks) = p.masks() {
            append(
                self.masks,
                new.iter()
                    .map(|&(i, _)| Val::num(masks[i as usize] as f32))
                    .collect(),
            );
        }
    }
    fn finish(&self, cx: &BridgeCx, stats: &InstallStats, convert: Option<f64>) -> BridgeOut {
        let areas = api::make_list(cx, &[]);
        for (&id, &count) in &stats.area_tiles {
            cx.vm
                .lists()
                .set(areas.data, Val::object(id), Val::num(count as f32));
        }
        let list = api::make_assoc(
            cx,
            &[
                ("tiles", Val::num(stats.tiles as f32)),
                ("objects", Val::num(stats.objects as f32)),
                ("eager", Val::num(stats.eager.len() as f32)),
                ("air_boundary", self.air),
                ("lighting_tiles", self.lighting),
                ("source_tiles", self.sources),
                ("eager_tiles", self.eager),
                ("image_multiz", self.image_multiz),
                (
                    "previous_areas",
                    object_list(cx, stats.previous_areas.clone()),
                ),
                ("ms", api::make_num(stats.ms)),
                ("area_tiles", areas),
            ],
        );
        if stats.ordinary_air {
            cx.vm.lists().set(list.data, api::make_text(cx, "ordinary_air"), Val::num(1.));
        }
        if let Some(ms) = convert {
            cx.vm
                .lists()
                .set(list.data, api::make_text(cx, "eager_masks"), self.masks);
            cx.vm.lists().set(
                list.data,
                api::make_text(cx, "convert_ms"),
                api::make_num(ms),
            );
        }
        BridgeOut::Value(list)
    }
}

#[derive(Default)]
pub(crate) struct Sessions {
    pub(crate) cleanup: std::cell::RefCell<cleanup::Index>,
    pub(crate) movables: std::cell::RefCell<movable_unload::Registry>,
    pub(crate) populate: std::cell::RefCell<movable_populate::Registry>,
    next: std::cell::Cell<u32>,
    active: std::cell::RefCell<BTreeMap<u32, Session>>,
}

impl Sessions {
    pub(crate) fn roots(&self, visit: &mut impl FnMut(Val)) -> Option<()> {
        for s in self.active.try_borrow().ok()?.values() {
            s.op.visit_roots(visit);
            if let Some(r) = &s.receipt {
                for v in [r.air, r.lighting, r.sources, r.image_multiz, r.eager, r.masks] {
                    visit(v);
                }
            }
        }
        self.populate.try_borrow().ok()?.visit_roots(visit);
        Some(())
    }
}
struct Session {
    receipt: Option<Receipt>,
    census: cleanup::Census,
    area_views: Option<AreaViews>,
    op: bands::Operation,
    source: Option<(JobHandle, usize)>,
    convert_ms: Option<f64>,
}
impl Session {
    fn advance(
        &mut self,
        cx: &BridgeCx,
        rows: u16,
        budget: Option<std::time::Duration>,
        bulk: bool,
    ) -> Result<Vec<u32>, String> {
        if rows == 0 {
            return Err("row count must be positive".into());
        }
        let start = Instant::now();
        let mut changes = Vec::new();
        let mut remaining = rows;
        while remaining > 0 && self.op.cursor < self.op.total() {
            let step = if budget.is_some() {
                if self.op.install.is_none() {
                    // Align release steps to 16-row chunk boundaries; with fast_cert
                    // enabled step full 16-row chunks (matching bulk install) under the
                    // slice budget instead of splitting every 16x16 chunk into 4 passes.
                    let tile_cap = if crate::engine::rustdream_disabled("cleanup_fast_cert") {
                        2048
                    } else {
                        8192
                    };
                    let max_step = (tile_cap / self.op.rect.w).max(1);
                    let row = (self.op.cursor / usize::from(self.op.rect.w)) as u16;
                    let y = self.op.rect.y + row;
                    let align = 16 - ((y - 1) % 16);
                    align.min(max_step).min(remaining)
                } else if bulk {
                    // Chunk-aligned install bands copy 16-row stripes directly into
                    // 16x16 chunks and cut cross-band air joins by 16x.
                    let max_step = (8192 / self.op.rect.w).max(1);
                    let row = (self.op.cursor / usize::from(self.op.rect.w)) as u16;
                    let y = self.op.rect.y + row;
                    let align = 16 - ((y - 1) % 16);
                    align.min(max_step).min(remaining)
                } else {
                    1
                }
            } else {
                remaining
            };
            let first = self.op.cursor;
            changes.extend(self.op.advance_mode(cx.vm, step, bulk)?);
            remaining -= step;
            if let Some(views) = &mut self.area_views {
                if self.op.modified.is_empty() && self.op.skipped.is_empty() {
                    views.append(cx, &self.op, first)?;
                } else {
                    self.area_views = None;
                }
            }
            if let (Some(r), Some(p)) = (&self.receipt, &self.op.install) {
                r.append(cx, self.op.rect, p);
            }
            if self.op.cursor == self.op.total()
                || budget.is_some_and(|limit| start.elapsed() >= limit)
            {
                break;
            }
        }
        Ok(changes)
    }
    fn publish(self, cx: &BridgeCx) -> BridgeResult {
        let Some((job, index)) = self.source else {
            return Ok(release_receipt(cx, self.op.release_stats()));
        };
        cx.vm.engine.jobs.record_commit(cx.vm.now.get(), job)?;
        let p = self.op.install.unwrap();
        let receipt = self.receipt.unwrap().finish(cx, &p.stats, self.convert_ms);
        if let (Some(views), BridgeOut::Value(value)) = (self.area_views, &receipt) {
            views.publish(cx, *value);
        }
        if self.convert_ms.is_some() {
            crate::engine::planet::bridge::v2::publish_level(
                cx,
                job,
                index,
                self.op.rect,
                p,
                self.op.births,
            )?;
        }
        Ok(receipt)
    }
}

fn prepare_commit(cx: &BridgeCx, a: &[Val]) -> Result<Session, String> {
    let start = Instant::now();
    let job = JobHandle(u32::try_from(api::arg_int(cx, a, 0)?).map_err(|_| "invalid job")?);
    let index = usize::from(
        word(cx, a, 1)?
            .checked_sub(1)
            .ok_or("levels start at one")?,
    );
    let (z, x, y) = (word(cx, a, 2)?, word(cx, a, 3)?, word(cx, a, 4)?);
    let areas = api::list_items(cx, a[5])?
        .into_iter()
        .enumerate()
        .map(|(i, v)| Ok((u8::try_from(i).map_err(|_| "too many areas")?, area(cx, v)?)))
        .collect::<Result<Vec<_>, String>>()?;

    let reset = match a.get(6..8) {
        None if a.len() == 6 => None,
        Some([c, v]) if a.len() >= 8 => {
            if c.tag == 0 && v.tag == 0 {
                None
            } else {
                Some(Proto {
                    class: api::arg_class(cx, a, 6)?,
                    area: area(cx, *v)?,
                })
            }
        }
        _ => return Err("provide both release turf class and release area".into()),
    };
    // The optional ninth argument selects a whole-plane area count (turf path)
    // or supplies the recipe's perimeter and air policy (options list).
    let (counted_type, recipe_options) = match a.get(8).copied() {
        None | Some(Val { tag: 0, .. }) => (None, None),
        Some(v) if v.tag == 0x0a => (Some(v), None),
        Some(v) if v.tag == 0x28 => (None, Some(v)),
        Some(_) => return Err("expected a counted turf type or recipe options list".into()),
    };
    let edge_smooth = a.get(9).is_some_and(|v| v.truthy());
    let (r, install, convert_ms) = if let Ok(data) =
        cx.vm
            .engine
            .jobs
            .with_output(job, |levels: &Vec<bands::Fixture>| {
                let d = levels.get(index).ok_or("missing job level")?;
                if recipe_options.is_some() {
                    return Err("authored commit options require a recipe job".into());
                }
                let (w, h) = d.dims();
                let r = Rect { z, x, y, w, h };
                Ok::<_, String>((r, d.resolve(cx.vm, r, &areas)?, None))
            }) {
        data?
    } else {
        let (r, i, ms) =
            crate::engine::planet::bridge::v2::prepare_level(cx, job, index, z, x, y, &areas, recipe_options, edge_smooth)?;
        (r, i, Some(ms))
    };
    let mut op = bands::Operation::commit(cx.vm, r, install, reset)?;
    let area_views = if let Some(counted_type) = counted_type {
        let (w, h, _) = tiles(cx)?.dims();
        if (r.x, r.y, r.w, r.h) != (1, 1, w, h) {
            return Err("area views require a whole plane and a turf type".into());
        }
        Some(AreaViews::new(counted_type, op.install.as_ref().unwrap()))
    } else {
        None
    };
    op.ms = start.elapsed().as_secs_f64() * 1000. - convert_ms.unwrap_or(0.);
    Ok(Session {
        op,
        source: Some((job, index)),
        convert_ms,
        receipt: Some(Receipt::new(cx)),
        census: cleanup::Census::default(),
        area_views,
    })
}
fn prepare_release(cx: &BridgeCx, a: &[Val]) -> Result<Session, String> {
    let start = Instant::now();
    let r = rect(cx, a)?;
    let proto = Proto {
        class: api::arg_class(cx, a, 5)?,
        area: area(cx, a[6])?,
    };
    let mut op = bands::Operation::release(cx.vm, r, proto)?;
    op.ms = start.elapsed().as_secs_f64() * 1000.;
    Ok(Session {
        op,
        source: None,
        convert_ms: None,
        receipt: None,
        census: cleanup::Census::default(),
        area_views: None,
    })
}

pub(super) fn commit(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let mut session = prepare_commit(cx, a)?;
    session.advance(cx, u16::MAX, None, true)?;
    session.publish(cx)
}

fn begin(cx: &BridgeCx, mut session: Session) -> BridgeResult {
    let sessions = &cx.vm.engine.bands;
    let id = sessions
        .next
        .get()
        .checked_add(1)
        .filter(|&id| id <= 0xffffff)
        .ok_or("band handle space exhausted")?;
    session.op.watch(cx.vm, id)?;
    if let Some((job, _)) = session.source {
        cx.vm.engine.jobs.hold_level(job);
    }
    sessions.active.borrow_mut().insert(id, session);
    sessions.next.set(id);
    Ok(BridgeOut::Value(Val::num(id as f32)))
}
pub(super) fn commit_begin(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    begin(cx, prepare_commit(cx, a)?)
}
pub(super) fn release_begin(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    begin(cx, prepare_release(cx, a)?)
}
pub(super) fn checked_begin(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    if !cx.vm.engine.bands.cleanup.borrow_mut().sync(cx.vm)? {
        return Ok(BridgeOut::Value(Val::null()));
    }
    let mut session = prepare_release(cx, a)?;
    session.op.checked = true;
    if let Some(trace) = &cx.vm.engine.bridge.light_trace {
        trace.region(cx.vm, session.op.rect, "certificate_begin");
    }
    begin(cx, session)
}
fn handle(cx: &BridgeCx, a: &[Val]) -> Result<u32, String> {
    let n = u32::try_from(api::arg_int(cx, a, 0)?).map_err(|_| "invalid band handle")?;
    if cx.vm.engine.bands.active.borrow().contains_key(&n) {
        Ok(n)
    } else {
        Err("unknown or closed level band handle".into())
    }
}
pub(super) fn band(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let id = handle(cx, a)?;
    let rows = word(cx, a, 1)?;
    let budget = if a.len() >= 3 {
        let us = u64::try_from(api::arg_int(cx, a, 2)?)
            .ok()
            .filter(|&n| n > 0)
            .ok_or("allowance must be positive")?;
        Some(std::time::Duration::from_micros(us))
    } else {
        None
    };
    let bulk = a.get(3).is_some_and(|v| v.truthy());
    let mut active = cx.vm.engine.bands.active.borrow_mut();
    let session = active.get_mut(&id).unwrap();
    if let Some((job, _)) = session.source {
        cx.vm.engine.jobs.status(job)?;
    }
    if session.op.checked && !cx.vm.engine.bands.cleanup.borrow_mut().sync(cx.vm)? {
        return Ok(cleanup::pending(cx));
    }
    let rows = if session.op.checked && budget.is_none() {
        rows.min((4096 / session.op.rect.w).max(1))
    } else {
        rows
    };
    let conflicts = session.advance(cx, rows, budget, bulk)?;
    let result = api::make_assoc(
        cx,
        &[
            ("cursor", Val::num(session.op.cursor as f32)),
            ("total", Val::num(session.op.total() as f32)),
            (
                "done",
                Val::num((session.op.cursor == session.op.total()) as u8 as f32),
            ),
            ("conflicts", object_list(cx, conflicts)),
        ],
    );
    if session.op.checked {
        set(cx, result, "ready", Val::num(1.));
        set(
            cx,
            result,
            "written_behind",
            object_list(
                cx,
                session
                    .op
                    .modified
                    .iter()
                    .map(|&i| session.op.rect.id(i))
                    .collect(),
            ),
        );
    }
    Ok(BridgeOut::Value(result))
}
fn set(cx: &BridgeCx, list: Val, name: &str, value: Val) {
    cx.vm
        .lists()
        .set(list.data, api::make_text(cx, name), value);
}
pub(super) fn finish(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let id = handle(cx, a)?;
    let max_rows = if a.len() == 2 { word(cx, a, 1)? } else { u16::MAX };
    if max_rows == 0 {
        return Err("certificate row count must be positive".into());
    }
    let mut active = cx.vm.engine.bands.active.borrow_mut();
    let session = active.get(&id).unwrap();
    if session.op.cursor != session.op.total() {
        return Err("level bands unfinished".into());
    }
    if let Some((job, _)) = session.source {
        cx.vm.engine.jobs.status(job)?;
    }
    let checked = if session.op.checked {
        if !cx.vm.engine.bands.cleanup.borrow_mut().sync(cx.vm)? {
            return Ok(cleanup::pending(cx));
        }
        let session = active.get_mut(&id).unwrap();
        let op = &mut session.op;
        let tiles = op.rect.check(cx.vm)?;
        op.changes(tiles);
        let Some(cert) = cleanup::certificate(cx, op, &mut session.census, max_rows)? else {
            return Ok(BridgeOut::Value(api::make_assoc(cx, &[
                ("ready", Val::num(0.)), ("verifying", Val::num(1.)),
            ])));
        };
        Some(cert)
    } else {
        None
    };
    let mut session = active.remove(&id).unwrap();
    drop(active);
    if session.area_views.is_some() {
        let tiles = tiles(cx)?;
        session.op.changes(tiles);
        if session.op.was_resized(tiles) || !session.op.modified.is_empty() || !session.op.skipped.is_empty() {
            session.area_views = None;
        }
    }
    session.op.close(cx.vm);
    if let Some((job, _)) = session.source {
        cx.vm.engine.jobs.unhold_level(job, cx.vm.now.get());
    }
    let result = session.publish(cx)?;
    if let (Some(cert), BridgeOut::Value(list)) = (checked, &result) {
        set(cx, *list, "ready", Val::num(1.));
        set(cx, *list, "certificate", cert);
    }
    Ok(result)
}
pub(super) fn cancel(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let id = handle(cx, a)?;
    let mut active = cx.vm.engine.bands.active.borrow_mut();
    let op = &mut active.get_mut(&id).unwrap().op;
    match &a[1..] {
        [] => (),
        [_, v] => op.reset_to(
            cx.vm,
            Proto {
                class: api::arg_class(cx, a, 1)?,
                area: area(cx, *v)?,
            },
        )?,
        _ => return Err("provide both release turf class and release area".into()),
    }
    let n = op.cancel(cx.vm)?;
    if let Some((job, _)) = active.remove(&id).unwrap().source {
        cx.vm.engine.jobs.unhold_level(job, cx.vm.now.get());
    }
    Ok(BridgeOut::Value(Val::num(n as f32)))
}
