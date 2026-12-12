//! Public numbers are weak, type-specific references. VM handles never change.
//! A direct binding (slot == handle) needs only an occupancy bit. Store both
//! directions explicitly only when a freed number is assigned to another handle.
use super::MAX_TEXT_SLOT;
use crate::runtime::heap::SparseIds;
use crate::runtime::id_pages::IdBits;
use hashbrown::HashTable;

// VM handles are allocated internally. Multiplication spreads consecutive IDs
// across the low bucket bits and the high control bits of the hash table.
fn hash(handle: u32) -> u64 { u64::from(handle).wrapping_mul(0x9e37_79b9_7f4a_7c15) }

const RECENT: usize = 256;
const UNBOUND: u32 = u32::MAX;

// Allocation usually runs forward through VM handles. Keep the latest page
// directly indexed so short-lived remaps need neither a hash insert nor a
// lookup on release. Only survivors spill to the old-handle index.
struct RecentPage {
    base: u32,
    slots: [u32; RECENT],
    used: usize,
}

impl Default for RecentPage {
    fn default() -> Self { Self { base: 0, slots: [UNBOUND; RECENT], used: 0 } }
}

impl RecentPage {
    #[inline]
    fn index(&self, handle: u32) -> Option<usize> {
        let offset = handle.wrapping_sub(self.base);
        (offset < RECENT as u32).then_some(offset as usize)
    }
}

// A short-lived datum often reuses a low public number many times. Keep
// that bounded prefix directly addressable in both directions.
#[derive(Default)]
struct SlotOwners {
    low: Vec<u32>,
    high: SparseIds,
}

impl SlotOwners {
    const LIMIT: usize = 4096;

    #[inline]
    fn get(&self, slot: usize) -> Option<u32> {
        if slot >= Self::LIMIT { return self.high.get(slot); }
        self.low.get(slot).copied().filter(|&owner| owner != UNBOUND)
    }

    fn set(&mut self, slot: usize, owner: u32) {
        if slot >= Self::LIMIT { self.high.set(slot, owner); return; }
        if self.low.len() <= slot { self.low.resize(slot + 1, UNBOUND); }
        self.low[slot] = owner;
    }

    fn clear(&mut self, slot: usize) {
        if slot >= Self::LIMIT { self.high.take(slot); }
        else { self.low[slot] = UNBOUND; }
    }

    fn bytes(&self) -> usize { self.low.capacity() * size_of::<u32>() + self.high.bytes() }
}

const SHARDS: usize = 256;

/// Slot of each remapped handle that outlived its recent page. A table that grows, or
/// clears out its removed entries, hashes every entry again, and this one has to read
/// each entry's handle from `by_slot` to do it. As one table that stopped the game for
/// 60 ms at 1.8 million live handles and 110 ms at 3.7 million, inside whichever list or
/// datum came next. Split by page of handles, one small part does it at a time.
/// `RUSTDREAM_DISABLE=split_handle_index` keeps it in one table.
struct HandleIndex(Box<[HashTable<u32>]>); // stores only slots; by_slot owns the handle used for equality

impl Default for HandleIndex {
    fn default() -> Self {
        Self::new(if crate::tick_gate::feature_enabled("split_handle_index") { SHARDS } else { 1 })
    }
}

impl HandleIndex {
    fn new(shards: usize) -> Self {
        debug_assert!(shards.is_power_of_two());
        Self((0..shards).map(|_| HashTable::new()).collect())
    }

    #[inline]
    fn shard(&self, handle: u32) -> usize { (handle as usize / RECENT) & (self.0.len() - 1) }

    fn find(&self, handle: u32, by_slot: &SlotOwners) -> Option<u32> {
        self.0[self.shard(handle)]
            .find(hash(handle), |&slot| by_slot.get(slot as usize) == Some(handle)).copied()
    }

    /// `by_slot` must already name `handle` as the owner of `slot`.
    fn insert(&mut self, handle: u32, slot: u32, by_slot: &SlotOwners) {
        let shard = self.shard(handle);
        self.0[shard].insert_unique(hash(handle), slot, |&s| hash(by_slot.get(s as usize).unwrap()));
    }

    fn remove(&mut self, handle: u32, by_slot: &SlotOwners) -> Option<u32> {
        let shard = self.shard(handle);
        self.0[shard].find_entry(hash(handle), |&s| by_slot.get(s as usize) == Some(handle))
            .ok().map(|entry| entry.remove().0)
    }

    fn len(&self) -> usize { self.0.iter().map(HashTable::len).sum() }

    fn bytes(&self) -> usize {
        self.0.len() * size_of::<HashTable<u32>>() + self.0.iter().map(HashTable::allocation_size).sum::<usize>()
    }
}

#[derive(Default)]
pub(super) struct ShortSlots {
    direct: IdBits,
    exposed: IdBits,
    recent: RecentPage,
    by_handle: HandleIndex,
    by_slot: SlotOwners,
    free: Vec<u32>,
    // The first possible never-issued slot when the natural handle exceeds 24 bits.
    next: u32,
}

impl ShortSlots {
    pub(super) fn handle(&self, slot: u32) -> Option<u32> {
        self.by_slot.get(slot as usize).or_else(|| self.direct.contains(slot).then_some(slot))
    }

    pub(super) fn spelling(&self, handle: u32) -> Option<u32> {
        let remapped = if let Some(offset) = self.recent.index(handle) {
            let slot = self.recent.slots[offset];
            (slot != UNBOUND).then_some(slot)
        } else {
            self.by_handle.find(handle, &self.by_slot)
        };
        remapped.or_else(|| (handle <= MAX_TEXT_SLOT && self.direct.contains(handle)).then_some(handle))
    }

    /// An internal value can survive temporary exhaustion of the public
    /// 24-bit space. Let a later format acquire a number if one has since died.
    pub(super) fn expose_handle(&mut self, handle: u32) -> Option<u32> {
        let slot = self.spelling(handle).or_else(|| {
            self.bind(handle);
            self.spelling(handle)
        })?;
        self.expose(slot);
        Some(slot)
    }

    pub(super) fn expose(&mut self, slot: u32) {
        self.exposed.insert(slot);
    }

    /// Preserve untouched, directly representable numbers. Above the 24-bit
    /// limit the scan crosses each previously occupied word at most once.
    fn unused(&mut self, handle: u32) -> Option<u32> {
        if handle <= MAX_TEXT_SLOT && self.handle(handle).is_none() { return Some(handle); }
        while self.next <= MAX_TEXT_SLOT {
            let base = self.next & !63;
            let mut available = !self.direct.word(base) & (u64::MAX << (self.next % 64));
            while available != 0 {
                let slot = base + available.trailing_zeros();
                if self.by_slot.get(slot as usize).is_none() {
                    self.next = slot + 1;
                    return Some(slot);
                }
                available &= available - 1;
            }
            self.next = base + 64;
        }
        None
    }

    fn remember_remap(&mut self, handle: u32, slot: u32) {
        let base = handle & !(RECENT as u32 - 1);
        if base > self.recent.base {
            if self.recent.used != 0 {
                for (offset, old) in self.recent.slots.iter_mut().enumerate() {
                    if *old == UNBOUND { continue; }
                    let key = self.recent.base + offset as u32;
                    self.by_handle.insert(key, *old, &self.by_slot);
                    *old = UNBOUND;
                }
                self.recent.used = 0;
            }
            self.recent.base = base;
        }
        self.by_slot.set(slot as usize, handle);
        if let Some(offset) = self.recent.index(handle) {
            debug_assert_eq!(self.recent.slots[offset], UNBOUND);
            self.recent.slots[offset] = slot;
            self.recent.used += 1;
        } else {
            // An older handle can acquire its first slot after exhaustion.
            self.by_handle.insert(handle, slot, &self.by_slot);
        }
    }

    /// Return whether DM already knows a spelling for this new occupant. Its
    /// small-world zero transition can then be visible before the next tick.
    pub(super) fn bind(&mut self, handle: u32) -> bool {
        let Some(slot) = self.free.pop().or_else(|| self.unused(handle)) else { return false };
        if slot == handle { self.direct.insert(slot); }
        else { self.remember_remap(handle, slot); }
        self.exposed.contains(slot)
    }

    pub(super) fn release(&mut self, handle: u32) {
        let remapped = if let Some(offset) = self.recent.index(handle) {
            let slot = std::mem::replace(&mut self.recent.slots[offset], UNBOUND);
            if slot != UNBOUND { self.recent.used -= 1; }
            (slot != UNBOUND).then_some(slot)
        } else {
            self.by_handle.remove(handle, &self.by_slot)
        };
        let slot = if let Some(slot) = remapped {
            self.by_slot.clear(slot as usize);
            slot
        } else if handle <= MAX_TEXT_SLOT && self.direct.contains(handle) {
            self.direct.remove(handle);
            handle
        } else { return; };
        self.free.push(slot);
    }

    pub(super) fn stats(&self) -> (usize, usize, usize, usize) {
        let remapped = self.by_handle.len() + self.recent.used;
        let bytes = self.by_handle.bytes() + self.by_slot.bytes() + size_of::<RecentPage>()
            + self.free.capacity() * size_of::<u32>() + self.direct.bytes() + self.exposed.bytes();
        (self.direct.len() + remapped, remapped, self.free.len(), bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unexposed_numbers_are_recycled_without_aliasing_raw_handles() {
        let mut slots = ShortSlots::default();
        for id in 0..4 { assert!(!slots.bind(id)); }
        slots.expose(1);
        slots.release(2);
        assert!(!slots.bind(8));
        assert_eq!(slots.handle(2), Some(8));
        assert_eq!(slots.spelling(2), None);
        assert_eq!(slots.handle(8), None);
        slots.release(2); // A second retirement of the old handle has no effect.
        slots.release(1);
        assert!(slots.bind(MAX_TEXT_SLOT + 2));
        assert_eq!(slots.handle(1), Some(MAX_TEXT_SLOT + 2));
        assert!(!slots.bind(MAX_TEXT_SLOT + 3)); // unused hole in the low namespace
        assert_eq!(slots.handle(4), Some(MAX_TEXT_SLOT + 3));
        assert_eq!(slots.stats().0, 5);
    }

    #[test]
    fn a_live_value_without_a_short_slot_can_claim_one_after_exhaustion() {
        let mut slots = ShortSlots::default();
        slots.bind(0);
        slots.next = MAX_TEXT_SLOT + 1; // The fresh-slot scan has reached its limit.
        let late = MAX_TEXT_SLOT + 2;
        slots.bind(late);
        assert_eq!(slots.spelling(late), None);
        slots.release(0);
        assert_eq!(slots.expose_handle(late), Some(0));
        assert_eq!(slots.handle(0), Some(late));
    }

    #[test]
    fn live_remaps_survive_recent_page_rollover_and_out_of_order_binding() {
        let mut slots = ShortSlots::default();
        for id in 0..4 { slots.bind(id); }
        for id in (0..4).rev() { slots.release(id); }
        let first = MAX_TEXT_SLOT + 1;
        let next_page = first + RECENT as u32;
        slots.bind(first);
        slots.bind(next_page);
        slots.bind(first + 1); // comes in after the recent page has advanced
        for (slot, handle) in [(0, first), (1, next_page), (2, first + 1)] {
            assert_eq!(slots.handle(slot), Some(handle));
            assert_eq!(slots.spelling(handle), Some(slot));
            slots.release(handle);
            assert_eq!(slots.handle(slot), None);
        }
        assert_eq!(slots.stats().0, 0);
    }

    #[test]
    fn a_million_churned_live_handles_keep_bounded_public_metadata() {
        const COUNT: u32 = 1_000_000;
        let mut slots = ShortSlots::default();
        for id in 0..COUNT { slots.bind(id); }
        assert!(slots.stats().3 < 1 << 20);
        for id in (0..COUNT).rev() { slots.release(id); }
        for id in 0..COUNT { slots.bind(MAX_TEXT_SLOT + 1 + id); }
        let (live, remapped, free, bytes) = slots.stats();
        assert_eq!((live, remapped, free), (COUNT as usize, COUNT as usize, 0));
        assert!(bytes < 20 << 20);
        assert_eq!(slots.spelling(MAX_TEXT_SLOT + COUNT), Some(COUNT - 1));
    }

    fn churned(shards: usize, count: u32) -> (ShortSlots, std::time::Duration) {
        let mut slots = ShortSlots { by_handle: HandleIndex::new(shards), ..Default::default() };
        for id in 0..count { slots.bind(id); }
        for id in (0..count).rev() { slots.release(id); }
        let mut longest = std::time::Duration::ZERO;
        for id in 0..count {
            let start = std::time::Instant::now();
            slots.bind(MAX_TEXT_SLOT + 1 + id);
            longest = longest.max(start.elapsed());
        }
        (slots, longest)
    }

    #[test]
    fn a_split_index_answers_like_one_table_and_no_part_holds_much_of_it() {
        const COUNT: u32 = 200_000;
        let (mut one, _) = churned(1, COUNT);
        let (mut split, _) = churned(SHARDS, COUNT);
        let biggest = split.by_handle.0.iter().map(HashTable::capacity).max().unwrap();
        assert!(biggest * 64 <= one.by_handle.0[0].capacity(), "{biggest}");
        for round in 0..2u32 {
            for id in 0..COUNT {
                let handle = MAX_TEXT_SLOT + 1 + id;
                assert_eq!(split.spelling(handle), one.spelling(handle));
                assert_eq!(split.handle(id), one.handle(id));
            }
            assert_eq!(split.stats().0, one.stats().0);
            assert_eq!(split.stats().1, one.stats().1);
            for slots in [&mut one, &mut split] {
                for id in (0..COUNT).filter(|id| id % 3 == round) { slots.release(MAX_TEXT_SLOT + 1 + id); }
                for id in 0..COUNT / 4 { slots.bind(MAX_TEXT_SLOT + 1 + COUNT * (round + 1) + id); }
            }
        }
    }

    /// Prints the longest single call while one table would double at 0.9, 1.8 and 3.7 million.
    #[test]
    #[ignore = "a measurement"]
    fn longest_bind_with_one_table_and_with_a_split_one() {
        for count in [1_000_000, 2_000_000, 4_000_000] {
            for shards in [1, SHARDS] {
                println!("{count} handles, {shards} tables: {:?}", churned(shards, count).1);
            }
        }
    }
}
