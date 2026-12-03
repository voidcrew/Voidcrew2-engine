use super::*;

pub(super) fn release_rect(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let mut session = prepare_release(cx, a)?;
    session.advance(cx, u16::MAX, None)?;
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
                (
                    "previous_areas",
                    object_list(cx, stats.previous_areas.clone()),
                ),
                ("ms", api::make_num(stats.ms)),
                ("area_tiles", areas),
            ],
        );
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
    next: std::cell::Cell<u32>,
    current: std::cell::RefCell<Option<(u32, Session)>>,
}

impl Sessions {
    pub(crate) fn roots(&self, visit: &mut impl FnMut(Val)) -> Option<()> {
        if let Some((_, s)) = &*self.current.try_borrow().ok()? {
            s.op.visit_roots(visit);
            if let Some(r) = &s.receipt {
                for v in [r.air, r.lighting, r.sources, r.eager, r.masks] {
                    visit(v);
                }
            }
        }
        Some(())
    }
}
struct Session {
    receipt: Option<Receipt>,
    census: cleanup::Census,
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
    ) -> Result<Vec<u32>, String> {
        if rows == 0 {
            return Err("row count must be positive".into());
        }
        let start = Instant::now();
        let mut changes = Vec::new();
        let step = if budget.is_some() { 1 } else { rows };
        for _ in 0..rows.div_ceil(step) {
            changes.extend(self.op.advance(cx.vm, step)?);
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

    let reset = match &a[6..] {
        [] => None,
        [_, v] => Some(Proto {
            class: api::arg_class(cx, a, 6)?,
            area: area(cx, *v)?,
        }),
        _ => return Err("provide both release turf class and release area".into()),
    };
    let (r, install, convert_ms) = if let Ok(data) =
        cx.vm
            .engine
            .jobs
            .with_output(job, |levels: &Vec<bands::Fixture>| {
                let d = levels.get(index).ok_or("missing job level")?;
                let (w, h) = d.dims();
                let r = Rect { z, x, y, w, h };
                Ok::<_, String>((r, d.resolve(cx.vm, r, &areas)?, None))
            }) {
        data?
    } else {
        let (r, i, ms) =
            crate::engine::planet::bridge::v2::prepare_level(cx, job, index, z, x, y, &areas)?;
        (r, i, Some(ms))
    };
    let mut op = bands::Operation::commit(cx.vm, r, install, reset)?;
    op.ms = start.elapsed().as_secs_f64() * 1000. - convert_ms.unwrap_or(0.);
    Ok(Session {
        op,
        source: Some((job, index)),
        convert_ms,
        receipt: Some(Receipt::new(cx)),
        census: cleanup::Census::default(),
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
    })
}

pub(super) fn commit(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let mut session = prepare_commit(cx, a)?;
    session.advance(cx, u16::MAX, None)?;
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
    session.op.watch(cx.vm)?;
    if let Some((job, _)) = session.source {
        cx.vm.engine.jobs.hold_level(job);
    }
    sessions.current.replace(Some((id, session)));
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
    begin(cx, session)
}
fn handle(cx: &BridgeCx, a: &[Val]) -> Result<u32, String> {
    let n = u32::try_from(api::arg_int(cx, a, 0)?).map_err(|_| "invalid band handle")?;
    if cx
        .vm
        .engine
        .bands
        .current
        .borrow()
        .as_ref()
        .is_some_and(|(id, _)| *id == n)
    {
        Ok(n)
    } else {
        Err("unknown or closed level band handle".into())
    }
}
pub(super) fn band(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    handle(cx, a)?;
    let rows = word(cx, a, 1)?;
    let budget = if a.len() == 3 {
        let us = u64::try_from(api::arg_int(cx, a, 2)?)
            .ok()
            .filter(|&n| n > 0)
            .ok_or("allowance must be positive")?;
        Some(std::time::Duration::from_micros(us))
    } else {
        None
    };
    let mut current = cx.vm.engine.bands.current.borrow_mut();
    let (_, session) = current.as_mut().unwrap();
    if let Some((job, _)) = session.source {
        cx.vm.engine.jobs.status(job)?;
    }
    if session.op.checked && !cx.vm.engine.bands.cleanup.borrow_mut().sync(cx.vm)? {
        return Ok(cleanup::pending(cx));
    }
    let rows = if session.op.checked {
        rows.min(4096 / session.op.rect.w)
    } else {
        rows
    };
    let conflicts = session.advance(cx, rows, budget)?;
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
    handle(cx, a)?;
    let max_rows = if a.len() == 2 { word(cx, a, 1)? } else { u16::MAX };
    if max_rows == 0 {
        return Err("certificate row count must be positive".into());
    }
    let mut current = cx.vm.engine.bands.current.borrow_mut();
    let (_, session) = current.as_ref().unwrap();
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
        let session = &mut current.as_mut().unwrap().1;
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
    let (_, mut session) = current.take().unwrap();
    drop(current);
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
    handle(cx, a)?;
    let mut current = cx.vm.engine.bands.current.borrow_mut();
    let op = &mut current.as_mut().unwrap().1.op;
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
    if let Some((job, _)) = current.take().unwrap().1.source {
        cx.vm.engine.jobs.unhold_level(job, cx.vm.now.get());
    }
    Ok(BridgeOut::Value(Val::num(n as f32)))
}
