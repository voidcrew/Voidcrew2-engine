//! Independent first step of a reverse reachability walk. Scan actual stored
//! values, including associative keys and values, without consulting the DM
//! counters. A vertex with no incoming edges can only be reached as a root.
//! Keep a multiset per storage page and refresh mutated pages at safe points.
//! Positive answers are conservative and require a forward walk.
use super::*;

const PAGE: usize = 32;

#[derive(Default)]
struct Pages {
    dirty: Vec<usize>,
    marked: Vec<bool>,
    outgoing: Vec<Vec<Val>>,
    slots: usize,
}

impl Pages {
    fn invalidate(&mut self, page: usize) {
        // An unallocated page will be queued in order by refresh at first use.
        if let Some(marked) = self.marked.get_mut(page) && !*marked {
            *marked = true;
            self.dirty.push(page);
        }
    }

    fn refresh(&mut self, slots: usize, incoming: &mut [Vec<u32>; 2],
               mut scan: impl FnMut(usize, &mut Vec<Val>)) {
        if slots > self.slots {
            let pages = slots.div_ceil(PAGE);
            self.marked.resize(pages, false);
            self.outgoing.resize_with(pages, Vec::new);
            for page in self.slots / PAGE..pages { self.invalidate(page); }
            self.slots = slots;
        }
        for page in self.dirty.drain(..) {
            self.marked[page] = false;
            let values = &mut self.outgoing[page];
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
            // Historical pages normally empty permanently once their lists die.
            if values.is_empty() { *values = Vec::new(); }
        }
    }
}

#[derive(Default)]
pub(super) struct Edges {
    pages: [Pages; 2],
    globals: Pages,
    incoming: [Vec<u32>; 2],
    permanent: HashSet<u64>,
    defaults_seen: bool,
    appearances_seen: usize,
}

impl Edges {
    pub(super) fn storage_bytes(&self) -> usize {
        let page_bytes = self.pages.iter().chain(std::iter::once(&self.globals)).map(|p| {
            p.outgoing.capacity() * size_of::<Vec<Val>>()
                + p.outgoing.iter().map(|vs| vs.capacity() * size_of::<Val>()).sum::<usize>()
                + p.dirty.capacity() * size_of::<usize>() + p.marked.capacity() * size_of::<bool>()
        }).sum::<usize>();
        page_bytes + self.incoming.iter().map(|v| v.capacity() * size_of::<u32>()).sum::<usize>()
            + self.permanent.capacity() * size_of::<u64>()
    }

    pub(super) fn dirty(&mut self, object: bool, id: u32) {
        self.pages[usize::from(object)].invalidate(id as usize / PAGE);
    }

    pub(super) fn dirty_global(&mut self, slot: usize) {
        self.globals.invalidate(slot / PAGE);
    }

    pub(super) fn refresh(&mut self, vm: &Vm<'_>) {
        let lists = vm.dmlists.borrow();
        let assoc = vm.assoc.borrow();
        let objects = vm.objects.borrow();
        let contents = vm.contents.borrow();
        let proxies = vm.vars_proxies.borrow();
        let globals = vm.globals.borrow();
        self.globals.refresh(globals.len(), &mut self.incoming, |id, values| {
            if counted::tracked(globals[id]) { values.push(globals[id]); }
        });
        self.pages[0].refresh(lists.len(), &mut self.incoming, |id, values| {
            if let Some(VarProxy::Obj(owner)) = proxies.get(&(id as u32)) {
                values.push(Val::object(*owner));
            }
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
                values.extend(slot.fields.entries().filter_map(|(field, v)| {
                    (counted::tracked(v) && !vm.heap().weak_image_location(slot.class_id, field, v)).then_some(v)
                }));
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

    fn incoming_count(&self, v: Val) -> u32 {
        self.incoming[usize::from(v.tag == 0x29)].get(v.data as usize).copied().unwrap_or(0)
    }

    pub(super) fn might_hold(&self, v: Val) -> bool {
        self.incoming_count(v) != 0 || self.permanent.contains(&key(v))
    }

    pub(super) fn has_external_edge(&self, v: Val, internal: u32) -> bool {
        self.incoming_count(v) > internal || self.permanent.contains(&key(v))
    }

    pub(super) fn one_incoming_edge(&self, v: Val) -> bool {
        self.incoming_count(v) == 1 && !self.permanent.contains(&key(v))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_count_does_not_hide_the_physical_holder() {
        let target = Val::object(7);
        let owner = Val { tag: 0x28, data: 9 };
        let mut counts = RefCounts::default();
        counts.add(target);
        counts.remove(target); // inject an incorrect decrement while the list still holds target
        let mut edges = Edges::default();
        edges.globals.refresh(1, &mut edges.incoming, |_, vs| vs.push(owner));
        edges.pages[0].refresh(10, &mut edges.incoming, |id, vs| {
            if id == owner.data as usize { vs.push(target); }
        });
        assert_eq!(counts.object(target.data), 0);
        assert!(edges.might_hold(target));
        assert!(edges.might_hold(owner));
        edges.dirty(false, owner.data);
        edges.pages[0].refresh(10, &mut edges.incoming, |_, _| {});
        assert!(!edges.might_hold(target));
        assert!(edges.might_hold(owner));
    }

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
        pages.invalidate(0);
        physical.push(vec![b]);
        pages.refresh(physical.len(), &mut incoming, |i, vs| vs.extend_from_slice(&physical[i]));
        assert_eq!((incoming[1][42], incoming[0][42]), (0, 2));
    }
}
