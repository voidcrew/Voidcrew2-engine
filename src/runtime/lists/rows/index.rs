//! The forward mapping from a stable list ID to its movable physical row.
use crate::runtime::id_pages::Directory;
use std::sync::atomic::{AtomicU64, Ordering};

// Readers can share a frozen list table across worker threads. Each entry
// publishes the stable ID and physical row together; only live rows are cached.
struct RecentRows([AtomicU64; 64]);

impl Default for RecentRows {
    fn default() -> Self { Self(std::array::from_fn(|_| AtomicU64::new(u64::MAX))) }
}

impl RecentRows {
    #[inline]
    fn get(&self, id: usize) -> Option<u32> {
        let pair = self.0[id % self.0.len()].load(Ordering::Relaxed);
        (pair != u64::MAX && pair >> 32 == id as u64).then_some(pair as u32)
    }

    #[inline]
    fn remember(&self, id: usize, row: u32) {
        if let Ok(id32) = u32::try_from(id) {
            self.0[id % self.0.len()].store(u64::from(id32) << 32 | u64::from(row), Ordering::Relaxed);
        }
    }

    fn forget(&mut self, id: usize) {
        let index = id % self.0.len();
        *self.0[index].get_mut() = u64::MAX;
    }
}

pub(super) const PAGE: usize = 128;
pub(super) const EMPTY: u32 = u32::MAX;
const SHORT: usize = 12;
pub(super) const MAX_SCANNED_PAGES: usize = 131_072;
pub(super) const MAX_PACKED_PAGES: usize = 8192;

struct Dense {
    rows: [u32; PAGE],
    used: usize,
}

impl Default for Dense {
    fn default() -> Self { Self { rows: [EMPTY; PAGE], used: 0 } }
}

// 64 bytes for up to twelve surviving offsets. Fixed capacity means a quiet
// pass can convert each page without growing or rehashing a shared index.
#[derive(Default)]
struct Short {
    rows: [u32; SHORT],
    offsets: [u8; SHORT],
    used: u8,
}

impl Short {
    #[inline]
    fn position(&self, offset: usize) -> Option<usize> {
        self.offsets[..self.used as usize].iter().position(|&v| v == offset as u8)
    }

    fn push(&mut self, offset: usize, row: u32) {
        let i = self.used as usize;
        self.offsets[i] = offset as u8;
        self.rows[i] = row;
        self.used += 1;
    }
}

enum Page {
    Dense(Box<Dense>),
    Short(Box<Short>),
}

impl Page {
    fn insert_if_absent(&mut self, offset: usize, row: u32, short_pages: &mut usize) -> u32 {
        match self {
            Self::Dense(p) => {
                let slot = &mut p.rows[offset];
                if *slot == EMPTY {
                    *slot = row;
                    p.used += 1;
                }
                *slot
            }
            Self::Short(p) => {
                if let Some(i) = p.position(offset) { return p.rows[i]; }
                if usize::from(p.used) < SHORT {
                    p.push(offset, row);
                } else {
                    let mut full = Box::<Dense>::default();
                    for i in 0..SHORT { full.rows[p.offsets[i] as usize] = p.rows[i]; }
                    full.rows[offset] = row;
                    full.used = SHORT + 1;
                    *self = Self::Dense(full);
                    *short_pages -= 1;
                }
                row
            }
        }
    }

    fn take(&mut self, offset: usize) -> Option<(u32, bool)> {
        match self {
            Self::Dense(p) => {
                let row = std::mem::replace(&mut p.rows[offset], EMPTY);
                if row == EMPTY { return None; }
                p.used -= 1;
                Some((row, p.used == 0))
            }
            Self::Short(p) => {
                let i = p.position(offset)?;
                let row = p.rows[i];
                p.used -= 1;
                p.offsets[i] = p.offsets[p.used as usize];
                p.rows[i] = p.rows[p.used as usize];
                Some((row, p.used == 0))
            }
        }
    }
}

#[derive(Default)]
pub(super) struct RowIndex {
    pages: Directory<Page>,
    recent: RecentRows,
    spare_dense: Option<Box<Dense>>,
    short_pages: usize,
    scan_page: usize,
}

impl RowIndex {
    #[inline]
    pub(super) fn get(&self, id: usize) -> u32 {
        if let Some(row) = self.recent.get(id) { return row; }
        let offset = id % PAGE;
        let row = match self.pages.get(id / PAGE) {
            Some(Page::Dense(p)) => p.rows[offset],
            Some(Page::Short(p)) => p.position(offset).map_or(EMPTY, |i| p.rows[i]),
            None => EMPTY,
        };
        if row != EMPTY { self.recent.remember(id, row); }
        row
    }

    pub(super) fn insert_if_absent(&mut self, id: usize, row: u32) -> u32 {
        if let Some(existing) = self.recent.get(id) { return existing; }
        let p = self.pages.entry(id / PAGE, || Page::Dense(self.spare_dense.take().unwrap_or_default()));
        let stored = p.insert_if_absent(id % PAGE, row, &mut self.short_pages);
        self.recent.remember(id, stored);
        stored
    }

    pub(super) fn move_row(&mut self, id: usize, row: u32) {
        self.recent.remember(id, row);
        let offset = id % PAGE;
        match self.pages.get_mut(id / PAGE).expect("moved row has no index page") {
            Page::Dense(p) => p.rows[offset] = row,
            Page::Short(p) => {
                let i = p.position(offset).expect("moved row has no offset");
                p.rows[i] = row;
            }
        }
    }

    pub(super) fn take(&mut self, id: usize) -> Option<u32> {
        let page = id / PAGE;
        let (row, empty) = self.pages.get_mut(page)?.take(id % PAGE)?;
        self.recent.forget(id);
        if empty {
            match self.pages.remove(page) {
                Page::Dense(p) => self.spare_dense = Some(p),
                Page::Short(_) => self.short_pages -= 1,
            }
        }
        Some(row)
    }

    pub(super) fn compact(&mut self, logical_len: usize) -> (usize, usize) {
        // Keep the append page dense. Each unload resumes where the previous
        // one stopped, even when the monotonic handle range has grown.
        let end = logical_len.saturating_sub(1) / PAGE;
        if end == 0 { return (0, 0); }
        let mut converted = 0;
        for _ in 0..end.min(MAX_SCANNED_PAGES) {
            let at = self.scan_page;
            self.scan_page = if at + 1 == end { 0 } else { at + 1 };
            let Some(p) = self.pages.get_mut(at) else { continue };
            let Page::Dense(full) = p else { continue };
            if full.used > SHORT { continue; }
            let mut short = Box::<Short>::default();
            for (offset, &row) in full.rows.iter().enumerate() {
                if row != EMPTY { short.push(offset, row); }
            }
            *p = Page::Short(short);
            converted += 1;
            if converted == MAX_PACKED_PAGES { break; }
        }
        self.short_pages += converted;
        (converted, converted * (size_of::<Dense>() - size_of::<Short>()))
    }

    pub(super) fn bytes(&self) -> usize {
        let dense = self.pages.pages_used - self.short_pages + usize::from(self.spare_dense.is_some());
        size_of::<RecentRows>() + self.pages.bytes() + dense * size_of::<Dense>() + self.short_pages * size_of::<Short>()
    }
}
