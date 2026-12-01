use std::collections::HashMap;
use std::ops::Range;
use std::path::Path;

use super::mmap::MappedFile;

pub(crate) type ResourceKey = (u32, u8);

struct Resource {
    name: String,
    bytes: Range<usize>,
}

pub(crate) struct Resources {
    archive: MappedFile,
    entries: HashMap<ResourceKey, Resource>,
    cache: Vec<ResourceKey>,
}

impl Resources {
    pub(crate) fn memory_stats(&self) -> serde_json::Value {
        use crate::engine::memory::{map_bytes, vec_bytes};
        serde_json::json!({"entries": self.entries.len(), "mapped_bytes": self.archive.as_slice().len(),
            "index_bytes": map_bytes(&self.entries) + vec_bytes(&self.cache)
                + self.entries.values().map(|r| r.name.capacity()).sum::<usize>()})
    }

    pub(crate) fn open(path: &Path, dmb: &[u8], large: bool) -> Result<Self, String> {
        let archive =
            MappedFile::open(path).map_err(|err| format!("reading {}: {err}", path.display()))?;
        let data = archive.as_slice();
        let mut entries = HashMap::new();
        let mut offset = 0;
        while offset < data.len() {
            let header = data
                .get(offset..offset + 5)
                .ok_or("short RSC entry header")?;
            let size = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
            let start = offset + 5;
            let entry = data.get(start..start + size).ok_or("short RSC entry")?;
            offset = start + size;
            if header[4] == 0 {
                continue;
            }
            if header[4] != 1 || entry.len() < 17 {
                return Err("invalid RSC entry".into());
            }
            let key = (
                u32::from_le_bytes(entry[1..5].try_into().unwrap()),
                entry[0],
            );
            let data_len = u32::from_le_bytes(entry[13..17].try_into().unwrap()) as usize;
            let name_end = entry[17..]
                .iter()
                .position(|&b| b == 0)
                .ok_or("unterminated RSC filename")?;
            let data_start = 18 + name_end;
            if data_start + data_len > entry.len() {
                return Err("short RSC resource data".into());
            }
            entries.insert(
                key,
                Resource {
                    name: String::from_utf8_lossy(&entry[17..17 + name_end]).into_owned(),
                    bytes: start + data_start..start + data_start + data_len,
                },
            );
        }

        // The DMB ends with the cache-file table: an ID-width count, then a u32
        // resource id and a kind byte per file. Scan back from EOF for counts whose
        // table fits exactly, and prefer the one whose keys are all in the archive.
        let id_size = if large { 4 } else { 2 };
        let max_count = (dmb.len().saturating_sub(id_size) / 5).min(if large { u32::MAX as usize } else { 0xFFFF });
        let mut complete = None;
        let mut empty = false;
        let mut partial = Vec::new();
        for count in 0..=max_count {
            let start = dmb.len() - (count * 5 + id_size);
            let mut raw = [0; 4];
            raw[..id_size].copy_from_slice(&dmb[start..start + id_size]);
            if u32::from_le_bytes(raw) as usize != count {
                continue;
            }
            if count == 0 {
                empty = true;
                continue;
            }
            let candidate: Vec<_> = dmb[start + id_size..]
                .chunks_exact(5)
                .map(|entry| (u32::from_le_bytes(entry[..4].try_into().unwrap()), entry[4]))
                .collect();
            if candidate.iter().all(|key| entries.contains_key(key)) {
                if complete.replace(candidate).is_some() {
                    return Err("ambiguous DMB resource cache table".into());
                }
            } else {
                partial.push(candidate);
            }
        }
        // DD accepts an empty table, and keeps loading when files are missing: they
        // are reported and resolve to no resource.
        let cache = match (complete, empty, partial.len()) {
            (Some(cache), _, _) => cache,
            (None, true, _) => Vec::new(),
            (None, false, 1) => {
                let cache = partial.pop().unwrap();
                let found = cache.iter().filter(|key| entries.contains_key(key)).count();
                eprintln!(
                    "Missing or invalid {} file ({}/{} resource files found)",
                    path.display(),
                    found,
                    cache.len()
                );
                cache
            }
            _ => return Err("could not match DMB resource cache table to RSC".into()),
        };
        Ok(Self {
            archive,
            entries,
            cache,
        })
    }

    pub(crate) fn get(&self, id: u32) -> Option<&[u8]> {
        let key = self.cache.get(id as usize)?;
        self.archive.as_slice().get(self.entries.get(key)?.bytes.clone())
    }

    pub(crate) fn name(&self, id: u32) -> Option<&str> {
        let key = self.cache.get(id as usize)?;
        Some(&self.entries.get(key)?.name)
    }

    /// Translate a DMB cache ordinal into the CRC id used by the desktop
    /// resource list. The wire appearance record needs the latter.
    pub(crate) fn cache_key(&self, id: u32) -> Option<ResourceKey> {
        self.cache.get(id as usize).copied()
    }

    /// DMB cache order. The desktop manifest and appearance icon ordinals use
    /// this order, not the physical `.rsc` archive order.
    pub(crate) fn cache_entries(&self) -> &[ResourceKey] {
        &self.cache
    }
}
