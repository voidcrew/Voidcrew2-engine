//! Stable string IDs shared with DM and native extensions. The lookup index
//! stores only IDs. DMB spellings stay in the DMB, and common computed texts
//! can be represented exactly by their numeric payload.
use std::borrow::Cow;
use std::collections::{HashMap, hash_map::RandomState};
use std::hash::BuildHasher;

use hashbrown::HashTable;
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Recipe {
    Reference(u32),
    Decimal(i32),
    Rgb(u32),
    Rgba(u32),
}

impl Recipe {
    fn parse(text: &str) -> Option<Self> {
        let bytes = text.as_bytes();
        match bytes.first()? {
            b'[' => {
                let digits = text.strip_prefix("[0x")?.strip_suffix(']')?;
                if digits.is_empty() || digits.len() > 8 || digits.len() > 1 && digits.starts_with('0') {
                    return None;
                }
                lower_hex(digits).map(Self::Reference)
            }
            b'#' => match bytes.len() {
                7 => lower_hex(&text[1..]).map(Self::Rgb),
                9 => lower_hex(&text[1..]).map(Self::Rgba),
                _ => None,
            },
            b'-' | b'0'..=b'9' => {
                let digits = text.strip_prefix('-').unwrap_or(text);
                if digits.is_empty() || digits.len() > 10 || text == "-0"
                    || digits.len() > 1 && digits.starts_with('0') || !digits.as_bytes()[0].is_ascii_digit() {
                    return None;
                }
                text.parse().ok().map(Self::Decimal)
            }
            _ => None,
        }
    }

    fn render(self) -> String {
        match self {
            Self::Reference(value) => format!("[0x{value:x}]"),
            Self::Decimal(value) => value.to_string(),
            Self::Rgb(value) => format!("#{value:06x}"),
            Self::Rgba(value) => format!("#{value:08x}"),
        }
    }
}

fn lower_hex(digits: &str) -> Option<u32> {
    digits.bytes().try_fold(0u32, |value, byte| {
        let digit = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            _ => return None,
        };
        Some((value << 4) | u32::from(digit))
    })
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum Key<'a> {
    Literal(&'a str),
    Computed(Recipe),
}

impl<'a> Key<'a> {
    fn new(text: &'a str) -> Self {
        Recipe::parse(text).map_or(Self::Literal(text), Self::Computed)
    }
}

/// An equality-only view used when scanning for structural field names. A
/// generated spelling should never allocate a temporary string for this scan.
pub(crate) struct Spelling<'a>(&'a Storage, usize);

impl PartialEq<&str> for Spelling<'_> {
    fn eq(&self, other: &&str) -> bool { self.0.matches_dynamic(self.1, Key::new(other), other) }
}

#[derive(Clone, Copy)]
enum Entry {
    Small(u32),
    Large(u32),
    Computed(Recipe),
    /// A released id (string reclaim only): the next free index, or `NONE`.
    Free(u32),
}

const NONE: u32 = u32::MAX;

const PAGE_ROWS: usize = 256;
const LARGE: usize = 4096;

/// All DMB aliases for each spelling, in DMB order. A unique name borrows the
/// ID in its table bucket. Only names with a second occurrence need a list.
pub(crate) struct StaticNames {
    ids: HashTable<u32>,
    duplicates: HashMap<u32, Vec<u32>>,
    hashes: RandomState,
}

impl StaticNames {
    pub(crate) fn new(dmb: &[String]) -> Self {
        let mut names = Self { ids: HashTable::with_capacity(dmb.len()), duplicates: HashMap::new(),
            hashes: RandomState::new() };
        for (i, text) in dmb.iter().enumerate() {
            let hash = names.hashes.hash_one(text);
            if let Some(&first) = names.ids.find(hash, |&id| dmb[id as usize] == *text) {
                names.duplicates.entry(first).or_insert_with(|| vec![first]).push(i as u32);
            } else {
                names.ids.insert_unique(hash, i as u32, |&id| names.hashes.hash_one(&dmb[id as usize]));
            }
        }
        names
    }

    pub(crate) fn get(&self, dmb: &[String], text: &str) -> &[u32] {
        let Some(id) = self.ids.find(self.hashes.hash_one(text), |&id| dmb[id as usize] == text)
            else { return &[] };
        self.duplicates.get(id).map_or_else(|| std::slice::from_ref(id), Vec::as_slice)
    }

    pub(crate) fn bytes(&self) -> usize {
        self.ids.allocation_size() + self.duplicates.capacity() * size_of::<(u32, Vec<u32>)>()
            + self.duplicates.values().map(|ids| ids.capacity() * size_of::<u32>()).sum::<usize>()
    }
}

#[derive(Default)]
struct Storage {
    entries: Vec<Entry>,
    // Each page holds at most 256 * 4096 bytes, so end offsets fit in u32.
    pages: Vec<String>,
    ends: Vec<u32>,
    large: super::string_archive::Archive,
    /// The page rows are appended to and how many of its rows are written.
    /// Without reclaim this is always the last page, so a row is `ends.len()`.
    current: Option<(u32, u16)>,
    /// String reclaim only (`RUSTYOND_STRING_RECLAIM`), empty otherwise.
    reclaim: Option<Box<Pages>>,
    /// Fixed page size in bytes (`RUSTYOND_STRING_PAGE_BYTES`), 0 when pages
    /// grow by doubling and are shrunk when full.
    page_bytes: usize,
}

/// Row bookkeeping that lets released rows give their page back. Ids never
/// move: an id reaches its bytes through `Entry::Small(row)`, so moving a row
/// to another page changes one entry.
#[derive(Default)]
struct Pages {
    live: Vec<u16>,       // live rows per page
    live_bytes: Vec<u32>, // live text bytes per page
    owner: Vec<u32>,      // row -> dynamic index, NONE when dead
    free_pages: Vec<u32>, // emptied pages whose 256 row slots can be refilled
    free_head: Option<u32>,
    free_ids: usize,
}

impl Storage {
    fn key(&self, index: usize) -> Option<Key<'_>> {
        match *self.entries.get(index)? {
            Entry::Computed(recipe) => Some(Key::Computed(recipe)),
            Entry::Large(_) | Entry::Free(_) => None, // independently archived, or released
            Entry::Small(i) => {
                let i = i as usize;
                let start = if i % PAGE_ROWS == 0 { 0 } else { self.ends[i - 1] };
                let end = self.ends[i];
                Some(Key::Literal(&self.pages[i / PAGE_ROWS][start as usize..end as usize]))
            }
        }
    }

    fn hash(&self, dmb: &[String], id: u32, hashes: &RandomState) -> u64 {
        if let Some(text) = dmb.get(id as usize) { return hashes.hash_one(Key::new(text)); }
        let index = id as usize - dmb.len();
        match self.entries[index] {
            Entry::Large(i) => self.large.hash(i),
            _ => hashes.hash_one(self.key(index).expect("issued string id")),
        }
    }

    fn matches_dynamic(&self, index: usize, key: Key<'_>, text: &str) -> bool {
        match self.entries.get(index) {
            Some(Entry::Large(i)) => self.large.matches(*i, text),
            _ => self.key(index) == Some(key),
        }
    }

    #[inline]
    fn matches(&self, dmb: &[String], id: u32, key: Key<'_>, text: &str) -> bool {
        match dmb.get(id as usize) {
            Some(existing) => existing == text,
            None => self.matches_dynamic(id as usize - dmb.len(), key, text),
        }
    }

    fn small_row(&self, row: usize) -> &str {
        let start = if row % PAGE_ROWS == 0 { 0 } else { self.ends[row - 1] };
        &self.pages[row / PAGE_ROWS][start as usize..self.ends[row] as usize]
    }

    /// Append a short text to the current page, starting a page (a refilled
    /// one when reclaim has emptied any) when it is full. Returns the row.
    fn write_row(&mut self, text: String) -> usize {
        let fixed = self.page_bytes;
        let (page, used) = match self.current {
            Some((page, used)) if (used as usize) < PAGE_ROWS
                && (fixed == 0 || self.pages[page as usize].len() + text.len() <= fixed) => (page as usize, used as usize),
            full => {
                if let Some((page, used)) = full {
                    let page = page as usize;
                    if fixed == 0 {
                        self.pages[page].shrink_to_fit();
                    } else {
                        // Seal a page that is out of bytes: its remaining rows stay
                        // empty and owned by nobody.
                        let end = self.pages[page].len() as u32;
                        for row in page * PAGE_ROWS + used as usize..(page + 1) * PAGE_ROWS {
                            if row == self.ends.len() { self.ends.push(end); } else { self.ends[row] = end; }
                        }
                        if let Some(r) = self.reclaim.as_mut() && r.owner.len() < (page + 1) * PAGE_ROWS {
                            r.owner.resize((page + 1) * PAGE_ROWS, NONE);
                        }
                    }
                    if let Some(r) = self.reclaim.as_mut() && r.live[page] == 0 {
                        self.pages[page] = String::new();
                        r.free_pages.push(page as u32);
                    }
                }
                let recycled = self.reclaim.as_mut().and_then(|r| r.free_pages.pop());
                (recycled.map_or(self.pages.len(), |p| p as usize), 0)
            }
        };
        let row = page * PAGE_ROWS + used;
        let len = text.len() as u32;
        if used == 0 {
            let text = if fixed == 0 { text } else {
                let mut page_text = String::with_capacity(fixed);
                page_text.push_str(&text);
                page_text
            };
            if page == self.pages.len() { self.pages.push(text); } else { self.pages[page] = text; }
        } else {
            self.pages[page].push_str(&text);
        }
        let end = self.pages[page].len() as u32;
        if row == self.ends.len() { self.ends.push(end); } else { self.ends[row] = end; }
        self.current = Some((page as u32, used as u16 + 1));
        if let Some(r) = self.reclaim.as_mut() {
            if r.live.len() <= page { r.live.resize(page + 1, 0); r.live_bytes.resize(page + 1, 0); }
            r.live[page] += 1;
            r.live_bytes[page] += len;
            if r.owner.len() <= row { r.owner.resize(row + 1, NONE); }
        }
        row
    }

    /// Store a new row at `at` (a released index) or at the end. Returns the index.
    fn push(&mut self, text: String, recipe: Option<Recipe>, hash: u64, at: Option<usize>) -> usize {
        let index = at.unwrap_or(self.entries.len());
        let entry = if let Some(recipe) = recipe {
            Entry::Computed(recipe)
        } else if text.len() > LARGE {
            Entry::Large(self.large.push(text, hash))
        } else {
            let row = self.write_row(text);
            if let Some(r) = self.reclaim.as_mut() { r.owner[row] = index as u32; }
            Entry::Small(row as u32)
        };
        if index == self.entries.len() { self.entries.push(entry); } else { self.entries[index] = entry; }
        index
    }

    /// Take the most recently released index (stock BYOND reissues the last
    /// freed string id first).
    fn take_free(&mut self) -> Option<usize> {
        let r = self.reclaim.as_mut()?;
        let head = r.free_head?;
        let Entry::Free(next) = self.entries[head as usize] else { unreachable!("free list entry") };
        r.free_head = (next != NONE).then_some(next);
        r.free_ids -= 1;
        Some(head as usize)
    }

    /// Release one row: its text goes, its index joins the free list unless
    /// `reuse` is false. Returns the text bytes released.
    fn release(&mut self, index: usize, reuse: bool) -> usize {
        let r = self.reclaim.as_mut().expect("release without reclaim");
        let bytes = match self.entries[index] {
            Entry::Free(_) => return 0,
            Entry::Computed(_) => 0,
            Entry::Large(i) => self.large.free(i),
            Entry::Small(row) => {
                let row = row as usize;
                let page = row / PAGE_ROWS;
                let start = if row % PAGE_ROWS == 0 { 0 } else { self.ends[row - 1] };
                let bytes = (self.ends[row] - start) as usize;
                r.owner[row] = NONE;
                r.live[page] -= 1;
                r.live_bytes[page] -= bytes as u32;
                if r.live[page] == 0 && self.current.map(|c| c.0 as usize) != Some(page) {
                    self.pages[page] = String::new();
                    r.free_pages.push(page as u32);
                }
                bytes
            }
        };
        let next = if reuse { r.free_ids += 1; r.free_head.replace(index as u32).unwrap_or(NONE) } else { NONE };
        self.entries[index] = Entry::Free(next);
        bytes
    }

    /// Move the live rows of sparse pages to the current page so the sparse
    /// pages can be dropped. Ids do not change. Copies at most `budget` bytes.
    fn evacuate(&mut self, budget: usize) -> (usize, usize) {
        let Some(r) = self.reclaim.as_ref() else { return (0, 0) };
        let current = self.current.map(|c| c.0 as usize);
        // Fixed pages can be sealed with rows to spare, so sparse means half
        // the page's bytes are dead rather than half its rows.
        let fixed = self.page_bytes;
        let sparse: Vec<usize> = (0..r.live.len()).filter(|&p| Some(p) != current && r.live[p] > 0
            && if fixed == 0 { (r.live[p] as usize) * 2 < PAGE_ROWS } else { (r.live_bytes[p] as usize) * 2 < fixed })
            .collect();
        let (mut pages, mut copied) = (0, 0);
        for page in sparse {
            let r = self.reclaim.as_ref().unwrap();
            if copied + r.live_bytes[page] as usize > budget { break; }
            let rows: Vec<(usize, u32)> = (page * PAGE_ROWS..(page + 1) * PAGE_ROWS)
                .filter_map(|row| r.owner.get(row).filter(|&&o| o != NONE).map(|&o| (row, o))).collect();
            for (row, owner) in rows {
                let text = self.small_row(row).to_owned();
                copied += text.len();
                let new = self.write_row(text);
                let r = self.reclaim.as_mut().unwrap();
                r.owner[new] = owner;
                r.owner[row] = NONE;
                self.entries[owner as usize] = Entry::Small(new as u32);
            }
            let r = self.reclaim.as_mut().unwrap();
            r.live[page] = 0;
            r.live_bytes[page] = 0;
            self.pages[page] = String::new();
            r.free_pages.push(page as u32);
            pages += 1;
        }
        (pages, copied)
    }
}

pub(crate) struct StringPool {
    storage: Storage,
    ids: HashTable<u32>,
    hashes: RandomState,
    producers: Option<HashMap<usize, Producer>>,
    pub(crate) last_join: Option<(usize, u32, usize, usize)>,
    pub(crate) last_insert_had_no_alias: bool,
    measure_releases: bool,
    released_strings: u64,
    released_bytes: u64,
    /// Creating proc of each dynamic row, kept with `RUSTYOND_STRING_PRODUCERS`
    /// for the value scan's lifetime report.
    pub(crate) origin: Option<Vec<u32>>,
    /// Guard mode of the value scan: rows the last scan would have freed.
    pub(crate) guard: Option<Box<super::reclaim::Condemned>>,
    /// String reclaim: never-freed rows by dynamic index (names native code
    /// keeps as raw ids, twins of DMB spellings, text made outside a DM proc).
    pinned: Vec<u64>,
    /// Reclaim with guard: released ids are never reissued.
    no_reuse: bool,
    /// Reads by id of a released row (a holder the scan missed).
    late_reads: std::sync::atomic::AtomicU64,
    reclaimed: [u64; 3], // strings, text bytes, pinned rows skipped
    /// Monotonic count of dynamic string insertions (triggers periodic scans).
    pub(crate) allocations: u64,
}

#[derive(Default)]
struct Producer { count: u64, bytes: u64, computed: u64 }

impl Default for StringPool {
    fn default() -> Self {
        Self { storage: Default::default(), ids: HashTable::new(), hashes: RandomState::new(),
            last_join: None, last_insert_had_no_alias: false, released_strings: 0, released_bytes: 0,
            measure_releases: ["RUSTYOND_MEM_REQUEST", "RUSTYOND_MEM_ALLOCATOR", "RUSTYOND_STRING_PRODUCERS"]
                .iter().any(|name| std::env::var_os(name).is_some()),
            producers: std::env::var_os("RUSTYOND_STRING_PRODUCERS").map(|_| HashMap::new()),
            origin: std::env::var_os("RUSTYOND_STRING_PRODUCERS").map(|_| Vec::new()), guard: None,
            pinned: Vec::new(), no_reuse: super::reclaim::mode() == super::reclaim::Mode::Guard,
            late_reads: Default::default(), reclaimed: [0; 3], allocations: 0 }
            .with_reclaim(super::reclaim::string_reclaim())
            .with_page_bytes(super::reclaim::string_page_bytes())
    }
}

impl StringPool {
    pub(crate) fn with_reclaim(mut self, on: bool) -> Self {
        self.storage.reclaim = on.then(Default::default);
        self
    }
    /// Fixed text page size (0: pages grow by doubling). Set before any insert.
    pub(crate) fn with_page_bytes(mut self, bytes: usize) -> Self {
        debug_assert!(self.storage.pages.is_empty() && (bytes == 0 || bytes >= LARGE));
        self.storage.page_bytes = bytes;
        self
    }
    pub(crate) fn reclaiming(&self) -> bool { self.storage.reclaim.is_some() }
    pub(crate) fn is_free(&self, index: usize) -> bool { matches!(self.storage.entries.get(index), Some(Entry::Free(_))) }
    pub(crate) fn is_pinned(&self, index: usize) -> bool {
        self.pinned.get(index / 64).is_some_and(|w| w & (1 << (index % 64)) != 0)
    }
    /// Keep a dynamic row forever (no effect without reclaim or on a DMB id).
    pub(crate) fn pin(&mut self, dmb: &[String], id: u32) {
        if self.storage.reclaim.is_none() { return; }
        let Some(index) = (id as usize).checked_sub(dmb.len()) else { return };
        if self.pinned.len() <= index / 64 { self.pinned.resize(index / 64 + 1, 0); }
        self.pinned[index / 64] |= 1 << (index % 64);
    }
    fn unpin(&mut self, index: usize) {
        if let Some(w) = self.pinned.get_mut(index / 64) { *w &= !(1 << (index % 64)); }
    }

    /// Release an unheld, unpinned dynamic row: remove its index entry, drop
    /// its text and (outside guard mode) make its id reusable. Returns the text
    /// bytes released, or None when the row is pinned or already free.
    pub(crate) fn release(&mut self, dmb: &[String], index: usize) -> Option<usize> {
        if self.storage.reclaim.is_none() || self.is_free(index) { return None; }
        if self.is_pinned(index) { self.reclaimed[2] += 1; return None; }
        let id = (dmb.len() + index) as u32;
        let hash = self.storage.hash(dmb, id, &self.hashes);
        if let Ok(entry) = self.ids.find_entry(hash, |&v| v == id) { entry.remove(); }
        let bytes = self.storage.release(index, !self.no_reuse);
        if self.last_join.is_some_and(|(_, j, _, _)| j == id) { self.last_join = None; }
        self.reclaimed[0] += 1;
        self.reclaimed[1] += bytes as u64;
        Some(bytes)
    }

    /// After a sweep: move live rows out of sparse pages (bounded).
    pub(crate) fn compact(&mut self, budget: usize) -> (usize, usize) { self.storage.evacuate(budget) }

    /// Reclaim counters: released strings and bytes, pinned rows kept, free
    /// ids waiting, free pages, reads of released rows.
    pub(crate) fn reclaim_stats(&self) -> Value {
        let Some(r) = self.storage.reclaim.as_ref() else { return Value::Null };
        json!({"released": self.reclaimed[0], "released_bytes": self.reclaimed[1], "pinned_kept": self.reclaimed[2],
            "pinned": self.pinned.iter().map(|w| w.count_ones() as u64).sum::<u64>(),
            "free_ids": r.free_ids, "free_pages": r.free_pages.len(), "pages": self.storage.pages.len(),
            "late_reads": self.late_reads.load(std::sync::atomic::Ordering::Relaxed)})
    }

    pub(crate) fn len(&self) -> usize { self.storage.entries.len() }
    pub(crate) fn index_len(&self) -> usize { self.ids.len() }
    pub(crate) fn index_bytes(&self) -> usize { self.ids.allocation_size() }
    pub(crate) fn literal_bytes(&self) -> usize {
        self.storage.pages.iter().map(String::len).sum::<usize>() + self.storage.large.logical_bytes()
    }
    pub(crate) fn nonempty(&self, index: usize) -> bool {
        matches!(self.storage.entries.get(index), Some(Entry::Large(_)))
            || !matches!(self.storage.key(index), None | Some(Key::Literal("")))
    }
    pub(crate) fn get(&self, index: usize) -> Option<Cow<'_, str>> {
        if let Some(guard) = &self.guard { guard.read(index); }
        match *self.storage.entries.get(index)? {
            Entry::Large(i) => return Some(self.storage.large.get(i)),
            Entry::Free(_) => {
                self.late_reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return None;
            }
            _ => {}
        }
        Some(match self.storage.key(index)? {
            Key::Literal(text) => Cow::Borrowed(text),
            Key::Computed(recipe) => Cow::Owned(recipe.render()),
        })
    }

    /// Kind (0 short, 1 archived, 2 computed) and text bytes of a dynamic row,
    /// without reading it through the guarded path.
    pub(crate) fn row_size(&self, index: usize) -> (u8, usize) {
        let s = &self.storage;
        match s.entries[index] {
            Entry::Small(i) => {
                let i = i as usize;
                let start = if i % PAGE_ROWS == 0 { 0 } else { s.ends[i - 1] };
                (0, (s.ends[i] - start) as usize)
            }
            Entry::Large(i) => (1, s.large.row_len(i)),
            Entry::Computed(_) | Entry::Free(_) => (2, 0),
        }
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = Spelling<'_>> {
        (0..self.len()).map(|id| Spelling(&self.storage, id))
    }

    pub(crate) fn find(&self, dmb: &[String], text: &str) -> Option<u32> {
        let key = Key::new(text);
        self.ids.find(self.hashes.hash_one(key), |&id| self.storage.matches(dmb, id, key, text)).copied()
    }

    pub(crate) fn load_dmb(&mut self, dmb: &[String]) {
        if !self.ids.is_empty() { return; }
        self.ids.reserve(dmb.len(), |_| unreachable!());
        for (i, text) in dmb.iter().enumerate() {
            let key = Key::new(text);
            let hash = self.hashes.hash_one(key);
            if self.ids.find(hash, |&id| dmb[id as usize] == *text).is_none() {
                self.ids.insert_unique(hash, i as u32, |&id| self.hashes.hash_one(Key::new(&dmb[id as usize])));
            }
        }
    }

    /// Decoded static text with different raw bytes can have a dynamic twin.
    /// The first static ID wins until the caller explicitly requests the twin.
    pub(crate) fn intern(&mut self, dmb: &[String], text: String, proc: impl FnOnce() -> usize, accepts: impl FnOnce(u32, &str) -> bool) -> u32 {
        self.load_dmb(dmb);
        let key = Key::new(&text);
        let hash = self.hashes.hash_one(key);
        let existing = self.ids.find_mut(hash, |&id| self.storage.matches(dmb, id, key, &text));
        if let Some(id) = existing.as_deref() && accepts(*id, &text) {
            if let Some(guard) = &self.guard && let Some(index) = (*id as usize).checked_sub(dmb.len()) {
                guard.revive(index);
            }
            return *id;
        }
        let recipe = match key { Key::Computed(recipe) => Some(recipe), Key::Literal(_) => None };
        let reuse = if self.no_reuse { None } else { self.storage.take_free() };
        let index = reuse.unwrap_or(self.storage.entries.len());
        let id = u32::try_from(dmb.len() + index).expect("string id overflow");
        let reclaim = self.storage.reclaim.is_some();
        let proc_now = if self.producers.is_some() || reclaim { proc() } else { usize::MAX };
        if let Some(producers) = self.producers.as_mut() {
            let row = producers.entry(proc_now).or_default();
            row.count += 1;
            row.bytes += text.len() as u64;
            row.computed += u64::from(recipe.is_some());
        }
        self.last_insert_had_no_alias = existing.is_none();
        let origin_now = super::reclaim::origin_of(proc_now);
        if let Some(origin) = self.origin.as_mut() {
            if index == origin.len() { origin.push(origin_now); } else { origin[index] = origin_now; }
        }
        self.storage.push(text, recipe, hash, reuse);
        self.allocations += 1;
        // Text made outside a DM proc or by a native site, and a twin that
        // takes a DMB spelling's place in the index, is never released.
        let pin = reclaim && (origin_now == u32::MAX || origin_now & super::reclaim::NATIVE != 0 || existing.is_some());
        if let Some(old) = existing {
            *old = id;
        } else {
            self.ids.insert_unique(hash, id, |&old| self.storage.hash(dmb, old, &self.hashes));
        }
        if pin { self.pin(dmb, id); } else if reuse.is_some() { self.unpin(index); }
        vm_count!(string_intern_misses);
        id
    }

    /// The only issued owner was an expression consumed by a legacy native
    /// call. Any reentry into the public API cancels collection before this.
    /// Keep the spelling if the native result or a newer issued row uses it.
    pub(crate) fn release_native_arg(&mut self, dmb: &[String], id: u32, len: usize, proc: usize, private: bool) {
        if !private || id as usize + 1 != dmb.len() + self.len() { return; }
        if self.storage.reclaim.is_some() {
            // Rows are not strictly appended here: release the id to the free
            // list, which reissues it next exactly as the pop below would.
            let measured = self.measure_releases;
            let saved = self.reclaimed;
            if self.release(dmb, id as usize - dmb.len()).is_some() && measured {
                self.released_strings += 1;
                self.released_bytes += len as u64;
            }
            self.reclaimed = saved;
            if let Some(rows) = self.producers.as_mut() && let Some(row) = rows.get_mut(&proc) {
                row.count -= 1; row.bytes -= len as u64;
            }
            return;
        }
        let hash = self.storage.hash(dmb, id, &self.hashes);
        let Ok(entry) = self.ids.find_entry(hash, |&v| v == id) else { return };
        entry.remove();
        if let Some(origin) = self.origin.as_mut() { origin.pop(); }
        let storage = &mut self.storage;
        match storage.entries.pop().unwrap() {
            Entry::Large(i) => { storage.large.pop_last(i); }
            Entry::Small(i) => {
                storage.ends.pop().unwrap();
                let begin = if i as usize % PAGE_ROWS == 0 { 0 } else { *storage.ends.last().unwrap() as usize };
                if i as usize % PAGE_ROWS == 0 { storage.pages.pop(); } else { storage.pages.last_mut().unwrap().truncate(begin); }
                let used = i as usize % PAGE_ROWS;
                storage.current = if used > 0 { Some(((i as usize / PAGE_ROWS) as u32, used as u16)) }
                    else { storage.pages.len().checked_sub(1).map(|p| (p as u32, PAGE_ROWS as u16)) };
            }
            Entry::Free(_) => unreachable!("released row without reclaim"),
            Entry::Computed(_) => {
                if let Some(rows) = self.producers.as_mut() { rows.get_mut(&proc).unwrap().computed -= 1; }
            }
        }
        if let Some(rows) = self.producers.as_mut() && let Some(row) = rows.get_mut(&proc) {
            row.count -= 1; row.bytes -= len as u64;
        }
        if self.measure_releases {
            self.released_strings += 1;
            self.released_bytes += len as u64;
        }
    }

    pub(crate) fn memory(&self) -> Value {
        let s = &self.storage;
        let (large_headers, large_buffers, archived, compressed) = s.large.memory();
        let computed = if s.reclaim.is_some() {
            s.entries.iter().filter(|e| matches!(e, Entry::Computed(_))).count()
        } else { s.entries.len() - s.ends.len() - s.large.len() };
        json!({"dynamic_count": self.len(), "computed_count": computed, "literal_bytes": self.literal_bytes(),
            "dynamic_header_bytes": s.entries.capacity() * size_of::<Entry>() + s.ends.capacity() * size_of::<u32>()
                + s.pages.capacity() * size_of::<String>() + large_headers,
            "dynamic_buffer_bytes": s.pages.iter().map(String::capacity).sum::<usize>() + large_buffers,
            "released_native_args": self.released_strings, "released_native_arg_bytes": self.released_bytes,
            "archived_input_bytes": archived, "archived_bytes": compressed,
            "intern_count": self.index_len(), "intern_table_bytes": self.index_bytes()})
    }

    /// Length against capacity, in bytes, for the pool's growable parts.
    pub(crate) fn capacity_stats(&self) -> Value {
        let s = &self.storage;
        json!({"entries": [s.entries.len() * size_of::<Entry>(), s.entries.capacity() * size_of::<Entry>()],
            "ends": [s.ends.len() * size_of::<u32>(), s.ends.capacity() * size_of::<u32>()],
            "page_text": [s.pages.iter().map(String::len).sum::<usize>(), s.pages.iter().map(String::capacity).sum::<usize>()],
            "intern_index": [self.ids.len() * size_of::<u32>(), self.ids.allocation_size()]})
    }

    pub(crate) fn producers(&self, paths: &[String]) -> Option<Value> {
        let mut rows: Vec<_> = self.producers.as_ref()?.iter().collect();
        // Preserve the full small proc table so two snapshots can be subtracted,
        // including producers which only became hot during the interval.
        rows.sort_unstable_by_key(|&(proc, n)| (std::cmp::Reverse(n.count), *proc));
        Some(Value::Array(rows.into_iter().map(|(proc, n)| json!({"proc": paths.get(*proc).map(String::as_str).unwrap_or("<native>"),
            "id": proc, "strings": n.count, "utf8_bytes": n.bytes, "computed": n.computed})).collect()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_name_lookup_preserves_every_duplicate_in_dmb_order() {
        let dmb: Vec<_> = ["loc", "", "loc", "name", "loc", ""].into_iter().map(str::to_owned).collect();
        let names = StaticNames::new(&dmb);
        assert_eq!(names.get(&dmb, "loc"), [0,2,4]);
        assert_eq!(names.get(&dmb, ""), [1,5]);
        assert_eq!(names.get(&dmb, "name"), [3]);
        assert!(names.get(&dmb, "unknown").is_empty());
        assert_eq!(names.duplicates.len(), 2);
    }

    #[test]
    fn generated_text_preserves_byte_spelling_id_and_static_precedence() {
        let dmb = vec!["[0x1]".into(), "[0x1]".into()];
        let mut pool = StringPool::default();
        for (text, computed) in [
            ("[0x7fffffff]", true), ("[0xffffffff]", true), ("0", true), ("-2147483648", true),
            ("#0012ab", true), ("#000000ff", true), ("-0", false), ("+1", false),
            ("[0x000]", false), ("[0xA]", false), ("[0x123456789]", false), ("#AB0000", false),
            ("#ééé", false), ("-01", false), ("-+1", false), ("--1", false), ("", false),
        ] {
            let id = pool.intern(&dmb, text.into(), || 0, |_, _| true);
            let index = id as usize - dmb.len();
            assert_eq!(pool.get(index).as_deref(), Some(text));
            assert_eq!(matches!(pool.storage.key(index), Some(Key::Computed(_))), computed);
            assert_eq!(pool.find(&dmb, text), Some(id));
            assert_eq!(pool.intern(&dmb, text.into(), || 1, |_, _| true), id);
        }
        assert_eq!(pool.intern(&dmb, "[0x1]".into(), || 0, |_, _| true), 0);
        let twin = pool.intern(&dmb, "[0x1]".into(), || 0, |_, _| false);
        assert_eq!(pool.find(&dmb, "[0x1]"), Some(twin));
        assert_eq!(pool.get(twin as usize - dmb.len()).as_deref(), Some("[0x1]"));
    }

    #[test]
    fn released_external_operands_return_their_space_without_moving_other_ids() {
        // The newest-id fast path of the reclaim-off pool (reclaim is on by default).
        let mut pool = StringPool { measure_releases: true, ..StringPool::default() }.with_reclaim(false);
        let dmb = vec!["unchanged".to_owned()];
        let live = pool.intern(&dmb, "held".into(), || 7, |_, _| true);
        for text in ["another row".to_owned(), "large text".repeat(1024), "345".to_owned()] {
            let id = pool.intern(&dmb, text.clone(), || 7, |_, _| true);
            let headers = pool.len();
            pool.release_native_arg(&dmb, id, text.len(), 7, true);
            assert_eq!(pool.len(), headers - 1);
            assert_eq!(pool.find(&dmb, &text), None);
            assert_eq!(pool.find(&dmb, "held"), Some(live));
        }
        assert_eq!(pool.released_strings, 3);
        let pinned = pool.intern(&dmb, "native lookup".into(), || 7, |_, _| true);
        pool.release_native_arg(&dmb, pinned, "native lookup".len(), 7, false);
        assert_eq!(pool.find(&dmb, "native lookup"), Some(pinned));
    }

    #[test]
    fn reclaim_reuses_ids_last_freed_first_and_returns_whole_pages() {
        let dmb = vec!["static".to_owned()];
        let mut pool = StringPool::default().with_reclaim(true);
        let mut ids = Vec::new();
        for i in 0..(PAGE_ROWS * 3) {
            ids.push(pool.intern(&dmb, format!("row {i}"), || 3, |_, _| true));
        }
        ids.push(pool.intern(&dmb, "123456".into(), || 3, |_, _| true)); // computed row
        let text = |i: usize| format!("row {i}");
        // Free the whole first page and three rows in four of the second.
        let freed: Vec<usize> = (0..PAGE_ROWS).chain((PAGE_ROWS..PAGE_ROWS * 2).filter(|i| i % 4 != 0)).collect();
        for &i in &freed { assert!(pool.release(&dmb, i).is_some()); }
        assert!(pool.release(&dmb, freed[0]).is_none(), "already free");
        let stats = pool.reclaim_stats();
        assert_eq!(stats["free_ids"], freed.len());
        assert_eq!(stats["free_pages"], 1, "the emptied first page is dropped");
        for &i in &freed { assert!(pool.is_free(i) && pool.find(&dmb, &text(i)).is_none()); }
        // Sparse second page: its live rows move, their ids and text do not.
        let (pages, _) = pool.compact(usize::MAX);
        assert_eq!(pages, 1);
        for i in (0..PAGE_ROWS * 3).filter(|i| !freed.contains(i)) {
            assert_eq!(pool.get(i).as_deref(), Some(text(i).as_str()), "row {i}");
            assert_eq!(pool.find(&dmb, &text(i)), Some(ids[i]));
        }
        // Reuse: the last id released comes back first, then the one before it.
        let a = pool.intern(&dmb, "new a".into(), || 3, |_, _| true);
        let b = pool.intern(&dmb, "new b".into(), || 3, |_, _| true);
        assert_eq!((a, b), (ids[*freed.last().unwrap()], ids[freed[freed.len() - 2]]));
        assert_eq!(pool.get(a as usize - 1).as_deref(), Some("new a"));
        assert_eq!(pool.find(&dmb, "new b"), Some(b));
        // Pinned and native (no proc) rows are never released.
        let native = pool.intern(&dmb, "native".into(), || usize::MAX, |_, _| true);
        let pinned = pool.intern(&dmb, "pinned".into(), || 3, |_, _| true);
        pool.pin(&dmb, pinned);
        assert!(pool.release(&dmb, native as usize - 1).is_none() && pool.release(&dmb, pinned as usize - 1).is_none());
        assert_eq!(pool.get(native as usize - 1).as_deref(), Some("native"));
        // A read of a released row is counted.
        assert!(pool.get(freed[0]).is_none());
        assert_eq!(pool.reclaim_stats()["late_reads"], 1);
        // Archived (long) text: the row's bytes go, the text is no longer found.
        let long = "L".repeat(LARGE * 2);
        let id = pool.intern(&dmb, long.clone(), || 3, |_, _| true);
        assert_eq!(pool.release(&dmb, id as usize - 1), Some(long.len()));
        assert_eq!(pool.find(&dmb, &long), None);
        assert_eq!(pool.storage.large.logical_bytes(), 0);
    }

    #[test]
    fn fixed_pages_are_allocated_once_sealed_when_full_and_reused_after_reclaim() {
        const FIXED: usize = 8192;
        let dmb = vec!["static".to_owned()];
        for reclaim in [false, true] {
            let mut pool = StringPool::default().with_reclaim(reclaim).with_page_bytes(FIXED);
            // Mixed sizes: short rows fill 256 slots, 3000-byte rows seal a page early.
            let text = |i: usize| if i % 7 == 3 { format!("{i:0>3000}") } else { format!("row {i}") };
            let ids: Vec<u32> = (0..PAGE_ROWS * 4).map(|i| pool.intern(&dmb, text(i), || 3, |_, _| true)).collect();
            assert!(pool.storage.pages.len() > 4, "large rows seal pages before 256 rows");
            for page in &pool.storage.pages {
                assert_eq!(page.capacity(), FIXED, "never grown or shrunk");
                assert!(page.len() <= FIXED);
            }
            for (i, &id) in ids.iter().enumerate() {
                assert_eq!(pool.get(id as usize - 1).as_deref(), Some(text(i).as_str()), "row {i}");
                assert_eq!(pool.find(&dmb, &text(i)), Some(id));
            }
            // The newest row can still be popped by the native-argument fast path.
            let last = pool.intern(&dmb, "x".repeat(4000), || 3, |_, _| true);
            pool.release_native_arg(&dmb, last, 4000, 3, true);
            assert_eq!(pool.find(&dmb, &"x".repeat(4000)), None);
            let again = pool.intern(&dmb, "after pop".into(), || 3, |_, _| true);
            assert_eq!(pool.get(again as usize - 1).as_deref(), Some("after pop"));
            if !reclaim { continue; }
            // Free every large row and most short ones: pages empty out or go
            // sparse by bytes, compaction moves the rest, and new pages reuse
            // the freed slots at the same fixed size.
            let pages_before = pool.storage.pages.len();
            for i in (0..PAGE_ROWS * 4).filter(|i| i % 7 == 3 || i % 5 != 0) {
                assert!(pool.release(&dmb, ids[i] as usize - 1).is_some());
            }
            let (moved, _) = pool.compact(usize::MAX);
            assert!(moved > 0 && pool.reclaim_stats()["free_pages"].as_u64().unwrap() > 0, "sparse pages evacuated");
            for i in (0..PAGE_ROWS * 4).filter(|i| !(i % 7 == 3 || i % 5 != 0)) {
                assert_eq!(pool.get(ids[i] as usize - 1).as_deref(), Some(text(i).as_str()), "row {i} after compaction");
            }
            for i in 0..PAGE_ROWS * 2 { pool.intern(&dmb, format!("{i:0>2000} new"), || 3, |_, _| true); }
            assert!(pool.storage.pages.iter().all(|p| p.capacity() == FIXED || p.capacity() == 0));
            assert!(pool.storage.pages.len() < pages_before + (PAGE_ROWS * 2 * 2005) / FIXED + 1,
                "freed pages are refilled before new ones are added");
        }
    }

    #[test]
    fn literals_survive_page_boundaries_rehash_and_oversized_strings() {
        let mut pool = StringPool::default();
        let mut expected = Vec::new();
        for i in 0..(PAGE_ROWS * 5) {
            let value = match i % 3 {
                0 => format!("name {i}"),
                1 => format!("[0x{i:x}]"),
                _ => format!("{} {i}", "é".repeat(LARGE / 2)),
            };
            assert_eq!(pool.intern(&[], value.clone(), || 0, |_, _| true) as usize, i);
            expected.push(value);
        }
        for (i, text) in expected.iter().enumerate() {
            assert_eq!(pool.find(&[], text), Some(i as u32));
            assert_eq!(pool.get(i).as_deref(), Some(text.as_str()));
        }
        assert_eq!(pool.memory()["computed_count"], expected.len() / 3 + 1);
    }
}
