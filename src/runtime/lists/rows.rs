//! Physical list payloads can be recycled while their public DM IDs stay stable.
//! An empty or released ID reads the shared empty value. The page is allocated
//! on the first write and dropped when its last physical row is released.
use std::ops::{Index, IndexMut};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, RwLock};
use crate::runtime::state::Val;
mod index;
use index::{EMPTY, RowIndex};
pub(crate) use index::IndexPacking;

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
    /// Value scan: rows found holding no string, appearance or pixloc and not
    /// handed out mutably since. Any `get_mut` (so every write) clears the
    /// row's bit; a moved row takes its bit along. `direct_plain` by ID,
    /// `block_plain` by dense row.
    direct_plain: PlainBits,
    block_plain: PlainBits,
    /// Value scan (`RUSTYOND_VALUE_GC_ROWS=clean`): rows that held text when
    /// scanned and are not handed out mutably since. The text they hold is
    /// counted in the shared `CleanTable`; the first `get_mut` or `take` of
    /// such a row takes its text back out of the counts.
    direct_clean: PlainBits,
    block_clean: PlainBits,
    clean: Option<CleanHook<T>>,
}

/// Per dynamic string: how many values in clean rows name it. A string with a
/// non-zero count is held.
pub(crate) struct CleanTable {
    pub(crate) statics: u32,
    pub(crate) counts: RwLock<Vec<AtomicU32>>,
}

impl CleanTable {
    pub(crate) fn new(statics: u32) -> Self { Self { statics, counts: RwLock::new(Vec::new()) } }

    #[inline]
    pub(crate) fn index(&self, v: Val) -> Option<usize> {
        matches!(v.tag, 0x06 | 0x0d | 0x27).then(|| v.data.checked_sub(self.statics)).flatten().map(|i| i as usize)
    }
}

struct CleanHook<T> {
    table: Arc<CleanTable>,
    values: fn(&T, &mut dyn FnMut(Val)),
}

impl<T> CleanHook<T> {
    fn forget(&self, row: &T) {
        let counts = self.table.counts.read().unwrap_or_else(|e| e.into_inner());
        (self.values)(row, &mut |v| if let Some(c) = self.table.index(v).and_then(|i| counts.get(i)) {
            let before = c.fetch_sub(1, Relaxed);
            debug_assert!(before > 0, "clean text count underflow");
        });
    }
}

/// One bit per row, set by scan workers through a shared reference.
#[derive(Default)]
pub(crate) struct PlainBits(Vec<AtomicU64>);

impl PlainBits {
    #[inline]
    fn get(&self, i: usize) -> bool { self.0.get(i / 64).is_some_and(|w| w.load(Relaxed) & (1 << (i % 64)) != 0) }
    #[inline]
    fn set(&self, i: usize) { if let Some(w) = self.0.get(i / 64) { w.fetch_or(1 << (i % 64), Relaxed); } }
    #[inline]
    fn clear(&mut self, i: usize) { if let Some(w) = self.0.get_mut(i / 64) { *w.get_mut() &= !(1 << (i % 64)); } }
    fn put(&mut self, i: usize, on: bool) { if on { self.grow(i); self.set(i); } else { self.clear(i); } }
    fn grow(&mut self, i: usize) { if self.0.len() <= i / 64 { self.0.resize_with(i / 64 + 1, Default::default); } }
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
            self.direct_plain.clear(id);
            if self.direct_clean.get(id) {
                self.direct_clean.clear(id);
                if let (Some(hook), Some(row)) = (&self.clean, &self.direct[id]) { hook.forget(row); }
            }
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
        self.block_plain.clear(row);
        if self.block_clean.get(row) {
            self.block_clean.clear(row);
            if let Some(hook) = &self.clean { hook.forget(&self.blocks[row / ROWS_PER_BLOCK].values[row % ROWS_PER_BLOCK]); }
        }
        Some(&mut self.blocks[row / ROWS_PER_BLOCK].values[row % ROWS_PER_BLOCK])
    }

    pub(crate) fn take(&mut self, id: usize) -> Option<T> {
        if id < self.direct_limit {
            self.direct_plain.clear(id);
            if self.direct_clean.get(id) {
                self.direct_clean.clear(id);
                if let (Some(hook), Some(Some(row))) = (&self.clean, self.direct.get(id)) { hook.forget(row); }
            }
            return self.direct.get_mut(id)?.take();
        }
        let row = self.index.take(id)? as usize;
        if self.block_clean.get(row) {
            self.block_clean.clear(row);
            if let Some(hook) = &self.clean { hook.forget(&self.blocks[row / ROWS_PER_BLOCK].values[row % ROWS_PER_BLOCK]); }
        }
        self.row_count -= 1;
        let last = self.row_count;
        // The last row moves into the hole with its bits.
        for bits in [&mut self.block_plain, &mut self.block_clean] {
            let moved = bits.get(last);
            bits.clear(last);
            bits.put(row, moved && row != last);
        }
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

    /// Materialized physical rows paired with their logical list IDs, read-only.
    /// Does not disturb `PlainBits` or `CleanTable` state on untouched rows.
    pub(crate) fn entries(&self) -> impl Iterator<Item = (u32, &T)> {
        self.direct
            .iter()
            .enumerate()
            .filter_map(|(id, slot)| slot.as_ref().map(|row| (id as u32, row)))
            .chain(
                self.blocks
                    .iter()
                    .flat_map(|b| b.owners.iter().copied().zip(b.values.iter())),
            )
    }

    /// Collect logical IDs of materialized rows matching `pred`, scanning
    /// across worker threads when the table is large so overflowed hard-deletes
    /// do not stall the game tick.
    pub(crate) fn find_matching_ids<F>(&self, pred: F) -> Vec<u32>
    where
        T: Sync,
        F: Fn(u32, &T) -> bool + Sync,
    {
        if self.physical_len() < 16_384 || crate::engine::rustdream_disabled("hard_delete_fast") {
            return self
                .entries()
                .filter(|&(id, row)| pred(id, row))
                .map(|(id, _)| id)
                .collect();
        }
        let workers = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .clamp(1, 8);
        if workers <= 1 {
            return self
                .entries()
                .filter(|&(id, row)| pred(id, row))
                .map(|(id, _)| id)
                .collect();
        }
        let direct = self.direct.as_slice();
        let blocks = self.blocks.as_slice();
        let pred = &pred;
        std::thread::scope(|scope| {
            let direct_chunk = direct.len().div_ceil(workers).max(1);
            let block_chunk = blocks.len().div_ceil(workers).max(1);
            let mut handles = Vec::with_capacity(workers);
            for w in 0..workers {
                let d_start = (w * direct_chunk).min(direct.len());
                let d_end = ((w + 1) * direct_chunk).min(direct.len());
                let b_start = (w * block_chunk).min(blocks.len());
                let b_end = ((w + 1) * block_chunk).min(blocks.len());
                if d_start == d_end && b_start == b_end {
                    continue;
                }
                handles.push(scope.spawn(move || {
                    let mut direct_hits = Vec::new();
                    let mut block_hits = Vec::new();
                    for (offset, slot) in direct[d_start..d_end].iter().enumerate() {
                        if let Some(row) = slot {
                            let id = (d_start + offset) as u32;
                            if pred(id, row) {
                                direct_hits.push(id);
                            }
                        }
                    }
                    for b in &blocks[b_start..b_end] {
                        for (&id, row) in b.owners.iter().zip(b.values.iter()) {
                            if pred(id, row) {
                                block_hits.push(id);
                            }
                        }
                    }
                    (direct_hits, block_hits)
                }));
            }
            let mut hits = Vec::new();
            // Match entries(): process every direct row before the first packed block.
            // Removing an associative key can queue its value for ordinary release.
            let mut block_parts = Vec::with_capacity(handles.len());
            for handle in handles {
                let (mut direct_hits, block_hits) = handle.join().expect("list scan worker panicked");
                hits.append(&mut direct_hits);
                block_parts.push(block_hits);
            }
            for mut part in block_parts {
                hits.append(&mut part);
            }
            hits
        })
    }

    /// Physical row count: the direct prefix slots, then the dense block rows.
    /// With `physical`, lets a scan visit stored rows without walking every
    /// issued ID through the index.
    pub(crate) fn physical_len(&self) -> usize { self.direct.len() + self.row_count }

    /// Visit only rows whose values still need marking. Read two bitmap words
    /// at a time, including partial words at the direct/dense boundary.
    pub(crate) fn visit_unclassified(&self, range: std::ops::Range<usize>, use_clean: bool,
        mut visit: impl FnMut(usize)) -> (u64, u64) {
        let mut skipped = (0, 0);
        let mut next = range.start;
        while next < range.end {
            let (i, end, plain, clean) = if next < self.direct.len() {
                (next, range.end.min(self.direct.len()), &self.direct_plain, &self.direct_clean)
            } else {
                (next - self.direct.len(), range.end, &self.block_plain, &self.block_clean)
            };
            let shift = i % 64;
            let n = (64 - shift).min(end - next);
            let mask = u64::MAX >> (64 - n);
            let word = |bits: &PlainBits| bits.0.get(i / 64).map_or(0, |w| (w.load(Relaxed) >> shift) & mask);
            let p = word(plain);
            let c = if use_clean { word(clean) & !p } else { 0 };
            skipped.0 += u64::from(p.count_ones());
            skipped.1 += u64::from(c.count_ones());
            let mut unknown = mask & !(p | c);
            while unknown != 0 {
                visit(next + unknown.trailing_zeros() as usize);
                unknown &= unknown - 1;
            }
            next += n;
        }
        skipped
    }

    /// Physical row `i` is known to hold no marked value (see `PlainBits`).
    #[cfg(test)]
    #[inline]
    pub(crate) fn physical_plain(&self, i: usize) -> bool {
        match i.checked_sub(self.direct.len()) { None => self.direct_plain.get(i), Some(row) => self.block_plain.get(row) }
    }

    /// Record that physical row `i` holds no marked value. The bit vectors are
    /// sized before a frozen window by `prepare_plain`.
    #[inline]
    pub(crate) fn set_physical_plain(&self, i: usize) {
        match i.checked_sub(self.direct.len()) { None => self.direct_plain.set(i), Some(row) => self.block_plain.set(row) }
    }

    /// Size the plain bits for every current physical row.
    pub(crate) fn prepare_plain(&mut self) {
        if !self.direct.is_empty() { self.direct_plain.grow(self.direct.len() - 1); self.direct_clean.grow(self.direct.len() - 1); }
        if self.row_count > 0 { self.block_plain.grow(self.row_count - 1); self.block_clean.grow(self.row_count - 1); }
    }

    /// Count clean rows' text in `table` (installed once; `values` lists a row's values).
    pub(crate) fn use_clean_table(&mut self, table: &Arc<CleanTable>, values: fn(&T, &mut dyn FnMut(Val))) {
        if self.clean.as_ref().is_some_and(|h| Arc::ptr_eq(&h.table, table)) { return; }
        assert!(self.direct_clean.0.iter().chain(&self.block_clean.0).all(|w| w.load(Relaxed) == 0),
            "clean rows counted in another table");
        self.clean = Some(CleanHook { table: table.clone(), values });
    }

    /// Physical row `i` held text when scanned and is unchanged since.
    #[cfg(test)]
    #[inline]
    pub(crate) fn physical_clean(&self, i: usize) -> bool {
        match i.checked_sub(self.direct.len()) { None => self.direct_clean.get(i), Some(row) => self.block_clean.get(row) }
    }

    /// Count physical row `i`'s text in the clean table (`counts` is its read
    /// guard) and mark it clean. Scan workers only, inside a frozen window.
    #[inline]
    pub(crate) fn set_physical_clean(&self, i: usize, counts: &[AtomicU32]) {
        let (Some(hook), Some(row)) = (&self.clean, self.physical(i)) else { return };
        (hook.values)(row, &mut |v| if let Some(c) = hook.table.index(v).and_then(|i| counts.get(i)) { c.fetch_add(1, Relaxed); });
        match i.checked_sub(self.direct.len()) { None => self.direct_clean.set(i), Some(row) => self.block_clean.set(row) }
    }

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

    pub(crate) fn compact_index_until(&mut self, pass: &mut IndexPacking, deadline: std::time::Instant) -> bool {
        self.index.compact(self.len, pass, deadline)
    }

    #[cfg(test)]
    fn compact_index(&mut self) -> (usize, usize) {
        let mut pass = IndexPacking::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        assert!(self.compact_index_until(&mut pass, deadline));
        pass.totals()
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
    fn parallel_matching_scans_the_same_live_ids_as_the_serial_walk() {
        let mut table = ListRows::<u32> { direct_limit: 256, ..Default::default() };
        table.grow_empty(20_000);
        for id in 0..table.len() { table[id] = id as u32; }
        for id in (0..table.len()).step_by(13) { table.take(id); }
        let matches = || table.find_matching_ids(|id, row| id == *row && id % 17 == 0);
        let fast = matches();
        assert!(!fast.is_empty());
        assert_eq!(fast, crate::engine::with_feature_disabled("hard_delete_fast", matches));
    }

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
    fn plain_bits_clear_on_mutable_access_and_move_with_swapped_rows() {
        let mut table = ListRows::<u32> { direct_limit: 2, ..Default::default() };
        table.grow_empty(2 + 3 * ROWS_PER_BLOCK);
        for id in 0..table.len() { table[id] = id as u32; }
        table.prepare_plain();
        for i in 0..table.physical_len() { table.set_physical_plain(i); }
        assert!((0..table.physical_len()).all(|i| table.physical_plain(i)));
        let _ = table.get(5); // a read keeps the bit
        assert!(table.physical_plain(2 + 3));
        let _ = table.get_mut(7); // any mutable access clears it
        assert!(!table.physical_plain(2 + 5));
        table[0] = 9;
        assert!(!table.physical_plain(0));
        // Take id 2 (row 0): the last row (id 2 + 3*1024 - 1) moves into row 0 with its set bit.
        let last_id = 1 + 3 * ROWS_PER_BLOCK;
        assert_eq!(table.take(2), Some(2));
        assert_eq!(table.physical(2), Some(&(last_id as u32)));
        assert!(table.physical_plain(2), "the moved row keeps its plain bit");
        // Take id 3 (row 1): the last row is now id last_id - 1; clear its bit first, then it moves.
        let _ = table.get_mut(last_id - 1);
        assert_eq!(table.take(3), Some(3));
        assert_eq!(table.physical(3), Some(&((last_id - 1) as u32)));
        assert!(!table.physical_plain(3), "a cleared bit moves too");
        assert_eq!(table.physical_len(), 2 + 3 * ROWS_PER_BLOCK - 2);
    }

    #[test]
    fn bitmap_walk_covers_partial_words_and_both_sides_of_the_direct_prefix() {
        let mut table = ListRows::<u32> { direct_limit: 83, ..Default::default() };
        table.grow_empty(277);
        for i in 0..277 { table[i] = i as u32; }
        table.prepare_plain();
        for i in 0..277 {
            if i % 7 == 0 { table.set_physical_plain(i); }
            else if i % 3 == 1 {
                if i < 83 { table.direct_clean.set(i); } else { table.block_clean.set(i - 83); }
            }
        }
        for range in [0..0, 1..257, 81..85, 83..277, 0..277] {
            for use_clean in [false, true] {
                let mut got = Vec::new();
                let skipped = table.visit_unclassified(range.clone(), use_clean, |i| got.push(i));
                let plain = range.clone().filter(|&i| table.physical_plain(i)).count();
                let clean = range.clone().filter(|&i| use_clean && table.physical_clean(i)).count();
                assert_eq!(skipped, (plain as u64, clean as u64));
                let expected: Vec<_> = range.clone().filter(|&i|
                    !table.physical_plain(i) && !(use_clean && table.physical_clean(i))).collect();
                assert_eq!(got, expected);
            }
        }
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
