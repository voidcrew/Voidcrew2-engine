//! Physical list payloads can be recycled while their public DM IDs stay stable.
//! An empty or released ID reads the shared empty value. The page is allocated
//! on the first write and dropped when its last physical row is released.
use std::ops::{Index, IndexMut};
use super::super::id_pages::Pages;

const PAGE: usize = 128;
const EMPTY: u32 = u32::MAX;

// A planet can take the live row count just past a power of two. Grow backing
// storage in fixed blocks so this does not double or copy the entire table.
const ROWS_PER_BLOCK: usize = 1024;

struct Page {
    slots: [u32; PAGE],
    occupied: usize,
}

impl Default for Page {
    fn default() -> Self { Self { slots: [EMPTY; PAGE], occupied: 0 } }
}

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
    pages: Pages<Page>,
    blocks: Vec<Block<T>>,
    row_count: usize,
    empty: T,
}

impl<T: Default> ListRows<T> {
    pub(crate) fn len(&self) -> usize { self.len }

    pub(crate) fn grow_empty(&mut self, len: usize) {
        self.len = self.len.max(len);
    }

    pub(crate) fn get(&self, id: usize) -> Option<&T> {
        if id >= self.len { return None; }
        let slot = self.pages.get(id / PAGE).map_or(EMPTY, |p| p.slots[id % PAGE]);
        Some(if slot == EMPTY {
            &self.empty
        } else {
            let row = slot as usize;
            &self.blocks[row / ROWS_PER_BLOCK].values[row % ROWS_PER_BLOCK]
        })
    }

    pub(crate) fn get_mut(&mut self, id: usize) -> Option<&mut T> {
        if id >= self.len { return None; }
        let page = self.pages.entry(id / PAGE, Page::default);
        let slot = &mut page.slots[id % PAGE];
        if *slot == EMPTY {
            let row = self.row_count;
            *slot = u32::try_from(row).expect("physical list row overflow");
            assert_ne!(*slot, EMPTY, "physical list row overflow");
            let block = row / ROWS_PER_BLOCK;
            if block == self.blocks.len() { self.blocks.push(Block::default()); }
            self.blocks[block].values.push(T::default());
            self.blocks[block].owners.push(id as u32);
            self.row_count += 1;
            page.occupied += 1;
        }
        let row = *slot as usize;
        Some(&mut self.blocks[row / ROWS_PER_BLOCK].values[row % ROWS_PER_BLOCK])
    }

    pub(crate) fn take(&mut self, id: usize) -> Option<T> {
        let page = self.pages.get_mut(id / PAGE)?;
        let row = std::mem::replace(&mut page.slots[id % PAGE], EMPTY);
        if row == EMPTY { return None; }
        page.occupied -= 1;
        if page.occupied == 0 {
            self.pages.remove(id / PAGE);
        }
        let row = row as usize;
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
            self.pages.get_mut(owner / PAGE).unwrap().slots[owner % PAGE] = row as u32;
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
        self.blocks.iter().flat_map(|b| b.values.iter())
    }

    pub(crate) fn header_bytes(&self) -> usize {
        self.pages.bytes() + self.blocks.capacity() * size_of::<Block<T>>()
            + self.blocks.len() * ROWS_PER_BLOCK * (size_of::<T>() + size_of::<u32>())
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
        assert!(table.pages.get(0).is_none());
        table[2 * PAGE].push(56);
        assert_eq!(table.row_count, 2);
        assert!(table[0].is_empty());
        assert_eq!(table[PAGE + 1], [34]);
        assert_eq!(table[2 * PAGE], [56]);
        assert!(table.get(4 * PAGE).is_none());
        assert_eq!(table.iter().count(), 4 * PAGE);
        assert_eq!(table.take(0), None);
    }
}
