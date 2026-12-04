//! Physical list payloads can be recycled while their public DM IDs stay stable.
//! An empty or released ID reads the shared empty value. The page is allocated
//! on the first write and dropped when its last physical row is released.
use std::ops::{Index, IndexMut};
mod index;
use index::{EMPTY, RowIndex};

// A planet can take the live row count just past a power of two. Grow backing
// storage in fixed blocks so this does not double or copy the entire table.
const ROWS_PER_BLOCK: usize = 1024;

struct Block<T> {
    values: Vec<T>,
    // Reverse mapping allows removal to fill a hole from the last live row.
    owners: Vec<u32>,
}

impl<T> Default for Block<T> {
    fn default() -> Self {
        Self { values: Vec::with_capacity(ROWS_PER_BLOCK), owners: Vec::with_capacity(ROWS_PER_BLOCK) }
    }
}

#[derive(Default)]
pub(crate) struct ListRows<T> {
    len: usize,
    index: RowIndex,
    direct_limit: usize,
    direct: Vec<Option<T>>,
    blocks: Vec<Block<T>>,
    row_count: usize,
    empty: T,
}

impl<T: Default> ListRows<T> {
    pub(super) fn with_boot_prefix(large: bool) -> Self {
        Self { direct_limit: if large { 1 << 20 } else { 2048 }, ..Default::default() }
    }

    pub(crate) fn len(&self) -> usize { self.len }

    pub(crate) fn grow_empty(&mut self, len: usize) {
        self.len = self.len.max(len);
    }

    pub(crate) fn get(&self, id: usize) -> Option<&T> {
        if id >= self.len { return None; }
        if id < self.direct_limit {
            return Some(self.direct.get(id).and_then(Option::as_ref).unwrap_or(&self.empty));
        }
        let slot = self.index.get(id);
        Some(if slot == EMPTY {
            &self.empty
        } else {
            let row = slot as usize;
            &self.blocks[row / ROWS_PER_BLOCK].values[row % ROWS_PER_BLOCK]
        })
    }

    pub(crate) fn get_mut(&mut self, id: usize) -> Option<&mut T> {
        if id >= self.len { return None; }
        if id < self.direct_limit {
            if id >= self.direct.len() { self.direct.resize_with(id + 1, || None); }
            return Some(self.direct[id].get_or_insert_with(T::default));
        }
        let new = u32::try_from(self.row_count).expect("physical list row overflow");
        let row = self.index.insert_if_absent(id, new) as usize;
        if row == self.row_count {
            assert_ne!(new, EMPTY, "physical list row overflow");
            let block = row / ROWS_PER_BLOCK;
            if block == self.blocks.len() { self.blocks.push(Block::default()); }
            self.blocks[block].values.push(T::default());
            self.blocks[block].owners.push(id as u32);
            self.row_count += 1;
        }
        Some(&mut self.blocks[row / ROWS_PER_BLOCK].values[row % ROWS_PER_BLOCK])
    }

    pub(crate) fn take(&mut self, id: usize) -> Option<T> {
        if id < self.direct_limit { return self.direct.get_mut(id)?.take(); }
        let row = self.index.take(id)? as usize;
        self.row_count -= 1;
        let last = self.row_count;
        let block = &mut self.blocks[last / ROWS_PER_BLOCK];
        let owner = block.owners.pop().unwrap() as usize;
        let tail = block.values.pop().unwrap();
        let removed = if row == last {
            tail
        } else {
            let dest = &mut self.blocks[row / ROWS_PER_BLOCK];
            dest.owners[row % ROWS_PER_BLOCK] = owner as u32;
            self.index.move_row(owner, row as u32);
            std::mem::replace(&mut dest.values[row % ROWS_PER_BLOCK], tail)
        };
        // Keep one spare block to avoid allocator churn at a block boundary.
        let used = self.row_count.div_ceil(ROWS_PER_BLOCK);
        if self.blocks.len() > used + 1 { self.blocks.pop(); }
        Some(removed)
    }

    pub(crate) fn iter(&self) -> impl ExactSizeIterator<Item=&T> {
        (0..self.len).map(|id| &self[id])
    }

    /// Dense physical rows, in an implementation-defined order. Use only for
    /// commutative census totals. Unmaterialized rows are logically empty.
    pub(crate) fn allocated(&self) -> impl Iterator<Item = &T> {
        self.direct.iter().flatten().chain(self.blocks.iter().flat_map(|b| b.values.iter()))
    }

    /// Physical row count: the direct prefix slots, then the dense block rows.
    /// With `physical`, lets a scan visit stored rows without walking every
    /// issued ID through the index.
    pub(crate) fn physical_len(&self) -> usize { self.direct.len() + self.row_count }

    /// Physical row `i` (see `physical_len`); `None` for an empty prefix slot.
    #[inline]
    pub(crate) fn physical(&self, i: usize) -> Option<&T> {
        if let Some(slot) = self.direct.get(i) { return slot.as_ref(); }
        let row = i - self.direct.len();
        (row < self.row_count).then(|| &self.blocks[row / ROWS_PER_BLOCK].values[row % ROWS_PER_BLOCK])
    }

    pub(crate) fn header_bytes(&self) -> usize {
        self.direct.capacity() * size_of::<Option<T>>() + self.index.bytes() + self.blocks.capacity() * size_of::<Block<T>>()
            + self.blocks.len() * ROWS_PER_BLOCK * (size_of::<T>() + size_of::<u32>())
    }

    pub(crate) fn compact_index(&mut self) -> (usize, usize) {
        self.index.compact(self.len)
    }
}

impl ListRows<super::Positions> {
    pub(crate) fn push(&mut self, items: super::Positions) {
        let id = self.len;
        assert!(id < u32::MAX as usize, "VM list handle space exhausted");
        self.grow_empty(id + 1);
        if !items.is_empty() { self[id] = items; }
    }
}

impl<T: Default> Index<usize> for ListRows<T> {
    type Output = T;
    fn index(&self, index: usize) -> &T { self.get(index).expect("list id out of bounds") }
}
impl<T: Default> IndexMut<usize> for ListRows<T> {
    fn index_mut(&mut self, index: usize) -> &mut T { self.get_mut(index).expect("list id out of bounds") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use index::PAGE;
    #[test]
    fn direct_prefix_and_movable_tail_keep_one_logical_namespace() {
        let mut table = ListRows::<u32> { direct_limit: 4, ..Default::default() };
        table.grow_empty(12);
        for id in [0, 3, 4, 7, 11] { table[id] = id as u32 + 1; }
        assert_eq!(table.take(4), Some(5));
        assert_eq!(table.take(3), Some(4));
        assert_eq!(table.take(3), None);
        table[3] = 37;
        assert_eq!((table[0], table[3], table[4], table[7], table[11]), (1, 37, 0, 8, 12));
        assert_eq!(table.allocated().count(), 4);
    }

    #[test]
    fn growth_across_blocks_preserves_existing_and_recycled_rows() {
        let mut table = ListRows::<Vec<u32>>::default();
        table.grow_empty(ROWS_PER_BLOCK + 3);
        for id in 0..=ROWS_PER_BLOCK {
            table[id].push(id as u32);
        }
        assert_eq!(table.blocks.len(), 2);
        assert_eq!(table.take(0), Some(vec![0]));
        table[ROWS_PER_BLOCK + 1].push(42);
        assert!(table[0].is_empty());
        assert_eq!(table[ROWS_PER_BLOCK - 1], [(ROWS_PER_BLOCK - 1) as u32]);
        assert_eq!(table[ROWS_PER_BLOCK], [ROWS_PER_BLOCK as u32]);
        assert_eq!(table[ROWS_PER_BLOCK + 1], [42]);
        assert_eq!(table.row_count, ROWS_PER_BLOCK + 1);
    }

    #[test]
    fn scattered_removals_compact_rows_and_release_unloaded_blocks() {
        let mut table = ListRows::<u32>::default();
        let end = 12 * ROWS_PER_BLOCK;
        table.grow_empty(end);
        for id in 0..end { table[id] = id as u32 + 1; }
        let before = table.header_bytes();
        for id in 0..end {
            if id % 113 != 0 { assert_eq!(table.take(id), Some(id as u32 + 1)); }
        }
        for id in (0..end).step_by(113) { assert_eq!(table[id], id as u32 + 1); }
        assert_eq!(table.blocks.len(), 2);
        assert!(table.header_bytes() < before);
    }

    #[test]
    fn recycling_backing_rows_preserves_logical_ids_and_drops_empty_pages() {
        let mut table = ListRows::<Vec<u32>>::default();
        table.grow_empty(PAGE * 4);
        table[0].push(12);
        table[PAGE + 1].push(34);
        assert_eq!(table.take(0), Some(vec![12]));
        assert_eq!(table.index.get(0), EMPTY);
        table[2 * PAGE].push(56);
        assert_eq!(table.row_count, 2);
        assert!(table[0].is_empty());
        assert_eq!(table[PAGE + 1], [34]);
        assert_eq!(table[2 * PAGE], [56]);
        assert!(table.get(4 * PAGE).is_none());
        assert_eq!(table.iter().count(), 4 * PAGE);
        assert_eq!(table.take(0), None);
    }

    #[test]
    fn compacted_pages_support_updates_swap_repair_promotion_and_reuse() {
        let mut table = ListRows::<u32>::default();
        table.grow_empty(5 * PAGE);
        for id in [0, 2, PAGE, 2 * PAGE, 2 * PAGE + 127] { table[id] = id as u32 + 1; }
        assert_eq!(table.compact_index().0, 3);
        table[2] = 76;
        assert_eq!(table.take(PAGE), Some(PAGE as u32 + 1));
        assert_eq!(table[2 * PAGE + 127], 2 * PAGE as u32 + 128); // tail row moved into the hole
        assert_eq!(table.take(2), Some(76));
        assert_eq!(table.index.get(2), EMPTY);
        for id in 1..=18 { table[id] = id as u32 * 3; } // short page becomes dense again
        assert_eq!(table[0], 1);
        assert_eq!(table.take(0), Some(1));
        table[PAGE] = 42; // previously emptied page
        table[2 * PAGE + 127] = 99;
        assert_eq!(table.get(5 * PAGE), None);
        assert_eq!(table.get_mut(5 * PAGE), None);
        assert_eq!(table.take(5 * PAGE), None);
        let present: Vec<_> = table.iter().copied().enumerate().filter(|(_, v)| *v != 0).collect();
        let mut expected: Vec<_> = (1..=18).map(|id| (id, id as u32 * 3)).collect();
        expected.extend([(PAGE, 42), (2 * PAGE, 2 * PAGE as u32 + 1), (2 * PAGE + 127, 99)]);
        assert_eq!(present, expected);
        assert_eq!(table.allocated().count(), expected.len());
    }

    #[test]
    fn quiet_pass_resumes_after_each_budget_and_preserves_the_append_page() {
        let mut table = ListRows::<u32>::default();
        let far = index::MAX_SCANNED_PAGES * PAGE;
        let append = far + PAGE;
        table.grow_empty(append + 1);
        table[far] = 17;
        table[append] = 42;
        assert_eq!(table.compact_index().0, 0);
        assert_eq!(table.compact_index().0, 1);
        assert_eq!(table[append], 42);
        assert_eq!(table[far], 17);

        let mut table = ListRows::<u32>::default();
        let filled = index::MAX_PACKED_PAGES + 17;
        table.grow_empty(filled * PAGE + 1);
        for page in 0..filled { table[page * PAGE] = page as u32 + 1; }
        assert_eq!(table.compact_index().0, index::MAX_PACKED_PAGES);
        assert_eq!(table.compact_index().0, 17);
        for page in 0..filled { assert_eq!(table[page * PAGE], page as u32 + 1); }
    }

    #[test]
    fn sparse_survivors_reduce_forward_index_capacity_at_unload() {
        // The 40-player hour added ~1 live list per 491 issued IDs. Keep a
        // densely used boot prefix and that ratio in the following million.
        let mut table = ListRows::<u32>::default();
        let prefix = 16 * 1024;
        let end = prefix + 1024 * 1024;
        table.grow_empty(end);
        for id in 0..end { table[id] = id as u32 + 1; }
        for id in prefix..end {
            if (id - prefix) % 491 != 0 { assert_eq!(table.take(id), Some(id as u32 + 1)); }
        }
        // Original index: one pointer and full-size page per occupied page
        // plus the reclaimed spare allocation. Match the identical live IDs.
        let mut original = crate::runtime::id_pages::Pages::<([u32; PAGE], usize)>::default();
        for id in (0..prefix).chain((prefix..end).step_by(491)) {
            original.entry(id / PAGE, || ([EMPTY; PAGE], 0));
        }
        let unused_page = prefix / PAGE + 1;
        original.entry(unused_page, || ([EMPTY; PAGE], 0));
        original.remove(unused_page);
        let before = table.index.bytes();
        let start = std::time::Instant::now();
        let (pages, saved) = table.compact_index();
        let elapsed = start.elapsed();
        let after = table.index.bytes();
        eprintln!("issued={end} live_rows={} pages_packed={pages} original={} index_before={before} index_after={after} saved={saved} elapsed_us={}",
            table.row_count, original.bytes(), elapsed.as_micros());
        assert_eq!(saved, before - after);
        assert!(pages > 2000 && after * 3 < original.bytes());
        assert_eq!(table.compact_index(), (0, 0));
        for id in (0..prefix).chain((prefix..end).step_by(491)) {
            assert_eq!(table[id], id as u32 + 1);
        }
    }
}
