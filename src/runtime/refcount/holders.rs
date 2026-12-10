//! Reverse holder index for `del()` reference scrubbing (`scrub_deleted_refs`).
//!
//! Records every scrubbable container (list/alist, arena object, tile, or
//! interned tile image row) that has held a counted reference to a tracked
//! object or list since its stored count was last zero. Entries stay sticky on
//! individual removals and clear when a value's stored count drops to zero or
//! when the value is explicitly deleted.
//!
//! Low IDs use a lazily-grown direct table for single-index lookup; higher IDs
//! use sparse 256-slot pages that release when empty. Multi-holder slots store
//! up to 4 holders inline (`SmallVec<[u64; 4]>`) with zero heap allocation, and
//! compact dead list/object holders before promoting to an overflow sentinel
//! that still remembers whether any tile or tile image has ever held the value.

use super::super::id_pages::Pages;
use crate::engine::tiles::is_tile;
use crate::runtime::state::Val;
use smallvec::SmallVec;

const PAGE: usize = 256;
const DIRECT: usize = 256 * 1024;
const MAX_MULTI: usize = 128;

const EMPTY: u64 = 0;
const TAG_SHIFT: u32 = 32;
const PAYLOAD_MASK: u64 = 0xFFFF_FFFF;

const TAG_LIST: u64 = 1;
const TAG_OBJ: u64 = 2;
const TAG_TILE: u64 = 3;
const TAG_IMAGE: u64 = 4;
const TAG_MULTI: u64 = 5;
const TAG_OVERFLOW_NO_TILE: u64 = 6;
const TAG_OVERFLOW_TILE: u64 = 7;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Holder {
    List(u32),
    Object(u32),
    Tile(u32),
    TileImage(u32),
}

impl Holder {
    #[inline]
    pub(crate) fn from_object(id: u32) -> Self {
        if is_tile(id) {
            Self::Tile(id)
        } else {
            Self::Object(id)
        }
    }

    #[inline]
    fn pack(self) -> u64 {
        let (tag, id) = match self {
            Self::List(id) => (TAG_LIST, id),
            Self::Object(id) => (TAG_OBJ, id),
            Self::Tile(id) => (TAG_TILE, id),
            Self::TileImage(id) => (TAG_IMAGE, id),
        };
        (tag << TAG_SHIFT) | u64::from(id)
    }

    #[inline]
    fn unpack(raw: u64) -> Option<Self> {
        let id = (raw & PAYLOAD_MASK) as u32;
        match raw >> TAG_SHIFT {
            TAG_LIST => Some(Self::List(id)),
            TAG_OBJ => Some(Self::Object(id)),
            TAG_TILE => Some(Self::Tile(id)),
            TAG_IMAGE => Some(Self::TileImage(id)),
            _ => None,
        }
    }

    #[inline]
    fn is_tile_like(self) -> bool {
        matches!(self, Self::Tile(_) | Self::TileImage(_))
    }
}

#[inline]
fn raw_is_tile_like(raw: u64) -> bool {
    matches!(raw >> TAG_SHIFT, TAG_TILE | TAG_IMAGE)
}

struct Page {
    slots: [u64; PAGE],
    occupied: u16,
}

#[derive(Default)]
struct Multi {
    items: SmallVec<[u64; 4]>,
    has_tile: bool,
}

#[derive(Default)]
pub(super) struct HolderTable {
    direct: Vec<u64>,
    pages: Pages<Page>,
    multi: Vec<Multi>,
    free_multi: Vec<u32>,
}

#[derive(Default, Debug)]
pub(crate) struct HolderSet {
    pub(crate) lists: Vec<u32>,
    pub(crate) objects: Vec<u32>,
    pub(crate) images: Vec<u32>,
    pub(crate) overflow: SmallVec<[Val; 4]>,
    pub(crate) overflow_tiles: bool,
}

impl HolderSet {
    fn push_packed(&mut self, raw: u64) {
        match Holder::unpack(raw) {
            Some(Holder::List(id)) => self.lists.push(id),
            Some(Holder::Object(id) | Holder::Tile(id)) => self.objects.push(id),
            Some(Holder::TileImage(idx)) => self.images.push(idx),
            None => {}
        }
    }

    pub(crate) fn dedup(&mut self) {
        if self.lists.len() > 1 {
            self.lists.sort_unstable();
            self.lists.dedup();
        }
        if self.objects.len() > 1 {
            self.objects.sort_unstable();
            self.objects.dedup();
        }
        if self.images.len() > 1 {
            self.images.sort_unstable();
            self.images.dedup();
        }
    }
}

impl HolderTable {
    #[inline]
    pub(super) fn record(&mut self, id: u32, holder: Holder, is_live: impl Fn(Holder) -> bool) {
        let packed = holder.pack();
        let slot_idx = id as usize;
        let (slot, page_occ) = if slot_idx < DIRECT {
            if slot_idx >= self.direct.len() {
                self.direct.resize(slot_idx + 1, EMPTY);
            }
            (&mut self.direct[slot_idx], None)
        } else {
            let page = self.pages.entry(slot_idx / PAGE, || Page {
                slots: [EMPTY; PAGE],
                occupied: 0,
            });
            (&mut page.slots[slot_idx % PAGE], Some(&mut page.occupied))
        };
        let cur = *slot;
        if cur == packed {
            return;
        }
        if cur == EMPTY {
            *slot = packed;
            if let Some(occ) = page_occ {
                *occ += 1;
            }
            return;
        }
        match cur >> TAG_SHIFT {
            TAG_OVERFLOW_TILE => {}
            TAG_OVERFLOW_NO_TILE => {
                if holder.is_tile_like() {
                    *slot = TAG_OVERFLOW_TILE << TAG_SHIFT;
                }
            }
            TAG_MULTI => {
                let idx = (cur & PAYLOAD_MASK) as usize;
                let entry = &mut self.multi[idx];
                if entry.items.last() == Some(&packed) || entry.items.contains(&packed) {
                    return;
                }
                if entry.items.len() == MAX_MULTI {
                    // Compact retired list/object holders before overflowing so
                    // long-lived items passed through temporary lists stay exact.
                    entry
                        .items
                        .retain(|raw| Holder::unpack(*raw).is_some_and(&is_live));
                    entry.has_tile = entry.items.iter().any(|&raw| raw_is_tile_like(raw));
                }
                if entry.items.len() < MAX_MULTI {
                    entry.items.push(packed);
                    if holder.is_tile_like() {
                        entry.has_tile = true;
                    }
                } else {
                    let has_tile = entry.has_tile || holder.is_tile_like();
                    entry.items = SmallVec::new();
                    entry.has_tile = false;
                    self.free_multi.push(idx as u32);
                    *slot = if has_tile {
                        TAG_OVERFLOW_TILE << TAG_SHIFT
                    } else {
                        TAG_OVERFLOW_NO_TILE << TAG_SHIFT
                    };
                }
            }
            _ => {
                let idx = if let Some(reused) = self.free_multi.pop() {
                    reused as usize
                } else {
                    let next = self.multi.len();
                    self.multi.push(Multi::default());
                    next
                };
                let entry = &mut self.multi[idx];
                entry.items.clear();
                entry.items.push(cur);
                entry.items.push(packed);
                entry.has_tile = raw_is_tile_like(cur) || holder.is_tile_like();
                *slot = (TAG_MULTI << TAG_SHIFT) | (idx as u64);
            }
        }
    }

    #[inline]
    pub(super) fn clear(&mut self, id: u32) {
        let slot_idx = id as usize;
        let cur = if slot_idx < DIRECT {
            let Some(slot) = self.direct.get_mut(slot_idx) else {
                return;
            };
            let cur = *slot;
            if cur == EMPTY {
                return;
            }
            *slot = EMPTY;
            cur
        } else {
            let page_idx = slot_idx / PAGE;
            let Some(page) = self.pages.get_mut(page_idx) else {
                return;
            };
            let slot = &mut page.slots[slot_idx % PAGE];
            let cur = *slot;
            if cur == EMPTY {
                return;
            }
            *slot = EMPTY;
            page.occupied -= 1;
            if page.occupied == 0 {
                self.pages.remove(page_idx);
            }
            cur
        };
        if (cur >> TAG_SHIFT) == TAG_MULTI {
            let idx = (cur & PAYLOAD_MASK) as usize;
            let entry = &mut self.multi[idx];
            if entry.items.spilled() && entry.items.capacity() > 32 {
                entry.items = SmallVec::new();
            } else {
                entry.items.clear();
            }
            entry.has_tile = false;
            self.free_multi.push(idx as u32);
        }
    }

    pub(super) fn collect(&self, id: u32, target: Val, out: &mut HolderSet) {
        let slot_idx = id as usize;
        let cur = if slot_idx < DIRECT {
            self.direct.get(slot_idx).copied().unwrap_or(EMPTY)
        } else {
            let Some(page) = self.pages.get(slot_idx / PAGE) else {
                return;
            };
            page.slots[slot_idx % PAGE]
        };
        if cur == EMPTY {
            return;
        }
        match cur >> TAG_SHIFT {
            TAG_OVERFLOW_NO_TILE => {
                out.overflow.push(target);
            }
            TAG_OVERFLOW_TILE => {
                out.overflow.push(target);
                out.overflow_tiles = true;
            }
            TAG_MULTI => {
                let idx = (cur & PAYLOAD_MASK) as usize;
                for &raw in &self.multi[idx].items {
                    out.push_packed(raw);
                }
            }
            _ => out.push_packed(cur),
        }
    }

    pub(super) fn storage_bytes(&self) -> usize {
        self.direct.capacity() * size_of::<u64>()
            + self.pages.bytes()
            + self.multi.capacity() * size_of::<Multi>()
            + self
                .multi
                .iter()
                .filter(|m| m.items.spilled())
                .map(|m| m.items.capacity() * size_of::<u64>())
                .sum::<usize>()
            + self.free_multi.capacity() * size_of::<u32>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_multi_overflow_and_page_reclaim() {
        let mut table = HolderTable::default();
        let all_live = |_: Holder| true;
        let v = Val::object(10);

        // Single inline holder with duplicate insert (direct prefix).
        table.record(10, Holder::Object(1), all_live);
        table.record(10, Holder::Object(1), all_live);
        assert!(table.multi.is_empty());
        let mut set = HolderSet::default();
        table.collect(10, v, &mut set);
        assert_eq!(set.objects, vec![1]);
        assert!(set.overflow.is_empty());

        // Second distinct holder promotes to inline SmallVec multi.
        table.record(10, Holder::List(2), all_live);
        table.record(10, Holder::Tile(0x8000_0001), all_live);
        table.record(10, Holder::TileImage(3), all_live);
        let mut set = HolderSet::default();
        table.collect(10, v, &mut set);
        set.dedup();
        assert_eq!(set.lists, vec![2]);
        assert_eq!(set.objects, vec![1, 0x8000_0001]);
        assert_eq!(set.images, vec![3]);
        assert!(set.overflow.is_empty());

        // Clear recycles multi slot.
        table.clear(10);
        assert_eq!(table.free_multi.len(), 1);
        let mut set = HolderSet::default();
        table.collect(10, v, &mut set);
        assert!(set.lists.is_empty() && set.objects.is_empty() && set.images.is_empty());

        // High ID exercises sparse page allocation and release.
        let high = (DIRECT + 300) as u32;
        table.record(high, Holder::List(9), all_live);
        let mut set = HolderSet::default();
        table.collect(high, Val::object(high), &mut set);
        assert_eq!(set.lists, vec![9]);
        table.clear(high);
        assert!(table.pages.get(high as usize / PAGE).is_none());

        // Overflow without tile holders keeps overflow_tiles = false.
        let v2 = Val::object(20);
        for h in 0..=(MAX_MULTI as u32) {
            table.record(20, Holder::Object(h), all_live);
        }
        let mut set = HolderSet::default();
        table.collect(20, v2, &mut set);
        assert_eq!(set.overflow.as_slice(), &[v2]);
        assert!(!set.overflow_tiles);

        // Adding a tile holder upgrades overflow_tiles = true.
        table.record(20, Holder::Tile(0x8000_0002), all_live);
        let mut set = HolderSet::default();
        table.collect(20, v2, &mut set);
        assert_eq!(set.overflow.as_slice(), &[v2]);
        assert!(set.overflow_tiles);

        table.clear(20);
        let mut set = HolderSet::default();
        table.collect(20, v2, &mut set);
        assert!(set.overflow.is_empty());
    }

    #[test]
    fn dead_holder_compaction_avoids_overflow() {
        let mut table = HolderTable::default();
        let v = Val::object(42);
        // Pass through 300 temporary lists, keeping only the last 4 live.
        for h in 0..300u32 {
            let cutoff = h.saturating_sub(4);
            table.record(42, Holder::List(h), |holder| match holder {
                Holder::List(id) => id >= cutoff,
                _ => true,
            });
        }
        let mut set = HolderSet::default();
        table.collect(42, v, &mut set);
        assert!(set.overflow.is_empty(), "dead lists should have compacted instead of overflowing");
        assert!(set.lists.contains(&299));
    }
}
