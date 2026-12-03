//! Store the common small counts inline. A sparse overflow table retains the
//! full u32 range for popular references without four bytes per issued ID.
use std::collections::HashMap;
use super::super::id_pages::Pages;

const PAGE: usize = 256;
// Most boot objects and many small-world references use low IDs. Cap the
// dense prefix so a long-running world's historical tail stays sparse.
const DIRECT: usize = 2 * 1024 * 1024;

struct Page {
    counts: [u8; PAGE],
    occupied: usize,
}

#[derive(Default)]
pub(super) struct Counters {
    direct: Vec<u8>,
    pages: Pages<Page>,
    // The highest touched reference participates in the collector mode switch.
    len: usize,
    overflow: HashMap<u32, u32>,
}

impl Counters {
    pub(super) fn len(&self) -> usize { self.len }

    /// A saturated inline byte is always nonzero, irrespective of the overflow count.
    #[inline]
    pub(super) fn is_zero(&self, id: u32) -> bool {
        self.byte(id) == 0
    }

    #[inline]
    fn byte(&self, id: u32) -> u8 {
        let id = id as usize;
        if id < DIRECT { return self.direct.get(id).copied().unwrap_or(0); }
        self.pages.get(id / PAGE).map_or(0, |p| p.counts[id % PAGE])
    }

    pub(super) fn get(&self, id: u32) -> u32 {
        match self.byte(id) {
            u8::MAX => self.overflow.get(&id).copied().unwrap_or(u8::MAX.into()),
            n => n.into(),
        }
    }

    pub(super) fn increment(&mut self, id: u32) -> u32 {
        let slot = id as usize;
        self.len = self.len.max(slot + 1);
        let n = if slot < DIRECT {
            if slot >= self.direct.len() { self.direct.resize(slot + 1, 0); }
            &mut self.direct[slot]
        } else {
            let page = self.pages.entry(slot / PAGE, || Page { counts: [0; PAGE], occupied: 0 });
            let n = &mut page.counts[slot % PAGE];
            if *n == 0 { page.occupied += 1; }
            n
        };
        if *n < u8::MAX {
            *n += 1;
            return (*n).into();
        }
        let wide = self.overflow.entry(id).or_insert(u8::MAX.into());
        *wide = wide.saturating_add(1);
        *wide
    }

    pub(super) fn decrement(&mut self, id: u32) -> Option<u32> {
        let slot = id as usize;
        let index = slot / PAGE;
        let (n, occupancy) = if slot < DIRECT {
            (self.direct.get_mut(slot)?, None)
        } else {
            let page = self.pages.get_mut(index)?;
            (&mut page.counts[slot % PAGE], Some(&mut page.occupied))
        };
        if *n == u8::MAX && let Some(wide) = self.overflow.get_mut(&id) {
            *wide -= 1;
            let value = *wide;
            if value == u32::from(u8::MAX) {
                self.overflow.remove(&id);
            }
            return Some(value);
        }
        *n = n.checked_sub(1)?;
        let value = u32::from(*n);
        if value == 0 && let Some(occupied) = occupancy {
            *occupied -= 1;
            if *occupied == 0 { self.pages.remove(index); }
        }
        Some(value)
    }

    pub(super) fn storage_bytes(&self) -> usize {
        self.direct.capacity() + self.pages.bytes() + self.overflow.capacity() * size_of::<(u32, u32)>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn counts_cross_the_direct_prefix_without_aliasing_or_leaking_pages() {
        let mut counts = Counters::default();
        let last = (DIRECT - 1) as u32;
        for id in [last, last + 1, last + 1] { counts.increment(id); }
        assert_eq!(counts.decrement(last), Some(0));
        assert_eq!(counts.decrement(last + 1), Some(1));
        assert_eq!(counts.decrement(last + 1), Some(0));
        assert!(counts.is_zero(last) && counts.is_zero(last + 1));
        assert_eq!(counts.len(), DIRECT + 1);
    }

    #[test]
    fn crossing_the_inline_limit_in_both_directions_keeps_the_exact_count() {
        let mut counts = Counters::default();
        assert_eq!(counts.decrement(301), None);
        for n in 1..=513 {
            assert_eq!(counts.increment(301), n);
            assert_eq!(counts.get(301), n);
            assert_eq!(counts.is_zero(301), n == 0);
        }
        assert_eq!(counts.get(300), 0);
        for n in (0..513).rev() {
            assert_eq!(counts.decrement(301), Some(n));
            assert_eq!(counts.get(301), n);
            assert_eq!(counts.is_zero(301), n == 0);
        }
        assert_eq!(counts.decrement(301), None);
        assert!(counts.overflow.is_empty());
        assert_eq!(counts.len(), 302);
        assert!(counts.storage_bytes() < 4096);
        assert!(counts.is_zero(301));
    }
}
