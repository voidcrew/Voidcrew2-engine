use super::*;
use crate::engine::{
    bridge as api,
    jobs::JobSystem,
    level,
    tiles::{Proto, TileMap},
};
use crate::runtime::{Frame, Val, Var, WORLD, byondapi::ApiCall, set_loc, set_var, with_test_vm};
use std::rc::Rc;

const W: i32 = 22;
const H: i32 = 9;
const N: fn(f32) -> Val = Val::num;

fn text(vm: &Vm, s: &str) -> Val {
    Val {
        tag: 6,
        data: vm.alloc_string(s.into()),
    }
}
pub(crate) fn call(vm: &Vm, name: &str, args: &[Val]) -> Result<Val, String> {
    let frame = vm.standalone_frame(WORLD, 0);
    match api::try_call(
        vm,
        &frame,
        0,
        text(vm, "rustdream"),
        text(vm, &format!("byond:{name}")),
        args,
    )
    .unwrap()?
    {
        ApiCall::Value(v) => Ok(v),
        _ => panic!("unexpected parked light call"),
    }
}
fn tile(vm: &Vm, (x, y, z): Coords) -> Val {
    Val::object(vm.turf_at(x, y, z).unwrap())
}
fn list(vm: &Vm, vals: &[Val]) -> Val {
    Val {
        tag: 0x28,
        data: vm.lists().create(vals.to_vec(), false),
    }
}
fn write(f: &mut Frame, object: Val, field: u32, value: f32) {
    f.set_cache(object);
    set_var(f, Var::Field(field), N(value));
}

pub(crate) fn fixture(workers: usize, test: impl FnOnce(&Vm, Proto)) {
    with_test_vm(|vm| {
        vm.engine.jobs = JobSystem::new(workers);
        for f in ["luminosity", "dynamic_lumcount", "flags_1", "invisibility"] {
            text(vm, f);
        }
        let area = vm.heap().alloc(vm.world.default_area, &[]);
        let proto = Proto {
            class: vm.world.default_turf,
            area,
        };
        let world = Rc::get_mut(&mut vm.world).unwrap();
        let tiles = Rc::new(TileMap::new(
            vm.type_field,
            vm.density_id,
            vm.opacity_id,
            vec![],
            world.ref_counts.clone(),
            world.next_object_creation.clone(),
        ));
        tiles.resize_xy(W as u16, H as u16);
        tiles.grow_z(2, proto);
        world.tiles = Some(tiles.clone());
        world.bindings = tiles.bindings.clone();
        let grid = world.grid.get_mut();
        grid.dimensions = (W, H, 2);
        grid.positions.tiles = Some(tiles.clone());
        grid.turfs.clear();
        world.contents.get_mut().tiles = Some(tiles);
        let _binding = vm.exec.bind_world(&vm.world);
        test(vm, proto);
    });
}

#[derive(Clone)]
struct Lamp {
    atom: Val,
    at: Coords,
    range: f32,
    power: f32,
    rgb: [u8; 3],
    offset: [f32; 2],
    angle: f32,
    height: f32,
}

#[test]
fn ambient_bleed_uses_current_neighbor_receiver_area_and_type() {
    fixture(0, |vm, proto| {
        let ambient = text(vm, "ambient_lighting").data;
        let alpha = text(vm, "base_lighting_alpha").data;
        let static_light = text(vm, "static_lighting").data;
        let candidate = tile(vm, (2, 2, 1));
        let excluded = vm.text_to_path("/obj/probe");
        let check = |point, excluded| {
            call(vm, "rd_light_bleed_target_near", &[tile(vm, point), excluded]).unwrap().truthy()
        };
        assert!(!check((1, 1, 1), excluded));
        call(vm, "rd_light_region", &[1., 2., 2., 1., 1., 1.].map(N)).unwrap();
        assert!(check((1, 1, 1), excluded));
        assert!(!check((1, 1, 1), vm.text_to_path("/turf")));
        assert!(!check((1, 1, 2), excluded));
        vm.heap().set(proto.area, ambient, N(1.));
        vm.heap().set(proto.area, alpha, N(160.));
        assert!(!check((1, 1, 1), excluded));
        let neighborhood = [tile(vm, (1, 1, 1)), N(0.), N(1.)];
        assert!(call(vm, "rd_light_boundary_work", &neighborhood).unwrap().truthy());
        vm.heap().set(proto.area, static_light, N(1.));
        assert!(!call(vm, "rd_light_boundary_work", &neighborhood).unwrap().truthy());
        assert!(check((1, 1, 1), excluded));
        let dark = vm.heap().alloc(vm.world.default_area, &[]);
        set_loc(&vm.standalone_frame(WORLD, 0), candidate.data, Val::object(dark));
        vm.heap().set(proto.area, static_light, N(0.));
        assert!(check((1, 1, 1), excluded));
        call(vm, "rd_light_region", &[1., 2., 2., 1., 1., 0.].map(N)).unwrap();
        assert!(!check((1, 1, 1), excluded));
    });
}
impl Lamp {
    fn row(&self, vm: &Vm) -> Vec<Val> {
        let [r, g, b] = self.rgb;
        vec![
            self.atom,
            N(self.range),
            N(self.power),
            text(vm, &format!("#{r:02x}{g:02x}{b:02x}")),
            N(self.height),
            N(4.),
            N(self.angle),
            N(self.offset[0]),
            N(self.offset[1]),
        ]
    }
}

// Direct transcription of impacted_corners, generate_sheet and APPLY_CORNER.
// The reference uses the ordinary VM view() opcode's turf list and an explicit
// distance/angle calculation. It never reads a native footprint or page.
fn dm_sums(vm: &Vm, lamps: &[Lamp], fully_opaque: &BTreeSet<Coords>) -> BTreeMap<Coords, Rgb> {
    let f = vm.standalone_frame(WORLD, 0);
    let lum = vm.string_ids("luminosity")[0];
    let mut sums = BTreeMap::new();
    for l in lamps {
        let origin = tile(vm, l.at);
        let working = (l.range + l.offset[0].abs().max(l.offset[1].abs()).ceil()).ceil();
        let previous = vm.heap().set(origin.data, lum, N(working.min(127.)));
        let items = vm.range_items(&f, N(working), origin, false, true).unwrap();
        if let Some(v) = previous {
            vm.heap().set(origin.data, lum, v);
        } else {
            vm.heap().unset(origin.data, lum);
        }
        let mut found = BTreeSet::new();
        for t in items {
            if vm.heap().kind_of(t.data) != 0x0a {
                continue;
            }
            let p = vm.world.grid.borrow().positions.coords(t.data).unwrap();
            if fully_opaque.contains(&p) {
                continue;
            }
            for dx in [-1, 0] {
                for dy in [-1, 0] {
                    found.insert((p.0 + dx, p.1 + dy, p.2));
                }
            }
        }
        for key in found {
            let dx = f64::from(key.0 - l.at.0) + 0.5 + f64::from(l.offset[0]);
            let dy = f64::from(key.1 - l.at.1) + 0.5 + f64::from(l.offset[1]);
            let mut strength = (1.
                - (dx * dx + dy * dy + f64::from(l.height)).sqrt() / f64::from(l.range.max(1.)))
            .max(0.);
            if l.angle > 0. && l.angle < 360. {
                // The fixture points east. Dot with unit east independently of dir2angle.
                let delta = (dx / dx.hypot(dy)).clamp(-1., 1.).acos().to_degrees();
                strength *= (1. - (delta - f64::from(l.angle) / 2.).max(0.) / 30.).max(0.);
            }
            let rgb = sums.entry(key).or_insert([0.; 3]);
            for (i, channel) in rgb.iter_mut().enumerate() {
                *channel += (strength * f64::from(l.power) * f64::from(l.rgb[i]) / 255.) as f32;
            }
        }
    }
    sums
}

type CornerViews = BTreeMap<u32, [(Rgb, bool); 4]>;
fn compare(
    vm: &Vm,
    lamps: &[Lamp],
    walls: &BTreeSet<Coords>,
    saved: &mut Vec<u32>,
    previous: &mut CornerViews,
) {
    let mut changed = BTreeSet::new();
    let expected = dm_sums(vm, lamps, walls);
    vm.advance_tick();
    let lights = vm.world.lighting.get().unwrap().borrow();
    for y in 0..=H {
        for x in 0..=W {
            let p = (x, y, 1);
            let want = expected.get(&p).copied().unwrap_or([0.; 3]);
            let got = lights.raw(p);
            for i in 0..3 {
                assert!(
                    (want[i] - got[i]).abs() <= 1. / 64.,
                    "{p:?} channel {i}: {want:?} vs {got:?}"
                );
                saved.push(got[i].to_bits());
            }
            if x > 0 && y > 0 {
                let render = lights.tile(p).unwrap();
                let id = tile(vm, p).data;
                let caches = corners(p).map(|c| display(lights.raw(c)));
                if previous.insert(id, caches) != Some(caches) {
                    changed.insert(id);
                }
                let mut raw = 0.;
                let mut visible = false;
                for (i, (dx, dy)) in [(-1, -1), (0, -1), (-1, 0), (0, 0)].into_iter().enumerate() {
                    let c = expected
                        .get(&(x + dx, y + dy, 1))
                        .copied()
                        .unwrap_or([0.; 3]);
                    raw += c.iter().sum::<f32>();
                    let m = c.into_iter().fold(f32::NEG_INFINITY, f32::max);
                    visible |= (m * 64. + 0.5).floor() > 0.;
                    for (v, actual) in c.into_iter().zip(render.colors[i]) {
                        let rounded = (v / m.max(1.) * 64. + 0.5).floor() / 64.;
                        assert!((rounded - actual).abs() <= 1. / 64.);
                        saved.push(actual.to_bits());
                    }
                }
                assert_eq!(visible, render.lit);
                let lum = lights.lum(p, 0.1, 1.3, 0.18).unwrap();
                assert!((lum - ((raw / 12. - 0.1) / 1.2 + 0.18).clamp(0., 1.)).abs() <= 1. / 64.);
                saved.push(lum.to_bits());
            }
        }
    }
    drop(lights);
    let mut dirty = BTreeSet::new();
    loop {
        let rows = call(vm, "rd_light_drain", &[N(13.)]).unwrap();
        let rows = vm.lists().items(rows.data);
        if rows.is_empty() {
            break;
        }
        assert!(rows.len() <= 13);
        for row in rows {
            let vals = vm.lists().items(row.data);
            assert_eq!(vals.len(), 14);
            assert!(dirty.insert(vals[0].data));
            let direct = call(vm, "rd_light_colors", &vals[..1]).unwrap();
            assert_eq!(&vals[1..], vm.lists().items(direct.data));
            saved.extend(vals.iter().map(|v| v.data));
        }
    }
    assert_eq!(dirty, changed);
    saved.push(u32::MAX);
}

#[test]
fn dm_corner_sums_movement_opacity_and_worker_order() {
    let mut reference = None;
    for workers in [1, 8] {
        fixture(workers, |vm, proto| {
            let mut saved = Vec::new();
            let mut previous = CornerViews::new();
            let mut f = vm.standalone_frame(WORLD, 0);
            let holder = vm.heap().alloc(3, &[]);
            let torch = Val::object(vm.heap().alloc(3, &[]));
            let door = Val::object(vm.heap().alloc(3, &[]));
            let door_at = (15, 5, 1);
            let first = (12, 5, 1);
            set_loc(&f, holder, tile(vm, first));
            set_loc(&f, torch.data, Val::object(holder));
            set_loc(&f, door.data, tile(vm, door_at));
            write(&mut f, door, vm.opacity_id, 1.);
            let mut walls = BTreeSet::new();
            for y in 1..=H {
                let p = (15, y, 1);
                walls.insert(p);
                if p != door_at {
                    write(&mut f, tile(vm, p), vm.opacity_id, 1.);
                }
            }
            vm.heap()
                .set(proto.area, vm.string_ids("luminosity")[0], N(1.));
            let mut lamps = vec![
                Lamp {
                    atom: torch,
                    at: first,
                    range: 8.,
                    power: 2.,
                    rgb: [255, 68, 0],
                    offset: [-0.25, 0.],
                    angle: 100.,
                    height: 1.,
                },
                Lamp {
                    atom: tile(vm, (19, 4, 1)),
                    at: (19, 4, 1),
                    range: 3.8,
                    power: 1.2,
                    rgb: [0, 120, 255],
                    offset: [0., 0.],
                    angle: 360.,
                    height: 0.,
                },
                Lamp {
                    atom: tile(vm, (12, 6, 1)),
                    at: (12, 6, 1),
                    range: 2.5,
                    power: -0.6,
                    rgb: [32, 255, 16],
                    offset: [0., 0.],
                    angle: 360.,
                    height: -0.5,
                },
            ];
            assert_eq!(call(vm, "rd_light_lum", &[tile(vm, first)]).unwrap(), N(1.));
            assert!(vm.world.lighting.get().is_none());
            call(
                vm,
                "rd_light_region",
                &[N(1.), N(1.), N(1.), N(W as f32), N(H as f32), N(1.)],
            )
            .unwrap();
            let rows: Vec<_> = lamps.iter().map(|l| list(vm, &l.row(vm))).collect();
            let bad = list(vm, &[rows[0], N(7.)]);
            assert!(call(vm, "rd_light_batch", &[bad]).is_err());
            assert_eq!(call(vm, "rd_light_pending", &[]).unwrap(), N(0.));
            call(vm, "rd_light_batch", &[list(vm, &rows)]).unwrap();
            compare(vm, &lamps, &walls, &mut saved, &mut previous);
            let behind = (16, 5, 1);
            assert_eq!(vm.world.lighting.get().unwrap().borrow().raw(behind)[0], 0.);
            // The held light follows a moving host without a new rd_light_set call.
            lamps[0].at = (13, 5, 1);
            set_loc(&f, holder, tile(vm, lamps[0].at));
            compare(vm, &lamps, &walls, &mut saved, &mut previous);
            write(&mut f, door, vm.opacity_id, 0.);
            walls.remove(&door_at);
            compare(vm, &lamps, &walls, &mut saved, &mut previous);
            assert!(vm.world.lighting.get().unwrap().borrow().raw(behind)[0] > 0.);
            // Moving an opaque movable invalidates both ends, including a
            // formerly hidden corner with no contribution recorded there.
            write(&mut f, door, vm.opacity_id, 1.);
            let new_door = (13, 6, 1);
            set_loc(&f, door.data, tile(vm, new_door));
            walls.insert(new_door);
            compare(vm, &lamps, &walls, &mut saved, &mut previous);
            lamps[0].rgb = [20, 255, 90];
            call(vm, "rd_light_set", &lamps[0].row(vm)).unwrap();
            compare(vm, &lamps, &walls, &mut saved, &mut previous);
            vm.delete_movable(&f, holder);
            lamps.remove(0);
            compare(vm, &lamps, &walls, &mut saved, &mut previous);
            call(vm, "rd_light_remove", &[lamps.pop().unwrap().atom]).unwrap();
            compare(vm, &lamps, &walls, &mut saved, &mut previous);
            assert_eq!(&saved, reference.get_or_insert_with(|| saved.clone()));
        });
    }
}

#[test]
fn stack_portals_partial_release_and_shared_corners() {
    fixture(2, |vm, proto| {
        let lower = (16, 4, 1);
        let upper = (16, 4, 2);
        let source = tile(vm, upper);
        call(
            vm,
            "rd_light_region",
            &[N(1.), N(1.), N(1.), N(W as f32), N(H as f32), N(1.)],
        )
        .unwrap();
        call(
            vm,
            "rd_light_set",
            &[source, N(4.), N(3.), text(vm, "white")],
        )
        .unwrap();
        call(vm, "rd_light_stack", &[N(2.), N(1.), N(1.), N(0.)]).unwrap();
        call(
            vm,
            "rd_light_links",
            &[source, N(1.), tile(vm, lower), Val::null()],
        )
        .unwrap();
        vm.advance_tick();
        assert!(
            call(vm, "rd_light_lum", &[tile(vm, lower)])
                .unwrap()
                .as_f32()
                > 0.5
        );
        let p = (18, 4, 1);
        call(
            vm,
            "rd_light_set",
            &[tile(vm, p), N(3.), N(1.), text(vm, "red")],
        )
        .unwrap();
        vm.advance_tick();
        level::release(vm, 2, 16, 4, 1, 1, proto).unwrap();
        vm.advance_tick();
        let lights = vm.world.lighting.get().unwrap().borrow();
        assert_eq!(lights.raw(lower)[1], 0.);
        assert!(lights.raw(lower)[0] > 0.);
        assert!(lights.pages.keys().all(|k| k.2 == 1));
        drop(lights);
        level::release(vm, 1, 1, 1, W as u16, H as u16, proto).unwrap();
        let lights = vm.world.lighting.get().unwrap().borrow();
        assert!(lights.pages.is_empty() && lights.effects.is_empty() && lights.watchers.is_empty());
        assert!(lights.receivers.0.is_empty() && lights.dirty.0.is_empty());
        assert!(lights.topology.tiles.is_empty());
    });
}

#[test]
fn partial_border_stops_view_but_can_supply_its_own_corners() {
    fixture(1, |vm, proto| {
        let mut frame = vm.standalone_frame(WORLD, 0);
        let origin = tile(vm, (3, 5, 1));
        let door = Val::object(vm.heap().alloc(3, &[]));
        let aperture = tile(vm, (4, 5, 1));
        let directional = text(vm, "directional_opacity").data;
        let base_lum = vm.string_ids("luminosity")[0];
        vm.heap().set(proto.area, base_lum, N(1.));
        for y in 1..=H {
            if y == 5 {
                continue;
            }
            let wall = tile(vm, (4, y, 1));
            write(&mut frame, wall, vm.opacity_id, 1.);
            write(&mut frame, wall, directional, 15.);
        }
        set_loc(&frame, door.data, aperture);
        write(&mut frame, door, vm.opacity_id, 1.);
        write(&mut frame, door, vm.string_ids("flags_1")[0], 2.);
        write(&mut frame, aperture, directional, 4.);
        call(vm, "rd_light_set", &[origin, N(5.), N(1.), Val::null()]).unwrap();
        vm.advance_tick();
        let reg = vm.world.lighting.get().unwrap();
        assert!(reg.borrow().raw((4, 5, 1))[0] > 0.);
        assert_eq!(reg.borrow().raw((5, 5, 1)), [0.; 3]);
        write(&mut frame, aperture, directional, 15.);
        vm.advance_tick();
        assert_eq!(reg.borrow().raw((4, 5, 1)), [0.; 3]);

        // Bulk appearance assignment bypasses DM's ordinary field setter.
        let clear = Val::object(vm.heap().alloc(3, &[]));
        vm.heap().set(clear.data, vm.opacity_id, N(0.));
        vm.write_appearance(&frame, door.data, clear);
        assert_eq!(call(vm, "rd_light_pending", &[]).unwrap(), N(1.));
        vm.advance_tick();
        assert!(reg.borrow().raw((5, 5, 1))[0] > 0.);

        // Negative and positive ties in DM round(x,1/64) go towards +infinity.
        assert_eq!(
            display([-1. / 128., 1. / 128., 3. / 128.]),
            ([0., 1. / 64., 2. / 64.], true)
        );
        assert_eq!(display([4., 2., 1.]), ([1., 0.5, 0.25], true));
        // Disabling a receiver produces exactly one removal row even when it was dark.
        let args = [N(1.), N(5.), N(5.), N(1.), N(1.), N(1.)];
        call(vm, "rd_light_region", &args).unwrap();
        assert_eq!(
            call(vm, "rd_light_receiver", &[tile(vm, (5, 5, 1))]).unwrap(),
            N(1.)
        );
        call(vm, "rd_light_drain", &[N(1.)]).unwrap();
        call(vm, "rd_light_region", &args).unwrap();
        assert!(
            vm.lists()
                .items(call(vm, "rd_light_drain", &[N(1.)]).unwrap().data)
                .is_empty()
        );
        let mut off = args;
        off[5] = N(0.);
        call(vm, "rd_light_region", &off).unwrap();
        let rows = vm
            .lists()
            .items(call(vm, "rd_light_drain", &[N(1.)]).unwrap().data);
        assert_eq!(rows.len(), 1);
        assert_eq!(vm.lists().items(rows[0].data), [tile(vm, (5, 5, 1))]);
        assert_eq!(
            call(vm, "rd_light_lum", &[tile(vm, (5, 5, 1))]).unwrap(),
            N(1.)
        );
    });
}

#[test]
fn bordered_transfer_matches_the_full_generation_and_preserves_the_far_cursor() {
    type Row = (Coords, Vec<Val>);
    let mut reference = None;
    for (scoped, workers) in [(false, 0), (true, 1), (true, 6)] {
        fixture(workers, |vm, proto| {
            let f = vm.standalone_frame(WORLD, 0);
            let lights = |name: &str, args: &[Val]| call(vm, name, args).unwrap();
            let drain = |limit| lights("rd_light_drain", &[N(limit)]);
            let rows = |value: Val| -> Vec<Row> {
                vm.lists()
                    .items(value.data)
                    .into_iter()
                    .map(|v| {
                        let values = vm.lists().items(v.data);
                        (
                            vm.world
                                .grid
                                .borrow()
                                .positions
                                .coords(values[0].data)
                                .unwrap(),
                            values[1..].to_vec(),
                        )
                    })
                    .collect()
            };
            let register = |p, enabled| {
                let (x, y, z) = p;
                lights(
                    "rd_light_region",
                    &[
                        N(z as f32),
                        N(x as f32),
                        N(y as f32),
                        N(1.),
                        N(1.),
                        N(enabled),
                    ],
                );
            };
            let (from, to) = ((4, 4, 2), (12, 4, 1));
            let far = (22, 8, 2);
            let new_receiver = (14, 5, 1);
            let removed = (11, 2, 1);
            let linked = tile(vm, (14, 6, 2));
            let holder = vm.heap().alloc(3, &[]);
            let lamp = Val::object(vm.heap().alloc(3, &[]));
            vm.heap()
                .set(proto.area, vm.string_ids("luminosity")[0], N(1.));
            set_loc(&f, holder, tile(vm, from));
            set_loc(&f, lamp.data, Val::object(holder));
            for z in [1., 2.] {
                lights(
                    "rd_light_region",
                    &[N(z), N(1.), N(1.), N(W as f32), N(H as f32), N(1.)],
                );
            }
            register(new_receiver, 0.);
            lights("rd_light_set", &[lamp, N(5.), N(2.), text(vm, "red")]);
            lights("rd_light_stack", &[N(2.), N(1.), N(1.), N(0.)]);
            lights(
                "rd_light_links",
                &[linked, N(1.), tile(vm, (14, 6, 1)), Val::null()],
            );
            vm.advance_tick();
            let _ = drain(1000.);

            register((1, 1, 1), 0.);
            register((20, 7, 2), 0.);
            assert_eq!(rows(drain(1.))[0].0, (1, 1, 1)); // partial prior cursor
            register(removed, 0.);
            register(new_receiver, 1.);
            set_loc(&f, holder, tile(vm, to));
            lights(
                "rd_light_set",
                &[
                    lamp,
                    N(5.),
                    N(2.),
                    text(vm, "blue"),
                    N(1.),
                    N(8.),
                    N(90.),
                    N(-0.75),
                    N(0.),
                ],
            );
            lights("rd_light_set", &[linked, N(4.), N(1.), text(vm, "green")]);
            lights(
                "rd_light_set",
                &[tile(vm, far), N(2.), N(1.), text(vm, "white")],
            );
            let rect = |a: [f32; 5]| list(vm, &a.map(N));
            let bounds = [rect([2., 2., 2., 8., 5.]), rect([1., 11., 2., 15., 7.])];
            let inside = |(x, y, z)| {
                (z == 2 && (2..=8).contains(&x) && (2..=5).contains(&y))
                    || (z == 1 && (11..=15).contains(&x) && (2..=7).contains(&y))
            };
            let cx = api::BridgeCx { vm, frame: &f, depth: 0, func: "rd_test_light_reference_rects" };
            let api::BridgeOut::Value(snapshot) = publication::reference_rects(&cx, &bounds).unwrap() else {
                panic!("full reference parked the caller")
            };
            let snapshot: BTreeMap<_, _> = rows(snapshot).into_iter().collect();
            assert_eq!(snapshot.len(), 7 * 4 + 5 * 6);
            let (local, outside) = if scoped {
                let invalid = rect([1., 11., 2., 100., 7.]);
                assert!(call(vm, "rd_light_publish_rects", &[bounds[0], invalid]).is_err());
                let local = rows(lights("rd_light_publish_rects", &bounds));
                assert!(local.iter().all(|(p, _)| inside(*p)));
                assert_eq!(lights("rd_light_pending", &[]), N(1.)); // only the far source
                assert!(rows(lights("rd_light_publish_rects", &bounds)).is_empty());
                (local, None)
            } else {
                vm.run_tick_window(&[], |_, _| {});
                let (local, outside) = rows(drain(1000.))
                    .into_iter()
                    .partition(|(p, _)| inside(*p));
                (local, Some(outside))
            };
            assert!(local.iter().any(|(p, row)| *p == removed && row.is_empty()));
            assert!(
                local
                    .iter()
                    .any(|(p, row)| *p == new_receiver && row.len() == 13)
            );
            let mut reads = Vec::new();
            for z in 1..=2 {
                for y in 1..=H {
                    for x in 1..=W {
                        if inside((x, y, z)) {
                            let p = tile(vm, (x, y, z));
                            let c = lights("rd_light_colors", &[p]);
                            let rgb = if c.tag == 0 {
                                vec![]
                            } else {
                                vm.lists().items(c.data)
                            };
                            assert_eq!(&rgb, &snapshot[&(x,y,z)]);
                            reads.push((rgb, lights("rd_light_lum", &[p])));
                        }
                    }
                }
            }
            let outside = outside.unwrap_or_else(|| {
                vm.run_tick_window(&[], |_, _| {});
                rows(drain(1000.))
            });
            assert!(outside.iter().all(|(p, _)| !inside(*p)));
            assert!(outside.iter().any(|(p, row)| *p == far && row[0] == N(1.)));
            let result = (local, reads, outside);
            assert_eq!(&result, reference.get_or_insert_with(|| result.clone()));
        });
    }
}

#[test]
fn repeated_overlapping_fences_deliver_each_receiver_transition_once() {
    fixture(2, |vm, _| {
        let rect = |x, right| list(vm, &[N(1.), N(x), N(2.), N(right), N(2.)]);
        let bounds = [rect(2., 5.), rect(4., 7.)];
        let sub = |enabled| {
            call(
                vm,
                "rd_light_region",
                &[N(1.), N(2.), N(2.), N(6.), N(1.), N(enabled)],
            )
            .unwrap()
        };
        for (on, size) in [(1., 14), (0., 1), (1., 14)] {
            sub(on);
            let rows = vm
                .lists()
                .items(call(vm, "rd_light_publish_rects", &bounds).unwrap().data);
            assert_eq!(rows.len(), 6);
            let mut unique = BTreeSet::new();
            for r in rows {
                let row = vm.lists().items(r.data);
                assert_eq!(row.len(), size);
                assert!(unique.insert(row[0].data));
            }
            assert!(
                vm.lists()
                    .items(call(vm, "rd_light_publish_rects", &bounds).unwrap().data)
                    .is_empty()
            );
        }
    });
}

#[test]
fn served_window_lends_published_light_even_when_job_admission_is_full() {
    use crate::engine::jobs::{
        JobStatus,
        frozen::{Access, FrozenSpec},
    };
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fixture(8, |vm, _| {
        let p = (3, 5, 1);
        call(
            vm,
            "rd_light_region",
            &[N(1.), N(3.), N(5.), N(1.), N(1.), N(1.)],
        )
        .unwrap();
        call(
            vm,
            "rd_light_set",
            &[tile(vm, p), N(5.), N(1.), Val::null()],
        )
        .unwrap();

        let jobs = &vm.engine.jobs;
        let stats: HashMap<_, _> = jobs.stats().into_iter().collect();
        let reserve = |bytes_hint| {
            jobs.submit_frozen(
                0,
                FrozenSpec {
                    system: "window-test",
                    seed: 0,
                    bytes_hint,
                    access: Access::new(&[], None),
                    run: Box::new(|_, _| Ok(Box::new(17u32))),
                    output_hash: |_| None,
                },
            )
            .unwrap()
        };
        let job = reserve(stats["byte_limit"] as usize).unwrap();
        assert!(reserve(1).is_none());

        let sent = AtomicUsize::new(0);
        let run = || {
            vm.run_tick_window(&[2, 9], |i, lights| {
                let lights = lights.unwrap();
                assert!(lights.pending.is_empty());
                assert!(lights.tile(p).unwrap().lit);
                sent.fetch_or(1 << i, Ordering::Relaxed);
            })
        };
        let busy = vm.world.globals.borrow();
        assert!(catch_unwind(AssertUnwindSafe(run)).is_err());
        drop(busy);
        assert_eq!(sent.load(Ordering::Relaxed), 0);
        assert_eq!(jobs.status(job), Ok(JobStatus::Queued));
        assert_eq!(call(vm, "rd_light_pending", &[]).unwrap(), N(1.));
        assert!(
            !vm.world
                .lighting
                .get()
                .unwrap()
                .borrow()
                .tile(p)
                .unwrap()
                .lit
        );

        run();
        assert_eq!(sent.load(Ordering::Relaxed), 3);
        jobs.pump(vm);
        assert_eq!(*jobs.take_output::<u32>(job).unwrap(), 17);
    });
}

/// Drive the mask renderer through four displayed states for the connected-map fixture.
pub(crate) fn test_receiver_looks(vm: &Vm, turf: u32, mut checkpoint: impl FnMut()) {
    use super::holder_appearance::{Installed, Template};
    let frame = vm.standalone_frame(WORLD, 0);
    let class = vm.class_paths.iter().position(|p| p == "/mutable_appearance").unwrap() as u32;
    let mask = Val::object(vm.heap().alloc(class, &[(vm.alloc_string("plane".into()), N(-7.))]));
    let template = Template::from_mask(vm, &frame, mask).unwrap();
    let (mut installed, _) = Installed::install(vm, turf, &template).unwrap();
    checkpoint();
    for (lit, colors) in [
        (true, [[0.25, 0.5, 0.75]; 4]),
        (true, [[1.; 3]; 4]),
        (false, [[0.; 3]; 4]),
    ] {
        installed.render(vm, &frame, turf, &template, &TileLight { lit, colors });
        checkpoint();
    }
}

#[test]
fn bare_field_writes_and_read_modify_write_observe_the_implicit_src() {
    fixture(0, |vm, _| {
        for name in ["lighting_object", "affected_turf", "current_underlay", "underlays"] {
            text(vm, name);
        }
        let class = |path: &str| vm.class_paths.iter().position(|p| p == path).unwrap() as u32;
        let holder_class = class("/datum/lighting_object");
        let mask = Val::object(vm.heap().alloc(class("/mutable_appearance"), &[]));
        let result = call(vm, "rd_light_receiver_plan", &[
            N(1.), N(1.), N(1.), N(3.), N(1.), Val { tag: 0x20, data: holder_class }, mask,
        ]).unwrap();
        assert_eq!(vm.lists().index_get(result.data, text(vm, "accepted")), N(3.));
        let field = text(vm, "lighting_object").data;
        let stats = || {
            let values = call(vm, "rd_light_holder_stats", &[]).unwrap();
            vm.lists().index_get(values.data, text(vm, "materialized"))
        };

        // A nested null receiver is an error, even in a turf's method.
        let first = tile(vm, (1, 1, 1));
        let mut frame = vm.standalone_frame(first, 0);
        let member = Var::SetCache(Box::new(Var::Null), Box::new(Var::Field(field)));
        assert!(vm.read_var(&frame, &member).is_err());
        assert!(vm.assign_var(&mut frame, member, Val::null(), 0).is_err());
        assert_eq!(stats(), N(0.));

        // Bare assignments use the frame's src when no receiver is cached.
        let replacement = Val::object(vm.heap().alloc(holder_class, &[]));
        vm.assign_var(&mut frame, Var::Field(field), replacement, 0).unwrap();
        assert_eq!(stats(), N(1.));
        assert_eq!(vm.heap().get(first.data, field), Some(replacement));

        // Postincrement reads the old datum with get_var before assigning.
        let second = tile(vm, (2, 1, 1));
        let mut frame = vm.standalone_frame(second, 0);
        let Ok(crate::runtime::Outcome::Done(old)) =
            vm.exec(&[0x63, field, 0x12], &mut frame, 0, &mut Vec::new(), 0)
        else { panic!("postincrement") };
        assert_eq!(old.tag, 0x29);
        assert_eq!(vm.field_by_name(old, "affected_turf"), Some(second));
        assert_eq!(stats(), N(2.));

        // A cached list has no ordinary datum fields. The raw lookup falls back
        // to src here, just as a source-qualified field read subsequently does.
        let third = tile(vm, (3, 1, 1));
        let frame = vm.standalone_frame(third, 0);
        frame.set_cache(list(vm, &[]));
        let read = vm.read_var(&frame, &Var::Field(field)).unwrap();
        frame.set_cache(third);
        assert_eq!(vm.read_var(&frame, &Var::Field(field)).unwrap(), read);
        assert_eq!(vm.field_by_name(read, "affected_turf"), Some(third));
        assert_eq!(stats(), N(3.));
    });
}
