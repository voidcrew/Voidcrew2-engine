//! Validate all coordinates and bindings before replacing any turf.
use super::bridge::{Output, class, job, record, uint};
use crate::engine::bridge::{self as api, BridgeCx, BridgeOut, BridgeResult};
use crate::engine::metrics::{Stage, Timer};
use crate::runtime::{
    Frame, MapMutation, Val, alloc_creation_seq, object_loc, object_tag, set_loc,
};
use std::collections::HashMap;

struct Tile {
    id: u32,
    class: u32,
    area: Val,
    biome: Val,
    field: u32,
}

fn area(cx: &BridgeCx, v: Val, name: &str) -> Result<Val, String> {
    if v.tag == 0x29 && object_tag(cx.frame, v.data) == 0x0b {
        Ok(v)
    } else {
        Err(format!("{name} must be a live area"))
    }
}

fn targets(cx: &BridgeCx, out: &Output, args: &[Val]) -> Result<Vec<Tile>, String> {
    let level = &out.planet.levels[0];
    let z = uint(args[1], "z", 1, i32::MAX as u32)? as i32;
    let x = uint(args[2], "x", 1, i32::MAX as u32)? as i32;
    let y = uint(args[3], "y", 1, i32::MAX as u32)? as i32;
    let row = uint(args[5], "row", 0, u32::from(level.height))?;
    let count = uint(args[6], "nrows", 0, u32::from(level.height) - row)?;
    let (w, h, d) = cx.vm.world.grid.borrow().dimensions;
    if z > d
        || x > w
        || i32::from(level.width) - 1 > w - x
        || y > h
        || i32::from(level.height) - 1 > h - y
    {
        return Err("planet rectangle leaves the map".into());
    }
    let [surface, cave, field, biomes] =
        record(cx, args[4], ["surface", "cave", "biome_var", "biomes"])?;
    let areas = [area(cx, surface, "surface")?, area(cx, cave, "cave")?];
    let name = api::arg_text(cx, &[field], 0).map_err(|_| "biome_var must be a field name")?;
    let aliases = cx.vm.string_ids(&name);
    let builtins = cx.frame.builtin_var_ids.get(&0x0a);
    if aliases.is_empty()
        || builtins.is_some_and(|fields| aliases.iter().any(|id| fields.contains(id)))
    {
        return Err(format!(
            "biome_var '{name}' must name a declared turf variable"
        ));
    }
    let mut fields = HashMap::new();
    for &t in out.counts.keys() {
        let declared = &cx.frame.class_var_order[t as usize];
        let id = aliases
            .iter()
            .find(|id| declared.contains(id))
            .ok_or_else(|| {
                format!(
                    "biome_var '{name}' missing on {}",
                    cx.vm.class_paths[t as usize]
                )
            })?;
        fields.insert(t, *id);
    }
    let mut instances = HashMap::new();
    for (key, value) in api::assoc_items(cx, biomes)? {
        let k = class(cx, key, 0x20, "biome")?;
        if api::arg_object(cx, &[value], 0).is_err() || !cx.vm.istype_value(cx.frame, value, key) {
            return Err(format!(
                "biomes entry {} must be a live matching datum",
                cx.vm.class_paths[k as usize]
            ));
        }
        instances.insert(k, value);
    }
    let mut tiles = Vec::with_capacity(level.width as usize * count as usize);
    for dy in row..row + count {
        for dx in 0..level.width {
            let i = dy as usize * usize::from(level.width) + usize::from(dx);
            let tx = x + i32::from(dx);
            let ty = y + dy as i32;
            let id = cx
                .vm
                .turf_at(tx, ty, z)
                .filter(|&id| object_tag(cx.frame, id) == 0x0a)
                .ok_or_else(|| format!("target ({tx},{ty},{z}) is not a turf"))?;
            let class = level.turf[i];
            let key = out.definition.spec.biomes[usize::from(level.biome[i])].key;
            let biome = *instances.get(&key).ok_or_else(|| {
                format!("missing biome datum {}", cx.vm.class_paths[key as usize])
            })?;
            tiles.push(Tile {
                id,
                class,
                area: areas[level.area[i] as usize],
                biome,
                field: fields[&class],
            });
        }
    }
    Ok(tiles)
}

fn move_areas(f: &Frame, tiles: &[Tile]) {
    for tile in tiles {
        if object_loc(f, tile.id) != Some(tile.area.data) {
            set_loc(f, tile.id, tile.area);
        }
    }
}

pub(super) fn apply(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let h = job(cx, args[0])?;
    let _timer = Timer::start(Stage::Commit);
    let tiles = cx
        .vm
        .engine
        .jobs
        .with_output(h, |out: &Output| targets(cx, out, args))??;
    let f = cx.frame;
    move_areas(f, &tiles);
    // Make the complete batch structurally consistent before an initializer can observe it.
    {
        let mut objects = f.objects.borrow_mut();
        for tile in &tiles {
            let slot = &mut objects[tile.id as usize];
            // The map owns turf.loc. Exclude it from clear()'s DM reference decrements.
            slot.fields.insert_untracked(f.loc_id_spatial, Val::null());
            slot.fields.clear();
            slot.class_id = tile.class;
            slot.created = alloc_creation_seq(&f.world);
            slot.fields.insert(
                cx.vm.type_field,
                Val {
                    tag: 0x0a,
                    data: tile.class,
                },
            );
            slot.fields.insert_untracked(f.loc_id_spatial, tile.area);
            f.world.dir_set.init_image_family(tile.id, tile.class);
            f.world.note_mutation(MapMutation::Visual(tile.id));
        }
    }
    for tile in &tiles {
        cx.vm
            .run_initializers(tile.class, Val::object(tile.id), cx.depth, Some(f))?;
        f.objects.borrow_mut()[tile.id as usize]
            .fields
            .insert(tile.field, tile.biome);
    }
    cx.vm.engine.jobs.record_commit(cx.vm.now.get(), h)?;
    Ok(BridgeOut::Value(Val::num(tiles.len() as f32)))
}
