//! Store the common small counts inline. A sparse overflow table retains the
//! full u32 range for popular references without four bytes per issued ID.
use std::collections::HashMap;

#[derive(Default)]
pub(super) struct Counters {
    inline: Vec<u8>,
    overflow: HashMap<u32, u32>,
}

impl Counters {
    pub(super) fn len(&self) -> usize { self.inline.len() }

    /// A saturated inline byte is always nonzero, irrespective of the overflow count.
    #[inline]
    pub(super) fn is_zero(&self, id: u32) -> bool {
        self.inline.get(id as usize).copied().unwrap_or(0) == 0
    }

    pub(super) fn get(&self, id: u32) -> u32 {
        match self.inline.get(id as usize).copied().unwrap_or(0) {
            u8::MAX => self.overflow.get(&id).copied().unwrap_or(u8::MAX.into()),
            n => n.into(),
        }
    }

    pub(super) fn increment(&mut self, id: u32) -> u32 {
        let slot = id as usize;
        if slot >= self.inline.len() {
            self.inline.resize(slot + 1, 0);
        }
        let n = &mut self.inline[slot];
        if *n < u8::MAX {
            *n += 1;
            return (*n).into();
        }
        let wide = self.overflow.entry(id).or_insert(u8::MAX.into());
        *wide = wide.saturating_add(1);
        *wide
    }

    pub(super) fn decrement(&mut self, id: u32) -> Option<u32> {
        let n = self.inline.get_mut(id as usize)?;
        if *n == u8::MAX && let Some(wide) = self.overflow.get_mut(&id) {
            *wide -= 1;
            let value = *wide;
            if value == u32::from(u8::MAX) {
                self.overflow.remove(&id);
            }
            return Some(value);
        }
        *n = n.checked_sub(1)?;
        Some((*n).into())
    }

    pub(super) fn storage_bytes(&self) -> usize {
        self.inline.capacity() + self.overflow.capacity() * size_of::<(u32, u32)>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
    }
}
