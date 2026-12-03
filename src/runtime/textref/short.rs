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

const UNBOUND: u32 = u32::MAX;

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

#[derive(Default)]
pub(super) struct ShortSlots {
    occupied: IdBits,
    exposed: IdBits,
    by_handle: HashTable<u32>, // stores only slots; by_slot owns the handle used for equality
    by_slot: SlotOwners,
    free: Vec<u32>,
    // The first possible never-issued slot when the natural handle exceeds 24 bits.
    next: u32,
}

impl ShortSlots {
    pub(super) fn handle(&self, slot: u32) -> Option<u32> {
        self.occupied.contains(slot).then(|| self.by_slot.get(slot as usize).unwrap_or(slot))
    }

    pub(super) fn spelling(&self, handle: u32) -> Option<u32> {
        self.by_handle.find(hash(handle), |&slot| self.by_slot.get(slot as usize) == Some(handle)).copied()
            .or_else(|| (handle <= MAX_TEXT_SLOT && self.handle(handle) == Some(handle)).then_some(handle))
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
        if handle <= MAX_TEXT_SLOT && !self.occupied.contains(handle) { return Some(handle); }
        while self.next <= MAX_TEXT_SLOT {
            let base = self.next & !63;
            let available = !self.occupied.word(base) & (u64::MAX << (self.next % 64));
            if available != 0 {
                let slot = base + available.trailing_zeros();
                self.next = slot + 1;
                return Some(slot);
            }
            self.next = base + 64;
        }
        None
    }

    /// Return whether DM already knows a spelling for this new occupant. Its
    /// small-world zero transition can then be visible before the next tick.
    pub(super) fn bind(&mut self, handle: u32) -> bool {
        let Some(slot) = self.free.pop().or_else(|| self.unused(handle)) else { return false };
        if slot != handle {
            self.by_slot.set(slot as usize, handle);
            self.by_handle.insert_unique(hash(handle), slot, |&s| hash(self.by_slot.get(s as usize).unwrap()));
        }
        self.occupied.insert(slot);
        self.exposed.contains(slot)
    }

    pub(super) fn release(&mut self, handle: u32) {
        let slot = if let Ok(entry) = self.by_handle.find_entry(hash(handle), |&s| self.by_slot.get(s as usize) == Some(handle)) {
            let (slot, _) = entry.remove();
            self.by_slot.clear(slot as usize);
            slot
        } else if handle <= MAX_TEXT_SLOT && self.handle(handle) == Some(handle) {
            handle
        } else { return; };
        self.occupied.remove(slot);
        self.free.push(slot);
    }

    pub(super) fn stats(&self) -> (usize, usize, usize, usize) {
        let bytes = self.by_handle.allocation_size() + self.by_slot.bytes()
            + self.free.capacity() * size_of::<u32>() + self.occupied.bytes() + self.exposed.bytes();
        (self.occupied.len(), self.by_handle.len(), self.free.len(), bytes)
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
    fn live_remaps_survive_distant_and_out_of_order_binding() {
        let mut slots = ShortSlots::default();
        for id in 0..4 { slots.bind(id); }
        for id in (0..4).rev() { slots.release(id); }
        let first = MAX_TEXT_SLOT + 1;
        let next_page = first + 256;
        slots.bind(first);
        slots.bind(next_page);
        slots.bind(first + 1);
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
}
