//! Direct lookup by stable VM handle. Empty pages release their backing and the
//! directory for each vacant group, even when later groups remain in use.

const GROUP: usize = 256;

struct Group<T> {
    entries: [Option<T>; GROUP],
    used: usize,
}

pub(super) struct Directory<T> {
    groups: Vec<Option<Box<Group<T>>>>,
    spare_group: Option<Box<Group<T>>>,
    groups_used: usize,
    pub(super) pages_used: usize,
}

impl<T> Default for Directory<T> {
    fn default() -> Self {
        Self { groups: Vec::new(), spare_group: None, groups_used: 0, pages_used: 0 }
    }
}

impl<T> Directory<T> {
    #[inline]
    pub(super) fn get(&self, page: usize) -> Option<&T> {
        self.groups.get(page / GROUP)?.as_ref()?.entries[page % GROUP].as_ref()
    }

    #[inline]
    pub(super) fn get_mut(&mut self, page: usize) -> Option<&mut T> {
        self.groups.get_mut(page / GROUP)?.as_mut()?.entries[page % GROUP].as_mut()
    }

    pub(super) fn entry(&mut self, page: usize, init: impl FnOnce() -> T) -> &mut T {
        let index = page / GROUP;
        if self.groups.len() <= index { self.groups.resize_with(index + 1, || None); }
        let group = self.groups[index].get_or_insert_with(|| {
            self.groups_used += 1;
            self.spare_group.take().unwrap_or_else(|| Box::new(Group { entries: std::array::from_fn(|_| None), used: 0 }))
        });
        group.entries[page % GROUP].get_or_insert_with(|| {
            group.used += 1;
            self.pages_used += 1;
            init()
        })
    }

    pub(super) fn remove(&mut self, page: usize) -> T {
        let entry = &mut self.groups[page / GROUP];
        let group = entry.as_mut().expect("removing absent page group");
        let removed = group.entries[page % GROUP].take().expect("removing absent page");
        self.pages_used -= 1;
        group.used -= 1;
        if group.used == 0 {
            self.spare_group = entry.take();
            self.groups_used -= 1;
        }
        removed
    }

    pub(super) fn bytes(&self) -> usize {
        self.groups.capacity() * size_of::<Option<Box<Group<T>>>>()
            + (self.groups_used + usize::from(self.spare_group.is_some())) * size_of::<Group<T>>()
    }
}

/// Uniform-size bit and count pages reuse one empty allocation at the hot boundary.
pub(super) struct Pages<T> {
    directory: Directory<Box<T>>,
    spare_page: Option<Box<T>>,
}

impl<T> Default for Pages<T> {
    fn default() -> Self { Self { directory: Directory::default(), spare_page: None } }
}

impl<T> Pages<T> {
    #[inline]
    pub(super) fn get(&self, page: usize) -> Option<&T> {
        self.directory.get(page).map(Box::as_ref)
    }

    #[inline]
    pub(super) fn get_mut(&mut self, page: usize) -> Option<&mut T> {
        self.directory.get_mut(page).map(Box::as_mut)
    }

    pub(super) fn entry(&mut self, page: usize, init: impl FnOnce() -> T) -> &mut T {
        self.directory.entry(page, || {
            if let Some(mut spare) = self.spare_page.take() {
                *spare = init();
                spare
            } else { Box::new(init()) }
        })
    }

    pub(super) fn remove(&mut self, page: usize) {
        self.spare_page = Some(self.directory.remove(page));
    }

    pub(super) fn bytes(&self) -> usize {
        self.directory.bytes() + (self.directory.pages_used + usize::from(self.spare_page.is_some())) * size_of::<T>()
    }
}

const WORDS: usize = 32;
const BITS: usize = WORDS * 64;

struct BitPage {
    words: [u64; WORDS],
    count: usize,
}

/// Explicit deletion, collector release and assoc-only flags are queried by
/// old handles. Uniform pages use one bit per 2048 IDs. Mixed pages retain the
/// individual bits until the last exception disappears.
#[derive(Default)]
pub(crate) struct IdBits {
    // A fixed low-ID window serves the frequently accessed collector words.
    // Uniform and mixed sparse pages still represent the unbounded tail.
    direct_words: usize,
    direct: Vec<u64>,
    full: Vec<u64>,
    mixed: Pages<BitPage>,
    count: usize,
}

impl IdBits {
    pub(crate) fn for_heap() -> Self { Self { direct_words: 1 << 16, ..Self::default() } }

    pub(crate) fn len(&self) -> usize { self.count }

    pub(crate) fn bytes(&self) -> usize {
        (self.direct.capacity() + self.full.capacity()) * size_of::<u64>() + self.mixed.bytes()
    }

    fn full(&self, page: usize) -> bool {
        self.full.get(page / 64).is_some_and(|v| v & (1 << (page % 64)) != 0)
    }

    #[inline]
    pub(super) fn word(&self, id: u32) -> u64 {
        let index = id as usize / 64;
        if index < self.direct_words { return self.direct.get(index).copied().unwrap_or(0); }
        let page = id as usize / BITS;
        if let Some(mixed) = self.mixed.get(page) {
            mixed.words[id as usize / 64 % WORDS]
        } else if self.full(page) { u64::MAX } else { 0 }
    }

    #[inline]
    pub(crate) fn contains(&self, id: u32) -> bool {
        self.count != 0 && self.word(id) & (1 << (id % 64)) != 0
    }

    /// Live IDs in a tombstone bitmap. Skip fully retired words without
    /// touching list payloads or issuing a lookup per historical handle.
    pub(crate) fn unset_below(&self, limit: usize) -> impl Iterator<Item = usize> + '_ {
        (0..limit.div_ceil(64)).flat_map(move |word| {
            let base = word * 64;
            let mut available = !self.word(base as u32);
            std::iter::from_fn(move || {
                if available == 0 { return None; }
                let id = base + available.trailing_zeros() as usize;
                available &= available - 1;
                (id < limit).then_some(id)
            })
        })
    }

    pub(crate) fn insert(&mut self, id: u32) {
        let index = id as usize / 64;
        if index < self.direct_words {
            if self.direct.len() <= index { self.direct.resize(index + 1, 0); }
            let bit = 1u64 << (id % 64);
            self.count += usize::from(self.direct[index] & bit == 0);
            self.direct[index] |= bit;
            return;
        }
        let page = id as usize / BITS;
        if self.full(page) { return; }
        let mixed = self.mixed.entry(page, || BitPage { words: [0; WORDS], count: 0 });
        let word = &mut mixed.words[id as usize / 64 % WORDS];
        let bit = 1 << (id % 64);
        if *word & bit != 0 { return; }
        *word |= bit;
        self.count += 1;
        mixed.count += 1;
        if mixed.count == BITS {
            self.mixed.remove(page);
            if self.full.len() <= page / 64 { self.full.resize(page / 64 + 1, 0); }
            self.full[page / 64] |= 1 << (page % 64);
        }
    }

    pub(super) fn remove(&mut self, id: u32) {
        let index = id as usize / 64;
        if index < self.direct_words {
            if let Some(word) = self.direct.get_mut(index) {
                let bit = 1u64 << (id % 64);
                self.count -= usize::from(*word & bit != 0);
                *word &= !bit;
            }
            return;
        }
        let page = id as usize / BITS;
        let mixed = if self.full(page) {
            self.full[page / 64] &= !(1 << (page % 64));
            self.mixed.entry(page, || BitPage { words: [u64::MAX; WORDS], count: BITS })
        } else if let Some(mixed) = self.mixed.get_mut(page) {
            mixed
        } else { return; };
        let word = &mut mixed.words[id as usize / 64 % WORDS];
        let bit = 1 << (id % 64);
        if *word & bit == 0 { return; }
        *word &= !bit;
        self.count -= 1;
        mixed.count -= 1;
        if mixed.count == 0 { self.mixed.remove(page); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_words_and_sparse_pages_share_count_and_iteration() {
        let mut bits = IdBits { direct_words: 32, ..Default::default() };
        for id in [0, 2047, 2048, 2048, 4096] { bits.insert(id); }
        assert_eq!(bits.len(), 4);
        bits.remove(2047);
        bits.remove(2047);
        assert_eq!(bits.len(), 3);
        assert_eq!(bits.unset_below(2049).count(), 2047);
        assert!(bits.contains(2048) && bits.contains(4096) && !bits.contains(2047));
    }

    #[test]
    fn uniform_pages_drop_storage_and_preserve_neighboring_exceptions() {
        let mut bits = IdBits::default();
        let end = (BITS * GROUP + BITS) as u32;
        bits.insert(end);
        for id in 0..end { bits.insert(id); }
        assert_eq!(bits.len(), end as usize + 1);
        assert_eq!(bits.mixed.directory.pages_used, 1);
        assert_eq!(bits.mixed.directory.groups_used, 1);
        assert!(bits.bytes() < 8192);
        for id in [0, 64, BITS as u32, end, end] { bits.remove(id); }
        assert_eq!(bits.len(), end as usize - 3);
        for id in [0, 64, BITS as u32, end] { assert!(!bits.contains(id)); }
        for id in [1, 65, BITS as u32 + 1, end - 1] { assert!(bits.contains(id)); }
        for id in 0..end { bits.remove(id); }
        assert_eq!(bits.mixed.directory.pages_used, 0);
        assert_eq!(bits.mixed.directory.groups_used, 0);
        assert_eq!(bits.len(), 0);
    }
}
