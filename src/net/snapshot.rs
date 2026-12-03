//! Copy-on-write storage for the read-side wire scene. A tick can publish several
//! versions of one numeric ref before workers start. Pinning a version shares
//! the directory, and subsequent writes copy only the affected page.
use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Shared<T>(Arc<T>);
impl<T> From<T> for Shared<T> {
    fn from(value: T) -> Self {
        Self(Arc::new(value))
    }
}
impl<T> Deref for Shared<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}
impl<T: Clone> DerefMut for Shared<T> {
    fn deref_mut(&mut self) -> &mut T {
        Arc::make_mut(&mut self.0)
    }
}

pub trait PageKey: Copy + Eq + Hash {
    fn page(self) -> u64;
}
impl PageKey for u32 {
    fn page(self) -> u64 {
        u64::from(self >> 7)
    }
}
impl PageKey for (u16, u16, u16) {
    fn page(self) -> u64 {
        (u64::from(self.0) << 32) | (u64::from(self.1 >> 3) << 16) | u64::from(self.2 >> 3)
    }
}

#[derive(Clone, Debug)]
pub struct PagedMap<K, V> {
    pages: Shared<HashMap<u64, Shared<HashMap<K, V>>>>,
    len: usize,
}
impl<K, V> Default for PagedMap<K, V> {
    fn default() -> Self {
        Self {
            pages: Default::default(),
            len: 0,
        }
    }
}
impl<K: PageKey, V: Clone> PagedMap<K, V> {
    pub fn get(&self, k: &K) -> Option<&V> {
        self.pages.get(&k.page())?.get(k)
    }
    pub fn get_mut(&mut self, k: &K) -> Option<&mut V> {
        self.pages.get_mut(&k.page())?.get_mut(k)
    }
    pub fn insert(&mut self, k: K, v: V) {
        if self
            .pages
            .entry(k.page())
            .or_default()
            .insert(k, v)
            .is_none()
        {
            self.len += 1;
        }
    }
    pub fn remove(&mut self, k: &K) -> Option<V> {
        self.get(k)?;
        let page = self.pages.get_mut(&k.page())?;
        let old = page.remove(k)?;
        if page.is_empty() {
            self.pages.remove(&k.page());
        }
        self.len -= 1;
        Some(old)
    }
    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.pages.values().flat_map(|page| page.values())
    }
    pub fn entries(&self) -> impl Iterator<Item = (&K, &V)> {
        self.pages.values().flat_map(|page| page.iter())
    }
    pub fn len(&self) -> usize {
        self.len
    }
    #[cfg(test)]
    pub fn keys(&self) -> impl Iterator<Item = &K> {
        self.pages.values().flat_map(|page| page.keys())
    }
    #[cfg(test)]
    pub fn contains_key(&self, k: &K) -> bool {
        self.get(k).is_some()
    }
    pub fn memory_bytes(&self) -> usize {
        crate::engine::memory::map_bytes(&self.pages)
            + self
                .pages
                .values()
                .map(|page| crate::engine::memory::map_bytes(page))
                .sum::<usize>()
    }
}

pub type Looks = PagedMap<u32, Arc<Vec<u8>>>;
impl From<BTreeMap<u32, Vec<u8>>> for Looks {
    fn from(rows: BTreeMap<u32, Vec<u8>>) -> Self {
        let mut map = Self::default();
        for (k, v) in rows {
            map.insert(k, Arc::new(v));
        }
        map
    }
}
#[cfg(test)]
impl std::ops::Index<&u32> for Looks {
    type Output = Vec<u8>;
    fn index(&self, k: &u32) -> &Self::Output {
        self.get(k).unwrap()
    }
}

/// Each z-level has its own backing allocation. A tile edit during publication
/// can detach a single level while every other level stays shared.
#[derive(Clone, Debug, Default)]
pub struct LevelGrid(Shared<Vec<Shared<Vec<u32>>>>);
#[cfg(test)]
impl LevelGrid {
    pub(super) fn holders(&self) -> usize {
        Arc::strong_count(&self.0.0)
    }
}
impl From<Vec<Vec<u32>>> for LevelGrid {
    fn from(levels: Vec<Vec<u32>>) -> Self {
        Self(
            levels
                .into_iter()
                .map(Shared::from)
                .collect::<Vec<_>>()
                .into(),
        )
    }
}
impl Deref for LevelGrid {
    type Target = Vec<Shared<Vec<u32>>>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl DerefMut for LevelGrid {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// Area-index -> appearance-id bindings, keeping insertion order for wire
/// serialization while providing O(1) map lookups (`c2s 0x0085` area queries
/// and map flushes).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AreaAppids {
    entries: Vec<(u32, u32)>,
    by_area: HashMap<u32, u32>,
}

impl AreaAppids {
    pub fn get(&self, area: u32) -> Option<u32> {
        self.by_area.get(&area).copied()
    }

    pub fn contains(&self, area: u32) -> bool {
        self.by_area.contains_key(&area)
    }

    pub fn push(&mut self, entry: (u32, u32)) {
        if let Some(slot) = self.by_area.get_mut(&entry.0) {
            *slot = entry.1;
            if let Some(existing) = self.entries.iter_mut().find(|(a, _)| *a == entry.0) {
                existing.1 = entry.1;
            }
        } else {
            self.by_area.insert(entry.0, entry.1);
            self.entries.push(entry);
        }
    }

    pub fn insert_front(&mut self, area: u32, appid: u32) {
        if self.by_area.contains_key(&area) {
            self.set(area, appid);
        } else {
            self.by_area.insert(area, appid);
            self.entries.insert(0, (area, appid));
        }
    }

    pub fn set(&mut self, area: u32, appid: u32) {
        if let Some(slot) = self.by_area.get_mut(&area) {
            *slot = appid;
            for binding in &mut self.entries {
                if binding.0 == area {
                    binding.1 = appid;
                }
            }
        } else {
            self.push((area, appid));
        }
    }

    pub fn memory_bytes(&self) -> usize {
        crate::engine::memory::vec_bytes(&self.entries)
            + crate::engine::memory::map_bytes(&self.by_area)
    }
}

impl From<Vec<(u32, u32)>> for AreaAppids {
    fn from(entries: Vec<(u32, u32)>) -> Self {
        let mut by_area = HashMap::with_capacity(entries.len());
        for &(area, appid) in &entries {
            by_area.entry(area).or_insert(appid);
        }
        Self { entries, by_area }
    }
}

impl From<Vec<(u32, u32)>> for Shared<AreaAppids> {
    fn from(entries: Vec<(u32, u32)>) -> Self {
        Self::from(AreaAppids::from(entries))
    }
}

impl Deref for AreaAppids {
    type Target = [(u32, u32)];
    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}
