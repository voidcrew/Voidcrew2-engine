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
}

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
}

impl Storage {
    fn key(&self, index: usize) -> Option<Key<'_>> {
        match *self.entries.get(index)? {
            Entry::Computed(recipe) => Some(Key::Computed(recipe)),
            Entry::Large(_) => None, // independently archived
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

    fn push(&mut self, text: String, recipe: Option<Recipe>, hash: u64) {
        let entry = if let Some(recipe) = recipe {
            Entry::Computed(recipe)
        } else if text.len() > LARGE {
            Entry::Large(self.large.push(text, hash))
        } else {
            let index = self.ends.len();
            if index % PAGE_ROWS == 0 {
                if let Some(full) = self.pages.last_mut() { full.shrink_to_fit(); }
                self.pages.push(text);
            } else {
                self.pages.last_mut().unwrap().push_str(&text);
            }
            self.ends.push(self.pages.last().unwrap().len() as u32);
            Entry::Small(index as u32)
        };
        self.entries.push(entry);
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
            origin: std::env::var_os("RUSTYOND_STRING_PRODUCERS").map(|_| Vec::new()), guard: None }
    }
}

impl StringPool {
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
        if let Entry::Large(i) = *self.storage.entries.get(index)? { return Some(self.storage.large.get(i)); }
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
            Entry::Computed(_) => (2, 0),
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
        let id = u32::try_from(dmb.len() + self.storage.entries.len()).expect("string id overflow");
        let proc_now = if self.producers.is_some() { proc() } else { usize::MAX };
        if let Some(producers) = self.producers.as_mut() {
            let row = producers.entry(proc_now).or_default();
            row.count += 1;
            row.bytes += text.len() as u64;
            row.computed += u64::from(recipe.is_some());
        }
        self.last_insert_had_no_alias = existing.is_none();
        if let Some(origin) = self.origin.as_mut() { origin.push(super::reclaim::origin_of(proc_now)); }
        self.storage.push(text, recipe, hash);
        if let Some(old) = existing {
            *old = id;
        } else {
            self.ids.insert_unique(hash, id, |&old| self.storage.hash(dmb, old, &self.hashes));
        }
        vm_count!(string_intern_misses);
        id
    }

    /// The only issued owner was an expression consumed by a legacy native
    /// call. Any reentry into the public API cancels collection before this.
    /// Keep the spelling if the native result or a newer issued row uses it.
    pub(crate) fn release_native_arg(&mut self, dmb: &[String], id: u32, len: usize, proc: usize, private: bool) {
        if !private || id as usize + 1 != dmb.len() + self.len() { return; }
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
            }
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
        let computed = s.entries.len() - s.ends.len() - s.large.len();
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
        let mut pool = StringPool { measure_releases: true, ..StringPool::default() };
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
