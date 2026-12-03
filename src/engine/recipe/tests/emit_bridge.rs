use super::{emit::*, *};
use crate::engine::{
    jobs::{JobSystem, NoCx},
    planet::spec::TileClass,
    recipe::{
        doc::{Names, Vertical},
        seam::{Layers, Placed},
    },
};
use std::sync::mpsc;
use std::time::Duration;

fn fixture(w: u16, h: u16) -> (Names, Level, Layers) {
    let names = Names::from_doc(
        &Node::json(r#"{"levels":["top"],"kinds":{"top":["mix","wall","shaft"]}}"#).unwrap(),
    )
    .unwrap();
    let layers = Layers::new(&names, w, h);
    let solid = Vertical::Solid;
    let tiles = vec![
        Tile {
            choices: vec![(10, 1.), (11, 4.)],
            area: 0,
            vertical: solid,
        },
        Tile {
            choices: vec![(12, 1.)],
            area: 1,
            vertical: solid,
        },
        Tile {
            choices: vec![(13, 1.)],
            area: 2,
            vertical: Vertical::Open,
        },
    ];
    let mut classes: BTreeMap<_, _> = (10..=13)
        .map(|id| {
            (
                id,
                TileClass {
                    image: 1,
                    ..Default::default()
                },
            )
        })
        .collect();
    let wall = classes.get_mut(&12).unwrap();
    wall.smoothing_flags = 1;
    wall.smoothing_groups = vec![7];
    wall.can_smooth_with = vec![7];
    wall.base_icon_state = "wall".into();
    (
        names,
        Level {
            smoothed_classes: Default::default(),
            junction_images: BTreeMap::new(),
            tiles,
            classes,
            areas: vec!["hollow".into(), "rim".into()],
        },
        layers,
    )
}

#[test]
fn weighted_palette_and_three_areas_match_each_cell() {
    let (names, spec, mut layers) = fixture(4, 3);
    layers
        .kinds_mut(0)
        .copy_from_slice(&[0, 2, 1, 0, 0, 1, 0, 2, 0, 0, 0, 0]);
    let (level, meta) = level(&layers, 0, &names, &spec, 41, &NoCx(41)).unwrap();
    let data = level.data;
    assert_eq!(meta.areas, ["rim", "hollow"]);
    assert_eq!(
        data.cells
            .iter()
            .map(|c| data.classes[c.class as usize])
            .collect::<Vec<_>>(),
        [11, 13, 12, 11, 10, 12, 10, 13, 10, 11, 10, 11]
    );
    assert_eq!(
        data.cells
            .iter()
            .map(|c| data.area_keys[c.area as usize])
            .collect::<Vec<_>>(),
        [0, 1, 2, 0, 0, 2, 0, 1, 0, 0, 0, 0]
    );
}

#[test]
fn smoothing_uses_cardinals_and_their_shared_corner() {
    let (names, mut spec, mut layers) = fixture(3, 3);
    spec.junction_images
        .insert(12, BTreeMap::from([("wall-21".into(), 25)]));
    layers
        .kinds_mut(0)
        .copy_from_slice(&[0, 0, 0, 0, 1, 1, 0, 1, 1]);
    let (level, _) = level(&layers, 0, &names, &spec, 41, &NoCx(41)).unwrap();
    let i = level.data.cells[4].look as usize;
    assert_eq!(level.data.looks[i].junction, 21);
    assert_eq!(level.icon_states[i], "wall-21");
    assert_eq!(level.data.cells[4].image, 25);
    assert_eq!(level.data.cells[8].image, 0);
}

#[test]
fn open_kind_retains_vertical_class_and_stays_eager() {
    let (names, spec, mut layers) = fixture(2, 2);
    layers.kinds_mut(0)[2] = 2;
    let (level, meta) = level(&layers, 0, &names, &spec, 41, &NoCx(41)).unwrap();
    assert_eq!(
        meta.vertical,
        [
            Vertical::Solid,
            Vertical::Solid,
            Vertical::Open,
            Vertical::Solid
        ]
    );
    assert_eq!(level.plans.eager, [(2, 13)]);
}

#[test]
fn resolved_hash_matches_nocx_and_eight_job_workers() {
    let (names, spec, mut layers) = fixture(123, 79);
    for (i, k) in layers.kinds_mut(0).iter_mut().enumerate() {
        *k = (i % 3) as u16;
    }
    let generate = move |cx: &dyn GenCx| -> Result<u64, String> {
        let (level, meta) = level(&layers, 0, &names, &spec, cx.seed(), cx)?;
        Ok(output_hash(layers.hash(), &[level], &[meta]))
    };
    let expected = generate(&NoCx(41)).unwrap();
    let pool = JobSystem::new(8);
    let (tx, rx) = mpsc::channel();
    pool.submit(
        0,
        JobSpec {
            system: "recipe",
            seed: 41,
            deadline_tick: None,
            latency_ticks: None,
            bytes_hint: 0,
            run: Box::new(move |cx| {
                tx.send(generate(cx)).unwrap();
                Ok(Box::new(()))
            }),
        },
    )
    .unwrap();
    assert_eq!(
        expected,
        rx.recv_timeout(Duration::from_secs(20)).unwrap().unwrap()
    );
}

#[test]
fn colocated_placements_keep_individual_variables_and_types() {
    let (mut names, spec, mut layers) = fixture(4, 3);
    names
        .palette
        .extend(["flower".into(), "stair".into(), "ant".into()]);
    let row = |name, x, vars| Placed {
        level: 0,
        x,
        y: 2,
        name: names.palette_id(name).unwrap(),
        vars,
    };
    let arg = names.palette_id("arg").unwrap();
    let light = names.palette_id("light").unwrap();
    layers
        .objects_mut()
        .push(row("flower", 3, vec![(arg, Value::Num(2.))]));
    layers.objects_mut().push(row(
        "flower",
        3,
        vec![(
            light,
            Value::Light {
                range: 3.,
                power: 0.5,
                color: "#ef0".into(),
            },
        )],
    ));
    layers.connectors_mut().push(row("stair", 1, vec![]));
    layers.mobs_mut().push(row("ant", 4, vec![]));
    let (level, _) = level(&layers, 0, &names, &spec, 41, &NoCx(41)).unwrap();
    let mut levels = vec![level];
    let paths = Paths::from([
        ("flower".into(), (9, 501)),
        ("stair".into(), (9, 502)),
        ("ant".into(), (8, 503)),
    ]);
    placements(&mut levels, &layers, &names, &paths, &NoCx(41)).unwrap();
    let p = levels[0].plans.recipe.as_ref().unwrap();
    assert_eq!(
        (p.objects[0].cell, p.objects[1].cell, p.objects[0].path),
        (6, 6, 501)
    );
    assert_eq!(p.objects[0].vars, [("arg".into(), Value::Num(2.))]);
    assert_eq!(p.objects[1].vars[0].0, "light");
    assert_eq!((p.connectors[0].path, p.mobs[0].path), (502, 503));
}
