//! The forward mapping from a stable list ID to its movable physical row.
use crate::runtime::id_pages::Directory;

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

/// Caps one unload pass even if more list handles are issued between slices.
#[derive(Default, Debug)]
pub(crate) struct IndexPacking {
    remaining: Option<usize>,
    converted: usize,
}

impl IndexPacking {
    pub(crate) fn totals(&self) -> (usize, usize) {
        (self.converted, self.converted * (size_of::<Dense>() - size_of::<Short>()))
    }
}

#[derive(Default)]
pub(super) struct RowIndex {
    pages: Directory<Page>,
    spare_dense: Option<Box<Dense>>,
    short_pages: usize,
    scan_page: usize,
}

impl RowIndex {
    #[inline]
    pub(super) fn get(&self, id: usize) -> u32 {
        let offset = id % PAGE;
        match self.pages.get(id / PAGE) {
            Some(Page::Dense(p)) => p.rows[offset],
            Some(Page::Short(p)) => p.position(offset).map_or(EMPTY, |i| p.rows[i]),
            None => EMPTY,
        }
    }

    pub(super) fn insert_if_absent(&mut self, id: usize, row: u32) -> u32 {
        let p = self.pages.entry(id / PAGE, || Page::Dense(self.spare_dense.take().unwrap_or_default()));
        p.insert_if_absent(id % PAGE, row, &mut self.short_pages)
    }

    pub(super) fn move_row(&mut self, id: usize, row: u32) {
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
        if empty {
            match self.pages.remove(page) {
                Page::Dense(p) => self.spare_dense = Some(p),
                Page::Short(_) => self.short_pages -= 1,
            }
        }
        Some(row)
    }

    pub(super) fn compact(&mut self, logical_len: usize, pass: &mut IndexPacking,
        deadline: std::time::Instant) -> bool {
        // Walk only past append pages. No page pointer survives an intervening
        // insert, take or swap repair. New handles can extend the next pass.
        let end = logical_len.saturating_sub(1) / PAGE;
        let remaining = pass.remaining.get_or_insert(end.min(MAX_SCANNED_PAGES));
        if end == 0 || self.pages.pages_used == 0 { return true; }
        while *remaining > 0 && pass.converted < MAX_PACKED_PAGES {
            if std::time::Instant::now() >= deadline { return false; }
            let batch = (*remaining).min(64).min(MAX_PACKED_PAGES - pass.converted);
            *remaining -= batch;
            for _ in 0..batch {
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
                self.short_pages += 1;
                pass.converted += 1;
            }
        }
        true
    }

    pub(super) fn bytes(&self) -> usize {
        let dense = self.pages.pages_used - self.short_pages + usize::from(self.spare_dense.is_some());
        self.pages.bytes() + dense * size_of::<Dense>() + self.short_pages * size_of::<Short>()
    }
}
