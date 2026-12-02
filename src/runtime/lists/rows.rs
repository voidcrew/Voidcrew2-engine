//! Physical list payloads can be recycled while their public DM IDs stay stable.
//! An empty or released ID reads the shared empty value. The page is allocated
//! on the first write and dropped when its last physical row is released.
use std::ops::{Index, IndexMut};

const PAGE: usize = 128;
const EMPTY: u32 = u32::MAX;

struct Page {
    slots: [u32; PAGE],
    occupied: usize,
}

impl Default for Page {
    fn default() -> Self { Self { slots: [EMPTY; PAGE], occupied: 0 } }
}

#[derive(Default)]
pub(crate) struct ListRows<T> {
    len: usize,
    pages: Vec<Option<Box<Page>>>,
    allocated_pages: usize,
    rows: Vec<T>,
    free: Vec<u32>,
    empty: T,
}

impl<T: Default> ListRows<T> {
    pub(crate) fn len(&self) -> usize { self.len }

    pub(crate) fn grow_empty(&mut self, len: usize) {
        if len > self.len {
            self.pages.resize_with(len.div_ceil(PAGE), || None);
            self.len = len;
        }
    }

    pub(crate) fn get(&self, id: usize) -> Option<&T> {
        if id >= self.len { return None; }
        let slot = self.pages[id / PAGE].as_ref().map_or(EMPTY, |p| p.slots[id % PAGE]);
        Some(if slot == EMPTY { &self.empty } else { &self.rows[slot as usize] })
    }

    pub(crate) fn get_mut(&mut self, id: usize) -> Option<&mut T> {
        if id >= self.len { return None; }
        let page = self.pages[id / PAGE].get_or_insert_with(|| {
            self.allocated_pages += 1;
            Box::default()
        });
        let slot = &mut page.slots[id % PAGE];
        if *slot == EMPTY {
            *slot = self.free.pop().unwrap_or_else(|| {
                let next = u32::try_from(self.rows.len()).expect("physical list row overflow");
                assert_ne!(next, EMPTY, "physical list row overflow");
                self.rows.push(T::default());
                next
            });
            page.occupied += 1;
        }
        Some(&mut self.rows[*slot as usize])
    }

    pub(crate) fn take(&mut self, id: usize) -> Option<T> {
        let entry = self.pages.get_mut(id / PAGE)?;
        let page = entry.as_mut()?;
        let row = std::mem::replace(&mut page.slots[id % PAGE], EMPTY);
        if row == EMPTY { return None; }
        page.occupied -= 1;
        if page.occupied == 0 {
            *entry = None;
            self.allocated_pages -= 1;
        }
        self.free.push(row);
        Some(std::mem::take(&mut self.rows[row as usize]))
    }

    pub(crate) fn iter(&self) -> impl ExactSizeIterator<Item=&T> {
        (0..self.len).map(|id| &self[id])
    }

    pub(crate) fn header_bytes(&self) -> usize {
        self.pages.capacity() * size_of::<Option<Box<Page>>>()
            + self.allocated_pages * size_of::<Page>()
            + self.rows.capacity() * size_of::<T>() + self.free.capacity() * size_of::<u32>()
    }
}

impl ListRows<Vec<super::Val>> {
    pub(crate) fn push(&mut self, items: Vec<super::Val>) {
        let id = self.len;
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
    fn recycling_backing_rows_preserves_logical_ids_and_drops_empty_pages() {
        let mut table = ListRows::<Vec<u32>>::default();
        table.grow_empty(PAGE * 4);
        table[0].push(12);
        table[PAGE + 1].push(34);
        assert_eq!(table.take(0), Some(vec![12]));
        assert_eq!(table.allocated_pages, 1);
        table[2 * PAGE].push(56);
        assert_eq!(table.rows.len(), 2);
        assert!(table[0].is_empty());
        assert_eq!(table[PAGE + 1], [34]);
        assert_eq!(table[2 * PAGE], [56]);
        assert!(table.get(4 * PAGE).is_none());
        assert_eq!(table.iter().count(), 4 * PAGE);
        assert_eq!(table.take(0), None);
    }
}
