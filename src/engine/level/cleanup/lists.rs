//! Reverse lookup from coordinate to DM-owned registration tables, kept per
//! list instead of per owner.
//!
//! Each list which an owner's registration fields can reach is one node: the
//! tiles and lists it held when it was last read, and who holds it. A write to a
//! list re-reads that list alone and applies only the entries which differ, and a
//! list shared by a thousand owners is read once. Queued work runs oldest first,
//! so a table rewritten every tick cannot keep the others waiting.
//!
//! Answers are the ones `registrations::Index` gives. Nothing here owns a VM
//! reference or calls into DM.
use super::registrations::{held_values, Classes, Edge, Owner, Swept, TileCensus};
use super::*;
use crate::runtime::IdBits;
use smallvec::SmallVec;
use std::collections::btree_map::Entry as Slot;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Duration;

/// What one call may spend before it yields.
const LIMIT: Duration = Duration::from_millis(2);

#[derive(Clone, Copy, PartialEq)]
enum Sweep {
    Unknown,
    /// Registered only by what an instance stores in a registration field.
    OwnFields,
    Always,
}

#[derive(Clone, Copy)]
enum Item {
    Owner(Owner),
    List(u32),
}

/// Written by the VM's write barriers, drained by `Index::sync`.
pub(super) struct Changes {
    queue: VecDeque<Item>,
    /// What `queue` holds. Bits, since a hash table of half a million entries
    /// stops the writer for milliseconds whenever it grows.
    owners: IdBits,
    starlight: bool,
    lists: IdBits,
    /// Lists with a node, and owners registered through every field. Every list
    /// and object write in the world asks one of these.
    watched: IdBits,
    special: IdBits,
    /// Objects below this id have been read once. The sweep reads the rest as
    /// they then stand, so a write to one of those needs no second read.
    swept: u32,
}
impl Default for Changes {
    fn default() -> Self {
        Self {
            queue: VecDeque::new(),
            owners: IdBits::for_heap(),
            starlight: false,
            lists: IdBits::for_heap(),
            watched: IdBits::for_heap(),
            special: IdBits::for_heap(),
            swept: 0,
        }
    }
}
impl Changes {
    #[inline]
    pub(super) fn list_write(&mut self, id: u32) {
        if self.watched.contains(id) {
            self.list(id);
        }
    }
    pub(super) fn list_writes(&mut self, ids: &[u32]) {
        if self.watched.len() != 0 {
            for &id in ids {
                self.list_write(id);
            }
        }
    }
    #[inline]
    pub(super) fn is_special(&self, id: u32) -> bool {
        self.special.contains(id)
    }
    pub(super) fn owner(&mut self, owner: Owner) {
        match owner {
            None if self.starlight => return,
            None => self.starlight = true,
            Some(id) if (id >= self.swept && !is_tile(id)) || self.owners.contains(id) => return,
            Some(id) => self.owners.insert(id),
        }
        self.queue.push_back(Item::Owner(owner));
    }
    /// Withdraw an owner. False when it was not waiting.
    fn take_owner(&mut self, owner: Owner) -> bool {
        let Some(id) = owner else { return std::mem::take(&mut self.starlight) };
        let waiting = self.owners.contains(id);
        if waiting {
            self.owners.remove(id);
        }
        waiting
    }
    fn list(&mut self, id: u32) {
        if !self.lists.contains(id) {
            self.lists.insert(id);
            self.queue.push_back(Item::List(id));
        }
    }
    /// Entries withdrawn after they were queued are skipped here.
    fn pop(&mut self) -> Option<Item> {
        loop {
            let item = self.queue.pop_front()?;
            match item {
                Item::Owner(owner) if self.take_owner(owner) => return Some(item),
                Item::List(id) if self.lists.contains(id) => {
                    self.lists.remove(id);
                    return Some(item);
                }
                _ => (),
            }
        }
    }
    pub(super) fn queued(&self) -> usize {
        self.owners.len() + self.lists.len() + usize::from(self.starlight)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Parent {
    Owner(Owner, u32, u32), // owner, field, reason
    List(u32),
}

/// Who holds a list, and how many times. Nearly every list has one holder.
enum Parents {
    Few(SmallVec<[(Parent, u32); 1]>),
    Many(HashMap<Parent, u32>),
}
impl Parents {
    const FEW: usize = 16;

    /// True when this holder is new.
    fn add(&mut self, parent: Parent) -> bool {
        match self {
            Self::Few(few) => {
                if let Some(row) = few.iter_mut().find(|row| row.0 == parent) {
                    row.1 += 1;
                    return false;
                }
                if few.len() < Self::FEW {
                    few.push((parent, 1));
                } else {
                    let mut many: HashMap<_, _> = few.drain(..).collect();
                    many.insert(parent, 1);
                    *self = Self::Many(many);
                }
                true
            }
            Self::Many(many) => {
                let count = many.entry(parent).or_insert(0);
                *count += 1;
                *count == 1
            }
        }
    }

    /// True when the holder let go of its last reference.
    fn remove(&mut self, parent: Parent) -> bool {
        match self {
            Self::Few(few) => {
                let Some(at) = few.iter().position(|row| row.0 == parent) else { return false };
                few[at].1 -= 1;
                if few[at].1 == 0 {
                    few.swap_remove(at);
                    return true;
                }
                false
            }
            Self::Many(many) => {
                let Some(count) = many.get_mut(&parent) else { return false };
                *count -= 1;
                if *count == 0 {
                    many.remove(&parent);
                    return true;
                }
                false
            }
        }
    }

    fn any(&self) -> Option<Parent> {
        match self {
            Self::Few(few) => few.first().map(|row| row.0),
            Self::Many(many) => many.keys().next().copied(),
        }
    }

    fn is_empty(&self) -> bool {
        self.any().is_none()
    }

    fn each(&self, mut visit: impl FnMut(Parent)) {
        match self {
            Self::Few(few) => few.iter().for_each(|row| visit(row.0)),
            Self::Many(many) => many.keys().for_each(|&parent| visit(parent)),
        }
    }
}

struct Node {
    /// Tiles and lists in reading order, as applied or queued in `edits`.
    seen: Vec<Val>,
    /// Whether the list had entries when its owners were last told.
    filled: bool,
    parents: Parents,
}

struct Held {
    birth: u32,
    /// Sorted, without repeats: value, field, reason.
    values: SmallVec<[(Val, u32, u32); 2]>,
}

/// One list's entries still to be entered or struck out.
struct Edit {
    list: u32,
    adding: bool,
    values: Vec<Val>,
    at: usize,
}

/// A map of a million entries takes tens of milliseconds to grow. In parts, each
/// grows on its own and the slice can stop in between.
struct Parts<K, V>(Vec<HashMap<K, V>>);
impl<K, V> Default for Parts<K, V> {
    fn default() -> Self {
        Self((0..Self::PARTS).map(|_| HashMap::new()).collect())
    }
}
impl<K, V> Parts<K, V> {
    const PARTS: usize = 256;
    fn len(&self) -> usize {
        self.0.iter().map(HashMap::len).sum()
    }
}
impl<V> Parts<u32, V> {
    #[inline]
    fn part(&self, id: u32) -> &HashMap<u32, V> {
        &self.0[id as usize % Self::PARTS]
    }
    #[inline]
    fn part_mut(&mut self, id: u32) -> &mut HashMap<u32, V> {
        &mut self.0[id as usize % Self::PARTS]
    }
}
impl<V> Parts<Owner, V> {
    #[inline]
    fn part(&self, owner: Owner) -> &HashMap<Owner, V> {
        &self.0[owner.unwrap_or(0) as usize % Self::PARTS]
    }
    #[inline]
    fn part_mut(&mut self, owner: Owner) -> &mut HashMap<Owner, V> {
        &mut self.0[owner.unwrap_or(0) as usize % Self::PARTS]
    }
}

#[derive(Default)]
pub(crate) struct Index {
    schema: Option<Schema>,
    changes: Rc<RefCell<Changes>>,
    roots: BTreeMap<u32, u32>,
    classes: Classes,
    /// Per class, what the sweep has to look at.
    sweeps: Vec<Sweep>,
    owners: Parts<Owner, Held>,
    nodes: Parts<u32, Node>,
    /// (tile, list) -> times the list names the tile.
    within: BTreeMap<(u32, u32), u32>,
    /// A tile named by a field itself, and a tile with a table of its own.
    direct: BTreeSet<(u32, Edge)>,
    edits: VecDeque<Edit>,
    objects: u32,
    cells: TileCensus,
    star: Option<Val>,
    star_field: u32,
    values: Vec<(Val, u32, u32)>,
    read: Vec<Val>,
    trace: trace::Trace,
}

fn key(v: Val) -> u64 {
    u64::from(v.tag) << 32 | u64::from(v.data)
}

fn kept(v: Val) -> bool {
    v.tag == 0x28 || (v.tag == 0x29 && is_tile(v.data))
}

fn names_any(vm: &Vm, list: u32) -> bool {
    let lists = vm.lists();
    let mut any = lists.with_positions(list, |items| items.iter().any(|&v| kept(v)));
    if !any {
        lists.for_each_assoc(list, |k, v| any |= kept(k) || kept(v));
    }
    any
}

/// The entries which turn `old` into `new`, as (missing, extra), with entries
/// that only moved left out. Follows the order both reads share; gives up on that
/// and compares by value when the orders have little in common.
fn difference(old: &[Val], new: &[Val]) -> (Vec<Val>, Vec<Val>) {
    let (mut gone, mut come) = (Vec::new(), Vec::new());
    let head = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let (old, new) = (&old[head..], &new[head..]);
    let tail = old.iter().rev().zip(new.iter().rev()).take_while(|(a, b)| a == b).count();
    let (old, new) = (&old[..old.len() - tail], &new[..new.len() - tail]);
    let mut allowance = 4 * (old.len() + new.len()) + 64;
    let (mut i, mut j) = (0, 0);
    while i < old.len() && j < new.len() {
        if old[i] == new[j] {
            (i, j) = (i + 1, j + 1);
            continue;
        }
        if allowance == 0 {
            break;
        }
        // A few entries replaced in place, as swaps with the last entry do.
        let replaced = (1..=8).find(|&n| old.get(i + n).is_some_and(|a| new.get(j + n) == Some(a)));
        if let Some(run) = replaced {
            gone.extend_from_slice(&old[i..i + run]);
            come.extend_from_slice(&new[j..j + run]);
            (i, j) = (i + run, j + run);
            allowance = allowance.saturating_sub(run);
            continue;
        }
        let reach = allowance.min(old.len().max(new.len()));
        let mut limit = reach.min(16);
        let found = loop {
            let cut = old[i + 1..].iter().take(limit).position(|&v| v == new[j]);
            let put = new[j + 1..].iter().take(limit).position(|&v| v == old[i]);
            allowance = allowance.saturating_sub(2 * limit);
            if cut.is_some() || put.is_some() || limit == reach {
                break (cut, put);
            }
            limit = reach.min(limit * 16);
        };
        match found {
            (Some(cut), put) if put.is_none_or(|put| cut <= put) => {
                gone.extend_from_slice(&old[i..=i + cut]);
                i += cut + 1;
                continue;
            }
            (_, Some(put)) => {
                come.extend_from_slice(&new[j..=j + put]);
                j += put + 1;
                continue;
            }
            _ => (),
        }
        gone.push(old[i]);
        come.push(new[j]);
        (i, j) = (i + 1, j + 1);
    }
    gone.extend_from_slice(&old[i..]);
    come.extend_from_slice(&new[j..]);
    if gone.is_empty() || come.is_empty() {
        return (gone, come);
    }
    // What left one position and arrived at another did not change.
    gone.sort_unstable_by_key(|&v| key(v));
    come.sort_unstable_by_key(|&v| key(v));
    let (mut a, mut b) = (0, 0);
    let (mut left, mut right) = (Vec::new(), Vec::new());
    while a < gone.len() || b < come.len() {
        let order = match (gone.get(a), come.get(b)) {
            (Some(&x), Some(&y)) => key(x).cmp(&key(y)),
            (Some(_), None) => std::cmp::Ordering::Less,
            _ => std::cmp::Ordering::Greater,
        };
        match order {
            std::cmp::Ordering::Less => {
                left.push(gone[a]);
                a += 1;
            }
            std::cmp::Ordering::Greater => {
                right.push(come[b]);
                b += 1;
            }
            std::cmp::Ordering::Equal => (a, b) = (a + 1, b + 1),
        }
    }
    (left, right)
}

impl Index {
    pub(super) fn schema(&self) -> &Schema {
        self.schema.as_ref().unwrap()
    }

    pub(super) fn ensure_init(&mut self, vm: &Vm) {
        if vm.world.ref_counts.borrow().cleanup.is_none() || self.schema.is_none() {
            self.init(vm);
        }
    }

    fn init(&mut self, vm: &Vm) {
        *self = Self::default();
        self.schema = Some(Schema::new(vm));
        self.star_field = names(vm, "starlight")[0];
        self.roots = registrations::root_fields(vm);
        let fields = Rc::new(self.roots.keys().copied().collect());
        vm.world.ref_counts.borrow_mut().cleanup =
            Some(Journal { by_owner: None, by_list: Some(self.changes.clone()), tile_fields: fields });
    }

    pub(super) fn sync(&mut self, vm: &Vm) -> Result<bool, String> {
        let start = Instant::now();
        if vm.world.ref_counts.borrow().cleanup.is_none() {
            self.init(vm);
        }
        let ready = self.slice(vm, start, LIMIT)?;
        if self.trace.on() {
            let left = vm.heap().arena_len().saturating_sub(self.objects) as usize;
            let queued = self.changes.borrow().queued() + self.edits.len();
            self.trace.call(vm, start, ready, (left, queued, self.nodes.len()));
        }
        Ok(ready)
    }

    fn slice(&mut self, vm: &Vm, start: Instant, limit: Duration) -> Result<bool, String> {
        let tiles = vm.world.tiles.as_deref().ok_or("cleanup requires tile storage")?;
        self.cells.resize(tiles.dims());
        let star = global(vm, "starlight");
        if self.star != star {
            self.star = star;
            self.changes.borrow_mut().owner(None);
        }
        // Readers are admitted only when the sweep, the queue and the edits are
        // all drained, so entering a large table can be spread over slices.
        let mut spent = 0;
        loop {
            if spent >= 256 {
                spent = 0;
                // Out of time, unless the work just ran out too.
                if start.elapsed() >= limit
                    && (!self.edits.is_empty()
                        || self.objects < vm.heap().arena_len()
                        || self.cells.left()
                        || self.changes.borrow().queued() != 0)
                {
                    return Ok(false);
                }
            }
            if let Some(mut edit) = self.edits.pop_front() {
                let since = self.trace.clock();
                let end = (edit.at + 256).min(edit.values.len());
                for &v in &edit.values[edit.at..end] {
                    self.apply(vm, tiles, edit.list, v, edit.adding);
                }
                spent += end - edit.at;
                if self.trace.on() {
                    self.trace.work(trace::Kind::Named("edits"), 0, since, (end - edit.at) as u64);
                }
                edit.at = end;
                if end < edit.values.len() {
                    self.edits.push_front(edit);
                }
                continue;
            }
            let arena_len = vm.heap().arena_len();
            let mut next = None;
            if self.objects < arena_len {
                let since = self.trace.clock();
                let from = self.objects;
                next = self.sweep(vm, arena_len.min(from + 256 - spent as u32));
                spent += (self.objects - from) as usize;
                if self.trace.on() {
                    self.trace.work(trace::Kind::Named("sweep"), 0, since, u64::from(self.objects - from));
                }
                if next.is_none() && self.objects < arena_len {
                    continue;
                }
            }
            let swept = next.map_or_else(|| self.cells.step(vm, tiles, &self.roots), Swept::Tile);
            let item = match swept {
                Swept::Tile(id) => Item::Owner(Some(id)),
                Swept::Band => {
                    spent = 256;
                    continue;
                }
                Swept::Done => match self.changes.borrow_mut().pop() {
                    Some(item) => item,
                    None => return Ok(true),
                },
            };
            let since = self.trace.clock();
            spent += match item {
                Item::Owner(owner) => self.read_owner(vm, tiles, owner),
                Item::List(list) => self.read_list(vm, tiles, list),
            };
            if self.trace.on() {
                let kind = match item {
                    Item::Owner(owner) => trace::Kind::of(vm, owner, None),
                    Item::List(list) => match self.first_root(list) {
                        Some((owner, field, _)) => trace::Kind::of(vm, owner, Some(field)),
                        None => trace::Kind::Named("dropped list"),
                    },
                };
                self.trace.work(kind, 1, since, 1);
            }
        }
    }

    /// Go through new objects for the next one to read. Most register nothing.
    fn sweep(&mut self, vm: &Vm, to: u32) -> Option<u32> {
        let Self { classes, sweeps, roots, .. } = self;
        let world = &vm.world;
        let found = vm.heap().find_object(self.objects..to, |class, own| {
            let at = class as usize;
            if sweeps.len() <= at {
                sweeps.resize(at + 1, Sweep::Unknown);
            }
            if sweeps[at] == Sweep::Unknown {
                let always = classes.flag(vm, class) != 0
                    || roots.keys().any(|&f| {
                        class_default_value(&world.class_defaults, &world.class_tags, class, f)
                            .is_some_and(kept)
                    });
                sweeps[at] = if always { Sweep::Always } else { Sweep::OwnFields };
            }
            sweeps[at] == Sweep::Always || roots.keys().any(|&f| own(f).is_some_and(kept))
        });
        self.objects = found.map_or(to, |id| id + 1);
        self.changes.borrow_mut().swept = self.objects;
        found
    }

    /// Read an owner's registration fields again. Its tables are read on their own.
    fn read_owner(&mut self, vm: &Vm, tiles: &TileMap, owner: Owner) -> usize {
        let mut values = std::mem::take(&mut self.values);
        values.clear();
        let mut birth = 0;
        match owner {
            None => values.extend(
                self.star.filter(|&v| kept(v)).map(|v| (v, self.star_field, STAR)),
            ),
            Some(id) => {
                let class = vm.heap().class_of(id);
                let special = class.map_or(0, |class| self.classes.flag(vm, class));
                if !is_tile(id) {
                    let mut changes = self.changes.borrow_mut();
                    if special != 0 {
                        changes.special.insert(id);
                    } else {
                        changes.special.remove(id);
                    }
                }
                if let Some(class) = class {
                    birth = vm.heap().created_seq(id);
                    held_values(vm, &self.roots, id, class, special, |v, field, reason| {
                        if kept(v) {
                            values.push((v, field, reason));
                        }
                    });
                }
            }
        }
        values.sort_unstable_by_key(|&(v, field, reason)| (key(v), field, reason));
        values.dedup();
        let cost = 2 + values.len();
        let old = match self.owners.part_mut(owner).get_mut(&owner) {
            Some(held) if held.birth == birth && held.values[..] == values[..] => {
                self.values = values;
                return cost;
            }
            Some(_) => self.owners.part_mut(owner).remove(&owner),
            None => None,
        };
        let reborn = old.as_ref().is_some_and(|old| old.birth != birth);
        let before = old.map_or_else(SmallVec::new, |old| old.values);
        // Join first: a table moved between two fields is not read again.
        for row in &values {
            let known = before.contains(row);
            if !known || reborn {
                self.join(vm, tiles, owner, *row, known);
            }
        }
        for row in &before {
            if !values.contains(row) {
                self.part(tiles, owner, *row);
            }
        }
        if !values.is_empty() {
            self.owners.part_mut(owner).insert(owner, Held { birth, values: SmallVec::from_slice(&values) });
        }
        self.values = values;
        cost
    }

    fn join(&mut self, vm: &Vm, tiles: &TileMap, owner: Owner, row: (Val, u32, u32), known: bool) {
        let (v, field, reason) = row;
        if v.tag == 0x28 {
            if known {
                self.announce(tiles, v.data);
            } else {
                self.link(vm, tiles, v.data, Parent::Owner(owner, field, reason));
            }
        } else if (self.direct.insert((v.data, (owner, field, reason))) || known)
            && tiles.band_watch.checked()
        {
            tiles.band_watch.write_field(v.data, Some(field), owner.map(Val::object));
        }
    }

    fn part(&mut self, tiles: &TileMap, owner: Owner, (v, field, reason): (Val, u32, u32)) {
        if v.tag == 0x28 {
            self.unlink(tiles, v.data, Parent::Owner(owner, field, reason));
        } else if self.direct.remove(&(v.data, (owner, field, reason))) && tiles.band_watch.checked() {
            tiles.band_watch.write_field(v.data, Some(field), owner.map(Val::object));
        }
    }

    fn link(&mut self, vm: &Vm, tiles: &TileMap, list: u32, parent: Parent) {
        let length = vm.lists().len(list);
        let filled = length != 0;
        let mut changes = self.changes.borrow_mut();
        let node = self.nodes.part_mut(list).entry(list).or_insert_with(|| {
            changes.watched.insert(list);
            // Most tables are short and name neither a tile nor another table.
            if length > 16 || names_any(vm, list) {
                changes.list(list);
            }
            Node { seen: Vec::new(), filled, parents: Parents::Few(SmallVec::new()) }
        });
        Self::tell(&mut changes, node, filled);
        let fresh = node.parents.add(parent);
        let known = !node.seen.is_empty();
        drop(changes);
        if fresh && known && tiles.band_watch.checked() {
            self.announce(tiles, list);
        }
    }

    fn unlink(&mut self, tiles: &TileMap, list: u32, parent: Parent) {
        let Some(node) = self.nodes.part_mut(list).get_mut(&list) else { return };
        if !node.parents.remove(parent) {
            return;
        }
        if node.parents.is_empty() {
            let node = self.nodes.part_mut(list).remove(&list).unwrap();
            let mut changes = self.changes.borrow_mut();
            changes.watched.remove(list);
            changes.lists.remove(list);
            if !node.seen.is_empty() {
                self.edits.push_back(Edit { list, adding: false, values: node.seen, at: 0 });
            }
        } else if tiles.band_watch.checked() {
            self.announce(tiles, list);
        }
    }

    /// A tile with a non-empty table is registered on itself, so its own row
    /// depends on whether the table has entries.
    fn tell(changes: &mut Changes, node: &mut Node, filled: bool) {
        if node.filled != filled {
            node.filled = filled;
            node.parents.each(|parent| {
                if let Parent::Owner(Some(id), ..) = parent
                    && is_tile(id)
                {
                    changes.owner(Some(id));
                }
            });
        }
    }

    fn read_list(&mut self, vm: &Vm, tiles: &TileMap, list: u32) -> usize {
        let Some(node) = self.nodes.part_mut(list).get_mut(&list) else { return 1 };
        let mut read = std::mem::take(&mut self.read);
        read.clear();
        let lists = vm.lists();
        let mut length = lists.with_positions(list, |items| {
            read.extend(items.iter().copied().filter(|&v| kept(v)));
            items.len()
        });
        lists.for_each_assoc(list, |k, v| {
            length += 1;
            read.extend([k, v].into_iter().filter(|&v| kept(v)));
        });
        let mut changes = self.changes.borrow_mut();
        Self::tell(&mut changes, node, lists.len(list) != 0);
        if lists.is_dead(list) {
            // A turf replaced in place drops its tables without a field write.
            node.parents.each(|parent| {
                if let Parent::Owner(owner, ..) = parent {
                    changes.owner(owner);
                }
            });
        }
        drop(changes);
        let cost = 2 + length / 16;
        if node.seen == read {
            self.read = read;
            return cost;
        }
        let (gone, come) = if node.seen.is_empty() {
            (Vec::new(), read.clone())
        } else {
            difference(&node.seen, &read)
        };
        node.seen.clear();
        if node.seen.capacity() > 64 && node.seen.capacity() / 4 > read.len() {
            node.seen = Vec::new();
        }
        node.seen.extend_from_slice(&read);
        self.read = read;
        // New entries first: a nested table which changed places keeps a holder.
        for (adding, values) in [(true, come), (false, gone)] {
            if values.len() <= 64 && self.edits.is_empty() {
                for v in values {
                    self.apply(vm, tiles, list, v, adding);
                }
            } else if !values.is_empty() {
                self.edits.push_back(Edit { list, adding, values, at: 0 });
            }
        }
        cost
    }

    fn apply(&mut self, vm: &Vm, tiles: &TileMap, list: u32, v: Val, adding: bool) {
        if v.tag == 0x28 {
            return if adding {
                self.link(vm, tiles, v.data, Parent::List(list));
            } else {
                self.unlink(tiles, v.data, Parent::List(list));
            };
        }
        let changed = match self.within.entry((v.data, list)) {
            Slot::Vacant(slot) if adding => {
                slot.insert(1);
                true
            }
            Slot::Vacant(_) => false,
            Slot::Occupied(mut slot) if adding => {
                *slot.get_mut() += 1;
                false
            }
            Slot::Occupied(mut slot) if *slot.get() > 1 => {
                *slot.get_mut() -= 1;
                false
            }
            Slot::Occupied(slot) => {
                slot.remove();
                true
            }
        };
        if changed && tiles.band_watch.checked() {
            let root = self.first_root(list);
            tiles.band_watch.write_field(
                v.data,
                root.map(|(_, field, _)| field),
                root.and_then(|(owner, ..)| owner).map(Val::object),
            );
        }
    }

    /// Record every tile under a list as written for an open checked operation.
    fn announce(&self, tiles: &TileMap, list: u32) {
        if !tiles.band_watch.checked() {
            return;
        }
        let root = self.first_root(list);
        let mut known = HashSet::from([list]);
        let mut left = vec![list];
        while let Some(list) = left.pop() {
            let Some(node) = self.nodes.part(list).get(&list) else { continue };
            for &v in &node.seen {
                if v.tag == 0x29 {
                    tiles.band_watch.write_field(
                        v.data,
                        root.map(|(_, field, _)| field),
                        root.and_then(|(owner, ..)| owner).map(Val::object),
                    );
                } else if known.insert(v.data) {
                    left.push(v.data);
                }
            }
        }
    }

    /// Every owner which reaches this list, once per field it reaches it through.
    fn owners_of(&self, list: u32, mut found: impl FnMut(Edge)) {
        let mut known = HashSet::new();
        let mut left: SmallVec<[u32; 4]> = SmallVec::from_slice(&[list]);
        while let Some(list) = left.pop() {
            let Some(node) = self.nodes.part(list).get(&list) else { continue };
            node.parents.each(|parent| match parent {
                Parent::Owner(owner, field, reason) => found((owner, field, reason)),
                Parent::List(up) => {
                    if known.insert(up) {
                        left.push(up);
                    }
                }
            });
        }
    }

    /// One owner if a short climb finds it, for diagnostics.
    fn first_root(&self, mut list: u32) -> Option<Edge> {
        for _ in 0..8 {
            match self.nodes.part(list).get(&list)?.parents.any()? {
                Parent::Owner(owner, field, reason) => return Some((owner, field, reason)),
                Parent::List(up) => list = up,
            }
        }
        None
    }

    /// The signal fields of these tiles were just cleared natively. Let go of their
    /// tables now instead of reading tens of thousands of empty tiles again.
    pub(super) fn apply_scrubbed_tiles(&mut self, vm: &Vm, z: u16, tile_ids: &[u32]) {
        if tile_ids.is_empty() || self.schema.is_none() {
            return;
        }
        let Some(tiles) = vm.world.tiles.as_deref() else { return };
        let roots = std::mem::take(&mut self.roots);
        let mut registered = registrations::still_registered(vm, tiles, &roots, z);
        for &id in tile_ids {
            if registered(id) {
                continue;
            }
            let owner = Some(id);
            self.changes.borrow_mut().take_owner(owner);
            if let Some(held) = self.owners.part_mut(owner).remove(&owner) {
                for row in held.values {
                    self.part(tiles, owner, row);
                }
            }
        }
        drop(registered);
        self.roots = roots;
    }

    pub(super) fn visit(&self, vm: &Vm, rect: Rect, mut f: impl FnMut(u32, Owner, u32, u32)) {
        let mut edges: Vec<Edge> = Vec::new();
        // Neighbouring tiles usually sit in the same large table.
        let mut last: Option<(u32, Vec<Edge>)> = None;
        for y in rect.y..rect.y + rect.h {
            let first = tile_id(rect.x, y, rect.z);
            let end = first + u32::from(rect.w - 1);
            let mut direct = self
                .direct
                .range((first, (None, 0, 0))..=(end, (Some(u32::MAX), u32::MAX, u32::MAX)))
                .peekable();
            let mut within = self.within.range((first, 0)..=(end, u32::MAX)).peekable();
            loop {
                let tile = match (direct.peek(), within.peek()) {
                    (Some(a), Some(b)) => a.0.min(b.0.0),
                    (Some(a), None) => a.0,
                    (None, Some(b)) => b.0.0,
                    (None, None) => break,
                };
                edges.clear();
                while let Some(&(_, edge)) = direct.next_if(|row| row.0 == tile) {
                    edges.push(edge);
                }
                while let Some((&(_, list), _)) = within.next_if(|row| row.0.0 == tile) {
                    if last.as_ref().is_none_or(|(known, _)| *known != list) {
                        let mut owners = Vec::new();
                        self.owners_of(list, |edge| owners.push(edge));
                        last = Some((list, owners));
                    }
                    edges.extend_from_slice(&last.as_ref().unwrap().1);
                }
                edges.sort_unstable();
                edges.dedup();
                for &(owner, field, reason) in &edges {
                    // A raw replacement invalidates the old owner's tables,
                    // including one on a sibling plane between index slices.
                    if owner.is_some_and(|id| {
                        self.owners.part(owner).get(&owner).is_none_or(|held| held.birth != vm.heap().created_seq(id))
                    }) {
                        continue;
                    }
                    f(tile, owner, field, reason);
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "lists_tests.rs"]
mod tests;
