//! Independent first step of a reverse reachability walk. Scan actual stored
//! values, including associative keys and values, without consulting the DM
//! counters. A vertex with no incoming edges can only be reached as a root.
//! Keep a multiset per storage page and refresh mutated pages at safe points.
//! Positive answers are conservative and require a forward walk.
use super::*;

const PAGE: usize = 32;

#[derive(Default)]
struct Pages {
    dirty: HashSet<usize>,
    outgoing: Vec<Vec<Val>>,
    slots: usize,
}

impl Pages {
    fn refresh(&mut self, slots: usize, incoming: &mut [Vec<u32>; 2],
               mut scan: impl FnMut(usize, &mut Vec<Val>)) {
        if slots > self.slots {
            self.dirty.extend(self.slots / PAGE..slots.div_ceil(PAGE));
            self.slots = slots;
            self.outgoing.resize_with(slots.div_ceil(PAGE), Vec::new);
        }
        for page in self.dirty.drain() {
            let Some(values) = self.outgoing.get_mut(page) else { continue };
            for v in values.drain(..) {
                incoming[usize::from(v.tag == 0x29)][v.data as usize] -= 1;
            }
            for id in page * PAGE..((page + 1) * PAGE).min(slots) {
                scan(id, values);
            }
            for v in values.iter() {
                let counts = &mut incoming[usize::from(v.tag == 0x29)];
                if counts.len() <= v.data as usize { counts.resize(v.data as usize + 1, 0); }
                counts[v.data as usize] += 1;
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Edges {
    pages: [Pages; 2],
    incoming: [Vec<u32>; 2],
    permanent: HashSet<u64>,
    defaults_seen: bool,
    appearances_seen: usize,
}

impl Edges {
    pub(super) fn dirty(&mut self, object: bool, id: u32) {
        self.pages[usize::from(object)].dirty.insert(id as usize / PAGE);
    }

    pub(super) fn refresh(&mut self, vm: &Vm<'_>) {
        let lists = vm.dmlists.borrow();
        let assoc = vm.assoc.borrow();
        let objects = vm.objects.borrow();
        let contents = vm.contents.borrow();
        self.pages[0].refresh(lists.len(), &mut self.incoming, |id, values| {
            if !contents.vis.is_locs_view(id as u32) {
                values.extend(lists[id].iter().copied().filter(|v| counted::tracked(*v)));
            }
            if let Some(tree) = assoc.get(id) {
                for (k, v) in tree.iter() {
                    if counted::tracked(k) { values.push(k); }
                    if counted::tracked(v) { values.push(v); }
                }
            }
        });
        self.pages[1].refresh(objects.len(), &mut self.incoming, |id, values| {
            let slot = &objects[id];
            if slot.class_id != DELETED_CLASS {
                values.extend(slot.fields.entries().map(|(_, v)| v).filter(|v| counted::tracked(*v)));
                values.extend(contents.get(id as u32).iter().copied().map(Val::object));
            }
        });
        if !self.defaults_seen {
            vm.for_each_class_default_value(|v| {
                if counted::tracked(v) { self.permanent.insert(key(v)); }
            });
            self.defaults_seen = true;
        }
        let appearances = vm.appearances.borrow();
        for row in &appearances.entries[self.appearances_seen..] {
            for (_, v) in row.entries() {
                if counted::tracked(v) { self.permanent.insert(key(v)); }
            }
        }
        self.appearances_seen = appearances.entries.len();
    }

    pub(super) fn might_hold(&self, v: Val) -> bool {
        self.incoming[usize::from(v.tag == 0x29)].get(v.data as usize).copied().unwrap_or(0) != 0
            || self.permanent.contains(&key(v))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reverse_walk_refreshes_changed_and_partially_allocated_pages() {
        let mut pages = Pages::default();
        let mut incoming = Default::default();
        let a = Val::object(42);
        let b = Val { tag: 0x28, data: 42 };
        let mut physical = vec![vec![]; PAGE + 1];
        physical[0] = vec![a, a];
        physical[PAGE] = vec![b];
        pages.refresh(physical.len(), &mut incoming, |i, vs| vs.extend_from_slice(&physical[i]));
        assert_eq!((incoming[1][42], incoming[0][42]), (2, 1));
        physical[0].clear();
        pages.dirty.insert(0);
        physical.push(vec![b]);
        pages.refresh(physical.len(), &mut incoming, |i, vs| vs.extend_from_slice(&physical[i]));
        assert_eq!((incoming[1][42], incoming[0][42]), (0, 2));
    }
}
