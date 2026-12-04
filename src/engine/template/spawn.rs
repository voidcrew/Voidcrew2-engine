//! Resolve models once per world. A definition error is local to that template.
use super::{Atom, Constant, Template};
use crate::engine::bridge::{self as api, BridgeCx, BridgeEntry, BridgeOut, BridgeResult};
use crate::engine::planet::{bridge::v2::placement, ruins::Placement};
use crate::runtime::{MapMutation, Val, Var, atom_coords, set_loc, vars_known};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

struct Member {
    kind: Val,
    edits: Vec<(u32, Constant)>,
}

struct Model {
    area: Option<Val>,
    turf: Option<Member>,
    objects: Vec<Member>,
}

struct Stamp {
    size: [u16; 2],
    areas: Vec<Val>,
    models: Vec<Model>,
    // File block order, then north to south and west to east as in _tgm_load/_dmm_load.
    cells: Vec<(u16, u16, usize)>,
}

type Definition = Result<Rc<Stamp>, String>;
#[derive(Default)]
pub(crate) struct Registry {
    pub(super) footprints: super::footprint::Cache,
    entries: RefCell<HashMap<u32, (String, Definition)>>,
}

fn kind(cx: &BridgeCx, path: &str) -> Option<Val> {
    let v = cx.vm.text_to_path(path);
    (v.tag != 0).then_some(v)
}

fn member(cx: &BridgeCx, atom: Atom, tag: u8) -> Result<Member, String> {
    let kind = kind(cx, &atom.path)
        .filter(|k| k.tag == tag)
        .ok_or_else(|| format!("unexpected mapped member {}", atom.path))?;
    if matches!(tag, 0x08 | 0x09 | 0x0a)
        && let Some(proc) = cx.vm.find_new_proc(kind.data)
    {
        let path = &cx.vm.proc_paths[proc];
        if !matches!(path.as_str(), "/atom/New" | "/atom/proc/New") {
            return Err(format!("{} requires {path}", atom.path));
        }
    }
    let mut edits = Vec::new();
    for (name, value) in atom.edits {
        // These change identity, containment or list views and cannot be ordinary map overrides.
        if matches!(
            name.as_str(),
            "type" | "loc" | "x" | "y" | "z" | "contents" | "vars" | "parent_type" | "verbs"
        ) {
            return Err(format!("{} has structural edit {name}", atom.path));
        }
        let ids = cx.vm.string_ids(&name);
        let field = ids
            .into_iter()
            .find(|&id| vars_known(cx.frame, kind.data as usize, id))
            .ok_or_else(|| format!("{} has unknown field {name}", atom.path))?;
        edits.push((field, value));
    }
    Ok(Member { kind, edits })
}

fn compile(cx: &BridgeCx, id: u32, path: &str) -> Result<Rc<Stamp>, String> {
    if let Some(base) = kind(cx, "/datum/map_template") {
        for method in ["load", "update_blacklist"] {
            if cx.vm.class_method(id as usize, method)
                != cx.vm.class_method(base.data as usize, method)
            {
                return Err(format!("custom template {method}"));
            }
        }
    }
    let path = cx.vm.resolve_path(path);
    let parsed = std::thread::scope(|scope| {
        scope
            .spawn(move || {
                crate::crash_record::thread_role("template-reader");
                let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
                Template::parse(&text).map_err(|e| e.to_string())
            })
            .join()
    })
    .map_err(|_| "template reader worker failed")??;
    let mut models = Vec::new();
    for m in parsed.models {
        let mut members = m.members;
        let area = members.pop().ok_or("model missing area")?;
        let turf = members.pop().ok_or("model missing turf")?;
        if !area.edits.is_empty() {
            return Err(format!("area overrides on {}", area.path));
        }
        let area = if area.path == "/area/template_noop" {
            None
        } else {
            Some(member(cx, area, 0x0b)?.kind)
        };
        let turf = if turf.path == "/turf/template_noop" {
            None
        } else {
            // The live game's ChangeTurf can observe an override inside New. It must use the DM loader.
            if !turf.edits.is_empty() && cx.vm.proc_index.contains_key("/proc/rd_ruin_live_ground")
            {
                return Err(format!("live turf overrides on {}", turf.path));
            }
            Some(member(cx, turf, 0x0a)?)
        };
        let objects = members
            .into_iter()
            .map(|m| {
                let tag = kind(cx, &m.path)
                    .map(|k| k.tag)
                    .ok_or_else(|| format!("unknown member {}", m.path))?;
                if !matches!(tag, 0x08 | 0x09) {
                    return Err(format!("unexpected movable {}", m.path));
                }
                member(cx, m, tag)
            })
            .collect::<Result<_, _>>()?;
        models.push(Model {
            area,
            turf,
            objects,
        });
    }
    let mut cells = Vec::new();
    let mut seen = BTreeSet::new();
    let mut areas = Vec::new();
    let mut size = [0; 2];
    for b in parsed.blocks {
        if b.origin[2] != 1 {
            return Err("multi-level template".into());
        }
        for row in (0..b.height).rev() {
            for col in 0..b.width {
                let x = u16::try_from(b.origin[0] + col).map_err(|_| "template too wide")?;
                let y = u16::try_from(b.origin[1] + row).map_err(|_| "template too tall")?;
                if !seen.insert((x, y)) {
                    return Err("overlapping blocks".into());
                }
                size[0] = size[0].max(x);
                size[1] = size[1].max(y);
                let model = b.tiles[row as usize * b.width as usize + col as usize];
                if let Some(a) = models[model].area
                    && !areas.contains(&a)
                {
                    areas.push(a);
                }
                cells.push((x - 1, y - 1, model));
            }
        }
    }
    if cells.is_empty() || cells.len() != usize::from(size[0]) * usize::from(size[1]) {
        return Err("empty or sparse footprint".into());
    }
    Ok(Rc::new(Stamp {
        size,
        cells,
        models,
        areas,
    }))
}

fn define(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let id = api::arg_class(cx, args, 0)?;
    let path = api::arg_text(cx, args, 1)?;
    let registry = &cx.vm.engine.templates.entries;
    if !registry.borrow().contains_key(&id) {
        let def = compile(cx, id, &path);
        if let Err(why) = &def {
            crate::engine::report::fallback(cx.vm, "ruin_templates", u64::from(id), || format!("{path}: {why}"));
        }
        registry.borrow_mut().insert(id, (path.clone(), def));
    }
    let entries = registry.borrow();
    let (registered, def) = &entries[&id];
    if *registered != path {
        return Err("template id already registered with another path".into());
    }
    Ok(BridgeOut::Value(match def {
        Ok(s) => api::make_list(cx, &s.areas),
        Err(e) => api::make_text(cx, e),
    }))
}

/// Boot row for `engine::report`.
pub(crate) fn boot_rows(
    vm: &crate::runtime::Vm,
    off: Option<String>,
) -> Vec<(String, crate::engine::report::State, String)> {
    use crate::engine::report::{all, class, row};
    vec![row(vm, "ruin_templates", "ruin", off, || {
        let base = class(vm, "/datum/map_template")?;
        all(["load", "update_blacklist"].map(|m| {
            vm.class_method(base, m).map(|_| ()).ok_or_else(|| format!("missing proc /datum/map_template/{m}"))
        }))
    })]
}

fn constant(cx: &BridgeCx, c: &Constant) -> Val {
    match c {
        Constant::Null => Val::null(),
        Constant::Number(n) => Val::num(*n),
        Constant::Text(s) => api::make_text(cx, s),
        Constant::File(s) => Val {
            tag: 0x27,
            data: cx.vm.alloc_string(s.clone()),
        },
        Constant::Path(s) => kind(cx, s).unwrap_or_else(|| api::make_text(cx, s)),
        Constant::List(items) => {
            let keys: Vec<_> = items.iter().map(|(k, _)| constant(cx, k)).collect();
            let list = api::make_list(cx, &keys);
            for (key, (_, v)) in keys.into_iter().zip(items) {
                if *v != Constant::Null {
                    cx.frame.lists().set_assoc(list.data, key, constant(cx, v));
                }
            }
            list
        }
    }
}

fn initialize_fields(cx: &BridgeCx, id: u32, member: &Member) -> Result<(), String> {
    let obj = Val::object(id);
    cx.vm
        .run_initializers(member.kind.data, obj, cx.depth, Some(cx.frame))?;
    if !member.edits.is_empty() {
        let mut frame = cx.vm.standalone_frame(obj, cx.depth);
        for (field, value) in &member.edits {
            frame.set_cache(obj);
            cx.vm.assign(
                &mut frame,
                Var::Field(*field),
                constant(cx, value),
                cx.depth,
            )?;
        }
    }
    Ok(())
}

struct Target {
    tile: u32,
    area: Option<Val>,
    model: usize,
}

fn targets(cx: &BridgeCx, stamp: &Stamp, plan: Placement, map: Val) -> Result<Vec<Target>, String> {
    if stamp.size != [plan.rect.width, plan.rect.height] {
        return Err("planned size differs from file".into());
    }
    let mut areas = HashMap::new();
    let mut origin = None;
    for (k, v) in api::assoc_items(cx, map)? {
        if k.tag == 0x06 && cx.vm.string_of(k.data) == "origin" {
            if v.tag != 0x29 || cx.frame.heap().kind_of(v.data) != 0x0a {
                return Err("origin must be a live turf".into());
            }
            origin = atom_coords(cx.frame, v.data);
        } else if k.tag == 0x0b && v.tag == 0x29 && cx.frame.heap().class_of(v.data) == Some(k.data)
        {
            areas.insert(k.data, v);
        } else {
            return Err("invalid area binding".into());
        }
    }
    let (x, y, z) = origin.ok_or("missing planet origin")?;
    let mut targets = Vec::with_capacity(stamp.cells.len());
    for &(dx, dy, model) in &stamp.cells {
        let tx = x
            .checked_add(i32::from(plan.rect.x) + i32::from(dx))
            .ok_or("x overflow")?;
        let ty = y
            .checked_add(i32::from(plan.rect.y) + i32::from(dy))
            .ok_or("y overflow")?;
        let tile = cx
            .vm
            .turf_at(tx, ty, z)
            .filter(|id| cx.frame.heap().kind_of(*id) == 0x0a)
            .ok_or("template leaves live map")?;
        if !cx
            .frame
            .heap()
            .loc_of(tile)
            .is_some_and(|a| cx.frame.heap().kind_of(a) == 0x0b)
        {
            return Err("target turf has no live area".into());
        }
        let area = stamp.models[model]
            .area
            .map(|a| areas.get(&a.data).copied().ok_or("missing area instance"))
            .transpose()?;
        targets.push(Target { tile, area, model });
    }
    Ok(targets)
}

/// Native cold-ground commit. Live game turfs carry lighting, signals and layered baseturfs.
/// Their game hook publishes those transfers while the native side owns the area membership.
fn ground(cx: &BridgeCx, t: &Target, m: &Model, hook: Option<usize>) -> Result<(), String> {
    if t.area.is_none() && m.turf.is_none() {
        return Ok(());
    }
    let f = cx.frame;
    let tile = Val::object(t.tile);
    let old = f
        .heap()
        .loc_of(t.tile)
        .map(Val::object)
        .ok_or("target turf has no area")?;
    let area = t.area.unwrap_or(old);
    if t.area.is_some() {
        set_loc(f, t.tile, area);
    }
    if let Some(proc) = hook {
        cx.vm.call_frame(
            proc,
            vec![
                tile,
                t.area.unwrap_or_else(Val::null),
                old,
                m.turf.as_ref().map_or_else(Val::null, |m| m.kind),
            ],
            cx.depth + 1,
            Val::null(),
            f,
        )?;
    } else if let Some(turf) = &m.turf {
        f.heap().replace(
            t.tile,
            turf.kind.data,
            &[(cx.vm.type_field, turf.kind), (f.world.loc_id_spatial, area)],
        );
        f.world.dir_set.init_image_family(t.tile, turf.kind.data);
        f.world.note_mutation(MapMutation::Visual(t.tile));
        initialize_fields(cx, t.tile, turf)?;
    }
    Ok(())
}

fn spawn(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let plan = placement(cx, args, false)?;
    let def = cx
        .vm
        .engine
        .templates
        .entries
        .borrow()
        .get(&plan.kind)
        .map(|(_, d)| d.clone());
    let stamp = match def {
        Some(Ok(s)) => s,
        Some(Err(e)) => return Ok(BridgeOut::Value(api::make_text(cx, &e))),
        None => {
            return Ok(BridgeOut::Value(api::make_text(
                cx,
                "template not registered",
            )));
        }
    };
    let targets = match targets(cx, &stamp, plan, args[2]) {
        Ok(t) => t,
        Err(e) => return Ok(BridgeOut::Value(api::make_text(cx, &e))),
    };
    placement(cx, args, true)?;
    let hook = cx.vm.proc_index.get("/proc/rd_ruin_live_ground").copied();
    let f = cx.frame;
    let mut objects = Vec::new();
    for target in targets {
        let model = &stamp.models[target.model];
        ground(cx, &target, model, hook)?;
        for obj in &model.objects {
            let id = f
                .heap()
                .alloc(obj.kind.data, &[(cx.vm.type_field, obj.kind)]);
            f.world.dir_set.init_image_family(id, obj.kind.data);
            f.world.note_mutation(MapMutation::Created(id));
            set_loc(f, id, Val::object(target.tile));
            initialize_fields(cx, id, obj)?;
            objects.push(Val::object(id));
        }
    }
    let batches: Vec<_> = objects
        .chunks(256)
        .map(|batch| api::make_list(cx, batch))
        .collect();
    Ok(BridgeOut::Value(api::make_list(cx, &batches)))
}

pub(crate) fn entries() -> &'static [BridgeEntry] {
    &[
        BridgeEntry {
            name: "rd_template_define",
            system: "ruin",
            min_args: 2,
            max_args: 2,
            call: define,
        },
        BridgeEntry {
            name: "rd_ruin_spawn",
            system: "ruin",
            min_args: 3,
            max_args: 3,
            call: spawn,
        },
        BridgeEntry { name: "rd_template_footprint", system: "ruin", min_args: 4, max_args: 4, call: super::footprint::read },
    ]
}
