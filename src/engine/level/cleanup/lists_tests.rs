use super::*;
use crate::engine::tiles::Proto;
use crate::runtime::with_custom_classes_vm;

const W: u16 = 80;
const H: u16 = 40;

struct Dice(u64);
impl Dice {
    fn roll(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % sides
    }
    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.roll(from.len())]
    }
}

struct World {
    component: u32,
    plain: u32,
    starlight: usize,
}

/// Two small levels, a component class, and a global starlight table.
fn world(test: impl FnOnce(&Vm, &World)) {
    let extra = [
        ("/datum/component", "/datum"),
        ("/datum/component/probe", "/datum/component"),
        ("/datum/holder", "/datum"),
    ];
    with_custom_classes_vm(&extra, &[], |vm| {
        let name = vm.alloc_name("starlight");
        let area = vm.heap().alloc(vm.world.default_area, &[]);
        let proto = Proto { class: vm.world.default_turf, area };
        let (type_field, density, opacity) = (vm.type_field, vm.density_id, vm.opacity_id);
        let state = Rc::get_mut(&mut vm.world).unwrap();
        let tiles = Rc::new(TileMap::new(
            type_field,
            density,
            opacity,
            vec![],
            state.ref_counts.clone(),
            state.next_object_creation.clone(),
        ));
        tiles.resize_xy(W, H);
        tiles.grow_z(2, proto);
        state.tiles = Some(tiles.clone());
        state.bindings = tiles.bindings.clone();
        let grid = state.grid.get_mut();
        grid.dimensions = (i32::from(W), i32::from(H), 2);
        grid.positions.tiles = Some(tiles.clone());
        grid.turfs.clear();
        state.contents.get_mut().tiles = Some(tiles);
        let starlight = state.globals.get_mut().len();
        state.globals.get_mut().push(Val::null());
        state.global_vars.entries.push((name, starlight, 0));
        state.global_vars.entries.sort_unstable();
        let class = |path: &str| vm.class_paths.iter().position(|p| p == path).unwrap() as u32;
        let world = World {
            component: class("/datum/component/probe"),
            plain: class("/datum/holder"),
            starlight,
        };
        let _binding = vm.exec.bind_world(&vm.world);
        test(vm, &world);
    });
}

fn list(vm: &Vm, values: Vec<Val>) -> Val {
    Val { tag: 0x28, data: vm.lists().create(values, false) }
}

fn rows(vm: &Vm, index: &Index) -> Vec<(u32, Owner, u32, u32)> {
    check::rows(vm, |rect, f| index.visit(vm, rect, f))
}

#[test]
fn the_difference_of_two_reads_turns_one_into_the_other() {
    let mut dice = Dice(0x9e37_79b9_7f4a_7c15);
    let tally = |values: &[Val]| {
        let mut tally = BTreeMap::new();
        for &v in values {
            *tally.entry(key(v)).or_insert(0i64) += 1;
        }
        tally
    };
    for round in 0..4000 {
        let size = [0, 3, 40, 900][round % 4];
        let range = [8, 1 << 20][round / 4 % 2];
        let old: Vec<Val> = (0..size).map(|_| Val::object(dice.roll(range) as u32)).collect();
        let mut new = old.clone();
        for _ in 0..dice.roll(6) {
            let at = dice.roll(new.len() + 1);
            match dice.roll(7) {
                0 => new.insert(at, Val::object(dice.roll(range) as u32)),
                1 => drop(new.drain(at..(at + dice.roll(400)).min(new.len()))),
                2 if at < new.len() => drop(new.swap_remove(at)),
                3 => new.rotate_left(at),
                4 => new.extend((0..dice.roll(80)).map(|_| Val::object(dice.roll(range) as u32))),
                5 => new.reverse(),
                _ => (),
            }
        }
        let (gone, come) = difference(&old, &new);
        let mut expected = tally(&new);
        for (id, n) in tally(&old) {
            *expected.entry(id).or_insert(0) -= n;
        }
        expected.retain(|_, n| *n != 0);
        let mut found = tally(&come);
        for (id, n) in tally(&gone) {
            assert!(!found.contains_key(&id), "an entry which only moved was reported");
            found.insert(id, -n);
        }
        assert_eq!(found, expected, "round {round}");
    }
}

#[test]
fn one_entry_out_of_a_large_table_changes_one_row() {
    let old: Vec<Val> = (0..95_000).map(|i| Val::object(i * 7)).collect();
    let mut removed = old.clone();
    let taken = removed.remove(41_000);
    assert_eq!(difference(&old, &removed), (vec![taken], vec![]));
    let mut swapped = old.clone();
    for at in [100, 101, 102, 9_000] {
        swapped.swap_remove(at);
    }
    let (gone, come) = difference(&old, &swapped);
    assert_eq!((gone.len(), come.len()), (4, 0));
    let mut run = old.clone();
    run.drain(500..3_500);
    run.push(Val::object(3));
    let (gone, come) = difference(&old, &run);
    assert_eq!((gone.len(), come.len()), (3_000, 1));
}

/// The old index follows the same writes, and a fresh census reads the world as it
/// stands. All three list the same rows in the same order whenever they are ready.
#[test]
fn random_edits_list_what_the_owner_index_and_a_census_list() {
    for seed in 1..=24u64 {
        world(|vm, world| {
            let mut dice = Dice(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
            let lists = vm.lists();
            let roots: Vec<u32> = ["_listen_lookup", "_signal_procs", "_datum_components", "active_turfs"]
                .map(|name| vm.alloc_name(name))
                .to_vec();
            let fields: Vec<u32> =
                roots.iter().copied().chain(["note", "targets"].map(|name| vm.alloc_name(name))).collect();
            let keys = ["moved", "entered", "exited"].map(|s| Val { tag: 6, data: vm.alloc_string(s.into()) });
            let any_tile = |dice: &mut Dice| {
                tile_id(1 + dice.roll(W.into()) as u16, 1 + dice.roll(H.into()) as u16, 1 + dice.roll(2) as u16)
            };
            let mut owners: Vec<u32> = (0..10).map(|_| any_tile(&mut dice)).collect();
            owners.extend((0..8).map(|_| vm.heap().alloc(world.component, &[])));
            owners.extend((0..6).map(|_| vm.heap().alloc(world.plain, &[])));
            // Tables need a holder, or the collector may take them between edits.
            let mut retired: Vec<u32> = vec![];
            let mut replaced: Vec<u32> = vec![];
            let mut tables: Vec<u32> = (0..14)
                .map(|_| {
                    let id = lists.create(vec![], false);
                    vm.world.ref_counts.borrow_mut().pin_list(id);
                    id
                })
                .collect();

            let mut index = Index::default();
            index.init(vm);
            let mut before = registrations::Index::unwatched(vm);
            vm.world.ref_counts.borrow_mut().cleanup.as_mut().unwrap().by_owner = Some(before.changes.clone());
            let watch = &vm.world.tiles.as_ref().unwrap().band_watch;
            watch.open_checked(1, Rect { z: 1, x: 1, y: 1, w: W, h: H });
            watch.open_checked(2, Rect { z: 2, x: 1, y: 1, w: W, h: H });
            let mut last: BTreeSet<(u32, Owner, u32, u32)> = BTreeSet::new();
            let (mut compared, mut settled) = (0, 0);
            for step in 0..700 {
                let objects = owners[10..].to_vec();
                let value = |dice: &mut Dice, tables: &[u32]| match dice.roll(8) {
                    0..4 => Val::object(any_tile(dice)),
                    4 => Val { tag: 0x28, data: dice.pick(tables) },
                    5 => Val::object(dice.pick(&objects)),
                    6 => dice.pick(&keys),
                    _ => Val::num(1.),
                };
                for _ in 0..1 + dice.roll(4) {
                    let table = dice.pick(&tables);
                    let len = lists.len(table);
                    match dice.roll(18) {
                        0..3 => {
                            let many = if dice.roll(16) == 0 { 300 } else { 1 + dice.roll(5) };
                            let values: Vec<_> = (0..many).map(|_| value(&mut dice, &tables)).collect();
                            lists.append(table, &values, &[]);
                        }
                        3 if len != 0 => {
                            let at = dice.roll(len);
                            lists.cut(table, at..at + 1 + dice.roll(40));
                        }
                        4 | 5 if len != 0 => {
                            let items = lists.items(table);
                            let gone: Vec<_> = (0..1 + dice.roll(3)).map(|_| dice.pick(&items)).collect();
                            lists.subtract_items(table, &gone);
                        }
                        6 | 7 => lists.set(table, value(&mut dice, &tables), value(&mut dice, &tables)),
                        8 if len != 0 => lists.set_at(table, dice.roll(len), value(&mut dice, &tables)),
                        9 if len != 0 => {
                            let mut items = lists.items(table);
                            items.rotate_left(dice.roll(len));
                            lists.replace_items(table, items);
                        }
                        10 => lists.clear(table),
                        11 if len != 0 => {
                            let copied = lists.copy(table, None);
                            vm.world.ref_counts.borrow_mut().pin_list(copied);
                            let at = dice.roll(tables.len());
                            retired.push(std::mem::replace(&mut tables[at], copied));
                        }
                        12..15 => {
                            let (owner, field) = (dice.pick(&owners), dice.pick(&fields));
                            let v = match dice.roll(5) {
                                0 => Val::null(),
                                1 => Val::object(any_tile(&mut dice)),
                                _ => Val { tag: 0x28, data: table },
                            };
                            vm.heap().set(owner, field, v);
                        }
                        15 => {
                            vm.heap().unset(dice.pick(&owners), dice.pick(&fields));
                        }
                        16 => {
                            let at = dice.roll(owners.len());
                            let class = vm.world.default_turf;
                            if is_tile(owners[at]) {
                                vm.heap().replace(owners[at], class, &[]);
                                replaced.push(std::mem::replace(&mut owners[at], any_tile(&mut dice)));
                            }
                        }
                        17 => {
                            let v = if dice.roll(4) == 0 { Val::null() } else { Val { tag: 0x28, data: table } };
                            vm.world.globals.borrow_mut()[world.starlight] = v;
                        }
                        _ => (),
                    }
                }
                if dice.roll(40) == 0 {
                    let at = 10 + dice.roll(owners.len() - 10);
                    let class = if at < 18 { world.component } else { world.plain };
                    vm.heap().tombstone(owners[at]);
                    owners[at] = vm.heap().alloc(class, &[]);
                }
                if dice.roll(60) == 0 {
                    let at = dice.roll(tables.len());
                    lists.kill(tables[at]);
                    tables[at] = lists.create(vec![], false);
                    vm.world.ref_counts.borrow_mut().pin_list(tables[at]);
                }
                // Leave edits behind a half-finished slice most of the time.
                if step % 7 != 6 {
                    if dice.roll(2) == 0 {
                        index.slice(vm, Instant::now(), Duration::ZERO).unwrap();
                    }
                    continue;
                }
                while !index.slice(vm, Instant::now(), Duration::ZERO).unwrap() {}
                while !before.sync(vm).unwrap() {}
                let found = rows(vm, &index);
                assert_eq!(found, check::census(vm).unwrap(), "seed {seed} step {step}: census");
                let old = check::rows(vm, |rect, f| before.visit(vm, rect, f));
                assert_eq!(found, old, "seed {seed} step {step}: owner index");
                // An open checked operation hears of every tile whose rows changed.
                let written: BTreeSet<u32> = watch.written(1).union(&watch.written(2)).copied().collect();
                let now: BTreeSet<_> = found.into_iter().collect();
                for row in now.symmetric_difference(&last) {
                    // A turf replaced in place takes its rows along unannounced.
                    let dropped = row.1.is_some_and(|id| replaced[settled..].contains(&id)) && last.contains(row);
                    assert!(dropped || written.contains(&row.0), "seed {seed} step {step}: {row:?} changed unseen");
                }
                settled = replaced.len();
                compared += usize::from(!now.is_empty());
                last = now;
            }
            assert!(compared > 80, "the edits left nothing to compare");
            // Nothing is kept for tables nobody holds. Retiring them all opens
            // any ring they had formed.
            for &owner in &owners {
                for &field in &fields {
                    vm.heap().set(owner, field, Val::null());
                }
            }
            vm.world.globals.borrow_mut()[world.starlight] = Val::null();
            for &table in tables.iter().chain(&retired) {
                lists.kill(table);
            }
            while !index.sync(vm).unwrap() {}
            assert!(rows(vm, &index).is_empty() && index.within.is_empty());
            // A turf replaced in place which named a tile itself, or a table already
            // dead, is let go on the next write to it.
            for &tile in &replaced {
                vm.heap().set(tile, fields[0], Val::null());
            }
            while !index.sync(vm).unwrap() {}
            assert!(index.owners.len() == 0 && index.nodes.len() == 0 && index.direct.is_empty());
            assert_eq!(index.changes.borrow().watched.len(), 0);
        });
    }
}

#[test]
fn a_table_rewritten_before_every_slice_does_not_hold_up_the_others() {
    world(|vm, world| {
        let lists = vm.lists();
        let (lookup, active) = (vm.alloc_name("_listen_lookup"), vm.alloc_name("active_turfs"));
        let busy = vm.heap().alloc(world.plain, &[]);
        let tiles: Vec<Val> =
            (0..W * H).map(|i| Val::object(tile_id(i % W + 1, i / W + 1, 1))).collect();
        let table = list(vm, tiles.iter().copied().cycle().take(20_000).collect());
        vm.heap().set(busy, active, table);
        let others: Vec<Val> = (0..5_000).map(|_| list(vm, vec![])).collect();
        for &other in &others {
            let holder = vm.heap().alloc(world.plain, &[]);
            vm.heap().set(holder, lookup, other);
        }
        let mut index = Index::default();
        while !index.sync(vm).unwrap() {}
        let far = Val::object(tile_id(5, 5, 2));
        for other in &others {
            lists.append(other.data, &[far], &[]);
        }
        let mut slices = 0;
        loop {
            let first = lists.items(table.data)[0];
            lists.cut(table.data, 0..1);
            lists.append(table.data, &[first], &[]);
            slices += 1;
            if index.slice(vm, Instant::now(), Duration::ZERO).unwrap() {
                break;
            }
            assert!(slices < 200, "the busy table kept the index from finishing");
        }
        let mut found = 0;
        index.visit(vm, Rect { z: 2, x: 5, y: 5, w: 1, h: 1 }, |_, _, _, _| found += 1);
        assert_eq!(found, 5_000);
        assert_eq!(rows(vm, &index), check::census(vm).unwrap());
    });
}

#[test]
fn a_table_many_owners_share_is_read_once() {
    world(|vm, world| {
        let note = vm.alloc_name("note");
        let target = tile_id(3, 3, 2);
        let shared = list(vm, vec![Val::object(target)]);
        let owners: Vec<u32> =
            (0..40).map(|_| vm.heap().alloc(world.component, &[(note, shared)])).collect();
        let mut index = Index::default();
        while !index.sync(vm).unwrap() {}
        assert_eq!(index.nodes.len(), 1);
        assert_eq!(index.within.len(), 1);
        assert_eq!(rows(vm, &index).len(), 40);
        for &owner in &owners[..39] {
            vm.heap().set(owner, note, Val::null());
        }
        while !index.sync(vm).unwrap() {}
        assert_eq!(rows(vm, &index), vec![(target, Some(owners[39]), note, COMPONENT)]);
        vm.heap().tombstone(owners[39]);
        while !index.sync(vm).unwrap() {}
        assert!(rows(vm, &index).is_empty() && index.nodes.len() == 0);
    });
}

/// How long a cold index takes over a world of ordinary registrations.
/// `cargo test --release cold_index_cost -- --ignored --nocapture`
#[test]
#[ignore]
fn cold_index_cost() {
    world(|vm, world| {
        let lists = vm.lists();
        let [lookup, signals] = ["_listen_lookup", "_signal_procs"].map(|name| vm.alloc_name(name));
        let names = ["moved", "entered", "exited"].map(|s| Val { tag: 6, data: vm.alloc_string(s.into()) });
        let table = |owner: u32, target: Val| {
            let (heard, outer, inner) = (list(vm, vec![]), list(vm, vec![]), list(vm, vec![]));
            lists.set(heard.data, names[0], target);
            lists.set(heard.data, names[1], target);
            for name in names {
                lists.set(inner.data, name, name);
            }
            lists.set(outer.data, target, inner);
            vm.heap().set(owner, lookup, heard);
            vm.heap().set(owner, signals, outer);
        };
        let tiles = u32::from(W) * u32::from(H);
        let objects: Vec<u32> = (0..300_000).map(|_| vm.heap().alloc(world.plain, &[])).collect();
        for (i, &object) in objects.iter().enumerate() {
            let target = match i % 4 {
                0 => tile_id((i as u32 % u32::from(W)) as u16 + 1, (i as u32 % tiles / u32::from(W)) as u16 + 1, 2),
                _ => objects[(i * 7919) % objects.len()],
            };
            table(object, Val::object(target));
        }
        for i in 0..tiles {
            let tile = tile_id((i % u32::from(W)) as u16 + 1, (i / u32::from(W)) as u16 + 1, 1);
            table(tile, Val::object(objects[i as usize]));
        }
        for round in 0..3 {
            let mut index = Index::default();
            index.init(vm);
            let start = Instant::now();
            let mut slices = 0;
            while !index.sync(vm).unwrap() {
                slices += 1;
            }
            let built = start.elapsed();
            let start = Instant::now();
            for (i, &object) in objects.iter().enumerate().filter(|(i, _)| i % 2 == 0) {
                table(object, Val::object(objects[(i * 31) % objects.len()]));
            }
            let written = start.elapsed();
            let start = Instant::now();
            while !index.sync(vm).unwrap() {}
            println!(
                "INDEX-COST round {round}: cold {built:?} in {slices} slices, {} lists, {} rows; \
                 150000 owners rewritten {written:?}, followed {:?}",
                index.nodes.len(),
                index.within.len() + index.direct.len(),
                start.elapsed()
            );
        }
    });
}
