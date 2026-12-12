use super::*;
use crate::engine::bridge::BridgeCx;
use crate::engine::signals::call_for_test;

fn call(vm: &Vm, name: &'static str, args: &[Val]) -> Val {
    let frame = vm.standalone_frame(WORLD, 0);
    call_for_test(&BridgeCx { vm, frame: &frame, depth: 0, func: name }, name, args)
}

/// What the DM procs leave behind, kept as plain ordered tables.
#[derive(Clone, Default, Debug, PartialEq)]
struct Model {
    lookup: Vec<(Val, Vec<(Val, Vec<Val>, bool)>)>,
    procs: Vec<(Val, Vec<(Val, Vec<Val>)>)>,
}

impl Model {
    fn unregister(&mut self, listener: Val, target: Val, signals: &[Val]) {
        let Some(mine) = self.procs.iter_mut().find(|(d, _)| *d == listener) else { return };
        let Some(row) = mine.1.iter().position(|(t, _)| *t == target) else { return };
        for signal in signals {
            let Some(at) = self.lookup.iter().position(|(d, _)| *d == target) else { break };
            if !mine.1[row].1.contains(signal) {
                continue;
            }
            let entries = &mut self.lookup[at].1;
            let Some(slot) = entries.iter().position(|(s, ..)| s == signal) else { continue };
            let (_, listeners, is_list) = &mut entries[slot];
            let Some(found) = listeners.iter().rposition(|l| *l == listener) else { continue };
            listeners.remove(found);
            if *is_list && listeners.len() == 1 {
                *is_list = false;
            } else if !*is_list {
                entries.remove(slot);
                if entries.is_empty() {
                    self.lookup.remove(at);
                    break;
                }
            }
        }
        mine.1[row].1.retain(|s| !signals.contains(s));
        if mine.1[row].1.is_empty() {
            mine.1.remove(row);
        }
    }

    fn clear(&mut self, datum: Val) {
        let heard = self.lookup.iter().find(|(d, _)| *d == datum).map(|(_, e)| e.clone()).unwrap_or_default();
        for (signal, listeners, _) in heard {
            for listener in listeners {
                self.unregister(listener, datum, &[signal]);
            }
        }
        self.lookup.retain(|(d, _)| *d != datum);
        let mine = self.procs.iter().find(|(d, _)| *d == datum).map(|(_, r)| r.clone()).unwrap_or_default();
        for (target, signals) in mine {
            self.unregister(datum, target, &signals);
        }
    }

    fn register(&mut self, listener: Val, target: Val, signal: Val) {
        let mine = match self.procs.iter().position(|(d, _)| *d == listener) {
            Some(i) => i,
            None => { self.procs.push((listener, vec![])); self.procs.len() - 1 }
        };
        let rows = &mut self.procs[mine].1;
        let row = match rows.iter().position(|(t, _)| *t == target) {
            Some(i) => i,
            None => { rows.push((target, vec![])); rows.len() - 1 }
        };
        if rows[row].1.contains(&signal) { return; }
        rows[row].1.push(signal);
        let at = match self.lookup.iter().position(|(d, _)| *d == target) {
            Some(i) => i,
            None => { self.lookup.push((target, vec![])); self.lookup.len() - 1 }
        };
        match self.lookup[at].1.iter_mut().find(|(s, ..)| *s == signal) {
            Some((_, listeners, is_list)) => { listeners.push(listener); *is_list = true; }
            None => self.lookup[at].1.push((signal, vec![listener], false)),
        }
    }

    /// Write the tables the way `RegisterSignal` lays them out.
    fn build(&self, vm: &Vm) {
        let lists = vm.lists();
        let list = |id| Val { tag: 0x28, data: id };
        let (lookup_field, procs_field) = (vm.alloc_name("_listen_lookup"), vm.alloc_name("_signal_procs"));
        for (target, entries) in &self.lookup {
            let table = lists.create(vec![], false);
            for (signal, listeners, is_list) in entries {
                let value = if *is_list { list(lists.create(listeners.clone(), false)) } else { listeners[0] };
                lists.set(table, *signal, value);
            }
            vm.heap().set(target.data, lookup_field, list(table));
        }
        for (listener, rows) in &self.procs {
            let table = lists.create(vec![], false);
            for (target, signals) in rows {
                let row = lists.create(vec![], false);
                for signal in signals { lists.set(row, *signal, Val::num(1.)); }
                lists.set(table, *target, list(row));
            }
            vm.heap().set(listener.data, procs_field, list(table));
        }
    }

    fn read(vm: &Vm, all: &[Val], like: &Model) -> Model {
        let lists = vm.lists();
        let (lookup_field, procs_field) = (vm.alloc_name("_listen_lookup"), vm.alloc_name("_signal_procs"));
        let table = |d: &Val, f| vm.heap().get(d.data, f).filter(|v| v.tag != 0).map(|v| v.data);
        let mut out = Model::default();
        for d in all {
            if let Some(id) = table(d, lookup_field) {
                let entries = lists.items(id).into_iter().map(|signal| {
                    let v = lists.get(id, signal).unwrap();
                    if v.tag == 0x28 { (signal, lists.items(v.data), true) } else { (signal, vec![v], false) }
                }).collect();
                out.lookup.push((*d, entries));
            }
            if let Some(id) = table(d, procs_field) {
                let rows = lists.items(id).into_iter()
                    .map(|target| (target, lists.items(lists.get(id, target).unwrap().data))).collect();
                out.procs.push((*d, rows));
            }
        }
        // Compare datum by datum, whatever order the tables were first made in.
        out.lookup.sort_by_key(|(d, _)| like.lookup.iter().position(|(o, _)| o == d));
        out.procs.sort_by_key(|(d, _)| like.procs.iter().position(|(o, _)| o == d));
        out
    }
}

#[test]
fn native_signal_removal_leaves_the_same_tables_as_the_dm_procs() {
    with_tiles(|vm, _, _| {
        let signals: Vec<Val> = ["entered", "exited", "moved", "qdel", "dir"].iter()
            .map(|s| Val { tag: 6, data: vm.alloc_name(s) }).collect();
        let mut seed = 0x9e37_79b9_u32;
        let mut roll = |n: usize| { seed ^= seed << 13; seed ^= seed >> 17; seed ^= seed << 5; seed as usize % n };
        for round in 0..400 {
            let mut all: Vec<Val> = (0..6).map(|_| datum(vm)).collect();
            all.extend((0..5).map(|i| Val::object(tile_id(2 + i, 3 + (round % 5) as u16, 1))));
            for d in &all[6..] {
                for name in ["_listen_lookup", "_signal_procs"] {
                    vm.heap().set(d.data, vm.alloc_name(name), Val::null());
                }
            }
            let mut model = Model::default();
            for _ in 0..roll(60) {
                let (l, t, s) = (all[roll(all.len())], all[roll(all.len())], signals[roll(signals.len())]);
                model.register(l, t, s);
            }
            model.build(vm);
            for _ in 0..6 {
                let who = all[roll(all.len())];
                if roll(3) == 0 {
                    assert_eq!(call(vm, "rd_signal_clear", &[who]), Val::num(1.));
                    model.clear(who);
                } else {
                    let asked: Vec<Val> = (0..1 + roll(3)).map(|_| signals[roll(signals.len())]).collect();
                    let targets: Vec<Val> = (0..1 + roll(6)).map(|_| all[roll(all.len())]).collect();
                    let list = |v: &[Val]| Val { tag: 0x28, data: vm.lists().create(v.to_vec(), false) };
                    if roll(2) == 0 {
                        assert_eq!(call(vm, "rd_signal_unregister", &[who, list(&targets), list(&asked)]), Val::num(targets.len() as f32));
                        for &t in &targets { model.unregister(who, t, &asked); }
                    } else {
                        assert_eq!(call(vm, "rd_signal_unregister", &[who, targets[0], asked[0]]), Val::num(1.));
                        model.unregister(who, targets[0], &asked[..1]);
                    }
                }
                assert_eq!(Model::read(vm, &all, &model), model, "round {round}");
            }
        }
    });
}

#[test]
fn odd_signal_tables_are_left_for_the_dm_proc() {
    with_tiles(|vm, _, _| {
        let list = |v: &[Val]| Val { tag: 0x28, data: vm.lists().create(v.to_vec(), false) };
        let signal = Val { tag: 6, data: vm.alloc_name("entered") };
        let (listener, good, odd) = (datum(vm), datum(vm), datum(vm));
        let mut model = Model::default();
        model.register(listener, good, signal);
        model.register(listener, odd, signal);
        model.build(vm);
        // A one-entry listener list never comes out of RegisterSignal: the DM proc reports it.
        let lookup = vm.heap().get(odd.data, vm.alloc_name("_listen_lookup")).unwrap();
        vm.lists().set(lookup.data, signal, list(&[listener]));
        assert_eq!(call(vm, "rd_signal_unregister", &[listener, list(&[good, odd]), signal]), Val::num(1.));
        let procs = vm.heap().get(listener.data, vm.alloc_name("_signal_procs")).unwrap();
        assert_eq!(vm.lists().items(procs.data), vec![odd]);
        assert_eq!(call(vm, "rd_signal_clear", &[listener]), Val::num(0.));
        assert_eq!(vm.lists().items(procs.data), vec![odd]);
        // Nulls, numbers and things that are not text are DM errors too.
        assert_eq!(call(vm, "rd_signal_unregister", &[listener, Val::null(), signal]), Val::num(0.));
        assert_eq!(call(vm, "rd_signal_unregister", &[listener, odd, Val::num(1.)]), Val::num(0.));
        assert_eq!(call(vm, "rd_signal_unregister", &[listener, good, signal]), Val::num(1.));
    });
}
