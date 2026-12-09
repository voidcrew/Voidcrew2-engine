//! Stable VM handles index packed object rows. A frame can keep an old handle
//! across a DM callback, so moving a row must never change what its handle names.
use super::{DELETED_CLASS, ObjSlot};
use std::collections::HashMap;

const PAGE: usize = 128;
const BLOCK: usize = 256;
const _: () = assert!(BLOCK == crate::runtime::reclaim::FIELD_PAGE_SIZE);
const EMPTY: u32 = u32::MAX;

struct Page {
    values: [u32; PAGE],
    used: usize,
}

/// Only pages containing a value have storage. Class IDs for underflow
/// diagnostics use the same index as the logical-to-physical row map.
#[derive(Default)]
pub(crate) struct SparseIds {
    pages: Vec<Option<Box<Page>>>,
    occupied_pages: usize,
    spare: Option<Box<Page>>,
}

impl SparseIds {
    #[inline]
    pub(crate) fn get(&self, id: usize) -> Option<u32> {
        let value = self.pages.get(id / PAGE)?.as_ref()?.values[id % PAGE];
        (value != EMPTY).then_some(value)
    }

    pub(crate) fn set(&mut self, id: usize, value: u32) {
        debug_assert_ne!(value, EMPTY);
        if id / PAGE >= self.pages.len() {
            self.pages.resize_with(id / PAGE + 1, || None);
        }
        let page = self.pages[id / PAGE].get_or_insert_with(|| {
            self.occupied_pages += 1;
            self.spare.take().unwrap_or_else(|| Box::new(Page { values: [EMPTY; PAGE], used: 0 }))
        });
        page.used += usize::from(page.values[id % PAGE] == EMPTY);
        page.values[id % PAGE] = value;
    }

    pub(crate) fn take(&mut self, id: usize) -> Option<u32> {
        let entry = self.pages.get_mut(id / PAGE)?;
        let page = entry.as_mut()?;
        let value = std::mem::replace(&mut page.values[id % PAGE], EMPTY);
        if value == EMPTY { return None; }
        page.used -= 1;
        if page.used == 0 {
            self.spare = entry.take();
            self.occupied_pages -= 1;
        }
        Some(value)
    }

    pub(crate) fn bytes(&self) -> usize {
        self.pages.capacity() * size_of::<Option<Box<Page>>>()
            + (self.occupied_pages + usize::from(self.spare.is_some())) * size_of::<Page>()
    }
}

/// The wire HUD digest can ask for the original serial of a tombstone. Most
/// allocations take consecutive IDs and serials. Store one anchor per run,
/// including zero runs for reserved icon IDs. Replacements at older handles
/// need an exception if their serial differs from the original run.
#[derive(Default)]
struct CreationOrder {
    runs: Vec<(u32, u32)>,
    replacements: HashMap<u32, u32>,
}

impl CreationOrder {
    fn at((start, first): (u32, u32), id: u32) -> u32 {
        if first == 0 { 0 } else { first.saturating_add(id - start) }
    }

    fn last_assignment(&mut self, id: u32, serial: u32) {
        if self.runs.last().is_some_and(|&(start, _)| start == id) {
            self.runs.pop();
        }
        if self.runs.last().map_or(0, |&run| Self::at(run, id)) != serial {
            self.runs.push((id, serial));
        }
    }

    fn initial(&self, id: u32) -> u32 {
        let end = self.runs.partition_point(|&(start, _)| start <= id);
        end.checked_sub(1).map_or(0, |i| Self::at(self.runs[i], id))
    }

    fn retired(&self, id: u32) -> u32 {
        self.replacements.get(&id).copied().unwrap_or_else(|| self.initial(id))
    }

    fn bytes(&self) -> usize {
        self.runs.capacity() * size_of::<(u32, u32)>()
            + self.replacements.capacity() * size_of::<(u32, u32)>()
    }
}

#[derive(Default)]
pub(crate) struct ObjectArena {
    pub(crate) value_pages: crate::runtime::reclaim::FieldPages,
    issued: usize,
    direct_limit: usize,
    direct: Vec<Option<ObjSlot>>,
    // New IDs have consecutive handles. Index their last page by offset so
    // allocating and deleting a short-lived row never touches the sparse map.
    recent: Vec<Option<ObjSlot>>,
    rows: SparseIds,
    blocks: Vec<Vec<ObjSlot>>,
    spare_block: Vec<ObjSlot>,
    stored: usize,
    live_atoms: usize,
    creation: CreationOrder,
}

impl ObjectArena {
    /// Keep a bounded prefix of boot-era handles directly addressable.
    /// Allocation past the prefix always uses recyclable physical rows.
    pub(super) fn set_direct_limit(&mut self, limit: usize) {
        assert_eq!(self.issued, 0);
        self.direct_limit = limit;
    }

    pub(crate) fn len(&self) -> usize { self.issued }
    pub(crate) fn live_atoms(&self) -> usize { self.live_atoms }
    pub(super) fn add_live_atom(&mut self) { self.live_atoms += 1; }
    pub(super) fn sub_live_atom(&mut self) {
        debug_assert!(self.live_atoms > 0, "live_atoms underflow");
        self.live_atoms -= 1;
    }
    pub(crate) fn capacity(&self) -> usize { self.direct.capacity() + self.blocks.len() * BLOCK + self.spare_block.capacity() + self.recent.capacity() }
    pub(crate) fn index_bytes(&self) -> usize {
        self.rows.bytes() + self.blocks.capacity() * size_of::<Vec<ObjSlot>>()
            + (self.direct.capacity() + self.recent.capacity()) * (size_of::<Option<ObjSlot>>() - size_of::<ObjSlot>())
    }
    pub(crate) fn history_bytes(&self) -> usize { self.creation.bytes() }

    /// A mark page spans two sparse index pages. Neither owns any rows when
    /// both entries are absent. The direct prefix and recent tail bypass that
    /// index, and their boundaries need not be aligned to a mark page.
    pub(crate) fn value_page_empty(&self, page: usize) -> bool {
        let first = page * BLOCK;
        let end = (first + BLOCK).min(self.issued);
        if first >= end { return true; }
        for index in (first / PAGE)..end.div_ceil(PAGE) {
            if self.rows.pages.get(index).is_some_and(Option::is_some) { return false; }
        }
        let direct_end = end.min(self.direct.len());
        if first < direct_end && self.direct[first..direct_end].iter().any(Option::is_some) { return false; }
        let base = self.issued - self.recent.len();
        let recent_first = first.max(base);
        recent_first >= end || self.recent[recent_first - base..end - base].iter().all(Option::is_none)
    }

    #[inline]
    pub(crate) fn get(&self, id: usize) -> Option<&ObjSlot> {
        if let Some(entry) = self.direct.get(id) { return entry.as_ref(); }
        let offset = id.wrapping_sub(self.issued - self.recent.len());
        if let Some(slot) = self.recent.get(offset) { return slot.as_ref(); }
        let row = self.rows.get(id)? as usize;
        Some(&self.blocks[row / BLOCK][row % BLOCK])
    }

    #[inline]
    pub(super) fn get_mut(&mut self, id: usize) -> Option<&mut ObjSlot> {
        // Includes writes to bound columns through the mutable slot.
        self.value_pages.invalidate(id / BLOCK);
        if let Some(entry) = self.direct.get_mut(id) { return entry.as_mut(); }
        let offset = id.wrapping_sub(self.issued - self.recent.len());
        if let Some(slot) = self.recent.get_mut(offset) { return slot.as_mut(); }
        let row = self.rows.get(id)? as usize;
        Some(&mut self.blocks[row / BLOCK][row % BLOCK])
    }

    pub(super) fn serial(&self, id: u32) -> Option<u32> {
        ((id as usize) < self.issued).then(|| {
            self.get(id as usize).map_or_else(|| self.creation.retired(id), |s| s.created)
        })
    }

    /// Preserve logical order for frozen iteration and boot index construction.
    pub(crate) fn entries(&self) -> impl Iterator<Item=(usize, &ObjSlot)> {
        let direct = self.direct.iter().enumerate().filter_map(|(id, entry)| Some((id, entry.as_ref()?)));
        direct.chain(self.rows.pages.iter().enumerate().filter_map(|(page, entry)| {
            entry.as_ref().map(|entry| (page, entry))
        }).flat_map(move |(page, entry)| {
            entry.values.iter().enumerate().filter_map(move |(offset, &row)| {
                (row != EMPTY).then(|| {
                    let i = row as usize;
                    (page * PAGE + offset, &self.blocks[i / BLOCK][i % BLOCK])
                })
            })
        })).chain(self.recent.iter().enumerate().filter_map(|(i, slot)| {
            slot.as_ref().map(|slot| (self.issued - self.recent.len() + i, slot))
        }))
    }

    pub(super) fn push(&mut self, slot: ObjSlot) {
        self.value_pages.invalidate(self.issued / BLOCK);
        if self.issued < self.direct_limit {
            self.creation.last_assignment(self.issued as u32, slot.created);
            self.issued += 1;
            self.direct.push((slot.class_id != DELETED_CLASS).then_some(slot));
            return;
        }
        if self.recent.len() == PAGE {
            let mut recent = std::mem::take(&mut self.recent);
            let base = self.issued - PAGE;
            for (i, survivor) in recent.drain(..).enumerate() {
                if let Some(row) = survivor { self.insert_old_row(base + i, row); }
            }
            self.recent = recent;
        }
        self.creation.last_assignment(self.issued as u32, slot.created);
        self.issued += 1;
        self.recent.push((slot.class_id != DELETED_CLASS).then_some(slot));
    }

    pub(super) fn physical_slots(&self) -> usize {
        self.direct.len() + self.stored + self.recent.len()
    }

    /// Keep only an integer position across ticks. Swap-removal may move a
    /// row behind it; that row can keep its spare capacity until the next pass.
    pub(super) fn compact_field_buffers(&mut self, next: &mut usize, end: usize,
        deadline: std::time::Instant) -> [usize; 3] {
        let mut totals = [0; 3];
        let end = end.min(self.physical_slots());
        while *next < end && std::time::Instant::now() < deadline {
            let batch_end = (*next + 16).min(end);
            for i in *next..batch_end {
                let slot = if i < self.direct.len() {
                    self.direct[i].as_mut()
                } else {
                    let row = i - self.direct.len();
                    if row < self.stored { Some(&mut self.blocks[row / BLOCK][row % BLOCK]) }
                    else { self.recent[row - self.stored].as_mut() }
                };
                if let Some((bytes, saved)) = slot.and_then(|s| s.fields.compact_capacity()) {
                    totals[0] += 1;
                    totals[1] += bytes;
                    totals[2] += saved;
                }
            }
            *next = batch_end;
        }
        totals
    }

    pub(super) fn assign(&mut self, id: usize, slot: ObjSlot) {
        self.value_pages.invalidate(id / BLOCK);
        debug_assert!(id < self.issued);
        if id + 1 == self.issued {
            self.creation.last_assignment(id as u32, slot.created);
        } else if slot.created == self.creation.initial(id as u32) {
            self.creation.replacements.remove(&(id as u32));
        } else {
            self.creation.replacements.insert(id as u32, slot.created);
        }
        if slot.class_id == DELETED_CLASS {
            self.remove_row(id);
        } else if let Some(old) = self.get_mut(id) {
            *old = slot;
        } else {
            self.insert_row(id, slot);
        }
    }

    pub(super) fn detached_mut(&mut self, id: usize) -> Option<&mut ObjSlot> {
        if id >= self.issued { return None; }
        if self.get(id).is_none() {
            let mut slot = ObjSlot { class_id: DELETED_CLASS,
                created: self.creation.retired(id as u32), ..Default::default() };
            slot.fields.0.assign_owner(id as u32);
            self.insert_row(id, slot);
        }
        self.get_mut(id)
    }

    fn insert_row(&mut self, id: usize, slot: ObjSlot) {
        if let Some(entry) = self.direct.get_mut(id) { *entry = Some(slot); return; }
        let offset = id.wrapping_sub(self.issued - self.recent.len());
        if let Some(entry) = self.recent.get_mut(offset) { *entry = Some(slot); }
        else { self.insert_old_row(id, slot); }
    }

    fn insert_old_row(&mut self, id: usize, slot: ObjSlot) {
        debug_assert_eq!(slot.fields.0.owner(), id as u32);
        if self.stored % BLOCK == 0 {
            let mut block = std::mem::take(&mut self.spare_block);
            block.reserve_exact(BLOCK);
            self.blocks.push(block);
        }
        self.rows.set(id, self.stored as u32);
        self.blocks.last_mut().unwrap().push(slot);
        self.stored += 1;
    }

    pub(super) fn remove_row(&mut self, id: usize) {
        self.value_pages.invalidate(id / BLOCK);
        if let Some(entry) = self.direct.get_mut(id) { *entry = None; return; }
        let offset = id.wrapping_sub(self.issued - self.recent.len());
        if let Some(entry) = self.recent.get_mut(offset) {
            *entry = None;
            return;
        }
        let Some(row) = self.rows.take(id) else { return };
        let row = row as usize;
        let tail = self.blocks.last_mut().unwrap();
        let moved = tail.pop().unwrap();
        self.stored -= 1;
        if tail.is_empty() {
            let block = self.blocks.pop().unwrap();
            self.spare_block = if self.blocks.len() > 1 { block } else { Vec::new() };
        }
        if row != self.stored {
            self.rows.set(moved.fields.0.owner() as usize, row as u32);
            self.blocks[row / BLOCK][row % BLOCK] = moved;
        }
    }
}

#[cfg(test)]
mod value_page_tests {
    use super::*;

    #[test]
    fn empty_pages_match_logical_lookup_across_sparse_direct_and_recent_rows() {
        let mut arena = ObjectArena::default();
        arena.set_direct_limit(13);
        let end = 4 * BLOCK + 50;
        for _ in 0..end { arena.push(ObjSlot { class_id: DELETED_CLASS, ..Default::default() }); }
        let check = |arena: &ObjectArena| {
            for page in 0..=arena.len().div_ceil(BLOCK) {
                let ids = page * BLOCK..((page + 1) * BLOCK).min(arena.len());
                assert_eq!(arena.value_page_empty(page), ids.into_iter().all(|id| arena.get(id).is_none()),
                    "logical page {page}");
            }
        };
        check(&arena);
        // Page zero overlaps the direct prefix and sparse map. Page four
        // overlaps the sparse map and the unaligned recent tail.
        let ids = [3, 140, BLOCK + 1, BLOCK + PAGE + 1, 4 * BLOCK + 1, end - 1];
        for id in ids {
            assert!(arena.detached_mut(id).is_some());
            check(&arena);
        }
        for id in ids {
            arena.remove_row(id);
            check(&arena);
        }
    }
}
