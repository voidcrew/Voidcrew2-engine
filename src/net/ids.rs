//! Wire identity bookkeeping shared by every connection: record refs per atom
//! table, the appearance-id allocator, and a spatial index of map movables.
//!
//! Fugue's model (`model/world.cpp`) keys the client's atom table by
//! `{table, id}`: `0x0008` addresses the obj table, `0x0007`/`0x0009` the mob
//! table, and the client ORs `0x8000_0000` into mob ids itself. A ref is
//! therefore unique per table, not globally, and a reused slot is told apart by
//! its generation key (a different key tears the held atom down). c2s input
//! names atoms the same way: kind 1 is an obj ref, kind 2 a mob ref
//! (`proto/enc_c2s_0002_input.h`).

use std::collections::{BTreeSet, HashMap, HashSet};

use super::snapshot::PagedMap;
use super::wire::WireObject;

/// One of the client's two atom tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Table {
    Obj,
    Mob,
}

impl Table {
    /// Table for a VM visual kind (`0x08` mob, `0x09` obj).
    pub fn for_kind(kind: u8) -> Table {
        if kind == 0x08 { Table::Mob } else { Table::Obj }
    }

    /// Table for an `0x0076`/flick wire kind (2 obj, 3 mob).
    pub fn for_wire_kind(kind: u8) -> Table {
        if kind == 3 { Table::Mob } else { Table::Obj }
    }

    /// Table named by a c2s atom ref kind: 1 obj, 2 mob. Turf refs (3, 7) and
    /// null (0) are not table refs.
    pub fn for_input_kind(kind: u8) -> Option<Table> {
        match kind {
            1 => Some(Table::Obj),
            2 => Some(Table::Mob),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct RefTable {
    by_object: HashMap<u32, u32>,
    owner: HashMap<u32, u32>,
    /// Refs reserved without a VM owner (the boot preview player's slot when
    /// the snapshot has no mob).
    reserved: HashSet<u32>,
    free: BTreeSet<u32>,
    next: u32,
}

impl RefTable {
    fn alloc(&mut self) -> u32 {
        if let Some(&id) = self.free.iter().next() {
            self.free.remove(&id);
            return id;
        }
        loop {
            let id = self.next;
            self.next = self.next.wrapping_add(1) & 0x7fff_ffff;
            if !self.owner.contains_key(&id) && !self.reserved.contains(&id) {
                return id;
            }
        }
    }
}

/// Record refs and generation keys for every atom the wire has named.
#[derive(Clone, Debug)]
pub struct WireRefs {
    obj: RefTable,
    mob: RefTable,
    keys: HashMap<(Table, u32), u16>,
    next_key: u16,
}

impl Default for WireRefs {
    fn default() -> Self {
        Self { obj: RefTable::default(), mob: RefTable::default(), keys: HashMap::new(), next_key: 1 }
    }
}

impl WireRefs {
    pub(crate) fn memory_bytes(&self) -> usize {
        use crate::engine::memory::map_bytes;
        map_bytes(&self.keys) + [&self.obj, &self.mob].iter().map(|t| map_bytes(&t.by_object)
            + map_bytes(&t.owner) + (t.reserved.capacity() + t.free.len()) * size_of::<u32>()).sum::<usize>()
    }

    fn table(&self, table: Table) -> &RefTable {
        match table {
            Table::Obj => &self.obj,
            Table::Mob => &self.mob,
        }
    }

    fn table_mut(&mut self, table: Table) -> &mut RefTable {
        match table {
            Table::Obj => &mut self.obj,
            Table::Mob => &mut self.mob,
        }
    }

    /// Next generation key. Keys only have to differ from the previous holder
    /// of the same slot, so the counter wraps; `0` is skipped because Fugue's
    /// model never compares a zero key.
    pub fn next_key(&mut self) -> u16 {
        let key = self.next_key;
        self.next_key = match self.next_key.wrapping_add(1) {
            0 => 1,
            n => n,
        };
        key
    }

    pub fn get(&self, table: Table, object: u32) -> Option<(u32, u16)> {
        let reference = *self.table(table).by_object.get(&object)?;
        Some((reference, self.keys.get(&(table, reference)).copied().unwrap_or(0)))
    }

    /// The ref an atom already has, or a fresh one with a new key.
    pub fn ensure(&mut self, table: Table, object: u32) -> (u32, u16) {
        if let Some(found) = self.get(table, object) {
            return found;
        }
        let reference = self.table_mut(table).alloc();
        let key = self.next_key();
        self.bind(table, object, reference, key);
        (reference, key)
    }

    /// Install an explicit ref/key (boot snapshot allocation).
    pub fn assign(&mut self, table: Table, object: u32, reference: u32, key: u16) {
        let t = self.table_mut(table);
        t.free.remove(&reference);
        t.reserved.remove(&reference);
        t.next = t.next.max(reference.wrapping_add(1) & 0x7fff_ffff);
        self.bind(table, object, reference, key);
    }

    /// Keep `reference` out of the allocator without naming a VM atom.
    pub fn reserve(&mut self, table: Table, reference: u32, key: u16) {
        let t = self.table_mut(table);
        t.reserved.insert(reference);
        t.free.remove(&reference);
        t.next = t.next.max(reference.wrapping_add(1) & 0x7fff_ffff);
        self.keys.insert((table, reference), key);
    }

    fn bind(&mut self, table: Table, object: u32, reference: u32, key: u16) {
        let t = self.table_mut(table);
        if let Some(old) = t.owner.insert(reference, object) {
            if old != object {
                t.by_object.remove(&old);
            }
        }
        t.by_object.insert(object, reference);
        self.keys.insert((table, reference), key);
    }

    /// Forget a destroyed atom. Its refs return to the free pool; a later owner
    /// gets a different key, which tears down any stale client record.
    pub fn release(&mut self, object: u32) -> Vec<(Table, u32, u16)> {
        let mut out = Vec::new();
        for table in [Table::Obj, Table::Mob] {
            let t = self.table_mut(table);
            if let Some(reference) = t.by_object.remove(&object) {
                t.owner.remove(&reference);
                t.free.insert(reference);
                let key = self.keys.remove(&(table, reference)).unwrap_or(0);
                out.push((table, reference, key));
            }
        }
        out
    }

    /// The VM atom a table ref currently names.
    pub fn owner(&self, table: Table, reference: u32) -> Option<u32> {
        self.table(table).owner.get(&reference).copied()
    }

    pub fn is_reserved(&self, table: Table, reference: u32) -> bool {
        self.table(table).reserved.contains(&reference)
    }
}

/// The one appearance-id allocator for the whole server.
///
/// Every source of appearances (boot scene, HUD screen atoms, client verb
/// refreshes, journaled map changes) shares DreamSeeker's single id space, so
/// they draw from this one allocator. Identical bodies are interned so repeated
/// changes reuse ids, and ids from `alloc_dynamic` are reference counted so an
/// id no atom uses any more is recycled.
///
/// Two counters mirror stock DD's observed numbering: `next` is the low-range
/// cursor post-login visuals use (6 in a minimal world, below the player's boot
/// appearance), skipping every reserved id; `high` is one past the highest id
/// any source has claimed, where the HUD builder's contiguous run starts.
#[derive(Clone, Debug, Default)]
pub struct AppidAllocator {
    next: u32,
    high: u32,
    reserved: HashSet<u32>,
    free: BTreeSet<u32>,
    /// Users of each recyclable (dynamic) id.
    users: HashMap<u32, u32>,
    /// Body (without its leading id) -> id, for interning.
    intern: HashMap<Vec<u8>, u32>,
    interned_body: HashMap<u32, Vec<u8>>,
}

impl AppidAllocator {
    pub(super) fn census(&self) -> serde_json::Value {
        serde_json::json!({"dynamic": self.users.len(), "reserved": self.reserved.len(),
            "free": self.free.len(), "interned": self.intern.len()})
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        use crate::engine::memory::{map_bytes, vec_bytes};
        (self.reserved.capacity() + self.free.len()) * size_of::<u32>() + map_bytes(&self.users)
            + map_bytes(&self.intern) + self.intern.keys().map(vec_bytes).sum::<usize>()
            + map_bytes(&self.interned_body) + self.interned_body.values().map(vec_bytes).sum::<usize>()
    }

    pub fn new(next: u32, high: u32) -> Self {
        Self { next, high, ..Self::default() }
    }

    /// First id of a contiguous run that no source has claimed: every id at or
    /// above it is unused.
    pub fn high_water(&self) -> u32 {
        self.high.max(self.next)
    }

    /// Ids the boot scene owns. The low-range cursor keeps its place and just
    /// skips them.
    pub fn reserve_boot(&mut self, ids: impl IntoIterator<Item = u32>) {
        for id in ids {
            self.reserved.insert(id);
            self.free.remove(&id);
            self.high = self.high.max(id.saturating_add(1));
        }
    }

    /// Ids claimed by a contiguous source such as the HUD builder. Later
    /// allocations continue after them. Returns the highest id reserved.
    pub fn reserve(&mut self, ids: impl IntoIterator<Item = u32>) -> u32 {
        let mut high = 0;
        for id in ids {
            high = high.max(id);
            self.reserved.insert(id);
            self.free.remove(&id);
            self.users.remove(&id);
        }
        if high != 0 {
            self.next = self.next.max(high.saturating_add(1));
            self.high = self.high.max(high.saturating_add(1));
        }
        high
    }

    /// Allocate an id that is never recycled.
    pub fn alloc(&mut self) -> u32 {
        loop {
            let id = self.next;
            self.next = self.next.saturating_add(1);
            if id != 0 && id != 0xffff && self.reserved.insert(id) {
                self.high = self.high.max(id.saturating_add(1));
                return id;
            }
        }
    }

    /// Allocate a recyclable id for a map visual with one user. Returns the id
    /// and whether it was recycled: a recycled id is still bound to its old body
    /// on clients, so callers must treat it as unpublished everywhere.
    pub fn alloc_dynamic(&mut self) -> (u32, bool) {
        if let Some(&id) = self.free.iter().next() {
            self.free.remove(&id);
            self.reserved.insert(id);
            self.users.insert(id, 1);
            return (id, true);
        }
        let id = self.alloc();
        self.users.insert(id, 1);
        (id, false)
    }

    /// An existing id whose body (without the id prefix) is `body`.
    pub fn lookup(&self, body: &[u8]) -> Option<u32> {
        self.intern.get(body).copied()
    }

    /// Record `id`'s body for interning.
    pub fn remember(&mut self, id: u32, body: Vec<u8>) {
        if let Some(old) = self.interned_body.insert(id, body.clone()) {
            if self.intern.get(&old) == Some(&id) {
                self.intern.remove(&old);
            }
        }
        self.intern.insert(body, id);
    }

    pub(super) fn replace_remembered(&mut self, id: u32, body: &[u8]) {
        if let Some(old) = self.interned_body.remove(&id) {
            if self.intern.get(&old) == Some(&id) { self.intern.remove(&old); }
            if let Some(key) = body.get(4..) { self.remember(id, key.to_vec()); }
        }
    }

    /// One more atom uses `id`. Ids outside the dynamic pool are permanent and
    /// ignore this.
    pub fn acquire(&mut self, id: u32) {
        if let Some(n) = self.users.get_mut(&id) {
            *n = n.saturating_add(1);
        }
    }

    pub(super) fn dynamic(&self, id: u32) -> bool {
        self.users.contains_key(&id)
    }

    pub(super) fn reserved(&self, id: u32) -> bool { self.reserved.contains(&id) }

    /// One atom stopped using `id`. Returns true when the id was freed.
    pub fn release(&mut self, id: u32) -> bool {
        let Some(n) = self.users.get_mut(&id) else { return false };
        *n = n.saturating_sub(1);
        if *n != 0 {
            return false;
        }
        self.users.remove(&id);
        self.reserved.remove(&id);
        if let Some(body) = self.interned_body.remove(&id) {
            if self.intern.get(&body) == Some(&id) {
                self.intern.remove(&body);
            }
        }
        self.free.insert(id);
        true
    }
}

const CHUNK: u16 = 16;

fn chunk_of(o: &WireObject) -> (u16, u16, u16) {
    (o.z, o.x / CHUNK, o.y / CHUNK)
}

/// Inclusive coordinates in the native draw-bucket grid. Isometric projection
/// and large transforms can place extents on either side of its origin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct DrawRect {
    pub left: i32,
    pub bottom: i32,
    pub right: i32,
    pub top: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct DrawBucket { z: u16, level: u32, x: i32, y: i32 }

impl super::snapshot::PageKey for DrawBucket {
    fn page(self) -> u64 {
        let axis = |v: i32| u64::from(((v >> 3) as u32) & 0x1f_ffff);
        u64::from(self.z) << 48 | u64::from(self.level) << 42 | axis(self.x) << 21 | axis(self.y)
    }
}

impl DrawRect {
    fn overlaps(self, other: Self) -> bool {
        self.left <= other.right && other.left <= self.right
            && self.bottom <= other.top && other.bottom <= self.top
    }

    /// Index each shape in at most four cells, including shapes spanning the
    /// whole map. The finest level is one native draw bucket.
    fn level(self) -> u32 {
        let span = self.right.abs_diff(self.left).max(self.top.abs_diff(self.bottom));
        u32::BITS - span.leading_zeros()
    }

    fn buckets(self, z: u16, level: u32) -> impl Iterator<Item = DrawBucket> {
        let index = |v| (i64::from(v) >> level) as i32;
        let (x0, x1) = (index(self.left), index(self.right));
        (index(self.bottom)..=index(self.top)).flat_map(move |y|
            (x0..=x1).map(move |x| DrawBucket { z, level, x, y }))
    }
}
/// Only appearances extending beyond their own cell need this second index.
/// The anchor index is also read directly by turf contents enumeration.
#[derive(Clone, Debug, Default)]
struct DrawIndex {
    bounds: PagedMap<u32, DrawRect>,
    buckets: PagedMap<DrawBucket, Vec<u32>>,
    counts: PagedMap<u32, [usize; 33]>,
}

impl DrawIndex {
    fn remove(&mut self, id: u32, z: u16) {
        let Some(rect) = self.bounds.remove(&id) else { return };
        let level = rect.level();
        for key in rect.buckets(z, level) {
            if let Some(entries) = self.buckets.get_mut(&key) {
                entries.retain(|&entry| entry != id);
                if entries.is_empty() { self.buckets.remove(&key); }
            }
        }
        if let Some(counts) = self.counts.get_mut(&u32::from(z)) {
            counts[level as usize] -= 1;
            if counts.iter().all(|&count| count == 0) { self.counts.remove(&u32::from(z)); }
        }
    }

    fn insert(&mut self, id: u32, z: u16, rect: DrawRect) {
        self.bounds.insert(id, rect);
        let level = rect.level();
        for key in rect.buckets(z, level) {
            if let Some(entries) = self.buckets.get_mut(&key) { entries.push(id); }
            else { self.buckets.insert(key, vec![id]); }
        }
        if let Some(counts) = self.counts.get_mut(&u32::from(z)) { counts[level as usize] += 1; }
        else {
            let mut counts = [0; 33];
            counts[level as usize] = 1;
            self.counts.insert(u32::from(z), counts);
        }
    }
}

/// Map movables keyed by VM object id, with a coarse spatial index so a view
/// query touches only the chunks under the client's map cache.
#[derive(Clone, Debug, Default)]
pub struct ObjectIndex {
    objects: PagedMap<u32, WireObject>,
    chunks: PagedMap<(u16, u16, u16), Vec<u32>>,
    drawn: DrawIndex,
}

impl ObjectIndex {
    pub(crate) fn memory_bytes(&self) -> usize {
        use crate::engine::memory::vec_bytes;
        self.objects.memory_bytes() + self.chunks.memory_bytes() + self.chunks.values().map(vec_bytes).sum::<usize>()
            + self.drawn.bounds.memory_bytes() + self.drawn.counts.memory_bytes()
            + self.drawn.buckets.memory_bytes() + self.drawn.buckets.values().map(vec_bytes).sum::<usize>()
    }

    pub fn from_objects(objects: impl IntoIterator<Item = WireObject>) -> Self {
        let mut index = Self::default();
        for object in objects {
            index.insert(object);
        }
        index
    }

    pub fn len(&self) -> usize {
        self.objects.len()
    }

    pub fn get(&self, object: u32) -> Option<&WireObject> {
        self.objects.get(&object)
    }

    fn unlink(&mut self, object: &WireObject) {
        self.drawn.remove(object.object_id, object.z);
        let chunk = chunk_of(object);
        if let Some(ids) = self.chunks.get_mut(&chunk) {
            ids.retain(|&id| id != object.object_id);
            if ids.is_empty() {
                self.chunks.remove(&chunk);
            }
        }
    }

    pub fn insert(&mut self, object: WireObject) {
        if let Some(old) = self.objects.remove(&object.object_id) {
            self.unlink(&old);
        }
        let chunk = chunk_of(&object);
        if let Some(ids) = self.chunks.get_mut(&chunk) { ids.push(object.object_id); }
        else { self.chunks.insert(chunk, vec![object.object_id]); }
        self.objects.insert(object.object_id, object);
    }

    pub fn remove(&mut self, object: u32) -> Option<WireObject> {
        let old = self.objects.remove(&object)?;
        self.unlink(&old);
        Some(old)
    }

    /// Apply `f` to one object, keeping the spatial index in step with its
    /// position.
    pub fn update(&mut self, object: u32, f: impl FnOnce(&mut WireObject)) -> Option<&WireObject> {
        let mut current = self.remove(object)?;
        f(&mut current);
        self.insert(current);
        self.objects.get(&object)
    }

    pub(super) fn set_draw_bounds(&mut self, id: u32, rect: Option<DrawRect>) -> bool {
        let Some(o) = self.objects.get(&id) else { return false };
        if self.drawn.bounds.get(&id).copied() == rect { return false; }
        self.drawn.remove(id, o.z);
        if let Some(rect) = rect { self.drawn.insert(id, o.z, rect); }
        true
    }

    pub(super) fn has_draw_bounds(&self, id: u32) -> bool {
        self.drawn.bounds.get(&id).is_some()
    }

    pub(super) fn drawn_in_rect_one(&self, o: &WireObject, x: u16, y: u16, w: u16, h: u16, z: u16, eye: DrawRect) -> bool {
        o.z == z && ((o.x >= x && o.x - x < w && o.y >= y && o.y - y < h)
            || self.drawn.bounds.get(&o.object_id).is_some_and(|r| r.overlaps(eye)))
    }

    /// Large movables attached to any draw bucket the eye covers. Stock sends
    /// the entire bucket, including movables anchored inside the map grid.
    pub(super) fn remote_in_rect(&self, rect: DrawRect, z: u16) -> Vec<&WireObject> {
        let mut remote = Vec::new();
        let Some(counts) = self.drawn.counts.get(&u32::from(z)) else { return remote };
        for (level, &count) in counts.iter().enumerate() {
            if count == 0 { continue; }
            for key in rect.buckets(z, level as u32) {
                let Some(ids) = self.drawn.buckets.get(&key) else { continue };
                for id in ids {
                    let Some(o) = self.objects.get(id) else { continue };
                    if self.drawn.bounds.get(id).is_some_and(|r| rect.overlaps(*r)) {
                        remote.push(o);
                    }
                }
            }
        }
        remote.sort_unstable_by_key(|o| (Table::for_kind(o.kind), o.reference, o.object_id));
        remote.dedup_by_key(|o| o.object_id);
        remote
    }

    pub(super) fn drawn_in_rect(&self, x: u16, y: u16, w: u16, h: u16, z: u16, eye: DrawRect) -> Vec<&WireObject> {
        let mut visible = self.in_rect(x, y, w, h, z);
        let remote = self.remote_in_rect(eye, z);
        if !remote.is_empty() {
            visible.extend(remote);
            visible.sort_unstable_by_key(|o| (Table::for_kind(o.kind), o.reference, o.object_id));
            visible.dedup_by_key(|o| o.object_id);
        }
        visible
    }

    /// Objects inside `[ox, ox+w) x [oy, oy+h)` on `z`, ordered by table and
    /// ref so frame contents are deterministic.
    pub fn in_rect(&self, ox: u16, oy: u16, w: u16, h: u16, z: u16) -> Vec<&WireObject> {
        let mut out = Vec::new();
        if w == 0 || h == 0 {
            return out;
        }
        let x_end = u32::from(ox) + u32::from(w);
        let y_end = u32::from(oy) + u32::from(h);
        let cx0 = ox / CHUNK;
        let cy0 = oy / CHUNK;
        let cx1 = ((x_end - 1) / u32::from(CHUNK)) as u16;
        let cy1 = ((y_end - 1) / u32::from(CHUNK)) as u16;
        for cy in cy0..=cy1 {
            for cx in cx0..=cx1 {
                let Some(ids) = self.chunks.get(&(z, cx, cy)) else { continue };
                for id in ids {
                    let Some(o) = self.objects.get(id) else { continue };
                    let (x, y) = (u32::from(o.x), u32::from(o.y));
                    if x >= u32::from(ox) && x < x_end && y >= u32::from(oy) && y < y_end {
                        out.push(o);
                    }
                }
            }
        }
        out.sort_by_key(|o| (Table::for_kind(o.kind), o.reference, o.object_id));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(id: u32, x: u16, y: u16, kind: u8) -> WireObject {
        WireObject { pixel: [0; 4], object_id: id, appid: 3, x, y, z: 0, dir: 2, kind, reference: id, key: 1 }
    }

    #[test]
    fn draw_chunks_share_snapshots_and_keep_anchor_contents_exact() {
        let mut index = ObjectIndex::from_objects([obj(1, 29, 11, 9), obj(2, 52, 11, 9), obj(3, 29, 11, 9)]);
        let eye = DrawRect { left: 1, right: 1, bottom: 0, top: 0 };
        let broad = DrawRect { left: -2000, right: 2000, bottom: -3000, top: 3000 };
        index.set_draw_bounds(1, Some(eye));
        index.set_draw_bounds(3, Some(broad));
        let ids = |objects: Vec<&WireObject>| objects.iter().map(|o| o.object_id).collect::<Vec<_>>();
        assert_eq!(ids(index.in_rect(50, 10, 4, 4, 0)), [2]);
        assert_eq!(ids(index.drawn_in_rect(50, 10, 4, 4, 0, eye)), [1, 2, 3]);
        assert_eq!(ids(index.remote_in_rect(eye, 0)), [1, 3]);
        let before = index.clone();
        index.remove(1);
        index.update(3, |o| o.z = 1);
        index.set_draw_bounds(3, Some(broad));
        assert!(index.remote_in_rect(eye, 0).is_empty());
        assert_eq!(ids(index.remote_in_rect(eye, 1)), [3]);
        assert_eq!(ids(before.remote_in_rect(eye, 0)), [1, 3]);
    }

    #[test]
    fn refs_are_unique_per_table_and_kind_aware() {
        let mut refs = WireRefs::default();
        refs.reserve(Table::Mob, 0, 1);
        let (o1, k1) = refs.ensure(Table::Obj, 100);
        let (o2, _) = refs.ensure(Table::Obj, 101);
        let (m1, _) = refs.ensure(Table::Mob, 200);
        assert_ne!(o1, o2);
        assert_ne!(m1, 0, "reserved player slot must not be handed out");
        // Obj and mob refs live in separate tables: the same number can name
        // two atoms, so lookups must carry the table.
        assert_eq!(refs.owner(Table::Obj, o1), Some(100));
        assert_eq!(refs.owner(Table::Mob, m1), Some(200));
        assert_eq!(refs.ensure(Table::Obj, 100), (o1, k1), "ensure is stable");
        // A released slot is reused with a different generation key.
        let released = refs.release(100);
        assert_eq!(released, vec![(Table::Obj, o1, k1)]);
        assert_eq!(refs.owner(Table::Obj, o1), None);
        let (o3, k3) = refs.ensure(Table::Obj, 102);
        assert_eq!(o3, o1);
        assert_ne!(k3, k1);
    }

    #[test]
    fn keys_wrap_without_zero() {
        let mut refs = WireRefs::default();
        refs.next_key = u16::MAX;
        assert_eq!(refs.next_key(), u16::MAX);
        assert_eq!(refs.next_key(), 1);
    }

    #[test]
    fn appid_allocator_skips_reserved_and_recycles() {
        // Boot ids are skipped by the low-range cursor without moving it.
        let mut ids = AppidAllocator::new(6, 2);
        ids.reserve_boot([2, 3, 4, 7, 8]);
        assert_eq!(ids.high_water(), 9);
        assert_eq!(ids.alloc(), 6);
        let (b, recycled) = ids.alloc_dynamic();
        assert_eq!((b, recycled), (9, false));
        ids.remember(b, vec![1, 2, 3]);
        assert_eq!(ids.lookup(&[1, 2, 3]), Some(b));
        ids.acquire(b);
        assert!(!ids.release(b));
        assert!(ids.release(b), "last user frees the id");
        assert_eq!(ids.lookup(&[1, 2, 3]), None);
        // Permanent ids are never freed.
        assert!(!ids.release(6));
        let (c, recycled) = ids.alloc_dynamic();
        assert_eq!((c, recycled), (b, true));
        assert_eq!(ids.alloc(), 10);
        // A HUD run reserved above the cursor pushes later ids past it.
        ids.reserve([11, 12]);
        assert_eq!(ids.high_water(), 13);
        assert_eq!(ids.alloc(), 13);
        // The allocator never yields the sentinels.
        let mut high = AppidAllocator::new(0xfffe, 0);
        assert_eq!(high.alloc(), 0xfffe);
        assert_eq!(high.alloc(), 0x1_0000);
    }

    #[test]
    fn object_index_queries_by_rect() {
        let mut index = ObjectIndex::from_objects([obj(1, 0, 0, 9), obj(2, 20, 5, 9), obj(3, 40, 40, 8)]);
        let ids: Vec<u32> = index.in_rect(0, 0, 25, 25, 0).iter().map(|o| o.object_id).collect();
        assert_eq!(ids, vec![1, 2]);
        index.update(2, |o| o.x = 41);
        let ids: Vec<u32> = index.in_rect(30, 30, 20, 20, 0).iter().map(|o| o.object_id).collect();
        assert_eq!(ids, vec![3]);
        let ids: Vec<u32> = index.in_rect(30, 0, 20, 50, 0).iter().map(|o| o.object_id).collect();
        assert_eq!(ids, vec![2, 3]);
        assert!(index.remove(3).is_some());
        assert_eq!(index.in_rect(0, 0, 100, 100, 0).len(), 2);
    }
}
