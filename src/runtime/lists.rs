//! `/list` and `/alist` storage, following BYOND's model.
//!
//! A `/list` is a vector of items plus an ordered tree of associated values. Every key is
//! also an item in the vector (`L[k] = v` appends `k` when it isn't there), the tree holds
//! only values, and a key that appears several times in the vector shares one value.
//! Removing or overwriting any copy of a key drops its value. Iteration, `len`, `Find`,
//! `Join` and `json_encode` all follow the vector.
//!
//! An `/alist` is the tree alone: no vector, iterated in key order.
//!
//! Tree order (checked against dd.exe in `tests/probes_diff/listmodel`): by BYOND type tag
//! first (null < turf/obj/mob/area refs < text < type paths < lists < datum refs <
//! numbers), then by id within a tag (strings by string-table id, refs by ref id), and
//! numbers by value.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};

mod frozen;
pub(crate) use frozen::FrozenLists;
mod rows;
pub(crate) use rows::{CleanTable, IndexPacking, ListRows};
/// A two-argument DM list fits in the space of a Vec header on 64-bit targets.
pub(crate) type Positions = smallvec::SmallVec<[Val; 2]>;

use super::refcount::RefCounts;
use super::id_pages::IdBits;
use super::state::*;
use super::refcount::counted;
use crate::engine::probe;
use crate::engine::phase::PhaseCell;

/// A value's position in BYOND's tree order. Two keys are the same key exactly when
/// their `AKey`s are equal (numbers by value with `-0 == 0`, every null alike).
#[derive(Copy, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub(crate) struct AKey {
    rank: u8,
    ord: u32,
}

#[derive(Default)]
pub(crate) struct ListCursor {
    position: usize,
    assoc_pos: usize,
    after: Option<AKey>,
}

#[inline]
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[inline]
fn hash_akey(k: AKey) -> u64 {
    splitmix64((u64::from(k.rank) << 32) | u64::from(k.ord))
}

#[inline]
fn hash_eq_key(k: (u8, u32)) -> u64 {
    splitmix64((u64::from(k.0) << 32) | u64::from(k.1))
}

/// Compact O(1) hash table backing associative lookups on ordinary `/list`s.
/// Keeps entries in a contiguous vector so GC paging (`reference_page`) and
/// frozen scans resume in O(1) without pointer chasing. Only `/alist` needs
/// tree-ordered iteration (`BTreeMap`).
#[derive(Clone, Debug, Default)]
struct AssocTable {
    entries: Vec<(AKey, (Val, Val))>,
    index: hashbrown::HashTable<u32>,
}

impl AssocTable {
    fn with_capacity(cap: usize) -> Self {
        Self {
            entries: Vec::with_capacity(cap),
            index: hashbrown::HashTable::with_capacity(cap),
        }
    }

    #[inline]
    fn get_pair(&self, key: AKey) -> Option<(Val, Val)> {
        let hash = hash_akey(key);
        self.index
            .find(hash, |&i| self.entries[i as usize].0 == key)
            .map(|&i| self.entries[i as usize].1)
    }

    #[inline]
    fn insert(&mut self, akey: AKey, pair: (Val, Val)) -> Option<Val> {
        let hash = hash_akey(akey);
        if let Some(&idx) = self.index.find(hash, |&i| self.entries[i as usize].0 == akey) {
            return Some(std::mem::replace(&mut self.entries[idx as usize].1, pair).1);
        }
        let idx = u32::try_from(self.entries.len()).expect("assoc table overflow");
        self.entries.push((akey, pair));
        let entries = &self.entries;
        self.index.insert_unique(hash, idx, |&i| hash_akey(entries[i as usize].0));
        None
    }

    #[inline]
    fn remove(&mut self, akey: AKey) -> Option<(Val, Val)> {
        let hash = hash_akey(akey);
        let entry = self.index.find_entry(hash, |&i| self.entries[i as usize].0 == akey).ok()?;
        let idx = *entry.get() as usize;
        entry.remove();
        let removed = self.entries.swap_remove(idx).1;
        let last = self.entries.len();
        if idx < last {
            let moved_hash = hash_akey(self.entries[idx].0);
            if let Some(slot) = self.index.find_mut(moved_hash, |&i| i as usize == last) {
                *slot = idx as u32;
            }
        }
        Some(removed)
    }

    #[inline]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn heap_bytes(&self) -> usize {
        size_of::<Self>()
            + self.entries.capacity() * size_of::<(AKey, (Val, Val))>()
            + self.index.allocation_size()
    }
}

/// Lazy multiplicity set for large non-`assoc_only` lists.
#[derive(Clone, Default)]
pub(crate) struct PosIndex {
    counts: hashbrown::HashTable<((u8, u32), u32)>,
}

impl PosIndex {
    fn build(items: &[Val]) -> Self {
        let mut counts: hashbrown::HashTable<((u8, u32), u32)> =
            hashbrown::HashTable::with_capacity(items.len());
        for &v in items {
            if let Some(k) = equality_key(v) {
                let hash = hash_eq_key(k);
                match counts.find_mut(hash, |&(ek, _)| ek == k) {
                    Some((_, n)) => *n = n.saturating_add(1),
                    None => {
                        counts.insert_unique(hash, (k, 1), |&(ek, _)| hash_eq_key(ek));
                    }
                }
            }
        }
        Self { counts }
    }

    #[inline]
    fn contains(&self, key: (u8, u32)) -> bool {
        self.counts.find(hash_eq_key(key), |&(ek, _)| ek == key).is_some()
    }

    #[inline]
    fn add(&mut self, key: (u8, u32)) {
        let hash = hash_eq_key(key);
        match self.counts.find_mut(hash, |&(ek, _)| ek == key) {
            Some((_, n)) => *n = n.saturating_add(1),
            None => {
                self.counts.insert_unique(hash, (key, 1), |&(ek, _)| hash_eq_key(ek));
            }
        }
    }

    #[inline]
    fn remove(&mut self, key: (u8, u32)) {
        let hash = hash_eq_key(key);
        if let Ok(mut entry) = self.counts.find_entry(hash, |&(ek, _)| ek == key) {
            let n = &mut entry.get_mut().1;
            if *n <= 1 {
                entry.remove();
            } else {
                *n -= 1;
            }
        }
    }
}

/// Most BYOND association maps hold one or two entries (signal tables, component
/// fields, icon smoothing caches). A `BTreeMap` allocates a whole node for even a
/// single entry, which dominated the VM's boot-time RSS. Dedicated one- and
/// two-entry variants keep the common cases compact and spill only when a list
/// genuinely needs a larger table. Ordinary `/list`s spill to an O(1) hash table;
/// `/alist`s spill to a `BTreeMap` to preserve BYOND tree order.
#[derive(Clone, Debug)]
struct PairData {
    first: (AKey, (Val, Val)),
    second: (AKey, (Val, Val)),
}

#[derive(Clone, Default, Debug)]
enum AssocStorage {
    #[default]
    Empty,
    Single { key: AKey, pair: (Val, Val) },
    // Two entries are common enough to special-case, but keeping the pair
    // inline made the enum as large as the third-entry map for every list in
    // the world. Box only the uncommon pair case.
    Pair(Box<PairData>),
    Hashed(Box<AssocTable>),
    Ordered(Box<BTreeMap<AKey, (Val, Val)>>),
}

fn shrink_hashed(table: &AssocTable) -> Option<AssocStorage> {
    match table.len() {
        0 => Some(AssocStorage::Empty),
        1 => {
            let (key, pair) = table.entries[0];
            Some(AssocStorage::Single { key, pair })
        }
        2 => {
            let (a, b) = (table.entries[0], table.entries[1]);
            let (first, second) = if a.0 <= b.0 { (a, b) } else { (b, a) };
            Some(AssocStorage::Pair(Box::new(PairData { first, second })))
        }
        _ => None,
    }
}

fn shrink_ordered(map: &BTreeMap<AKey, (Val, Val)>) -> Option<AssocStorage> {
    match map.len() {
        0 => Some(AssocStorage::Empty),
        1 => map.iter().next().map(|(&key, &pair)| AssocStorage::Single { key, pair }),
        2 => map.iter().next().zip(map.iter().nth(1)).map(|((&k1, &v1), (&k2, &v2))| {
            AssocStorage::Pair(Box::new(PairData { first: (k1, v1), second: (k2, v2) }))
        }),
        _ => None,
    }
}

/// A list's associated values: `AKey -> (key, value)` (in tree order for `/alist`).
#[derive(Clone, Default, Debug)]
pub(crate) struct Assoc {
    // The ID-indexed table includes every ordinary list, including deleted IDs.
    // Only associative lists need storage beyond this nullable pointer.
    storage: Option<Box<AssocStorage>>,
}

impl Assoc {
    fn storage(&self) -> &AssocStorage {
        self.storage.as_deref().unwrap_or(&AssocStorage::Empty)
    }

    /// Heap payload. Tree node headers and unused tree slots are excluded.
    pub(crate) fn heap_bytes(&self) -> usize {
        match self.storage() {
            AssocStorage::Empty => 0,
            AssocStorage::Single { .. } => size_of::<AssocStorage>(),
            AssocStorage::Pair(_) => size_of::<AssocStorage>() + size_of::<PairData>(),
            AssocStorage::Hashed(table) => size_of::<AssocStorage>() + table.heap_bytes(),
            AssocStorage::Ordered(map) => {
                size_of::<AssocStorage>()
                    + size_of::<BTreeMap<AKey, (Val, Val)>>()
                    + map.len() * size_of::<(AKey, (Val, Val))>()
            }
        }
    }

    #[inline]
    pub(crate) fn get_pair(&self, key: AKey) -> Option<(Val, Val)> {
        match self.storage() {
            AssocStorage::Empty => None,
            AssocStorage::Single { key: k, pair } => (*k == key).then_some(*pair),
            AssocStorage::Pair(pair) => {
                if pair.first.0 == key {
                    Some(pair.first.1)
                } else if pair.second.0 == key {
                    Some(pair.second.1)
                } else {
                    None
                }
            }
            AssocStorage::Hashed(table) => table.get_pair(key),
            AssocStorage::Ordered(map) => map.get(&key).copied(),
        }
    }

    #[inline]
    pub(crate) fn get(&self, key: AKey) -> Option<Val> {
        self.get_pair(key).map(|(_, value)| value)
    }

    pub(crate) fn contains(&self, key: AKey) -> bool {
        self.get_pair(key).is_some()
    }

    pub(crate) fn from_tile_adj(links: &[Val]) -> Self {
        let one = Val::num(1.);
        let akey = |v: Val| AKey { rank: 0x01, ord: v.data };
        let storage = match links {
            [] => return Self { storage: None },
            &[v0] => AssocStorage::Single {
                key: akey(v0),
                pair: (v0, one),
            },
            &[v0, v1] => {
                let (a, b) = ((akey(v0), (v0, one)), (akey(v1), (v1, one)));
                let (first, second) = if a.0 <= b.0 { (a, b) } else { (b, a) };
                AssocStorage::Pair(Box::new(PairData { first, second }))
            }
            _ => {
                let mut table = AssocTable::with_capacity(links.len());
                for &v in links {
                    table.insert(akey(v), (v, one));
                }
                AssocStorage::Hashed(Box::new(table))
            }
        };
        Self { storage: Some(Box::new(storage)) }
    }

    pub(crate) fn set(&mut self, akey: AKey, key: Val, value: Val, ordered: bool) -> Option<Val> {
        let storage = self.storage.get_or_insert_with(Box::default).as_mut();
        match storage {
            AssocStorage::Empty => {
                *storage = AssocStorage::Single { key: akey, pair: (key, value) };
            }
            AssocStorage::Single { key: k, pair } => {
                if *k == akey {
                    return Some(std::mem::replace(pair, (key, value)).1);
                } else if akey < *k {
                    *storage = AssocStorage::Pair(Box::new(PairData {
                        first: (akey, (key, value)),
                        second: (*k, *pair),
                    }));
                } else {
                    *storage = AssocStorage::Pair(Box::new(PairData {
                        first: (*k, *pair),
                        second: (akey, (key, value)),
                    }));
                }
            }
            AssocStorage::Pair(pair) => {
                if pair.first.0 == akey {
                    return Some(std::mem::replace(&mut pair.first.1, (key, value)).1);
                } else if pair.second.0 == akey {
                    return Some(std::mem::replace(&mut pair.second.1, (key, value)).1);
                } else if ordered {
                    let mut map = BTreeMap::new();
                    map.insert(pair.first.0, pair.first.1);
                    map.insert(pair.second.0, pair.second.1);
                    map.insert(akey, (key, value));
                    *storage = AssocStorage::Ordered(Box::new(map));
                } else {
                    let mut table = AssocTable::with_capacity(4);
                    table.insert(pair.first.0, pair.first.1);
                    table.insert(pair.second.0, pair.second.1);
                    table.insert(akey, (key, value));
                    *storage = AssocStorage::Hashed(Box::new(table));
                }
            }
            AssocStorage::Hashed(table) => {
                return table.insert(akey, (key, value));
            }
            AssocStorage::Ordered(map) => {
                return map.insert(akey, (key, value)).map(|(_, previous)| previous);
            }
        }
        None
    }

    pub(crate) fn remove(&mut self, key: AKey) -> Option<Val> {
        let shrink;
        let storage = self.storage.as_deref_mut()?;
        let removed = match storage {
            AssocStorage::Empty => return None,
            AssocStorage::Single { key: k, pair } => {
                if *k != key {
                    return None;
                }
                let removed = pair.1;
                self.storage = None;
                return Some(removed);
            }
            AssocStorage::Pair(pair) => {
                let removed = if pair.first.0 == key {
                    pair.first.1.1
                } else if pair.second.0 == key {
                    pair.second.1.1
                } else {
                    return None;
                };
                let remaining = if pair.first.0 == key { pair.second } else { pair.first };
                *storage = AssocStorage::Single { key: remaining.0, pair: remaining.1 };
                return Some(removed);
            }
            AssocStorage::Hashed(table) => {
                let (_, removed) = table.remove(key)?;
                shrink = shrink_hashed(table);
                removed
            }
            AssocStorage::Ordered(map) => {
                let removed = map.remove(&key).map(|(_, value)| value)?;
                shrink = shrink_ordered(map);
                removed
            }
        };
        if let Some(smaller) = shrink {
            if matches!(smaller, AssocStorage::Empty) {
                self.storage = None;
            } else {
                *storage = smaller;
            }
        }
        Some(removed)
    }

    pub(crate) fn len(&self) -> usize {
        match self.storage() {
            AssocStorage::Empty => 0,
            AssocStorage::Single { .. } => 1,
            AssocStorage::Pair(_) => 2,
            AssocStorage::Hashed(table) => table.len(),
            AssocStorage::Ordered(map) => map.len(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.storage.is_none()
    }

    pub(crate) fn contains_any(&self, targets: &[Val]) -> bool {
        self.contains_matching(|v| targets.contains(&v))
    }

    pub(crate) fn contains_matching(&self, pred: impl Fn(Val) -> bool) -> bool {
        match self.storage() {
            AssocStorage::Empty => false,
            AssocStorage::Single { pair: (k, v), .. } => pred(*k) || pred(*v),
            AssocStorage::Pair(pair) => {
                let (k1, v1) = pair.first.1;
                let (k2, v2) = pair.second.1;
                pred(k1) || pred(v1) || pred(k2) || pred(v2)
            }
            AssocStorage::Hashed(table) => {
                table.entries.iter().any(|&(_, (k, v))| pred(k) || pred(v))
            }
            AssocStorage::Ordered(map) => {
                map.values().any(|&(k, v)| pred(k) || pred(v))
            }
        }
    }

    /// Remove entries whose key is in `targets` (dropping both key and value),
    /// and null values in `targets` whose key survives. Calls `on_removed` for
    /// every counted removed or replaced value (`track_keys` is true only for
    /// `/alist`, since ordinary `/list` keys are owned by the positional vector).
    pub(crate) fn scrub(&mut self, targets: &[Val], track_keys: bool, on_removed: impl FnMut(Val)) {
        self.scrub_matching(|v| targets.contains(&v), track_keys, on_removed);
    }

    pub(crate) fn scrub_matching(
        &mut self,
        pred: impl Fn(Val) -> bool,
        track_keys: bool,
        mut on_removed: impl FnMut(Val),
    ) {
        let Some(storage) = self.storage.as_deref_mut() else { return };
        let shrink;
        match storage {
            AssocStorage::Empty => return,
            AssocStorage::Single { pair: (k, v), .. } => {
                if pred(*k) {
                    let (rk, rv) = (*k, *v);
                    self.storage = None;
                    if track_keys { on_removed(rk); }
                    on_removed(rv);
                    return;
                }
                if pred(*v) {
                    let old = std::mem::replace(v, Val::null());
                    on_removed(old);
                }
                return;
            }
            AssocStorage::Pair(pair) => {
                let rm1 = pred(pair.first.1.0);
                let rm2 = pred(pair.second.1.0);
                if !rm1 && pred(pair.first.1.1) {
                    let old = std::mem::replace(&mut pair.first.1.1, Val::null());
                    on_removed(old);
                }
                if !rm2 && pred(pair.second.1.1) {
                    let old = std::mem::replace(&mut pair.second.1.1, Val::null());
                    on_removed(old);
                }
                match (rm1, rm2) {
                    (true, true) => {
                        let ((k1, v1), (k2, v2)) = (pair.first.1, pair.second.1);
                        self.storage = None;
                        if track_keys { on_removed(k1); }
                        on_removed(v1);
                        if track_keys { on_removed(k2); }
                        on_removed(v2);
                    }
                    (true, false) => {
                        let (k1, v1) = pair.first.1;
                        let keep = pair.second;
                        *storage = AssocStorage::Single { key: keep.0, pair: keep.1 };
                        if track_keys { on_removed(k1); }
                        on_removed(v1);
                    }
                    (false, true) => {
                        let (k2, v2) = pair.second.1;
                        let keep = pair.first;
                        *storage = AssocStorage::Single { key: keep.0, pair: keep.1 };
                        if track_keys { on_removed(k2); }
                        on_removed(v2);
                    }
                    (false, false) => {}
                }
                return;
            }
            AssocStorage::Hashed(table) => {
                let mut removed_keys = Vec::new();
                for &mut (ak, (k, ref mut v)) in &mut table.entries {
                    if pred(k) {
                        removed_keys.push(ak);
                    } else if pred(*v) {
                        let old = std::mem::replace(v, Val::null());
                        on_removed(old);
                    }
                }
                for ak in removed_keys {
                    if let Some((k, v)) = table.remove(ak) {
                        if track_keys { on_removed(k); }
                        on_removed(v);
                    }
                }
                shrink = shrink_hashed(table);
            }
            AssocStorage::Ordered(map) => {
                let mut removed_keys = Vec::new();
                for (&ak, (k, v)) in map.iter_mut() {
                    if pred(*k) {
                        removed_keys.push(ak);
                    } else if pred(*v) {
                        let old = std::mem::replace(v, Val::null());
                        on_removed(old);
                    }
                }
                for ak in removed_keys {
                    if let Some((k, v)) = map.remove(&ak) {
                        if track_keys { on_removed(k); }
                        on_removed(v);
                    }
                }
                shrink = shrink_ordered(map);
            }
        }
        if let Some(smaller) = shrink {
            if matches!(smaller, AssocStorage::Empty) {
                self.storage = None;
            } else {
                *storage = smaller;
            }
        }
    }

    /// `(key, value)` pairs (in tree order for `/alist`).
    pub(crate) fn iter(&self) -> AssocIter<'_> {
        match self.storage() {
            AssocStorage::Empty => AssocIter::Empty,
            AssocStorage::Single { pair, .. } => {
                AssocIter::Small { pairs: std::slice::from_ref(pair), at: 0 }
            }
            AssocStorage::Pair(pair) => {
                AssocIter::Pair { pairs: [pair.first.1, pair.second.1], at: 0 }
            }
            AssocStorage::Hashed(table) => AssocIter::Hashed(table.entries.iter()),
            AssocStorage::Ordered(map) => AssocIter::Ordered(map.values()),
        }
    }
}

pub(crate) enum AssocIter<'a> {
    Empty,
    Small { pairs: &'a [(Val, Val)], at: usize },
    Pair { pairs: [(Val, Val); 2], at: usize },
    Hashed(std::slice::Iter<'a, (AKey, (Val, Val))>),
    Ordered(std::collections::btree_map::Values<'a, AKey, (Val, Val)>),
}

impl Iterator for AssocIter<'_> {
    type Item = (Val, Val);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            AssocIter::Empty => None,
            AssocIter::Small { pairs, at } => {
                let pair = pairs.get(*at).copied();
                *at += 1;
                pair
            }
            AssocIter::Pair { pairs, at } => {
                let pair = pairs.get(*at).copied();
                *at += 1;
                pair
            }
            AssocIter::Hashed(it) => it.next().map(|&(_, pair)| pair),
            AssocIter::Ordered(values) => values.next().copied(),
        }
    }
}

/// A number's total order as an unsigned integer (`-0` is `0`).
fn number_ord(x: f32) -> u32 {
    let bits = (if x == 0.0 { 0.0f32 } else { x }).to_bits();
    if bits & 0x8000_0000 != 0 { !bits } else { bits | 0x8000_0000 }
}

/// The BYOND reference tag a VM object sorts under: turf 0x01, obj 0x02, mob 0x03,
/// area 0x04, and datum 0x21 for everything else.
fn object_rank(class_tag: Option<u8>) -> u8 {
    match class_tag {
        Some(0x0A) => 0x01,
        Some(0x09) => 0x02,
        Some(0x08) => 0x03,
        Some(0x0B) => 0x04,
        _ => 0x21,
    }
}

/// Borrowed view of the VM's list storage, shared by `Frame` and `Vm`.
pub(crate) struct Lists<'a> {
    counts: &'a RefCell<super::refcount::RefCounts>,
    pub(crate) region_profile: Option<&'a super::region_profile::RegionProfile>,
    text_refs: &'a super::textref::LentIds,
    pub(crate) items: &'a PhaseCell<ListRows<Positions>>,
    pub(crate) assoc: &'a PhaseCell<ListRows<Assoc>>,
    pub(crate) alists: &'a PhaseCell<HashSet<u32>>,
    /// Lists whose owner is gone (a deleted atom's vis lists), one bit per list id:
    /// a held reference to one reads as null, its procs fail as on null, and
    /// `locate()` no longer finds it. A bitset keeps the read-time test to a bit.
    pub(crate) dead: &'a PhaseCell<IdBits>,
    /// Lists whose vector is exactly their assoc keys (see `WorldState::assoc_only`).
    pub(crate) assoc_only: &'a PhaseCell<IdBits>,
    pub(crate) native_adj: &'a PhaseCell<IdBits>,
    pub(crate) native_adj_tainted_z: &'a PhaseCell<IdBits>,
    pub(crate) native_adj_tainted_tiles: &'a PhaseCell<HashMap<u16, HashSet<u32>>>,
    pub(crate) native_adj_all_tainted: &'a std::cell::Cell<bool>,
    /// Lazy multiplicity index for large non-`assoc_only` lists.
    pub(crate) pos_index: &'a PhaseCell<HashMap<u32, PosIndex>>,
    /// Lists backing a frame's `args` special list.
    pub(crate) args_lists: &'a PhaseCell<IdBits>,
    /// Lists backing an atom or client's `.verbs` special list.
    pub(crate) verb_lists: &'a PhaseCell<IdBits>,
    pub(crate) filters: &'a super::filters::FilterState,
    pub(crate) objects: &'a PhaseCell<ObjectArena>,
    pub(crate) class_tags: &'a [u8],
}

pub(super) fn equality_key(v: Val) -> Option<(u8, u32)> {
    match v.tag {
        0 => Some((0, 0)),
        0x2A if v.as_f32().is_nan() => None,
        0x2A if v.as_f32() == 0.0 => Some((0x2A, 0)),
        tag => Some((tag, v.data)),
    }
}

fn disappeared_keys(old: &[Val], new: &[Val]) -> Vec<Val> {
    if old.len() >= 64 && new.len() >= 64 {
        let present: HashSet<_> = new.iter().copied().filter_map(equality_key).collect();
        old.iter().copied().filter(|value| {
            equality_key(*value).is_none_or(|key| !present.contains(&key))
        }).collect()
    } else {
        old.iter().filter(|value| !new.iter().any(|item| val_eq(item, value))).copied().collect()
    }
}

pub(super) struct ListMemory {
    pub(super) slots: usize,
    pub(super) dead: usize,
    pub(super) items: usize,
    pub(super) bytes: usize,
    pub(super) assoc_slots: usize,
    pub(super) assoc_entries: usize,
    pub(super) assoc_header_bytes: usize,
}

impl Lists<'_> {
    pub(crate) fn compact_index_until(&self, associations: bool, pass: &mut IndexPacking,
        deadline: std::time::Instant) -> bool {
        if associations { self.assoc.borrow_mut().compact_index_until(pass, deadline) }
        else { self.items.borrow_mut().compact_index_until(pass, deadline) }
    }

    /// Size the value scan's plain-row bits before a frozen window and, with
    /// a clean table, count clean rows' text in it.
    pub(crate) fn prepare_plain_rows(&self, clean: Option<&std::sync::Arc<rows::CleanTable>>) {
        let mut items = self.items.borrow_mut();
        let mut assoc = self.assoc.borrow_mut();
        if let Some(table) = clean {
            items.use_clean_table(table, |row, f| for &v in row.iter() { f(v) });
            assoc.use_clean_table(table, |row, f| for (k, v) in row.iter() { f(k); f(v) });
        }
        items.prepare_plain();
        assoc.prepare_plain();
    }

    /// IDs are append-only. A profiling slice can identify its new temporaries
    /// without keeping a reference to, or iterating, the list arena.
    pub(crate) fn slot_count(&self) -> usize {
        self.items.borrow().len()
    }

    /// Includes slots invalidated by del(list). Native TestRef and list2params
    /// check the allocated range before applying their own rules.
    pub(super) fn has_slot(&self, id: u32) -> bool {
        (id as usize) < self.items.borrow().len()
    }

    /// The physical sequence. An alist's iteration keys live in its association table.
    pub(super) fn positional_items(&self, id: u32) -> Vec<Val> {
        self.with_positions(id, <[Val]>::to_vec)
    }

    pub(crate) fn last_position(&self, id: u32, value: Val) -> Option<usize> {
        if self.assoc_only.borrow().contains(id) {
            if value.tag == 0x2A && value.as_f32().is_nan() {
                return None;
            }
            let akey = self.key(value);
            let present = self.assoc.borrow().get(id as usize)
                .and_then(|a| a.get_pair(akey))
                .is_some_and(|(k, _)| val_eq(&k, &value));
            if !present {
                return None;
            }
        } else if let Some(ek) = equality_key(value) {
            let idx = self.pos_index.borrow();
            if let Some(map) = idx.get(&id) && !map.contains(ek) {
                return None;
            }
        }
        self.items.borrow().get(id as usize)?.iter().rposition(|v| val_eq(v, &value))
    }

    pub(crate) fn has_associations(&self, id: u32) -> bool {
        self.assoc.borrow().get(id as usize).is_some_and(|a| !a.is_empty())
    }

    /// Insert positional items while retaining every existing key and its value.
    pub(crate) fn insert_items(&self, id: u32, mut at: usize, items: &[Val]) -> usize {
        vm_count!(list_insert);
        self.touch(id);
        self.clear_assoc_only(id);
        if let Some(list) = self.items.borrow_mut().get_mut(id as usize) {
            at = at.min(list.len());
            list.insert_from_slice(at, items);
        }
        self.pos_index_add_slice(id, items);
        for &value in items {
            counted::track_add_in(self.counts, super::refcount::Holder::List(id), value);
        }
        at + items.len()
    }

    pub(super) fn swap_items(&self, id: u32, a: usize, b: usize) -> Result<(), String> {
        vm_count!(list_swap);
        self.touch(id);
        let mut slots = self.items.borrow_mut();
        let list = &mut slots[id as usize];
        if a < 1 || b < 1 || a > list.len() || b > list.len() {
            return Err("list index out of bounds".into());
        }
        list.swap(a - 1, b - 1);
        Ok(())
    }

    pub(super) fn remove_all(&self, id: u32, items: &[Val], matches: impl Fn(&Val) -> bool) -> usize {
        vm_count!(list_remove);
        let (kept, removed): (Vec<Val>, Vec<Val>) = items.iter().partition(|v| !matches(v));
        self.touch(id);
        if let Some(list) = self.items.borrow_mut().get_mut(id as usize) {
            *list = kept.into();
        }
        self.pos_index_remove_slice(id, &removed);
        for &value in &removed {
            counted::track_remove(self.counts, value);
        }
        self.forget(id, &removed);
        removed.len()
    }

    /// Built-in client lists start with positional items and an empty association
    /// table. Even empty client lists start outside the assoc-only fast path.
    pub(super) fn create_client_list(&self, items: Vec<Val>) -> u32 {
        vm_count!(list_allocations);
        let id = {
            let mut slots = self.items.borrow_mut();
            let id = slots.len() as u32;
            for &item in &items {
                counted::track_add_in(self.counts, super::refcount::Holder::List(id), item);
            }
            slots.push(items.into());
            self.assoc.borrow_mut().grow_empty(slots.len());
            id
        };
        self.bind_text_reference(id, false);
        counted::candidate(self.counts, Val { tag: 0x28, data: id });
        id
    }

    /// The inverse vis_locs relation is sorted and holds no counted references.
    pub(super) fn insert_vis_holder(&self, list: u32, holder: Val) {
        let key = self.key(holder);
        self.dirty(list);
        let mut slots = self.items.borrow_mut();
        let Some(items) = slots.get_mut(list as usize) else { return };
        if !items.contains(&holder) {
            let at = items.partition_point(|v| self.key(*v) < key);
            items.insert(at, holder);
        }
    }

    pub(super) fn insert_vis_item(&self, list: u32, item: Val, at: Option<usize>) -> bool {
        self.dirty(list);
        let mut slots = self.items.borrow_mut();
        let Some(items) = slots.get_mut(list as usize) else { return false };
        items.insert(at.unwrap_or(items.len()).min(items.len()), item);
        true
    }

    /// Remove only positional occurrences. The caller counts forward links only.
    pub(super) fn remove_vis_item(&self, list: u32, item: Val) -> usize {
        self.dirty(list);
        let mut slots = self.items.borrow_mut();
        let Some(items) = slots.get_mut(list as usize) else { return 0 };
        let before = items.len();
        items.retain(|v| *v != item);
        before - items.len()
    }

    pub(super) fn has_positional_items(&self, list: u32) -> bool {
        self.items.borrow().get(list as usize).is_some_and(|items| !items.is_empty())
    }

    pub(super) fn stat_uses_keys(&self, id: u32) -> bool {
        self.is_alist(id) || self.has_associations(id)
    }

    /// The regex group list refreshes its positional captures in place. DM may
    /// have attached keys to it between matches, and their values survive.
    pub(super) fn set_captures(&self, id: u32, captures: Vec<Val>) {
        self.dirty(id);
        let mut slots = self.items.borrow_mut();
        if let Some(old) = slots.get(id as usize) {
            for &value in old {
                counted::track_remove(self.counts, value);
            }
        }
        for &value in &captures {
            counted::track_add_in(self.counts, super::refcount::Holder::List(id), value);
        }
        if let Some(slot) = slots.get_mut(id as usize) {
            *slot = captures.into();
        }
    }

    pub(super) fn memory_sample(&self) -> ListMemory {
        let slots = self.items.borrow();
        let assoc = self.assoc.borrow();
        ListMemory {
            slots: slots.len(),
            dead: self.dead.borrow().len(),
            items: slots.allocated().map(Positions::len).sum(),
            bytes: slots.header_bytes()
                + slots.allocated().filter(|v| v.spilled()).map(|v| v.capacity() * size_of::<Val>()).sum::<usize>(),
            assoc_slots: assoc.len(),
            assoc_entries: assoc.allocated().map(Assoc::len).sum(),
            assoc_header_bytes: assoc.header_bytes(),
        }
    }

    /// Inspect the physical positions used by the wire encoding, including for an alist.
    /// This read never materializes tree keys or records a DM list-profile event.
    pub(crate) fn with_positions<R>(&self, id: u32, read: impl FnOnce(&[Val]) -> R) -> R {
        read(self.items.borrow().get(id as usize).map(Positions::as_slice).unwrap_or_default())
    }

    /// True when every positional item and every association key and value
    /// satisfies `pred`, without allocating.
    pub(crate) fn all_entries(&self, id: u32, mut pred: impl FnMut(Val) -> bool) -> bool {
        let items = self.items.borrow();
        if let Some(pos) = items.get(id as usize)
            && !pos.as_slice().iter().copied().all(&mut pred)
        {
            return false;
        }
        drop(items);
        let assoc = self.assoc.borrow();
        if let Some(tree) = assoc.get(id as usize) {
            for (k, v) in tree.iter() {
                if !pred(k) || !pred(v) {
                    return false;
                }
            }
        }
        true
    }

    /// True when any positional item or association key/value satisfies `pred`, without allocating.
    pub(crate) fn any_entry(&self, id: u32, mut pred: impl FnMut(Val) -> bool) -> bool {
        !self.all_entries(id, |v| !pred(v))
    }

    /// Visit each `(key, value)` association pair on `id` without allocating a temporary `Vec`.
    pub(crate) fn for_each_assoc(&self, id: u32, mut visit: impl FnMut(Val, Val)) {
        let assoc = self.assoc.borrow();
        if let Some(tree) = assoc.get(id as usize) {
            for (k, v) in tree.iter() {
                visit(k, v);
            }
        }
    }

    /// Visit physical positions and both sides of associations in bounded
    /// slices. A caller that interleaves writes must journal them and rescan.
    pub(crate) fn reference_page(
        &self,
        id: u32,
        cursor: &mut ListCursor,
        mut visit: impl FnMut(Val),
    ) -> bool {
        const PAGE: usize = 256;
        let more = self.with_positions(id, |items| {
            let end = (cursor.position + PAGE).min(items.len());
            for &v in &items[cursor.position.min(end)..end] {
                visit(v);
            }
            cursor.position = end;
            end < items.len()
        });
        if more {
            return false;
        }
        let rows = self.assoc.borrow();
        let Some(tree) = rows.get(id as usize) else {
            return true;
        };
        match tree.storage() {
            AssocStorage::Hashed(table) => {
                let start = cursor.assoc_pos.min(table.entries.len());
                let end = (start + PAGE).min(table.entries.len());
                for &(_, (k, v)) in &table.entries[start..end] {
                    visit(k);
                    visit(v);
                }
                cursor.assoc_pos = end;
                return end >= table.entries.len();
            }
            AssocStorage::Ordered(map) => {
                use std::ops::Bound::{Excluded, Unbounded};
                let start = cursor.after.map_or(Unbounded, Excluded);
                let mut it = map.range((start, Unbounded));
                for (&key, &(k, v)) in it.by_ref().take(PAGE) {
                    visit(k);
                    visit(v);
                    cursor.after = Some(key);
                }
                return it.next().is_none();
            }
            _ => {}
        }
        for (k, v) in tree.iter() {
            visit(k);
            visit(v);
        }
        true
    }

    /// Publish the loader's positional data before reference counting begins.
    /// Each list starts with an empty association table and no side-table flags.
    pub(crate) fn install_boot_positions(&self, positions: Vec<Vec<Val>>) {
        let large = self.class_tags.len() >= 4096;
        let mut associations = ListRows::with_boot_prefix(large);
        associations.grow_empty(positions.len());
        let mut lists = ListRows::with_boot_prefix(large);
        for (id, items) in positions.into_iter().enumerate() {
            self.bind_text_reference(id as u32, false);
            lists.push(items.into());
        }
        self.items.replace(lists);
        self.assoc.replace(associations);
    }

    pub(crate) fn key(&self, v: Val) -> AKey {
        match v.tag {
            0x00 => AKey { rank: 0, ord: 0 },
            0x2A => AKey { rank: 0x2A, ord: number_ord(v.as_f32()) },
            // Coordinate handles have BYOND's turf rank. Keep that rank after shrink
            // so existing associative keys still compare the same way.
            0x29 if crate::engine::tiles::is_tile(v.data) =>
                AKey { rank: object_rank(Some(0x0a)), ord: v.data },
            0x29 => {
                let tag = self.objects.try_borrow().ok().and_then(|objects| {
                    let class = objects.get(v.data as usize)?.class_id;
                    self.class_tags.get(class as usize).copied()
                });
                AKey { rank: object_rank(tag), ord: v.data }
            }
            0x28 => AKey { rank: 0x0F, ord: v.data },
            tag => AKey { rank: tag, ord: v.data },
        }
    }

    pub(super) fn can_mutate_storage(&self) -> bool {
        self.items.try_borrow_mut().is_ok() && self.assoc.try_borrow_mut().is_ok()
            && self.assoc_only.try_borrow_mut().is_ok()
            && self.pos_index.try_borrow_mut().is_ok()
            && self.dead.try_borrow_mut().is_ok()
    }

    /// An argument written through a frame grows its positional vector without touching associations.
    pub(super) fn set_argument(&self, id: u32, index: usize, value: Val) {
        self.dirty(id);
        let mut slots = self.items.borrow_mut();
        let args = &mut slots[id as usize];
        counted::track_replace_in(
            self.counts,
            super::refcount::Holder::List(id),
            args.get(index).copied(),
            Some(value),
        );
        if index >= args.len() {
            args.resize(index + 1, Val::null());
        }
        args[index] = value;
    }

    pub(crate) fn is_alist(&self, id: u32) -> bool {
        self.alists.borrow().contains(&id)
    }

    pub(crate) fn is_assoc_only(&self, id: u32) -> bool {
        self.assoc_only.borrow().contains(id)
    }

    /// A list that exists and has not been killed.
    pub(crate) fn is_live(&self, id: u32) -> bool {
        (id as usize) < self.items.borrow().len() && !self.is_dead(id)
    }

    pub(crate) fn is_dead(&self, id: u32) -> bool {
        self.dead.borrow().contains(id)
    }

    /// The owner of this list went away: empty it and mark it dead.
    pub(crate) fn kill(&self, id: u32) {
        probe::list(id);
        let inc_sync = !crate::engine::rustdream_disabled("cleanup_inc_sync");
        if inc_sync {
            RefCounts::guard_dirty_skip_cleanup(self.counts, id);
        } else {
            RefCounts::guard_dirty(self.counts, false, id);
        }
        self.filters.forget_list(id);
        self.clear_assoc_only(id);
        self.native_adj.borrow_mut().remove(id);
        self.drop_pos_index(id);
        self.args_lists.borrow_mut().remove(id);
        self.verb_lists.borrow_mut().remove(id);
        let alist = self.is_alist(id);
        let items = self.items.borrow_mut().take(id as usize);
        let assoc = self.assoc.borrow_mut().take(id as usize);
        let had_entries = items.as_ref().is_some_and(|i| !i.is_empty())
            || assoc.as_ref().is_some_and(|a| !a.is_empty());
        let mut table = self.counts.borrow_mut();
        let cleanup = inc_sync.then(|| table.cleanup.clone()).flatten();
        if let Some(items) = items {
            for v in items { table.remove(v); }
        }
        if let Some(assoc) = assoc {
            for (key, value) in assoc.iter() {
                if alist { table.remove(key); }
                table.remove(value);
            }
        }
        table.forget_text_target(Val { tag: 0x28, data: id });
        table.forget_dead_list(id);
        drop(table);
        if let Some(journal) = cleanup {
            if had_entries {
                journal.list_write(id);
            } else {
                journal.prune_empty_dead_lists(&[id]);
            }
        }
        self.mark_dead(id);
    }

    /// Only a collector proof of no aliases can retire the dictionary type
    /// entry. An explicitly deleted list may still be present in a raw slot.
    pub(super) fn collect(&self, id: u32) {
        self.kill(id);
        self.alists.borrow_mut().remove(&id);
    }

    /// Batch-collect unreachable ordinary lists under single store borrows,
    /// returning spilled backing storage so callers can drop it off-thread.
    pub(crate) fn collect_ordinary_batch(
        &self,
        ids: &[u32],
        dropped_items: &mut Vec<Positions>,
        dropped_assoc: &mut Vec<Assoc>,
    ) -> usize {
        if ids.is_empty() {
            return 0;
        }
        for &id in ids {
            probe::list(id);
        }
        self.filters.forget_lists(ids);
        let mut dead = self.dead.borrow_mut();
        let mut assoc_only = self.assoc_only.borrow_mut();
        let mut native_adj = self.native_adj.borrow_mut();
        let mut pos_index = self.pos_index.borrow_mut();
        let mut args_lists = self.args_lists.borrow_mut();
        let mut verb_lists = self.verb_lists.borrow_mut();
        let mut alists = self.alists.borrow_mut();
        let mut items_store = self.items.borrow_mut();
        let mut assoc_store = self.assoc.borrow_mut();
        let mut table = self.counts.borrow_mut();
        let cleanup = table.cleanup.clone();
        let inc_sync = !crate::engine::rustdream_disabled("cleanup_inc_sync");
        let mut collected = 0usize;
        let mut live_ids = smallvec::SmallVec::<[u32; 64]>::new();
        let mut empty_dead_ids = smallvec::SmallVec::<[u32; 64]>::new();
        for &id in ids {
            if dead.contains(id) {
                continue;
            }
            collected += 1;
            table.mark_list_dirty(id);
            assoc_only.remove(id);
            native_adj.remove(id);
            if !pos_index.is_empty() {
                pos_index.remove(&id);
            }
            args_lists.remove(id);
            verb_lists.remove(id);
            let alist = alists.remove(&id);
            let mut had_entries = false;
            if let Some(items) = items_store.take(id as usize) {
                if !items.is_empty() {
                    had_entries = true;
                }
                for &v in &items {
                    table.remove(v);
                }
                if items.spilled() {
                    dropped_items.push(items);
                }
            }
            if let Some(assoc) = assoc_store.take(id as usize) {
                if !assoc.is_empty() {
                    had_entries = true;
                }
                for (key, value) in assoc.iter() {
                    if alist {
                        table.remove(key);
                    }
                    table.remove(value);
                }
                if !assoc.is_empty() {
                    dropped_assoc.push(assoc);
                }
            }
            if inc_sync && !had_entries {
                empty_dead_ids.push(id);
            } else {
                live_ids.push(id);
            }
            table.forget_text_target(Val { tag: 0x28, data: id });
            table.forget_dead_list(id);
            self.text_refs
                .release_reference(if alist { 0x55 } else { 0x0f }, id);
            dead.insert(id);
        }
        drop(table);
        if let Some(journal) = cleanup {
            journal.list_writes(&live_ids);
            if !empty_dead_ids.is_empty() {
                journal.prune_empty_dead_lists(&empty_dead_ids);
            }
        }
        collected
    }

    /// A native vis view ceases to exist with its owner even if DM holds a
    /// handle to it. Invalidate the handle now. Once its aliases leave, the
    /// collector can independently check and free its empty backing storage.
    pub(super) fn expire_empty_view(&self, id: u32) {
        debug_assert_eq!(self.len(id), 0);
        self.counts.borrow_mut().forget_text_target(Val { tag: 0x28, data: id });
        self.mark_dead(id);
    }

    fn mark_dead(&self, id: u32) {
        self.text_refs.release_reference(if self.is_alist(id) { 0x55 } else { 0x0f }, id);
        self.dead.borrow_mut().insert(id);
    }

    fn clear_assoc_only(&self, id: u32) {
        self.assoc_only.borrow_mut().remove(id);
    }

    #[inline]
    fn drop_pos_index(&self, id: u32) {
        if !self.pos_index.borrow().is_empty() {
            self.pos_index.borrow_mut().remove(&id);
        }
    }

    #[inline]
    fn pos_index_add(&self, id: u32, v: Val) {
        if self.pos_index.borrow().is_empty() {
            return;
        }
        if let Some(ek) = equality_key(v)
            && let Some(idx) = self.pos_index.borrow_mut().get_mut(&id)
        {
            idx.add(ek);
        }
    }

    #[inline]
    fn pos_index_add_slice(&self, id: u32, items: &[Val]) {
        if items.is_empty() || self.pos_index.borrow().is_empty() {
            return;
        }
        if let Some(idx) = self.pos_index.borrow_mut().get_mut(&id) {
            for &v in items {
                if let Some(ek) = equality_key(v) {
                    idx.add(ek);
                }
            }
        }
    }

    #[inline]
    fn pos_index_remove(&self, id: u32, v: Val) {
        if self.pos_index.borrow().is_empty() {
            return;
        }
        if let Some(ek) = equality_key(v)
            && let Some(idx) = self.pos_index.borrow_mut().get_mut(&id)
        {
            idx.remove(ek);
        }
    }

    #[inline]
    fn pos_index_remove_slice(&self, id: u32, items: &[Val]) {
        if items.is_empty() || self.pos_index.borrow().is_empty() {
            return;
        }
        if let Some(idx) = self.pos_index.borrow_mut().get_mut(&id) {
            for &v in items {
                if let Some(ek) = equality_key(v) {
                    idx.remove(ek);
                }
            }
        }
    }

    fn pos_contains(&self, id: u32, items: &[Val], key: Val) -> bool {
        if items.len() < 64 {
            return items.iter().any(|item| val_eq(item, &key));
        }
        let Some(ek) = equality_key(key) else {
            return false;
        };
        let mut map = self.pos_index.borrow_mut();
        let idx = map.entry(id).or_insert_with(|| PosIndex::build(items));
        idx.contains(ek)
    }

    fn ensure(&self, id: u32) {
        self.assoc.borrow_mut().grow_empty(id as usize + 1);
    }

    #[inline]
    fn taint_native_adj(&self, id: u32) {
        if !self.native_adj.borrow().contains(id) {
            return;
        }
        self.native_adj.borrow_mut().remove(id);
        let first_tile = self.items.try_borrow().ok().and_then(|rows| {
            let first = rows.get(id as usize)?.first().copied()?;
            (first.tag == 0x29 && crate::engine::tiles::is_tile(first.data)).then_some(first.data)
        });
        if let Some(tile) = first_tile {
            let (fx, fy, z) = crate::engine::tiles::tile_xyz(tile);
            self.native_adj_tainted_z.borrow_mut().insert(u32::from(z));
            let mut map = self.native_adj_tainted_tiles.borrow_mut();
            let set = map.entry(z).or_default();
            // Native horizontal adj lists hold cardinal same-Z neighbors of their
            // owner tile, so the owner is one of the <=4 cardinal neighbors of `first`.
            if fx > 1 { set.insert(crate::engine::tiles::tile_id(fx - 1, fy, z)); }
            if fx < 1024 { set.insert(crate::engine::tiles::tile_id(fx + 1, fy, z)); }
            if fy > 1 { set.insert(crate::engine::tiles::tile_id(fx, fy - 1, z)); }
            if fy < 1024 { set.insert(crate::engine::tiles::tile_id(fx, fy + 1, z)); }
        } else {
            self.native_adj_all_tainted.set(true);
        }
    }

    pub(crate) fn native_adj_clean_z(&self, z: u16) -> bool {
        !self.native_adj_all_tainted.get()
            && !self.native_adj_tainted_z.borrow().contains(u32::from(z))
    }

    pub(crate) fn native_adj_tainted_tiles_in(&self, rect: crate::engine::level::Rect, out: &mut Vec<u32>) {
        let map = self.native_adj_tainted_tiles.borrow();
        let Some(set) = map.get(&rect.z) else { return };
        for &id in set {
            if rect.contains(id) {
                out.push(id);
            }
        }
    }

    /// Batch-allocate horizontal `atmos_adjacent_turfs` lists (`1..=4` distinct tile
    /// keys on one Z level -> `Val::num(1.)`) under single store borrows. Caller
    /// immediately attaches each returned list to its owning tile.
    pub(crate) fn create_tile_adj_batch(
        &self,
        entries: &[(u32, [Val; 4], u8)],
        out: &mut Vec<(u32, Val)>,
    ) {
        out.clear();
        if entries.is_empty() {
            return;
        }
        out.reserve(entries.len());
        let mut items_store = self.items.borrow_mut();
        let mut assoc_store = self.assoc.borrow_mut();
        let mut assoc_only = self.assoc_only.borrow_mut();
        let mut native_adj = self.native_adj.borrow_mut();
        let start_id = items_store.len() as u32;
        assoc_store.grow_empty(items_store.len() + entries.len());
        for (offset, &(tile_id, ref links, count)) in entries.iter().enumerate() {
            vm_count!(list_allocations);
            let id = start_id + offset as u32;
            let slice = &links[..usize::from(count)];
            let mut pos = Positions::with_capacity(slice.len());
            pos.extend_from_slice(slice);
            items_store.push(pos);
            assoc_store[id as usize] = Assoc::from_tile_adj(slice);
            assoc_only.insert(id);
            native_adj.insert(id);
            probe::list(id);
            #[cfg(feature = "level-check")]
            if let Some(check) = self.region_profile.and_then(|p| p.checker.as_ref()) {
                check.list_alloc(id);
            }
            out.push((tile_id, Val { tag: 0x28, data: id }));
        }
        drop(native_adj);
        drop(assoc_only);
        drop(assoc_store);
        drop(items_store);
        for &(_, list_val) in out.iter() {
            self.bind_text_reference(list_val.data, false);
        }
    }

    /// Insert a same-Z tile neighbor into an existing horizontal adjacency list
    /// during cross-band commit join without tainting the Z level's vertical-air flag.
    pub(crate) fn join_tile_adj(&self, id: u32, insert_at: Option<usize>, other: Val) {
        let was_native = {
            let mut native = self.native_adj.borrow_mut();
            if native.contains(id) {
                native.remove(id);
                true
            } else {
                false
            }
        };
        if let Some(at) = insert_at {
            self.insert_items(id, at, &[other]);
        }
        self.set(id, other, Val::num(1.));
        if was_native {
            self.native_adj.borrow_mut().insert(id);
        }
    }

    /// Notify write barriers and profiling without discarding `assoc_only` or
    /// `pos_index` (for mutations that maintain those invariants).
    fn touch(&self, id: u32) {
        probe::list(id);
        self.taint_native_adj(id);
        RefCounts::guard_dirty(self.counts, false, id);
        if let Some(p) = self.region_profile { p.list(id, true, "list.dirty"); }
    }

    /// The vector no longer holds exactly the assoc keys; fall back to the
    /// indexed membership lookup on the next new assoc key. Also called by the
    /// few callers that still mutate `dmlists` directly.
    pub(crate) fn dirty(&self, id: u32) {
        self.touch(id);
        self.clear_assoc_only(id);
        self.native_adj.borrow_mut().remove(id);
        self.drop_pos_index(id);
    }

    /// A new, empty `/list` (or `/alist`) with these items.
    pub(crate) fn create(&self, items: Vec<Val>, alist: bool) -> u32 {
        self.create_positions(items.into(), alist)
    }

    pub(super) fn create_positions(&self, items: Positions, alist: bool) -> u32 {
        vm_count!(list_allocations);
        let assoc_only = !alist && items.is_empty();
        let id = {
            let mut lists = self.items.borrow_mut();
            let id = lists.len() as u32;
            if items.iter().any(|&v| counted::tracked_stored(v)) {
                let mut counts = self.counts.borrow_mut();
                let holder = super::refcount::Holder::List(id);
                for &item in &items {
                    if counted::tracked_stored(item) {
                        counts.add_in(holder, item);
                    }
                }
            }
            lists.push(items);
            id
        };
        self.ensure(id);
        probe::list(id);
        #[cfg(feature = "level-check")]
        if let Some(check) = self.region_profile.and_then(|p| p.checker.as_ref()) { check.list_alloc(id); }
        if alist {
            self.alists.borrow_mut().insert(id);
        } else if assoc_only {
            // Empty, and every later join is either an assoc key or marks this
            // list dirty, so the insert path can skip the membership scan.
            self.assoc_only.borrow_mut().insert(id);
        }
        self.bind_text_reference(id, alist);
        // A freshly created list has zero references until a slot stores it.
        // Queue it so an unreferenced temporary is reclaimed at the next safe
        // point instead of retaining its items forever.
        counted::candidate(self.counts, Val { tag: 0x28, data: id });
        id
    }

    fn bind_text_reference(&self, id: u32, alist: bool) {
        if self.text_refs.new_reference(if alist { 0x55 } else { 0x0f }, id) {
            self.counts.borrow_mut().observe_text_target(Val { tag: 0x28, data: id });
        }
    }

    /// A list owned by an engine store rather than a DM slot.
    pub(crate) fn create_pinned(&self, items: Vec<Val>, alist: bool) -> u32 {
        let id = self.create(items, alist);
        self.counts.borrow_mut().pin_list(id);
        id
    }

    /// The items `for (x in L)` visits: the vector, or an alist's keys in tree order.
    pub(crate) fn items(&self, id: u32) -> Vec<Val> {
        vm_count!(list_enumerate);
        if let Some(p) = self.region_profile { p.list(id, false, "list.items"); }
        if self.is_alist(id) {
            return self.assoc.borrow().get(id as usize)
                .map(|a| a.iter().map(|(key, _)| key).collect())
                .unwrap_or_default();
        }
        self.positional_items(id)
    }

    /// All `(key, value)` associations on `id`, in tree order.
    pub(crate) fn assoc_pairs(&self, id: u32) -> Vec<(Val, Val)> {
        self.assoc.borrow().get(id as usize).map(|a| a.iter().collect()).unwrap_or_default()
    }

    pub(crate) fn len(&self, id: u32) -> usize {
        vm_count!(list_length);
        if let Some(p) = self.region_profile { p.list(id, false, "list.len"); }
        if self.is_alist(id) {
            return self.assoc.borrow().get(id as usize).map_or(0, Assoc::len);
        }
        self.items.borrow().get(id as usize).map_or(0, Positions::len)
    }

    /// `L[key]` for a non-positional key.
    #[inline]
    pub(crate) fn get(&self, id: u32, key: Val) -> Option<Val> {
        vm_count!(list_assoc_get);
        if let Some(p) = self.region_profile { p.list(id, false, "list.get"); }
        let rows = self.assoc.borrow();
        let row = rows.get(id as usize)?;
        if row.is_empty() { return None; }
        row.get(self.key(key))
    }

    /// `L[key] = value` for a non-positional key. On a `/list` the key joins the vector
    /// when no copy of it is there.
    pub(crate) fn set(&self, id: u32, key: Val, value: Val) {
        vm_count!(list_assoc_set);
        probe::list(id);
        self.taint_native_adj(id);
        let inc_sync = !crate::engine::rustdream_disabled("cleanup_inc_sync");
        if inc_sync {
            RefCounts::guard_dirty_skip_cleanup(self.counts, id);
        } else {
            RefCounts::guard_dirty(self.counts, false, id);
        }
        if let Some(p) = self.region_profile { p.list(id, true, "list.set"); }
        if key.tag == 0x2A && key.as_f32().is_nan() {
            self.clear_assoc_only(id);
        }
        let akey = self.key(key);
        let alist = self.is_alist(id);
        let (old_value, assoc_len) = {
            let mut rows = self.assoc.borrow_mut();
            rows.grow_empty(id as usize + 1);
            let row = &mut rows[id as usize];
            let len = row.len();
            (row.set(akey, key, value, alist), len)
        };
        if old_value.is_none() && !alist {
            let pure = self.assoc_only.borrow().contains(id);
            let mut lists = self.items.borrow_mut();
            if let Some(items) = lists.get_mut(id as usize) {
                if (pure && items.len() == assoc_len) || !self.pos_contains(id, items, key) {
                    items.push(key);
                    self.pos_index_add(id, key);
                    counted::track_add_in(self.counts, super::refcount::Holder::List(id), key);
                }
            }
        }
        if old_value.is_none() && alist {
            counted::track_add_in(self.counts, super::refcount::Holder::List(id), key);
        }
        counted::track_replace_in(
            self.counts,
            super::refcount::Holder::List(id),
            old_value,
            Some(value),
        );
        if inc_sync && self.watches_cleanup_list(id) {
            self.maybe_dirty_cleanup_after_set(id, key, old_value, value);
        }
    }

    /// `L[key]`: a number indexes a `/list`'s vector (one-based); anything else, and
    /// every key of an alist, looks up the tree. Bounds are the caller's to check.
    #[inline]
    pub(crate) fn index_get(&self, id: u32, key: Val) -> Val {
        vm_count!(list_index_get);
        if let Some(p) = self.region_profile { p.list(id, false, "list.index_get"); }
        if key.tag == 0x2A && !self.is_alist(id) {
            let index = key.as_f32() as i64;
            return (index >= 1).then(|| self.items.borrow().get(id as usize)?.get(index as usize - 1).copied())
                .flatten()
                .unwrap_or_else(Val::null);
        }
        self.get(id, key).unwrap_or_else(Val::null)
    }

    /// `L[key] = value`, the write side of `index_get`. A positional write past the end
    /// grows the vector (callers that must raise dd.exe's bounds error check first).
    pub(crate) fn index_set(&self, id: u32, key: Val, value: Val) {
        vm_count!(list_index_set);
        if let Some(p) = self.region_profile { p.list(id, true, "list.index_set"); }
        if let Some(p) = self.region_profile { p.list_child(id, value); }
        if key.tag == 0x2A && !self.is_alist(id) {
            let index = key.as_f32() as i64;
            if index < 1 {
                return;
            }
            let i = index as usize - 1;
            let mut grew = false;
            if let Some(items) = self.items.borrow_mut().get_mut(id as usize)
                && i >= items.len()
            {
                items.resize(i + 1, Val::null());
                grew = true;
            }
            if grew {
                self.drop_pos_index(id);
            }
            self.set_at(id, i, value);
            return;
        }
        self.set(id, key, value);
    }

    /// Whether `x in L` holds: a vector item, or an alist key.
    pub(crate) fn contains(&self, id: u32, x: Val) -> bool {
        vm_count!(list_membership);
        if let Some(p) = self.region_profile { p.list(id, false, "list.contains"); }
        if self.is_alist(id) {
            let akey = self.key(x);
            return self.assoc.borrow().get(id as usize).is_some_and(|a| a.contains(akey));
        }
        if self.assoc_only.borrow().contains(id) {
            if x.tag == 0x2A && x.as_f32().is_nan() {
                return false;
            }
            let akey = self.key(x);
            return self.assoc.borrow().get(id as usize)
                .and_then(|a| a.get_pair(akey))
                .is_some_and(|(k, _)| val_eq(&k, &x));
        }
        self.items.borrow().get(id as usize).is_some_and(|items| self.pos_contains(id, items, x))
    }

    /// Drop the values of items that just left a `/list`'s vector (any copy leaving
    /// drops the shared value, as in dd.exe).
    pub(crate) fn forget(&self, id: u32, removed: &[Val]) {
        if removed.is_empty() {
            return;
        }
        let alist = self.is_alist(id);
        let mut rows = self.assoc.borrow_mut();
        let Some(assoc) = rows.get_mut(id as usize).filter(|a| !a.is_empty()) else { return };
        let mut counts = self.counts.borrow_mut();
        for &key in removed {
            if let Some(value) = assoc.remove(self.key(key)) {
                if alist { counts.remove(key); }
                counts.remove(value);
            }
        }
    }

    /// Variant of `forget` returning `(removed_key, removed_assoc_val_or_null)` for
    /// incremental cleanup-journal filtering on non-`assoc_only` lists.
    fn forget_returning(&self, id: u32, removed: &[Val]) -> Vec<(Val, Val)> {
        if removed.is_empty() {
            return Vec::new();
        }
        let alist = self.is_alist(id);
        let mut pairs = Vec::with_capacity(removed.len());
        let mut rows = self.assoc.borrow_mut();
        let assoc = rows.get_mut(id as usize).filter(|a| !a.is_empty());
        if let Some(assoc) = assoc {
            let mut counts = self.counts.borrow_mut();
            for &key in removed {
                if let Some(value) = assoc.remove(self.key(key)) {
                    if alist { counts.remove(key); }
                    counts.remove(value);
                    pairs.push((key, value));
                } else {
                    pairs.push((key, Val::null()));
                }
            }
        } else {
            for &key in removed {
                pairs.push((key, Val::null()));
            }
        }
        pairs
    }

    /// Remove an alist key with its value.
    pub(crate) fn remove_key(&self, id: u32, key: Val) -> bool {
        vm_count!(list_remove);
        let alist = self.is_alist(id);
        let inc_sync = alist && !crate::engine::rustdream_disabled("cleanup_inc_sync");
        if inc_sync {
            probe::list(id);
            self.taint_native_adj(id);
            RefCounts::guard_dirty_skip_cleanup(self.counts, id);
            if let Some(p) = self.region_profile { p.list(id, true, "list.dirty"); }
        } else {
            self.dirty(id);
        }
        let akey = self.key(key);
        let removed = {
            let mut assoc = self.assoc.borrow_mut();
            let Some(assoc) = assoc.get_mut(id as usize) else { return false };
            assoc.remove(akey)
        };
        if let Some(value) = removed {
            if alist { counted::track_remove(self.counts, key); }
            counted::track_remove(self.counts, value);
            if inc_sync {
                self.maybe_dirty_cleanup_after_removal(id, &[(key, value)]);
            }
            true
        } else {
            false
        }
    }

    /// Store an association without adding its key to the vector. Filter lists use
    /// this for `filters["name"]`: the name addresses an entry but is not an item,
    /// so `length()` and `for()` still see only filters.
    pub(crate) fn set_assoc(&self, id: u32, key: Val, value: Val) {
        self.ensure(id);
        self.dirty(id);
        let akey = self.key(key);
        let alist = self.is_alist(id);
        let old_value = self.assoc.borrow_mut()[id as usize].set(akey, key, value, alist);
        if old_value.is_none() {
            if alist {
                counted::track_add_in(self.counts, super::refcount::Holder::List(id), key);
            } else {
                counted::record_holder(self.counts, super::refcount::Holder::List(id), key);
            }
        }
        counted::track_replace_in(
            self.counts,
            super::refcount::Holder::List(id),
            old_value,
            Some(value),
        );
    }

    /// Drop every text-keyed association from a list's tree. Used when rebuilding
    /// a filter list's name index.
    pub(crate) fn remove_text_keys(&self, id: u32) {
        self.dirty(id);
        let keys: Vec<Val> = self
            .assoc
            .borrow()
            .get(id as usize)
            .map(|a| a.iter().filter(|(k, _)| matches!(k.tag, 0x06 | 0x0d)).map(|(k, _)| k).collect())
            .unwrap_or_default();
        for key in keys {
            self.remove_key(id, key);
        }
    }

    /// Replace a `/list`'s vector wholesale, dropping the values of items that are no
    /// longer present at all.
    pub(crate) fn replace_items(&self, id: u32, items: Vec<Val>) {
        if let Some(p) = self.region_profile { p.list(id, true, "list.replace_items"); }
        self.dirty(id);
        let gone: Vec<Val> = {
            let lists = self.items.borrow();
            let old = lists.get(id as usize).map(Positions::as_slice).unwrap_or(&[]);
            for &item in old {
                counted::track_remove(self.counts, item);
            }
            for &item in &items {
                counted::track_add_in(self.counts, super::refcount::Holder::List(id), item);
            }
            lists.get(id as usize).map(|old| disappeared_keys(old, &items)).unwrap_or_default()
        };
        if let Some(slot) = self.items.borrow_mut().get_mut(id as usize) {
            *slot = items.into();
        }
        self.forget(id, &gone);
    }

    /// `L[i] = value` with a positional `i` (zero-based, in range).
    pub(crate) fn set_at(&self, id: u32, index: usize, value: Val) {
        if let Some(p) = self.region_profile { p.list(id, true, "list.set_at"); }
        self.touch(id);
        self.clear_assoc_only(id);
        let old = {
            let mut lists = self.items.borrow_mut();
            let Some(items) = lists.get_mut(id as usize) else { return };
            if index >= items.len() {
                return;
            }
            std::mem::replace(&mut items[index], value)
        };
        if !val_eq(&old, &value) {
            self.pos_index_remove(id, old);
            self.pos_index_add(id, value);
            counted::track_remove(self.counts, old);
            counted::track_add_in(self.counts, super::refcount::Holder::List(id), value);
            self.forget(id, &[old]);
        }
    }

    /// Remove the vector items in `range` (zero-based) and their values.
    pub(crate) fn cut(&self, id: u32, range: std::ops::Range<usize>) {
        vm_count!(list_cut);
        if let Some(p) = self.region_profile { p.list(id, true, "list.cut"); }
        let inc_sync = !crate::engine::rustdream_disabled("cleanup_inc_sync") && !self.is_alist(id);
        if inc_sync {
            probe::list(id);
            self.taint_native_adj(id);
            RefCounts::guard_dirty_skip_cleanup(self.counts, id);
        } else {
            self.touch(id);
        }
        let watched = inc_sync && self.watches_cleanup_list(id);
        if self.assoc.borrow().get(id as usize).is_none_or(Assoc::is_empty) {
            let mut removed_pairs: smallvec::SmallVec<[(Val, Val); 4]> = smallvec::SmallVec::new();
            if let Some(items) = self.items.borrow_mut().get_mut(id as usize) {
                let range = range.start.min(items.len())..range.end.min(items.len());
                for &item in &items[range.clone()] {
                    counted::track_remove(self.counts, item);
                    if watched {
                        removed_pairs.push((item, Val::null()));
                    }
                }
                self.pos_index_remove_slice(id, &items[range.clone()]);
                items.drain(range);
            }
            if watched && !removed_pairs.is_empty() {
                self.maybe_dirty_cleanup_after_removal(id, &removed_pairs);
            }
            return;
        }
        let removed: Positions = {
            let mut lists = self.items.borrow_mut();
            let Some(items) = lists.get_mut(id as usize) else { return };
            let range = range.start.min(items.len())..range.end.min(items.len());
            for &item in &items[range.clone()] {
                counted::track_remove(self.counts, item);
            }
            items.drain(range).collect()
        };
        self.pos_index_remove_slice(id, &removed);
        if watched {
            let pairs = self.forget_returning(id, &removed);
            if !pairs.is_empty() {
                self.maybe_dirty_cleanup_after_removal(id, &pairs);
            }
        } else {
            self.forget(id, &removed);
        }
    }

    /// Batch the ordinary-list last-occurrence removals without repeated shifts.
    pub(crate) fn subtract_items(&self, id: u32, rhs: &[Val]) {
        if let Some(p) = self.region_profile { p.list(id, true, "list.subtract_items"); }
        let inc_sync = !crate::engine::rustdream_disabled("cleanup_inc_sync") && !self.is_alist(id);
        if inc_sync && self.is_assoc_only(id) {
            probe::list(id);
            self.taint_native_adj(id);
            RefCounts::guard_dirty_skip_cleanup(self.counts, id);
            let pairs = self.subtract_assoc_only_inner(id, rhs);
            if !pairs.is_empty() {
                self.maybe_dirty_cleanup_after_removal(id, &pairs);
            }
            return;
        }
        if inc_sync {
            probe::list(id);
            self.taint_native_adj(id);
            RefCounts::guard_dirty_skip_cleanup(self.counts, id);
        } else {
            self.touch(id);
        }
        let mut remaining = HashMap::<(u8, u32), usize>::with_capacity(rhs.len());
        for &value in rhs {
            if let Some(key) = equality_key(value) {
                *remaining.entry(key).or_default() += 1;
            }
        }
        let mut removed = Vec::new();
        let emptied = {
            let mut lists = self.items.borrow_mut();
            let Some(items) = lists.get_mut(id as usize) else { return };
            let mut keep = vec![true; items.len()];
            for (index, &value) in items.iter().enumerate().rev() {
                if let Some(count) = equality_key(value).and_then(|key| remaining.get_mut(&key))
                    && *count != 0
                {
                    *count -= 1;
                    keep[index] = false;
                    removed.push(value);
                }
            }
            let mut index = 0;
            items.retain(|_| {
                let retain = keep[index];
                index += 1;
                retain
            });
            items.is_empty()
        };
        if !removed.is_empty() {
            let mut counts = self.counts.borrow_mut();
            for &value in &removed {
                counts.remove(value);
            }
        }
        if emptied && !self.is_alist(id) {
            self.drop_pos_index(id);
            let old_assoc = self
                .assoc
                .borrow_mut()
                .get_mut(id as usize)
                .map(std::mem::take);
            let mut removed_pairs = Vec::new();
            if let Some(assoc) = old_assoc
                && !assoc.is_empty()
            {
                let mut counts = self.counts.borrow_mut();
                for (key, value) in assoc.iter() {
                    counts.remove(value);
                    if inc_sync {
                        removed_pairs.push((key, value));
                    }
                }
            }
            if inc_sync {
                for &val in &removed {
                    if val.tag == 0x28 || (val.tag == 0x29 && crate::engine::tiles::is_tile(val.data)) {
                        removed_pairs.push((val, Val::null()));
                    }
                }
                if !removed_pairs.is_empty() {
                    self.maybe_dirty_cleanup_after_removal(id, &removed_pairs);
                }
            }
        } else {
            self.pos_index_remove_slice(id, &removed);
            if inc_sync {
                let removed_pairs = self.forget_returning(id, &removed);
                if !removed_pairs.is_empty() {
                    self.maybe_dirty_cleanup_after_removal(id, &removed_pairs);
                }
            } else {
                self.forget(id, &removed);
            }
        }
    }

    /// Fast single-pass removal for `assoc_only` non-alist lists (unique keys matching `assoc`).
    /// Returns `(removed_key, removed_assoc_val)` for every key actually removed.
    fn subtract_assoc_only_inner(&self, id: u32, rhs: &[Val]) -> Vec<(Val, Val)> {
        if rhs.is_empty() {
            return Vec::new();
        }
        let mut removed_pairs: Vec<(Val, Val)> = Vec::new();
        let mut present_keys: HashSet<(u8, u32)> = HashSet::new();
        {
            let mut rows = self.assoc.borrow_mut();
            let Some(assoc) = rows.get_mut(id as usize) else {
                return Vec::new();
            };
            if assoc.is_empty() {
                return Vec::new();
            }
            for &key in rhs {
                let Some(ek) = equality_key(key) else {
                    continue;
                };
                if present_keys.contains(&ek) {
                    continue;
                }
                if let Some(val) = assoc.remove(self.key(key)) {
                    present_keys.insert(ek);
                    removed_pairs.push((key, val));
                }
            }
        }
        if removed_pairs.is_empty() {
            return Vec::new();
        }
        let emptied = {
            let mut lists = self.items.borrow_mut();
            let Some(items) = lists.get_mut(id as usize) else {
                return removed_pairs;
            };
            if present_keys.len() >= items.len() {
                items.clear();
            } else {
                items.retain(|v| equality_key(*v).is_none_or(|ek| !present_keys.contains(&ek)));
            }
            items.is_empty()
        };
        {
            let mut counts = self.counts.borrow_mut();
            for &(key, val) in &removed_pairs {
                counts.remove(key);
                counts.remove(val);
            }
        }
        if emptied {
            self.drop_pos_index(id);
        } else if !self.pos_index.borrow().is_empty() {
            if let Some(idx) = self.pos_index.borrow_mut().get_mut(&id) {
                for &ek in &present_keys {
                    idx.remove(ek);
                }
            }
        }
        removed_pairs
    }

    fn list_has_no_tiles_or_sublists(&self, id: u32) -> bool {
        if !self.is_live(id) {
            return true;
        }
        let no_ref = |v: Val| {
            v.tag != 0x28 && !(v.tag == 0x29 && crate::engine::tiles::is_tile(v.data))
        };
        if let Some(items) = self.items.borrow().get(id as usize)
            && !items.as_slice().iter().copied().all(no_ref)
        {
            return false;
        }
        if let Some(assoc) = self.assoc.borrow().get(id as usize)
            && !assoc.iter().all(|(k, v)| no_ref(k) && no_ref(v))
        {
            return false;
        }
        true
    }

    fn watches_cleanup_list(&self, id: u32) -> bool {
        let counts = self.counts.borrow();
        counts.cleanup.as_ref().is_some_and(|j| j.watches_list(id))
    }

    /// Notify `cleanup::Journal` only if any removed `(key, value)` entry could hold
    /// a tile reference or an aliased/non-trivial sublist. Dead tile-free sublists
    /// (such as `_signal_procs[movable]` tables) are pruned from `journal.lists`.
    fn maybe_dirty_cleanup_after_removal(&self, id: u32, removed_pairs: &[(Val, Val)]) {
        let cleanup = {
            let counts = self.counts.borrow();
            match &counts.cleanup {
                Some(j) if j.watches_list(id) => j.clone(),
                _ => return,
            }
        };
        let mut dead_sublists: smallvec::SmallVec<[u32; 4]> = smallvec::SmallVec::new();
        let mut needs_dirty = false;
        for &(k, v) in removed_pairs {
            if k.tag == 0x28
                || (k.tag == 0x29 && crate::engine::tiles::is_tile(k.data))
                || (v.tag == 0x29 && crate::engine::tiles::is_tile(v.data))
            {
                needs_dirty = true;
                break;
            }
            if v.tag == 0x28 {
                if self.counts.borrow().list(v.data) == 0 && self.list_has_no_tiles_or_sublists(v.data)
                {
                    dead_sublists.push(v.data);
                } else if self.len(v.data) == 0 && self.list_has_no_tiles_or_sublists(v.data) {
                    // Empty sublist still referenced by a local var (e.g. `target_procs` in
                    // DM `UnregisterSignal`): skip dirtying `id` and leave `v.data` watched in
                    // `journal.lists` so any later mutation dirties the owner, while empty GC
                    // reclaim prunes `v.data` cleanly without dirtying.
                } else {
                    needs_dirty = true;
                    break;
                }
            }
        }
        if needs_dirty || !cleanup.can_skip_removal_dirty(id, &dead_sublists) {
            cleanup.list_write(id);
        }
    }

    /// Notify `cleanup::Journal` after `Lists::set(id, key, value)` only if the
    /// key, old value, or new value could introduce or remove a tile reference.
    /// A fresh tile-free sublist (e.g. `elem._signal_procs[movable] = target_procs`)
    /// inherits `id`'s watched owners without dirtying `id`.
    fn maybe_dirty_cleanup_after_set(&self, id: u32, key: Val, old_value: Option<Val>, value: Val) {
        let cleanup = {
            let counts = self.counts.borrow();
            match &counts.cleanup {
                Some(j) if j.watches_list(id) => j.clone(),
                _ => return,
            }
        };
        let is_tile_val = |v: Val| v.tag == 0x29 && crate::engine::tiles::is_tile(v.data);
        if key.tag == 0x28 || is_tile_val(key) || is_tile_val(value) {
            cleanup.list_write(id);
            return;
        }
        let mut dead_old_sublist = None;
        if let Some(ov) = old_value
            && ov != value
        {
            if is_tile_val(ov) {
                cleanup.list_write(id);
                return;
            }
            if ov.tag == 0x28 {
                if self.counts.borrow().list(ov.data) == 0 && self.list_has_no_tiles_or_sublists(ov.data) {
                    dead_old_sublist = Some(ov.data);
                } else if self.len(ov.data) == 0 && self.list_has_no_tiles_or_sublists(ov.data) {
                    // Empty sublist still held by a local; remains watched until GC prunes it.
                } else {
                    cleanup.list_write(id);
                    return;
                }
            }
        }
        let mut new_sublist = None;
        if value.tag == 0x28 {
            if self.list_has_no_tiles_or_sublists(value.data) {
                new_sublist = Some(value.data);
            } else {
                cleanup.list_write(id);
                return;
            }
        }
        if !cleanup.can_skip_set_dirty(id, new_sublist, dead_old_sublist) {
            cleanup.list_write(id);
        }
    }

    /// Remove scrubbed tile keys from a listener's `_signal_procs` list without
    /// queueing the cleanup journal, returning `(incremental_ok, Vec<(tile_id, removed_tp_val)>)`.
    /// Falls back to standard dirtying removal if the list is neither `alist` nor `assoc_only`.
    pub(crate) fn scrub_signal_procs_keys(&self, id: u32, rhs: &[Val]) -> (bool, Vec<(u32, Val)>) {
        if self.is_alist(id) {
            probe::list(id);
            self.taint_native_adj(id);
            RefCounts::guard_dirty_skip_cleanup(self.counts, id);
            if let Some(p) = self.region_profile { p.list(id, true, "list.scrub_signal_procs"); }
            let mut removed = Vec::new();
            let mut assoc_rows = self.assoc.borrow_mut();
            let Some(assoc) = assoc_rows.get_mut(id as usize) else {
                return (true, removed);
            };
            let mut counts = self.counts.borrow_mut();
            for &key in rhs {
                if let Some(val) = assoc.remove(self.key(key)) {
                    counts.remove(key);
                    counts.remove(val);
                    if key.tag == 0x29 {
                        removed.push((key.data, val));
                    }
                }
            }
            return (true, removed);
        }
        if !self.is_assoc_only(id) {
            self.subtract_items(id, rhs);
            return (false, Vec::new());
        }
        probe::list(id);
        self.taint_native_adj(id);
        RefCounts::guard_dirty_skip_cleanup(self.counts, id);
        if let Some(p) = self.region_profile { p.list(id, true, "list.scrub_signal_procs"); }
        let pairs = self.subtract_assoc_only_inner(id, rhs);
        let removed = pairs
            .into_iter()
            .filter_map(|(k, v)| (k.tag == 0x29).then_some((k.data, v)))
            .collect();
        (true, removed)
    }

    /// Empty a `/list` or `/alist`, items and values alike (`L.len = 0`).
    pub(crate) fn clear(&self, id: u32) {
        if let Some(p) = self.region_profile { p.list(id, true, "list.clear"); }
        let inc_sync = !crate::engine::rustdream_disabled("cleanup_inc_sync");
        if inc_sync {
            probe::list(id);
            self.taint_native_adj(id);
            RefCounts::guard_dirty_skip_cleanup(self.counts, id);
        } else {
            self.touch(id);
        }
        let watched = inc_sync && self.watches_cleanup_list(id);
        let mut removed_pairs: Vec<(Val, Val)> = Vec::new();
        self.drop_pos_index(id);
        if let Some(items) = self.items.borrow_mut().get_mut(id as usize) {
            for &item in items.iter() {
                counted::track_remove(self.counts, item);
                if watched {
                    removed_pairs.push((item, Val::null()));
                }
            }
            items.clear();
        }
        let alist = self.is_alist(id);
        if let Some(assoc) = self.assoc.borrow_mut().get_mut(id as usize) {
            for (key, value) in assoc.iter() {
                if alist { counted::track_remove(self.counts, key); }
                counted::track_remove(self.counts, value);
                if watched {
                    removed_pairs.push((key, value));
                }
            }
            *assoc = Assoc::default();
        }
        if !alist {
            self.assoc_only.borrow_mut().insert(id);
        }
        if watched && !removed_pairs.is_empty() {
            self.maybe_dirty_cleanup_after_removal(id, &removed_pairs);
        }
    }

    /// `L.len = n` on a `/list`.
    pub(crate) fn resize(&self, id: u32, len: usize) {
        if let Some(p) = self.region_profile { p.list(id, true, "list.resize"); }
        let current = self.items.borrow().get(id as usize).map_or(0, Positions::len);
        if len < current {
            self.cut(id, len..current);
        } else if len > current {
            self.dirty(id);
            if let Some(items) = self.items.borrow_mut().get_mut(id as usize) {
                items.resize(len, Val::null());
            }
        } else {
            self.touch(id);
        }
    }

    /// The value of each item of `src` that has one, as `(key, value)` pairs.
    pub(crate) fn values_of(&self, src: u32) -> Vec<(Val, Val)> {
        self.assoc.borrow().get(src as usize).map(|a| a.iter().collect()).unwrap_or_default()
    }

    /// Append items to a `/list`, giving each the value it had in `values`.
    pub(crate) fn append(&self, id: u32, items: &[Val], values: &[(Val, Val)]) {
        vm_count!(list_append);
        if let Some(p) = self.region_profile { p.list(id, true, "list.append"); }
        let inc_sync = !crate::engine::rustdream_disabled("cleanup_inc_sync");
        if inc_sync {
            probe::list(id);
            self.taint_native_adj(id);
            RefCounts::guard_dirty_skip_cleanup(self.counts, id);
        } else {
            self.touch(id);
        }
        self.clear_assoc_only(id);
        if let Some(list) = self.items.borrow_mut().get_mut(id as usize) {
            for &item in items {
                counted::track_add_in(self.counts, super::refcount::Holder::List(id), item);
            }
            list.extend_from_slice(items);
        }
        self.pos_index_add_slice(id, items);
        let mut dirty_override = false;
        if !values.is_empty() {
            let present = (items.len() >= 64 && values.len() >= 64)
                .then(|| items.iter().copied().filter_map(equality_key).collect::<HashSet<_>>());
            let alist = self.is_alist(id);
            self.ensure(id);
            let mut assoc = self.assoc.borrow_mut();
            for &(key, value) in values {
                let included = match &present {
                    Some(set) => equality_key(key).is_some_and(|k| set.contains(&k)),
                    None => items.iter().any(|item| val_eq(item, &key)),
                };
                if included {
                    let akey = self.key(key);
                    let old = assoc[id as usize].get(akey);
                    if old.is_some() {
                        dirty_override = true;
                    }
                    if old.is_none() && alist {
                        counted::track_add_in(self.counts, super::refcount::Holder::List(id), key);
                    }
                    counted::track_replace_in(
                        self.counts,
                        super::refcount::Holder::List(id),
                        old,
                        Some(value),
                    );
                    assoc[id as usize].set(akey, key, value, alist);
                }
            }
        }
        if inc_sync && self.watches_cleanup_list(id) {
            let is_clean = |v: Val| {
                v.tag != 0x28 && !(v.tag == 0x29 && crate::engine::tiles::is_tile(v.data))
            };
            let clean = !dirty_override
                && items.iter().copied().all(is_clean)
                && values.iter().all(|&(k, v)| is_clean(k) && is_clean(v));
            let cleanup = self.counts.borrow().cleanup.clone();
            if let Some(cleanup) = cleanup
                && (!clean || !cleanup.can_skip_set_dirty(id, None, None))
            {
                cleanup.list_write(id);
            }
        }
    }

    /// Merge into an alist (`AL += x`, `AL |= x`, `AL.Add(x)`): a list source adds its
    /// keys, anything else is one key. A missing key gets the source's value, or null.
    /// An existing key keeps its value, unless `overwrite_plain` is set and the source is
    /// a plain list that gives the key a value (`+=` and `Add`, not `|=`).
    pub(crate) fn alist_merge(&self, id: u32, src: Val, overwrite_plain: bool) {
        let (keys, src_alist) = if src.tag == 0x28 {
            (self.items(src.data), self.is_alist(src.data))
        } else {
            (vec![src], true)
        };
        for key in keys {
            let value = if src.tag == 0x28 { self.get(src.data, key) } else { None };
            if !self.contains(id, key) {
                self.set(id, key, value.unwrap_or_else(Val::null));
            } else if overwrite_plain && !src_alist && let Some(value) = value {
                self.set(id, key, value);
            }
        }
    }

    /// A copy of the items in `range` (zero-based) with their values. Copying a whole
    /// alist keeps it an alist.
    pub(crate) fn copy(&self, id: u32, range: Option<std::ops::Range<usize>>) -> u32 {
        vm_count!(list_copy);
        if let Some(p) = self.region_profile { p.list(id, false, "list.copy"); }
        let alist = self.is_alist(id);
        let nid = self.create(Vec::new(), alist);
        if alist {
            let tree = self.assoc.borrow().get(id as usize).cloned().unwrap_or_default();
            for (key, value) in tree.iter() {
                counted::track_add_in(self.counts, super::refcount::Holder::List(nid), key);
                counted::track_add_in(self.counts, super::refcount::Holder::List(nid), value);
            }
            self.assoc.borrow_mut()[nid as usize] = tree;
        } else {
            let items = {
                let lists = self.items.borrow();
                let all = lists.get(id as usize).map_or(&[][..], Positions::as_slice);
                let slice = match range {
                    Some(r) => &all[r.start.min(all.len())..r.end.min(all.len())],
                    None => all,
                };
                Positions::from_slice(slice)
            };
            let values = self.values_of(id);
            if values.is_empty() {
                vm_count!(list_append);
                if let Some(p) = self.region_profile { p.list(nid, true, "list.append"); }
                self.dirty(nid);
                if items.iter().any(|&v| counted::tracked_stored(v)) {
                    let mut counts = self.counts.borrow_mut();
                    let holder = super::refcount::Holder::List(nid);
                    for &value in &items {
                        if counted::tracked_stored(value) {
                            counts.add_in(holder, value);
                        }
                    }
                }
                self.items.borrow_mut()[nid as usize] = items;
            } else {
                self.append(nid, &items, &values);
            }
        }
        nid
    }
    /// Register every stored list value in the counter table and holder index.
    pub(crate) fn track_all(&self) {
        for (id, items) in self.items.borrow().entries() {
            let holder = super::refcount::Holder::List(id);
            for &item in items {
                counted::track_add_in(self.counts, holder, item);
            }
        }
        let alists = self.alists.borrow();
        for (id, assoc) in self.assoc.borrow().entries() {
            let holder = super::refcount::Holder::List(id);
            let alist = alists.contains(&id);
            for (key, value) in assoc.iter() {
                if alist {
                    counted::track_add_in(self.counts, holder, key);
                } else {
                    counted::record_holder(self.counts, holder, key);
                }
                counted::track_add_in(self.counts, holder, value);
            }
        }
    }

    /// Scrub hard-deleted values out of a specific set of candidate list IDs.
    /// Returns `(list_id, was_assoc)` for each list that actually contained a match.
    pub(crate) fn scrub_deleted_ids(
        &self,
        ids: &[u32],
        active: &[Val],
        is_vis_locs: impl Fn(u32) -> bool,
    ) -> Vec<(u32, bool)> {
        let mut hits = Vec::new();
        if ids.is_empty() || active.is_empty() {
            return hits;
        }
        for &id in ids {
            if self.is_dead(id) {
                continue;
            }
            let assoc_hit = self
                .assoc
                .borrow()
                .get(id as usize)
                .is_some_and(|row| row.contains_any(active));
            if assoc_hit {
                self.dirty(id);
                let track_keys = self.is_alist(id);
                let mut removed = smallvec::SmallVec::<[Val; 4]>::new();
                if let Some(row) = self.assoc.borrow_mut().get_mut(id as usize) {
                    row.scrub(active, track_keys, |v| removed.push(v));
                }
                for v in removed {
                    counted::track_remove(self.counts, v);
                }
                hits.push((id, true));
            }
            let item_hit = self
                .items
                .borrow()
                .get(id as usize)
                .is_some_and(|items| items.iter().any(|v| active.contains(v)))
                && !is_vis_locs(id);
            if item_hit {
                self.dirty(id);
                let mut removed = smallvec::SmallVec::<[Val; 4]>::new();
                if let Some(items) = self.items.borrow_mut().get_mut(id as usize) {
                    for slot in items.iter_mut() {
                        if active.contains(slot) {
                            removed.push(std::mem::replace(slot, Val::null()));
                        }
                    }
                }
                for v in removed {
                    counted::track_remove(self.counts, v);
                }
                hits.push((id, false));
            }
        }
        hits
    }

    /// Scrub hard-deleted values out of all live lists and alists, updating
    /// refcounts and pruning `active` as each target's stored refcount reaches 0.
    pub(crate) fn scrub_deleted(
        &self,
        active: &mut smallvec::SmallVec<[Val; 4]>,
        is_vis_locs: impl Fn(u32) -> bool,
    ) {
        if active.is_empty() {
            return;
        }
        let fast = !crate::engine::rustdream_disabled("hard_delete_fast");
        let skip_native_adj = fast
            && !active
                .iter()
                .any(|v| v.tag == 0x29 && crate::engine::tiles::is_tile(v.data));
        // Pass 1: associative tables (keys removed, values nulled).
        let assoc_hits: Vec<u32> = {
            let dead_guard = self.dead.borrow();
            let dead: &IdBits = &dead_guard;
            let native_adj_guard = self.native_adj.borrow();
            let native_adj: &IdBits = &native_adj_guard;
            let rows = self.assoc.borrow();
            let active_slice = active.as_slice();
            rows.find_matching_ids(|id, row| {
                !dead.contains(id)
                    && !(skip_native_adj && native_adj.contains(id))
                    && row.contains_any(active_slice)
            })
        };
        for id in assoc_hits {
            self.dirty(id);
            let track_keys = self.is_alist(id);
            let mut removed = smallvec::SmallVec::<[Val; 4]>::new();
            if let Some(row) = self.assoc.borrow_mut().get_mut(id as usize) {
                row.scrub(active, track_keys, |v| removed.push(v));
            }
            for v in removed {
                counted::track_remove(self.counts, v);
            }
        }
        {
            let counts = self.counts.borrow();
            active.retain(|v| counts.stored_count(*v) > 0);
        }
        if active.is_empty() {
            return;
        }
        // Pass 2: positional vectors (matching slots nulled, keeping length).
        let mut item_hits: Vec<u32> = {
            let dead_guard = self.dead.borrow();
            let dead: &IdBits = &dead_guard;
            let native_adj_guard = self.native_adj.borrow();
            let native_adj: &IdBits = &native_adj_guard;
            let rows = self.items.borrow();
            let active_slice = active.as_slice();
            rows.find_matching_ids(|id, items| {
                !dead.contains(id)
                    && !(skip_native_adj && native_adj.contains(id))
                    && items.iter().any(|v| active_slice.contains(v))
            })
        };
        item_hits.retain(|&id| !is_vis_locs(id));
        for id in item_hits {
            self.dirty(id);
            let mut removed = smallvec::SmallVec::<[Val; 4]>::new();
            if let Some(items) = self.items.borrow_mut().get_mut(id as usize) {
                for slot in items.iter_mut() {
                    if active.contains(slot) {
                        removed.push(std::mem::replace(slot, Val::null()));
                    }
                }
            }
            for v in removed {
                counted::track_remove(self.counts, v);
            }
        }
        {
            let counts = self.counts.borrow();
            active.retain(|v| counts.stored_count(*v) > 0);
        }
    }

    /// Scrub untracked values matching `pred` (such as shrunk `TileMap` tiles or
    /// deleted `/icon` handles) out of all live lists and alists.
    pub(crate) fn scrub_matching(
        &self,
        pred: impl Fn(Val) -> bool + Copy,
        is_vis_locs: impl Fn(u32) -> bool,
    ) {
        let assoc_hits: Vec<u32> = {
            let dead = self.dead.borrow();
            let rows = self.assoc.borrow();
            rows.entries()
                .filter(|&(id, row)| !dead.contains(id) && row.contains_matching(pred))
                .map(|(id, _)| id)
                .collect()
        };
        for id in assoc_hits {
            self.dirty(id);
            let track_keys = self.is_alist(id);
            let mut removed = smallvec::SmallVec::<[Val; 4]>::new();
            if let Some(row) = self.assoc.borrow_mut().get_mut(id as usize) {
                row.scrub_matching(pred, track_keys, |v| removed.push(v));
            }
            for v in removed {
                counted::track_remove(self.counts, v);
            }
        }
        let item_hits: Vec<u32> = {
            let dead = self.dead.borrow();
            let rows = self.items.borrow();
            rows.entries()
                .filter(|&(id, items)| {
                    !dead.contains(id)
                        && items.iter().any(|&v| pred(v))
                        && !is_vis_locs(id)
                })
                .map(|(id, _)| id)
                .collect()
        };
        for id in item_hits {
            self.dirty(id);
            let mut removed = smallvec::SmallVec::<[Val; 4]>::new();
            if let Some(items) = self.items.borrow_mut().get_mut(id as usize) {
                for slot in items.iter_mut() {
                    if pred(*slot) {
                        removed.push(std::mem::replace(slot, Val::null()));
                    }
                }
            }
            for v in removed {
                counted::track_remove(self.counts, v);
            }
        }
    }
}

impl WorldState {
    #[inline]
    pub(crate) fn lists(&self) -> Lists<'_> {
        Lists {
            counts: &self.ref_counts,
            region_profile: self.region_profile.as_deref(),
            text_refs: &self.lent_ids,
            items: &self.dmlists,
            assoc: &self.assoc,
            alists: &self.alist_ids,
            dead: &self.dead_lists,
            assoc_only: &self.assoc_only,
            native_adj: &self.native_adj,
            native_adj_tainted_z: &self.native_adj_tainted_z,
            native_adj_tainted_tiles: &self.native_adj_tainted_tiles,
            native_adj_all_tainted: &self.native_adj_all_tainted,
            pos_index: &self.pos_index,
            args_lists: &self.args_lists,
            verb_lists: &self.verb_lists,
            filters: &self.filters,
            objects: &self.objects,
            class_tags: &self.class_tags,
        }
    }
}

impl Frame {
    #[inline]
    pub(crate) fn lists(&self) -> Lists<'_> {
        self.world.lists()
    }
}

impl Vm<'_> {
    #[inline]
    pub(crate) fn lists(&self) -> Lists<'_> {
        self.world.lists()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn short_positional_rows_survive_spilling_and_remain_independent() {
        use super::*;
        crate::runtime::with_test_vm(|vm| {
            let lists = vm.lists();
            let pair = [Val::num(1.0), Val::num(2.0)];
            let id = lists.create_positions(Positions::from_slice(&pair), false);
            assert!(!lists.items.borrow()[id as usize].spilled());
            let copy = lists.copy(id, None);
            lists.append(id, &[Val::num(3.0)], &[]);
            assert!(lists.items.borrow()[id as usize].spilled());
            lists.set_at(id, 0, Val::null());
            assert_eq!(lists.positional_items(copy), pair);
            assert_eq!(lists.index_get(id, Val::num(1.0)), Val::null());
            assert_eq!(lists.index_get(id, Val::num(3.0)), Val::num(3.0));
            assert_eq!(lists.len(id), 3);
        });
    }

    use super::*;

    #[test]
    fn find_and_membership_keep_their_distinct_numeric_equality() {
        crate::runtime::with_test_vm(|vm| {
            let f = vm.standalone_frame(Val::null(), 0);
            let id = f.push_list(vec![Val::null(), Val::num(-0.0), Val::num(f32::NAN)]);
            assert_eq!(vm.list_method("Find", id, &[Val::num(0.0)], &f), Ok(Val::num(1.0)));
            assert_eq!(vm.list_method("Find", id, &[Val::num(0.0), Val::num(2.0)], &f), Ok(Val::num(0.0)));
            assert_eq!(vm.list_method("Find", id, &[Val::num(f32::NAN)], &f), Ok(Val::num(3.0)));
            assert!(!f.lists().contains(id, Val::num(f32::NAN)));
        });
    }

    #[test]
    fn replacing_null_associations_preserves_keys_and_value_ownership() {
        crate::runtime::with_test_vm(|vm| {
            let lists = vm.lists();
            let id = lists.create(Vec::new(), false);
            let child = Val { tag: 0x28, data: lists.create(Vec::new(), false) };
            for n in 1..=4 {
                let key = Val::num(n as f32);
                lists.set(id, key, Val::null());
                lists.set(id, key, child);
                assert_eq!(lists.len(id), n);
                assert_eq!(vm.world.ref_counts.borrow().list(child.data), n as u32);
                lists.set_assoc(id, key, Val::null());
                assert_eq!(lists.get(id, key), Some(Val::null()));
                assert_eq!(vm.world.ref_counts.borrow().list(child.data), n as u32 - 1);
                lists.set(id, key, child);
            }
        });
    }

    #[test]
    fn indexed_membership_matches_value_equality_for_mixed_keys() {
        let pool = [Val::null(), Val { tag: 0, data: 17 },
            Val::num(0.0), Val::num(-0.0), Val::num(1.0),
            Val::num(f32::NAN), Val::num(f32::from_bits(0x7fc00001)),
            Val { tag: 0x29, data: 1 }, Val { tag: 0x29, data: 2 },
            Val { tag: 0x06, data: 1 }, Val { tag: 0x28, data: 1 }];
        for length in [0, 1, 63, 64, 128] {
            let old: Vec<_> = pool.into_iter().cycle().take(length).collect();
            for offset in 0..pool.len() {
                let new: Vec<_> = pool[offset..].iter().copied().cycle().take(length).collect();
                let expected: Vec<_> = old.iter().filter(|value|
                    !new.iter().any(|item| val_eq(item, value))).copied().collect();
                let actual = disappeared_keys(&old, &new);
                assert_eq!(actual.iter().map(|v| (v.tag, v.data)).collect::<Vec<_>>(),
                    expected.iter().map(|v| (v.tag, v.data)).collect::<Vec<_>>());
            }
        }
    }

    #[test]
    fn large_union_and_intersection_keep_order_multiplicity_and_left_values() {
        crate::runtime::with_test_vm(|vm| {
            let frame = vm.standalone_frame(Val::null(), 0);
            let lists = frame.lists();
            let key = |n| Val { tag: 6, data: n };
            let zeroes = [Val::num(-0.0), Val::num(0.0)];
            let nan = Val::num(f32::NAN);
            let left_items: Vec<_> = (0..96).map(key).chain([key(80), Val::null(), zeroes[0], nan]).collect();
            let right_items: Vec<_> = (32..128).rev().map(key)
                .chain([key(80), key(80), Val { tag: 0, data: 2 }, zeroes[1], nan, nan]).collect();
            let list = |items: Vec<Val>| Val { tag: 0x28, data: lists.create(items, false) };
            let left = list(left_items.clone());
            let right = list(right_items.clone());
            for n in 0..96 { lists.set(left.data, key(n), Val::num(1.)); }
            for n in 32..128 { lists.set(right.data, key(n), Val::num(2.)); }

            for op in ["|", "&"] {
                let result = vm.list_bitwise(&frame, op, left, right);
                let mut expected = Vec::new();
                if op == "|" {
                    expected.extend_from_slice(&left_items);
                    for item in &right_items {
                        if !expected.iter().any(|v| val_eq(v, item)) { expected.push(*item); }
                    }
                } else {
                    let mut pool = right_items.clone();
                    for item in &left_items {
                        if let Some(position) = pool.iter().position(|v| val_eq(v, item)) {
                            pool.remove(position);
                            expected.push(*item);
                        }
                    }
                }
                let actual = lists.items(result.data);
                let bits = |v: &Val| (v.tag, v.data);
                assert_eq!(actual.iter().map(bits).collect::<Vec<_>>(), expected.iter().map(bits).collect::<Vec<_>>());
                assert_eq!(lists.get(result.data, key(80)), Some(Val::num(1.)));
                assert_eq!(lists.get(result.data, key(120)), (op == "|").then(|| Val::num(2.)));
            }
        });
    }

    #[test]
    fn numbers_order_by_value() {
        let order: Vec<u32> = [-3.5f32, -1.0, -0.0, 0.0, 0.5, 2.0, 10.0].iter().map(|&x| number_ord(x)).collect();
        assert!(order.windows(2).all(|w| w[0] <= w[1]), "{order:?}");
        assert_eq!(number_ord(-0.0), number_ord(0.0));
    }

    #[test]
    fn destroyed_pinned_lists_release_metadata_without_reusing_ids() {
        crate::runtime::with_test_vm(|vm| {
            let lists = vm.lists();
            let base_pinned = vm.world.ref_counts.borrow().pinned_stats().0;
            let survivor = lists.create_pinned(vec![Val::num(42.0)], false);
            for _ in 0..3 {
                let mut batch = Vec::with_capacity(10_000);
                for _ in 0..10_000 {
                    batch.push(lists.create_pinned(vec![Val::num(1.0); 16], false));
                }
                assert_eq!(vm.world.ref_counts.borrow().pinned_stats().0, base_pinned + 1 + 10_000);
                for id in batch {
                    lists.kill(id);
                    assert!(lists.is_dead(id));
                }
                let counts = vm.world.ref_counts.borrow();
                let (len, cap) = counts.pinned_stats();
                assert_eq!(len, base_pinned + 1);
                assert!(counts.is_pinned(survivor));
                assert!(cap <= 1024);
            }
            assert_eq!(lists.items(survivor)[0].as_f32(), 42.0);
        });
    }

    #[test]
    fn ordinary_list_assoc_keys_count_once_and_scrub_without_underflow() {
        crate::runtime::with_test_vm(|vm| {
            let before_underflows = super::super::refcount::underflows();
            let lists = vm.lists();
            let key = Val::object(vm.heap().alloc(0, &[]));
            let val = Val::object(vm.heap().alloc(0, &[]));

            // Ordinary /list: key in vector + assoc counts once; value counts once.
            let ordinary = lists.create(Vec::new(), false);
            lists.set(ordinary, key, val);
            assert_eq!(vm.world.ref_counts.borrow().object(key.data), 1);
            assert_eq!(vm.world.ref_counts.borrow().object(val.data), 1);

            // Copying preserves single-counted key.
            let copy = lists.copy(ordinary, None);
            assert_eq!(vm.world.ref_counts.borrow().object(key.data), 2);
            assert_eq!(vm.world.ref_counts.borrow().object(val.data), 2);
            lists.kill(copy);
            assert_eq!(vm.world.ref_counts.borrow().object(key.data), 1);
            assert_eq!(vm.world.ref_counts.borrow().object(val.data), 1);

            // /alist: key and value each count once, released on kill.
            let strict = lists.create(Vec::new(), true);
            lists.set(strict, key, val);
            assert_eq!(vm.world.ref_counts.borrow().object(key.data), 2);
            assert_eq!(vm.world.ref_counts.borrow().object(val.data), 2);

            // Hard-deleting key scrubs both ordinary list and alist cleanly.
            let f = vm.standalone_frame(Val::null(), 0);
            vm.delete_object(&f, key, 0).unwrap();
            assert_eq!(vm.world.ref_counts.borrow().object(key.data), 0);
            assert_eq!(vm.world.ref_counts.borrow().object(val.data), 0);
            assert_eq!(lists.len(ordinary), 1);
            assert_eq!(lists.positional_items(ordinary), vec![Val::null()]);
            assert_eq!(lists.len(strict), 0);
            assert_eq!(super::super::refcount::underflows(), before_underflows);
        });
    }

    #[test]
    fn assoc_only_survives_removals_and_dirty_pos_index_stays_exact() {
        crate::runtime::with_test_vm(|vm| {
            let lists = vm.lists();
            let id = lists.create(Vec::new(), false);
            assert!(lists.assoc_only.borrow().contains(id));

            // Insert 200 distinct object keys -> spills Empty -> Single -> Pair -> Hashed.
            let keys: Vec<Val> = (0..200).map(|_| Val::object(vm.heap().alloc(0, &[]))).collect();
            for (i, &k) in keys.iter().enumerate() {
                lists.set(id, k, Val::num(i as f32 + 1.0));
            }
            assert!(lists.assoc_only.borrow().contains(id));
            assert_eq!(lists.len(id), 200);

            // cut (single L -= k from UnregisterSignal), subtract_items, remove_all, swap_items, resize shrink
            // must all preserve assoc_only so subsequent L[new_key] = val stays O(1).
            lists.cut(id, 0..1);
            assert!(lists.assoc_only.borrow().contains(id));
            assert!(!lists.contains(id, keys[0]));
            assert!(lists.contains(id, keys[1]));
            assert_eq!(lists.get(id, keys[0]), None);
            assert_eq!(lists.get(id, keys[1]), Some(Val::num(2.0)));

            lists.subtract_items(id, &[keys[1], keys[2]]);
            assert!(lists.assoc_only.borrow().contains(id));
            assert_eq!(lists.len(id), 197);

            let snapshot = lists.positional_items(id);
            let removed = lists.remove_all(id, &snapshot, |v| *v == keys[3] || *v == keys[4]);
            assert_eq!(removed, 2);
            assert!(lists.assoc_only.borrow().contains(id));
            assert_eq!(lists.len(id), 195);

            lists.swap_items(id, 1, 10).unwrap();
            assert!(lists.assoc_only.borrow().contains(id));

            lists.resize(id, 190);
            assert!(lists.assoc_only.borrow().contains(id));
            assert_eq!(lists.len(id), 190);

            // Re-adding a previously removed key works cleanly in O(1).
            lists.set(id, keys[0], Val::num(999.0));
            assert!(lists.assoc_only.borrow().contains(id));
            assert!(lists.contains(id, keys[0]));
            assert_eq!(lists.get(id, keys[0]), Some(Val::num(999.0)));

            // Now break assoc_only via append (mixed list) and verify pos_index matches exact val_eq.
            let extra = Val::object(vm.heap().alloc(0, &[]));
            lists.append(id, &[extra, Val::num(-0.0), Val::num(f32::NAN)], &[]);
            assert!(!lists.assoc_only.borrow().contains(id));
            // Setting a new assoc key triggers lazy pos_index build (>= 64 items).
            let fresh = Val::object(vm.heap().alloc(0, &[]));
            lists.set(id, fresh, Val::num(42.0));
            assert!(lists.pos_index.borrow().contains_key(&id));
            assert!(lists.contains(id, fresh));
            assert!(lists.contains(id, extra));
            assert!(lists.contains(id, Val::num(0.0))); // -0.0 == 0.0
            assert!(!lists.contains(id, Val::num(f32::NAN))); // NaN != NaN
            // Setting assoc on an already-present positional key must NOT duplicate it in items.
            let before_len = lists.len(id);
            lists.set(id, extra, Val::num(77.0));
            assert_eq!(lists.len(id), before_len);
            assert_eq!(lists.get(id, extra), Some(Val::num(77.0)));

            // Removing via cut updates pos_index accurately.
            let pos = lists.last_position(id, fresh).unwrap();
            lists.cut(id, pos..pos + 1);
            assert!(!lists.contains(id, fresh));
            assert_eq!(lists.last_position(id, fresh), None);

            // clear restores assoc_only and drops pos_index.
            lists.clear(id);
            assert!(lists.assoc_only.borrow().contains(id));
            assert!(!lists.pos_index.borrow().contains_key(&id));
            assert_eq!(lists.len(id), 0);
        });
    }

    #[test]
    fn hashed_assoc_reference_page_and_shrink_visit_every_entry() {
        crate::runtime::with_test_vm(|vm| {
            let lists = vm.lists();
            let id = lists.create(Vec::new(), false);
            let mut expected = HashSet::new();
            for i in 0..150u32 {
                let k = Val { tag: 0x06, data: i + 10 };
                let v = Val::num(i as f32);
                lists.set(id, k, v);
                expected.insert((k.tag, k.data));
            }
            // Page through all positions + hashed assoc entries.
            let mut cursor = ListCursor::default();
            let mut seen = Vec::new();
            loop {
                let done = lists.reference_page(id, &mut cursor, |v| seen.push((v.tag, v.data)));
                if done { break; }
            }
            // Each key appears once in items and once in assoc (plus 150 numeric values).
            for key in &expected {
                assert_eq!(seen.iter().filter(|x| *x == key).count(), 2);
            }
            // Shrink all the way down Hashed -> Pair -> Single -> Empty.
            for i in (0..150u32).rev() {
                let k = Val { tag: 0x06, data: i + 10 };
                let pos = lists.last_position(id, k).unwrap();
                lists.cut(id, pos..pos + 1);
                assert_eq!(lists.len(id), i as usize);
                if i > 0 {
                    let prev = Val { tag: 0x06, data: i - 1 + 10 };
                    assert_eq!(lists.get(id, prev), Some(Val::num((i - 1) as f32)));
                }
            }
            assert!(lists.assoc.borrow()[id as usize].is_empty());
            assert!(lists.assoc_only.borrow().contains(id));
        });
    }

    #[test]
    fn batch_ordinary_list_collection_balances_counts_and_defers_storage() {
        crate::runtime::with_test_vm(|vm| {
            let before_underflows = super::super::refcount::underflows();
            let lists = vm.lists();
            let a = Val::object(vm.heap().alloc(0, &[]));
            let b = Val::object(vm.heap().alloc(0, &[]));
            let spilled = lists.create(vec![a, b, Val::num(1.0), Val::num(2.0)], false);
            let assoc = lists.create(Vec::new(), false);
            lists.set(assoc, a, b);
            let strict = lists.create(Vec::new(), true);
            lists.set(strict, a, b);
            assert_eq!(vm.world.ref_counts.borrow().object(a.data), 3);
            assert_eq!(vm.world.ref_counts.borrow().object(b.data), 3);

            let mut dropped_items = Vec::new();
            let mut dropped_assoc = Vec::new();
            let collected = lists.collect_ordinary_batch(
                &[spilled, assoc, strict, assoc],
                &mut dropped_items,
                &mut dropped_assoc,
            );
            assert_eq!(collected, 3);
            assert!(lists.is_dead(spilled) && lists.is_dead(assoc) && lists.is_dead(strict));
            assert!(!lists.is_alist(strict));
            assert_eq!(dropped_items.len(), 1);
            assert_eq!(dropped_assoc.len(), 2);
            assert_eq!(vm.world.ref_counts.borrow().object(a.data), 0);
            assert_eq!(vm.world.ref_counts.borrow().object(b.data), 0);
            assert_eq!(super::super::refcount::underflows(), before_underflows);
        });
    }

    #[test]
    fn hashed_assoc_and_pos_index_keep_holder_table_and_batch_collect_exact() {
        crate::runtime::with_test_vm(|vm| {
            let before_underflows = super::super::refcount::underflows();
            let lists = vm.lists();
            let id = lists.create(Vec::new(), false);
            let mut keys = Vec::new();
            let mut vals = Vec::new();
            for _ in 0..80 {
                let k = Val::object(vm.heap().alloc(0, &[]));
                let v = Val::object(vm.heap().alloc(0, &[]));
                lists.set(id, k, v);
                keys.push(k);
                vals.push(v);
            }
            // Add an unindexed assoc-only key via set_assoc (holder recorded without item).
            // Give the key one external stored reference so hard-delete runs the HolderTable
            // path and verifies set_assoc recorded `Holder::List(id)` for the Hashed table.
            let assoc_only_key = Val::object(vm.heap().alloc(0, &[]));
            let assoc_only_val = Val::object(vm.heap().alloc(0, &[]));
            let holder_field = vm.alloc_name("wp263_ext_ref");
            let ext_holder = vm.heap().alloc(0, &[(holder_field, assoc_only_key)]);
            lists.set_assoc(id, assoc_only_key, assoc_only_val);
            // Trigger PosIndex on the now non-assoc_only large list.
            let extra_key = Val::object(vm.heap().alloc(0, &[]));
            lists.set(id, extra_key, Val::num(7.0));
            assert!(lists.pos_index.borrow().contains_key(&id));

            // Hard-delete a hashed key, a hashed value, and the set_assoc-only key; HolderTable
            // must locate `id`, scrub each without leaving dangling refs or underflows, and drop
            // the stale PosIndex when items are nulled.
            let f = vm.standalone_frame(Val::null(), 0);
            vm.delete_object(&f, keys[10], 0).unwrap();
            assert_eq!(vm.world.ref_counts.borrow().object(keys[10].data), 0);
            assert_eq!(vm.world.ref_counts.borrow().object(vals[10].data), 0);
            assert_eq!(lists.get(id, keys[10]), None);
            assert!(!lists.pos_index.borrow().contains_key(&id));
            assert!(!lists.contains(id, keys[10]));

            vm.delete_object(&f, vals[20], 0).unwrap();
            assert_eq!(vm.world.ref_counts.borrow().object(vals[20].data), 0);
            assert_eq!(lists.get(id, keys[20]), Some(Val::null()));

            vm.delete_object(&f, assoc_only_key, 0).unwrap();
            assert_eq!(vm.heap().get(ext_holder, holder_field), Some(Val::null()));
            assert_eq!(vm.world.ref_counts.borrow().object(assoc_only_key.data), 0);
            assert_eq!(vm.world.ref_counts.borrow().object(assoc_only_val.data), 0);
            assert_eq!(lists.get(id, assoc_only_key), None);

            // Re-trigger PosIndex then batch-collect `id` and verify PosIndex entry is cleaned up.
            let extra2 = Val::object(vm.heap().alloc(0, &[]));
            lists.set(id, extra2, Val::num(8.0));
            assert!(lists.pos_index.borrow().contains_key(&id));
            let mut dropped_items = Vec::new();
            let mut dropped_assoc = Vec::new();
            assert_eq!(lists.collect_ordinary_batch(&[id], &mut dropped_items, &mut dropped_assoc), 1);
            assert!(!lists.pos_index.borrow().contains_key(&id));
            assert_eq!(vm.world.ref_counts.borrow().object(keys[0].data), 0);
            assert_eq!(vm.world.ref_counts.borrow().object(vals[0].data), 0);
            assert_eq!(super::super::refcount::underflows(), before_underflows);
        });
    }
}
