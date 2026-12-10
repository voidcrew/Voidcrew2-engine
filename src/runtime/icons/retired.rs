//! Raw pixel handles can outlive their /icon wrapper, including in a lent text
//! reference. Keep their slot and full icon metadata. Only closed wrappers
//! nominate pixels, and only an exclusively owned allocation is packed.
use super::{Icon, Pixel};
use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::rc::{Rc, Weak};
use std::time::Instant;

#[derive(Clone)]
enum Slot {
    Decoded(Rc<Icon>),
    Packed(Rc<Packed>),
    Resource(u32),
    Deleted,
}

struct Packed {
    shape: Rc<Icon>,
    lengths: Box<[usize]>,
    bytes: Box<[u8]>,
    // replace_pixels can copy a packed slot. The first read decodes once and
    // both handles see the same immutable backing until either is changed.
    decoded: RefCell<Weak<Icon>>,
}

impl Packed {
    fn restore(&self) -> Rc<Icon> {
        if let Some(icon) = self.decoded.borrow().upgrade() { return icon; }
        let mut icon = (*self.shape).clone();
        let mut decoder = ZlibDecoder::new(&*self.bytes);
        for (tile, &len) in icon.states.iter_mut().flat_map(|s| &mut s.tiles).zip(&self.lengths) {
            tile.resize(len, [0; 4]);
            decoder.read_exact(tile.as_flattened_mut()).expect("invalid internally packed icon");
        }
        let icon = Rc::new(icon);
        *self.decoded.borrow_mut() = Rc::downgrade(&icon);
        icon
    }
}

#[derive(Default)]
pub(crate) struct PixelSlots {
    slots: Vec<Slot>,
    // These are stable slot numbers. A read or replacement cancels retirement.
    // De-duplicate so a heavily aliased icon cannot monopolize an unload.
    pending: VecDeque<u32>,
    retired: HashMap<u32, bool>,
    packed: u64,
    restored: u64,
}

impl PixelSlots {
    pub(crate) fn len(&self) -> usize { self.slots.len() }
    pub(super) fn push(&mut self, icon: Rc<Icon>) { self.slots.push(Slot::Decoded(icon)); }

    pub(super) fn delete(&mut self, id: u32) -> bool {
        let Some(slot) = self.slots.get_mut(id as usize) else { return false };
        if matches!(slot, Slot::Deleted) {
            return false;
        }
        *slot = Slot::Deleted;
        self.retired.remove(&id);
        true
    }

    pub(super) fn resource(&self, id: u32) -> Option<u32> {
        match self.slots.get(id as usize)? {
            Slot::Resource(resource) => Some(*resource),
            _ => None,
        }
    }

    pub(super) fn get(&mut self, id: u32) -> Option<Rc<Icon>> {
        self.get_mut(id).map(|icon| Rc::clone(icon))
    }

    pub(super) fn get_mut(&mut self, id: u32) -> Option<&mut Rc<Icon>> {
        if !self.retired.is_empty() && let Some(ready) = self.retired.get_mut(&id) { *ready = false; }
        let slot = self.slots.get_mut(id as usize)?;
        if let Slot::Packed(packed) = slot {
            *slot = Slot::Decoded(packed.restore());
            self.restored += 1;
        }
        let Slot::Decoded(icon) = slot else { return None };
        Some(icon)
    }

    pub(super) fn replace(&mut self, target: u32, source: u32, checkpoint: Option<usize>) {
        let Some(value) = self.slots.get(source as usize).cloned() else { return };
        let Some(slot) = self.slots.get_mut(target as usize) else { return };
        *slot = value;
        if let Some(ready) = self.retired.get_mut(&target) { *ready = false; }
        if let Some(start) = checkpoint && (target as usize) < start && start <= self.len() {
            // Only intrinsics' unexposed fresh results can be discarded here.
            self.slots.truncate(start);
        }
    }

    pub(super) fn retire(&mut self, id: u32) {
        let Some(slot) = self.slots.get_mut(id as usize) else { return };
        let Slot::Decoded(icon) = slot else { return };
        if let Some(super::IconSource::Resource(resource)) = icon.original {
            // The archive (including dynamic resources) is immutable. A lent raw
            // handle can reload exactly this icon, even after the LRU evicts it.
            *slot = Slot::Resource(resource);
        } else if Rc::strong_count(icon) == 1 && self.retired.insert(id, true).is_none() {
            self.pending.push_back(id);
        }
    }

    pub(super) fn decoded(&self) -> impl Iterator<Item=&Rc<Icon>> {
        self.slots.iter().filter_map(|s| if let Slot::Decoded(i) = s { Some(i) } else { None })
    }

    pub(crate) fn memory_stats(&self) -> serde_json::Value {
        let mut seen = HashSet::new();
        let mut bytes = 0usize;
        let mut count = 0usize;
        for slot in &self.slots {
            if let Slot::Packed(packed) = slot {
                count += 1;
                if seen.insert(Rc::as_ptr(packed)) { bytes += packed.bytes.len(); }
            }
        }
        serde_json::json!({"resource_slots": self.slots.iter().filter(|s| matches!(s, Slot::Resource(_))).count(),
            "packed_slots": count, "packed_pixel_bytes": bytes,
            "pending": self.retired.values().filter(|v| **v).count(), "pack_operations": self.packed, "restores": self.restored})
    }

    pub(crate) fn pending_retirements(&self) -> usize { self.pending.len() }

    /// A slot can be read or replaced while this pass is suspended. Check the
    /// current slot and its retirement flag together before packing it.
    pub(crate) fn pack_retired(&mut self, remaining: &mut usize, deadline: Instant) -> [usize; 3] {
        let (mut input, mut saved, mut packed) = (0, 0, 0);
        while *remaining > 0 && Instant::now() < deadline {
            let Some(id) = self.pending.pop_front() else { *remaining = 0; break };
            *remaining -= 1;
            if self.retired.remove(&id) != Some(true) { continue; }
            let Some(Slot::Decoded(icon)) = self.slots.get_mut(id as usize) else { continue };
            if Rc::strong_count(icon) != 1 { continue; }
            // Compression is indivisible. Bound the input and its descriptor
            // walk, including icons with many empty states or empty frames.
            if icon.states.len() > 64 || icon.states.iter().map(|s| s.tiles.len()).sum::<usize>() > 64 { continue; }
            let tiles = || icon.states.iter().flat_map(|s| &s.tiles);
            let size = tiles().map(|v| v.len() * size_of::<Pixel>()).sum::<usize>();
            if !(1024..=32 << 10).contains(&size) { continue; }
            input += size;
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
            let mut lengths = Vec::new();
            for tile in tiles() {
                encoder.write_all(tile.as_flattened()).expect("writing pixels into memory");
                lengths.push(tile.len());
            }
            let bytes = encoder.finish().expect("finishing in-memory pixel stream");
            let cost = bytes.len() + size_of_val(lengths.as_slice()) + size_of::<Packed>();
            if cost > size - size / 4 { continue; }
            for tile in Rc::make_mut(icon).states.iter_mut().flat_map(|s| &mut s.tiles) {
                *tile = Vec::new();
            }
            let cold = Packed { shape: Rc::clone(icon), lengths: lengths.into_boxed_slice(),
                bytes: bytes.into_boxed_slice(), decoded: Default::default() };
            self.slots[id as usize] = Slot::Packed(Rc::new(cold));
            saved += size - cost;
            packed += 1;
        }
        self.packed += packed as u64;
        [packed, input, saved]
    }
}
