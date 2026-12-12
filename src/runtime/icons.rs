use super::state::{Frame, Val, Vm};
use crate::format::resources::Resources;
use std::borrow::Cow;
use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{Cursor, Write};
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use flate2::Compression;
use flate2::write::ZlibEncoder;

mod recolor;
mod retired;
use recolor::{Change, Recolored};
use retired::PixelSlots;

pub(crate) const PIXELS: u8 = 0xFE;
const DYNAMIC_RESOURCE: u32 = 1 << 31;
const DIRECTIONS: [i32; 8] = [2, 1, 4, 8, 6, 10, 5, 9];
type Pixel = [u8; 4];

/// BYOND's savefile serialisation of the canonical empty `/icon()` (a 32x32
/// one-colour DMI). `icon2base64()` depends on the `filedata(...)` wrapper and
/// on the exact base64 payload length, so use dd.exe's own bytes here.
const EMPTY_ICON_BASE64: &str = "\
iVBORw0KGgoAAAANSUhEUgAAACAAAAAgAQMAAABJtOi3AAAAA1BMVEUAAACnej3aAAAAAXRSTlMA\n\
QObYZgAAAEl6VFh0RGVzY3JpcHRpb24AAHicU1ZwcnX39FNw8fXkKkstKs7Mz1OwVTDRM+DiLM9M\n\
KckAcoyNuDgzUjPTM0ogHGUFVz8XsAYA8dsPbUt93jsAAAAMSURBVAiZY2AY3AAAAKAAAeUbT64A\n\
AAAASUVORK5CYII=\n";

fn base64_decode(s: &str) -> Vec<u8> {
    fn nibble(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::new();
    let mut acc = 0u32;
    let mut bits = 0u32;
    for c in s.bytes().filter(|c| !c.is_ascii_whitespace()) {
        if c == b'=' {
            break;
        }
        let Some(value) = nibble(c) else {
            continue;
        };
        acc = acc << 6 | value as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out
}

fn zlib_bytes(data: &[u8], best: bool, byond_header: Option<[u8; 2]>) -> Vec<u8> {
    let mut encoder = ZlibEncoder::new(Vec::new(), if best { Compression::best() } else { Compression::default() });
    let _ = encoder.write_all(data);
    let mut out = encoder.finish().unwrap_or_default();
    if let Some(header) = byond_header
        && out.len() >= 2
    {
        out[0] = header[0];
        out[1] = header[1];
    }
    out
}

fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 12);
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc = crc32fast::Hasher::new();
    crc.update(kind);
    crc.update(data);
    out.extend_from_slice(&crc.finalize().to_be_bytes());
    out
}

#[derive(Clone, PartialEq)]
pub(crate) struct Icon {
    // fcopy of an untouched icon returns the source PNG, including ancillary chunks.
    original: Option<IconSource>,
    // Width()/Height() stay zero for a newly constructed /icon, even after
    // Insert supplies an atlas used by GetPixel, Blend and file export.
    reports_zero_size: bool,
    width: usize,
    height: usize,
    states: Vec<State>,
    /// Name of the DMI state this icon was selected from. The visible DMI uses
    /// an unnamed state, but dd.exe's internal DDMI reference keeps the source
    /// state name.
    ref_state: Option<String>,
}

#[derive(Clone, PartialEq)]
enum IconSource {
    Resource(u32),
    File(Rc<[u8]>),
}

#[derive(Clone, PartialEq)]
struct State {
    name: String,
    moving: bool,
    directions: usize,
    frames: usize,
    tiles: Vec<Vec<Pixel>>,
    /// Per-frame `delay` values as written in the DMI (only meaningful with
    /// more than one frame).
    delay: Option<String>,
    /// Other per-state DMI keys (`loop`, `rewind`, `hotspot`, ...) kept verbatim
    /// so an exported icon describes the same animation.
    extra: Vec<(String, String)>,
}

impl State {
    fn new(name: String) -> Self {
        Self {
            name,
            moving: false,
            directions: 1,
            frames: 1,
            tiles: Vec::new(),
            delay: None,
            extra: Vec::new(),
        }
    }

    fn direction(&self, dir: i32) -> Option<usize> {
        if dir == 0 || self.directions == 1 {
            Some(0)
        } else {
            DIRECTIONS
                .iter()
                .take(self.directions)
                .position(|&value| value == dir)
        }
    }

    fn tile(&self, dir: i32, frame: usize) -> Option<&[Pixel]> {
        let direction = self.direction(dir)?;
        let index = (frame.max(1) - 1)
            .checked_mul(self.directions)?
            .checked_add(direction)?;
        self.tiles.get(index).map(Vec::as_slice)
    }
}

impl Icon {
    fn empty() -> Self {
        Self { width: 0, height: 0, states: Vec::new(), reports_zero_size: true, original: None, ref_state: None }
    }

    fn edit(icon: &mut Rc<Self>) -> &mut Self {
        let icon = Rc::make_mut(icon);
        icon.original = None;
        icon
    }

    /// A valid DMI PNG for a decoded icon. Empty icons use dd.exe's canonical
    /// bytes (see `EMPTY_ICON_BASE64`); other icons get a palette PNG plus the
    /// DMI description block that BYOND's savefile serialiser expects.
    fn dmi_png(&self) -> Option<Vec<u8>> {
        if self.width == 0 || self.height == 0 {
            return None;
        }
        let mut meta = format!(
            "# BEGIN DMI\nversion = 4.0\n\twidth = {}\n\theight = {}\n",
            self.width, self.height
        );
        for state in &self.states {
            meta.push_str(&format!(
                "state = \"{}\"\n\tdirs = {}\n\tframes = {}\n",
                state.name, state.directions, state.frames
            ));
            if state.frames > 1
                && let Some(delay) = &state.delay
            {
                meta.push_str(&format!("\tdelay = {delay}\n"));
            }
            if state.moving {
                meta.push_str("\tmovement = 1\n");
            }
            for (key, value) in &state.extra {
                meta.push_str(&format!("\t{key} = {value}\n"));
            }
        }
        meta.push_str("# END DMI\n");

        // Every state's frames and directions go into one atlas, in DMI order
        // (state by state, frame-major, then direction), on the smallest square
        // grid of tiles that holds them all.
        let tiles: Vec<&[Pixel]> = self
            .states
            .iter()
            .flat_map(|state| state.tiles.iter().map(Vec::as_slice))
            .collect();
        let count = tiles.len().max(1);
        let columns = (1..=count).find(|c| c * c >= count).unwrap_or(1);
        let rows = count.div_ceil(columns);
        let (sheet_width, sheet_height) = (columns * self.width, rows * self.height);
        let mut sheet: Vec<Pixel> = vec![[0; 4]; sheet_width * sheet_height];
        for (index, tile) in tiles.iter().enumerate() {
            let corner = index / columns * self.height * sheet_width + index % columns * self.width;
            for (y, row) in tile.chunks(self.width).take(self.height).enumerate() {
                let start = corner + y * sheet_width;
                sheet[start..start + row.len()].copy_from_slice(row);
            }
        }

        let mut palette: Vec<Pixel> = Vec::new();
        let mut lookup: HashMap<Pixel, u8> = HashMap::new();
        let mut indices = Vec::with_capacity(sheet_width * sheet_height);
        let mut truecolor = false;
        // Most pixels repeat the one before them.
        let mut last: Option<(Pixel, u8)> = None;
        for &px in &sheet {
            let i = match last {
                Some((previous, i)) if previous == px => i,
                _ => match lookup.get(&px) {
                    Some(&i) => i,
                    None => {
                        if palette.len() == 256 {
                            truecolor = true;
                            break;
                        }
                        palette.push(px);
                        let i = (palette.len() - 1) as u8;
                        lookup.insert(px, i);
                        i
                    }
                },
            };
            last = Some((px, i));
            indices.push(i);
        }

        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&(sheet_width as u32).to_be_bytes());
        ihdr.extend_from_slice(&(sheet_height as u32).to_be_bytes());
        let mut raw = Vec::new();
        let mut chunks: Vec<(&[u8; 4], Vec<u8>)> = Vec::new();
        if truecolor {
            // More than 256 distinct colours do not fit a palette: write RGBA.
            ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
            raw.reserve_exact(sheet_height * (sheet_width * size_of::<Pixel>() + 1));
            for row in sheet.chunks(sheet_width) {
                raw.push(0);
                raw.extend_from_slice(row.as_flattened());
            }
        } else {
            let depth: u8 = match palette.len() {
                0..=2 => 1,
                3..=4 => 2,
                5..=16 => 4,
                _ => 8,
            };
            ihdr.extend_from_slice(&[depth, 3, 0, 0, 0]);
            for row in indices.chunks(sheet_width) {
                raw.push(0);
                let mut byte = 0u8;
                let mut bits = 0u8;
                for &i in row {
                    byte |= i << (8 - depth - bits);
                    bits += depth;
                    if bits == 8 {
                        raw.push(byte);
                        byte = 0;
                        bits = 0;
                    }
                }
                if bits != 0 {
                    raw.push(byte);
                }
            }
            let plte: Vec<u8> = palette.iter().flat_map(|p| [p[0], p[1], p[2]]).collect();
            let alphas: Vec<u8> = palette.iter().map(|p| p[3]).collect();
            chunks.push((b"PLTE", plte));
            chunks.push((b"tRNS", alphas));
        }
        let compressed_meta = zlib_bytes(meta.as_bytes(), true, Some([0x78, 0x9c]));
        let mut ztxt = b"Description\0\0".to_vec();
        ztxt.extend_from_slice(&compressed_meta);
        chunks.push((b"zTXt", ztxt));
        // dd.exe's image stream declares a 256-byte window (`08 99`). Our
        // encoder uses a 32K window, so that header is only truthful when the
        // input is short enough that no match can reach further back; larger
        // images keep the encoder's own header so strict inflaters accept them.
        let header = (raw.len() <= 256).then_some([0x08, 0x99]);
        chunks.push((b"IDAT", zlib_bytes(&raw, false, header)));
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        out.extend_from_slice(&png_chunk(b"IHDR", &ihdr));
        for (kind, data) in &chunks {
            out.extend_from_slice(&png_chunk(kind, data));
        }
        out.extend_from_slice(&png_chunk(b"IEND", &[]));
        Some(out)
    }

    /// The bytes fcopy()/fcopy_rsc() see for a decoded icon. Zero-sized
    /// `/icon()` values use dd.exe's canonical 182-byte DMI; other icons are
    /// serialised as a palette DMI with BYOND's zlib header.
    fn file_bytes(&self) -> Vec<u8> {
        if self.width == 0 || self.height == 0 {
            return base64_decode(EMPTY_ICON_BASE64);
        }
        self.dmi_png().unwrap_or_default()
    }

    /// The short DDMI operation string dd.exe stores for `fcopy_rsc(icon)`.
    /// Its bytes are not the DMI: `length()` and `md5()` report this reference,
    /// while `fcopy()` writes `file_bytes()`. The forms here are the ones dd.exe
    /// produces for a zero-sized icon and for one decoded icon state; richer
    /// operation pipelines need their own captured evidence.
    fn ref_bytes(&self) -> Vec<u8> {
        let mut payload = Vec::new();
        if self.width == 0 || self.height == 0 {
            payload.extend_from_slice(&[0x01, 0xff, 0xff, 0x00, 0x00, 0x01]);
        } else {
            payload.extend_from_slice(&[0x01, 0x00, 0x00, 0x00, 0x00, 0x08, 0x05]);
            let name = self.ref_state.as_deref()
                .or_else(|| self.states.first().map(|state| state.name.as_str()))
                .unwrap_or_default();
            payload.extend_from_slice(name.as_bytes());
            payload.extend_from_slice(&[0x00, 0x40, 0xff, 0xff, 0xff]);
        }
        let mut out = b"DDMI".to_vec();
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&payload);
        out
    }
}

struct CachedIcon {
    icon: Rc<Icon>,
    bytes: usize,
    previous: Option<u32>,
    next: Option<u32>,
}

// A mutation sweeps just one bucket of weak selection hints. Live keys in
// the same bucket must still share their decoded buffers on the next lookup.
const PIXEL_CACHE_SLOTS: usize = 2048;

/// Icon allocations whose exported resource is remembered (`pixel_resource`).
/// One body is drawn from a handful of recoloured icon files in turn.
const LAST_PIXELS: usize = 16;

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
struct ResourceSelection {
    resource: u32,
    state_string: u32,
    moving: Option<bool>,
    dir: i32,
    frame: usize,
}

impl ResourceSelection {
    fn bucket(self) -> usize {
        let mut hash = DefaultHasher::new();
        self.hash(&mut hash);
        hash.finish() as usize % PIXEL_CACHE_SLOTS
    }
}

pub(crate) struct DecodedIcons {
    entries: HashMap<u32, CachedIcon>,
    bytes: usize,
    limit: usize,
    oldest: Option<u32>,
    newest: Option<u32>,
    live_bases: HashMap<u32, Weak<Icon>>,
    insertions: usize,
    selections: Vec<Vec<(ResourceSelection, Weak<Icon>)>>,
    selection_hits: u64,
    recolored: Recolored,
}

impl Default for DecodedIcons {
    fn default() -> Self {
        let mib = std::env::var("RUSTYOND_ICON_CACHE_MIB")
            .map(|value| value.parse::<usize>().expect("RUSTYOND_ICON_CACHE_MIB must be a nonnegative integer"))
            .unwrap_or(64);
        Self::with_limit(mib.checked_mul(1024 * 1024).expect("RUSTYOND_ICON_CACHE_MIB is too large"))
    }
}

impl DecodedIcons {
    fn with_limit(limit: usize) -> Self {
        Self { entries: HashMap::new(), bytes: 0, limit, oldest: None, newest: None,
            live_bases: HashMap::new(), insertions: 0, selections: Vec::new(), selection_hits: 0,
            recolored: Recolored::from_env() }
    }

    pub(crate) fn memory_stats(&self) -> (usize, usize, usize, usize) {
        (self.entries.len(), self.bytes, self.limit, self.live_bases.len())
    }

    fn values(&self) -> impl Iterator<Item = &Rc<Icon>> {
        self.entries.values().map(|entry| &entry.icon).chain(self.recolored.values())
    }

    fn selection(&mut self, key: ResourceSelection) -> Option<Rc<Icon>> {
        let (_, pixels) = self.selections.get(key.bucket())?.iter()
            .find(|(saved, _)| *saved == key)?;
        let pixels = pixels.upgrade()?;
        self.selection_hits += 1;
        Some(pixels)
    }

    fn remember_selection(&mut self, key: ResourceSelection, pixels: &Rc<Icon>) {
        if self.selections.is_empty() {
            self.selections.resize_with(PIXEL_CACHE_SLOTS, Vec::new);
        }
        let bucket = &mut self.selections[key.bucket()];
        bucket.retain(|(saved, weak)| *saved != key && weak.strong_count() != 0);
        bucket.push((key, Rc::downgrade(pixels)));
    }

    fn get(&mut self, id: u32) -> Option<Rc<Icon>> {
        let Some(entry) = self.entries.get(&id) else {
            let icon = self.live_bases.get(&id).and_then(Weak::upgrade);
            if let Some(icon) = &icon {
                // A live icon may still own this base after LRU eviction. Reuse
                // it rather than decoding another copy of the same pixels.
                self.insert(id, Rc::clone(icon));
            } else {
                self.live_bases.remove(&id);
            }
            return icon;
        };
        let icon = Rc::clone(&entry.icon);
        let (previous, next) = (entry.previous, entry.next);
        if self.newest != Some(id) {
            self.unlink(previous, next);
            if let Some(newest) = self.newest {
                self.entries.get_mut(&newest).unwrap().next = Some(id);
            } else {
                self.oldest = Some(id);
            }
            let entry = self.entries.get_mut(&id).unwrap();
            entry.previous = self.newest;
            entry.next = None;
            self.newest = Some(id);
        }
        Some(icon)
    }

    fn unlink(&mut self, previous: Option<u32>, next: Option<u32>) {
        if let Some(previous) = previous {
            self.entries.get_mut(&previous).unwrap().next = next;
        } else {
            self.oldest = next;
        }
        if let Some(next) = next {
            self.entries.get_mut(&next).unwrap().previous = previous;
        } else {
            self.newest = previous;
        }
    }

    fn remove(&mut self, id: u32) {
        if let Some(entry) = self.entries.remove(&id) {
            if Rc::strong_count(&entry.icon) == 1 {
                self.live_bases.remove(&id);
            }
            self.unlink(entry.previous, entry.next);
            self.bytes -= entry.bytes;
        }
    }

    fn insert(&mut self, id: u32, icon: Rc<Icon>) {
        self.remove(id);
        self.insertions += 1;
        if self.insertions == 256 {
            self.live_bases.retain(|_, icon| icon.strong_count() > 0);
            if self.live_bases.capacity() > self.live_bases.len().saturating_mul(4).max(64) {
                self.live_bases.shrink_to(self.live_bases.len().saturating_mul(2));
            }
            self.insertions = 0;
        }
        self.live_bases.insert(id, Rc::downgrade(&icon));
        let bytes = decoded_storage_bytes(&icon);
        if bytes > self.limit || self.limit == 0 {
            return;
        }
        while self.bytes > self.limit - bytes {
            self.remove(self.oldest.expect("nonempty decoded-icon LRU"));
        }
        self.entries.insert(id, CachedIcon { icon, bytes, previous: self.newest, next: None });
        if let Some(newest) = self.newest {
            self.entries.get_mut(&newest).unwrap().next = Some(id);
        } else {
            self.oldest = Some(id);
        }
        self.newest = Some(id);
        self.bytes += bytes;
        if self.entries.capacity() > self.entries.len().saturating_mul(4).max(64) {
            self.entries.shrink_to(self.entries.len().saturating_mul(2));
        }
    }
}

fn decoded_storage_bytes(icon: &Icon) -> usize {
    size_of::<Icon>() + size_of::<CachedIcon>() + 2 * size_of::<usize>()
        + icon.ref_state.as_ref().map_or(0, String::capacity)
        + icon.states.capacity() * size_of::<State>()
        + icon.states.iter().map(|state| {
            state.name.capacity() + state.delay.as_ref().map_or(0, String::capacity)
                + state.extra.capacity() * size_of::<(String, String)>()
                + state.extra.iter().map(|(key, value)| key.capacity() + value.capacity()).sum::<usize>()
                + state.tiles.capacity() * size_of::<Vec<Pixel>>()
                + state.tiles.iter().map(|tile| tile.capacity() * size_of::<Pixel>()).sum::<usize>()
        }).sum::<usize>()
}

pub(crate) struct IconStore<'a> {
    pub(crate) archive: PathBuf,
    pub(crate) dmb: &'a [u8],
    pub(crate) large: bool,
    pub(crate) resources: OnceCell<Result<Resources, String>>,
    /// Run-time cache files. The bytes are shared with the server's resource
    /// list once a client is sent one, so each is held once.
    pub(crate) dynamic: RefCell<Vec<(String, Arc<[u8]>)>>,
    /// fcopy_rsc(icon) makes a resource whose visible bytes are the icon's DMI,
    /// but whose length()/md5() are the short internal icon reference. Keep
    /// that distinction here without changing the cache entries themselves.
    pub(crate) resource_meta: RefCell<HashMap<u32, (usize, Vec<u8>)>>,
    pub(crate) icons: RefCell<PixelSlots>,
    /// Decoded base icons for immutable DMB resources, keyed by resource id.
    /// `icon()` still returns an independent icon value: callers share this Rc
    /// only until a mutation, which uses `Rc::make_mut`. A changed file becomes
    /// a different resource id, so there is no stale-content path.
    pub(crate) decoded: RefCell<DecodedIcons>,
    /// Run-time icons appearances use, and what the clients know of them.
    pub(crate) appearance: RefCell<AppearanceIcons>,
}

/// One immutable wire resource can represent several decoded icons whose
/// savefile metadata differs. Only structurally equal allocations can share.
struct ExportedResource {
    id: u32,
    pixels: smallvec::SmallVec<[Weak<Icon>; 1]>,
}

impl ExportedResource {
    fn share_pixels(&mut self, pixels: &mut Rc<Icon>) -> bool {
        let mut equal = None;
        self.pixels.retain(|weak| {
            let Some(saved) = weak.upgrade() else { return false };
            if equal.is_none() && (Rc::ptr_eq(pixels, &saved) || **pixels == *saved) {
                equal = Some(saved);
            }
            true
        });
        if let Some(saved) = equal {
            if Rc::ptr_eq(pixels, &saved) {
                return false;
            }
            *pixels = saved;
            return true;
        }
        self.pixels.push(Rc::downgrade(pixels));
        false
    }
}

/// An `/icon` an appearance uses becomes a cache entry, one per distinct icon;
/// the server declares each to the clients before an appearance names it.
#[derive(Default)]
pub(crate) struct AppearanceIcons {
    /// Repeated appearance updates often use the same immutable pixel allocation.
    /// A weak reference releases its pixels and cannot alias a recycled address.
    last_pixels: std::collections::VecDeque<(Weak<Icon>, Val)>,
    private_slots_retired: u64,
    pixel_encodes: u64,
    reused_file_encodes: u64,
    shared_exports: u64,
    /// Cache entries made for appearances, by the CRC of their bytes.
    by_crc: HashMap<u32, Vec<ExportedResource>>,
    /// Dynamic cache entries an appearance uses that no client list has yet.
    pending: Vec<u32>,
    /// Dynamic cache entry -> its ordinal in the clients' resource list.
    ordinals: HashMap<u32, u32>,
    /// A reconstructed wire scene can read a dynamic DMI by the ordinal in
    /// its appearance, including icons declared before the scene existed.
    ordinal_resources: HashMap<u32, u32>,
    /// How many times a record was built naming a run-time icon that had no
    /// ordinal yet (`note_missed_ordinal`).
    missed: u64,
}

impl IconStore<'_> {
    /// Encode one immutable top-down frame using the same resource representation
    /// as assigning a decoded, unnamed icon to an appearance.
    pub(crate) fn encode_frame(width: usize, height: usize, pixels: Vec<[u8; 4]>) -> (Vec<u8>, Vec<u8>) {
        debug_assert_eq!(pixels.len(), width * height);
        let mut frame = State::new(String::new());
        frame.tiles.push(pixels);
        let icon = Icon { width, height, reports_zero_size: false, states: vec![frame], original: None, ref_state: None };
        (icon.file_bytes(), icon.ref_bytes())
    }

    fn replace_pixels(&self, target: u32, source: u32, temporary_start: Option<usize>) {
        let mut icons = self.icons.borrow_mut();
        let before = icons.len();
        icons.replace(target, source, temporary_start);
        if icons.len() < before {
            self.appearance.borrow_mut().private_slots_retired += (before - icons.len()) as u64;
        }
    }

    fn get_pixels(&self, id: u32) -> Option<Rc<Icon>> {
        let mut slots = self.icons.borrow_mut();
        if let Some(resource) = slots.resource(id) {
            return self.decode_resource(resource).ok().flatten();
        }
        slots.get(id)
    }

    fn decode_resource(&self, id: u32) -> Result<Option<Rc<Icon>>, String> {
        if let Some(icon) = self.decoded.borrow_mut().get(id) { return Ok(Some(icon)); }
        let Some(bytes) = self.resource(id) else { return Ok(None) };
        let mut icon = Icon::decode(&bytes)?;
        icon.original = Some(IconSource::Resource(id));
        let icon = Rc::new(icon);
        self.decoded.borrow_mut().insert(id, Rc::clone(&icon));
        Ok(Some(icon))
    }

    pub(crate) fn retained_bytes(&self) -> (usize, usize, usize) {
        let icons = self.icons.borrow();
        let cached = self.decoded.borrow();
        let mut seen = std::collections::HashSet::new();
        let decoded = icons.decoded().chain(cached.values())
            .filter(|icon| seen.insert(Rc::as_ptr(icon)))
            .flat_map(|icon| &icon.states).flat_map(|state| &state.tiles)
            .map(|tile| tile.capacity() * size_of::<Pixel>()).sum();
        let resources = self.dynamic.borrow().iter().map(|(_, bytes)| bytes.len()).sum();
        (icons.len(), decoded, resources)
    }

    pub(crate) fn pixel_activity(&self) -> serde_json::Value {
        let appearances = self.appearance.borrow();
        serde_json::json!({
            "private_slots_retired": appearances.private_slots_retired,
            "resource_selection_hits": self.decoded.borrow().selection_hits,
            "recolor_hits": self.decoded.borrow().recolored.hits,
            "pixel_encodes": appearances.pixel_encodes,
            "reused_file_encodes": appearances.reused_file_encodes,
            "shared_exports": appearances.shared_exports,
        })
    }

    pub(crate) fn resources(&self) -> Result<&Resources, String> {
        self.resources
            .get_or_init(|| Resources::open(&self.archive, self.dmb, self.large))
            .as_ref()
            .map_err(Clone::clone)
    }

    pub(crate) fn resource(&self, id: u32) -> Option<Cow<'_, [u8]>> {
        if id & DYNAMIC_RESOURCE != 0 {
            let dynamic = self.dynamic.borrow();
            return dynamic
                .get((id & !DYNAMIC_RESOURCE) as usize)
                .map(|(_, data)| Cow::Owned(data.to_vec()));
        }
        self.resources().ok()?.get(id).map(Cow::Borrowed)
    }

    /// A run-time cache file's bytes, shared rather than copied.
    pub(crate) fn dynamic_bytes(&self, id: u32) -> Option<Arc<[u8]>> {
        if id & DYNAMIC_RESOURCE == 0 {
            return None;
        }
        self.dynamic.borrow().get((id & !DYNAMIC_RESOURCE) as usize).map(|(_, data)| Arc::clone(data))
    }

    pub(crate) fn resource_name(&self, id: u32) -> Option<String> {
        if id & DYNAMIC_RESOURCE != 0 {
            return self
                .dynamic
                .borrow()
                .get((id & !DYNAMIC_RESOURCE) as usize)
                .map(|(name, _)| name.clone());
        }
        self.resources().ok()?.name(id).map(str::to_owned)
    }

    /// File copies reuse a resource-table identity, including compiled entries.
    pub(crate) fn cache_file_resource(&self, name: String, data: Vec<u8>) -> Val {
        let kind = crate::net::messages::file_name_type(&name);
        let key = (crate::net::resource::res_id(&data), kind);
        self.cache_keyed_file(name, key, data)
    }

    pub(crate) fn cache_keyed_file(&self, name: String, key: (u32, u8),
                                   data: impl AsRef<[u8]> + Into<Arc<[u8]>>) -> Val {
        if let Ok(resources) = self.resources()
            && let Some((id, _)) = resources.cache_entries().iter().enumerate()
                .find(|(id, entry)| **entry == key && resources.get(*id as u32) == Some(data.as_ref()))
        {
            return Val { tag: 0x0c, data: id as u32 };
        }
        if let Some((id, _)) = self.dynamic.borrow().iter().enumerate().find(|(_, (old_name, bytes))| {
            crate::net::messages::file_name_type(old_name) == key.1 && bytes.as_ref() == data.as_ref()
        }) {
            return Val { tag: 0x0c, data: id as u32 | DYNAMIC_RESOURCE };
        }
        self.cache_resource(name, data)
    }

    pub(crate) fn cache_resource(&self, name: String, data: impl Into<Arc<[u8]>>) -> Val {
        let mut resources = self.dynamic.borrow_mut();
        let data_id = resources.len() as u32 | DYNAMIC_RESOURCE;
        resources.push((name, data.into()));
        Val {
            tag: 0x0c,
            data: data_id,
        }
    }

    fn pixel_resource(&self, pixels: &mut Rc<Icon>) -> Val {
        if let Some((_, value)) = self.appearance.borrow().last_pixels.iter()
            .find(|(previous, _)| previous.as_ptr() == Rc::as_ptr(pixels))
        {
            return *value;
        }
        let given = Rc::downgrade(pixels);
        let old_len = self.dynamic.borrow().len();
        let value = self.intern_appearance_resource(pixels.file_bytes(), pixels.ref_bytes(), Some(pixels));
        let mut appearances = self.appearance.borrow_mut();
        appearances.pixel_encodes += 1;
        if self.dynamic.borrow().len() == old_len {
            appearances.reused_file_encodes += 1;
        }
        // An equal icon exported before may have taken the place of this one.
        // Either allocation is the same resource from here on.
        for pixels in [given, Rc::downgrade(pixels)] {
            if appearances.last_pixels.len() == LAST_PIXELS {
                appearances.last_pixels.pop_front();
            }
            appearances.last_pixels.push_back((pixels, value));
        }
        value
    }

    /// The cache entry for an icon's DMI bytes, made once per distinct icon
    /// (byondcore IconMath::SaveIcon reuses an existing entry for the same icon).
    pub(crate) fn appearance_resource(&self, bytes: Vec<u8>, reference: Vec<u8>) -> Val {
        self.intern_appearance_resource(bytes, reference, None)
    }

    fn intern_appearance_resource(
        &self,
        bytes: Vec<u8>,
        reference: Vec<u8>,
        pixels: Option<&mut Rc<Icon>>,
    ) -> Val {
        let crc = crate::net::resource::res_id(&bytes);
        let mut appearances = self.appearance.borrow_mut();
        let exports = appearances.by_crc.entry(crc).or_default();
        let known = exports.iter().position(|export| {
            self.dynamic_bytes(export.id).is_some_and(|data| *data == bytes[..])
        });
        let export = match known {
            Some(index) => &mut exports[index],
            None => {
                let resource = self.cache_resource(String::new(), bytes);
                self.set_resource_meta(resource.data, reference.len(), reference);
                exports.push(ExportedResource { id: resource.data, pixels: Default::default() });
                exports.last_mut().unwrap()
            }
        };
        let id = export.id;
        if pixels.is_some_and(|p| export.share_pixels(p)) {
            appearances.shared_exports += 1;
        }
        Val { tag: 0x0c, data: id }
    }

    /// Note that an appearance uses dynamic cache entry `id`, so the clients
    /// must get it before that appearance.
    pub(crate) fn want_on_client(&self, id: u32) {
        if id & DYNAMIC_RESOURCE == 0 {
            return;
        }
        let mut icons = self.appearance.borrow_mut();
        if !icons.ordinals.contains_key(&id) && !icons.pending.contains(&id) {
            icons.pending.push(id);
        }
    }

    /// The dynamic cache entries waiting for a client ordinal, with their bytes.
    pub(crate) fn take_client_pending(&self) -> Vec<(u32, Arc<[u8]>)> {
        let pending = std::mem::take(&mut self.appearance.borrow_mut().pending);
        pending.into_iter()
            .filter_map(|id| Some((id, self.dynamic_bytes(id)?)))
            .collect()
    }

    pub(crate) fn set_client_ordinal(&self, id: u32, ordinal: u32) {
        let mut appearance = self.appearance.borrow_mut();
        appearance.ordinals.insert(id, ordinal);
        appearance.ordinal_resources.insert(ordinal, id);
    }

    pub(crate) fn client_icon_bytes(&self, ordinal: u32) -> Option<Arc<[u8]>> {
        self.dynamic_bytes(*self.appearance.borrow().ordinal_resources.get(&ordinal)?)
    }

    /// The clients' resource-list ordinal of dynamic cache entry `id`. One
    /// without an ordinal is queued for the clients and counted as missed:
    /// the record being built names no icon, so it must not be kept.
    pub(crate) fn client_ordinal(&self, id: u32) -> Option<u32> {
        let ordinal = self.appearance.borrow().ordinals.get(&id).copied();
        if ordinal.is_none() && self.dynamic_bytes(id).is_some() {
            self.want_on_client(id);
            self.appearance.borrow_mut().missed += 1;
        }
        ordinal
    }

    /// The running count of `client_ordinal` misses. A builder compares it
    /// before and after a record to learn whether the record lacks an icon
    /// that the next `Server::declare_vm_resources` will number.
    pub(crate) fn missed_ordinals(&self) -> u64 {
        self.appearance.borrow().missed
    }

    pub(crate) fn set_resource_meta(&self, id: u32, len: usize, hash: Vec<u8>) {
        // The cache entry keeps the icon's visible DMI bytes. Only DM's
        // length()/md5() view of the resource uses the short DDMI reference.
        self.resource_meta.borrow_mut().insert(id, (len, hash));
    }

    pub(crate) fn resource_len(&self, id: u32) -> Option<usize> {
        self.resource_meta.borrow().get(&id).map(|(len, _)| *len)
    }

    /// Icons hash their logical DDMI reference. Ordinary resources hash the file bytes.
    pub(crate) fn digest_resource(&self, id: u32, digest: fn(&[u8]) -> String) -> Option<String> {
        if let Some((_, reference)) = self.resource_meta.borrow().get(&id) {
            return Some(digest(reference));
        }
        if id & DYNAMIC_RESOURCE != 0 {
            return self.dynamic_bytes(id).map(|bytes| digest(&bytes));
        }
        self.resources().ok()?.get(id).map(digest)
    }

    pub(crate) fn dynamic_meta(&self, id: u32) -> Option<(String, Arc<[u8]>, Option<Vec<u8>>)> {
        if id & DYNAMIC_RESOURCE == 0 {
            return None;
        }
        let dynamic = self.dynamic.borrow();
        let (name, bytes) = dynamic.get((id & !DYNAMIC_RESOURCE) as usize)?;
        let reference = self.resource_meta.borrow().get(&id).map(|(_, r)| r.clone());
        Some((name.clone(), Arc::clone(bytes), reference))
    }

    pub(crate) fn import_dynamic_resource(&self, name: String, bytes: Vec<u8>, reference: Option<Vec<u8>>) -> Val {
        let val = if name.is_empty() {
            let ref_bytes = reference.unwrap_or_default();
            self.appearance_resource(bytes, ref_bytes)
        } else {
            let v = self.cache_file_resource(name, bytes);
            if let Some(ref_bytes) = reference {
                self.set_resource_meta(v.data, ref_bytes.len(), ref_bytes);
            }
            v
        };
        self.want_on_client(val.data);
        val
    }

    pub(crate) fn export_pixels(&self, slot_id: u32) -> Option<(Option<u32>, Option<Vec<u8>>, bool, Option<String>)> {
        if let Some(res) = self.icons.borrow().resource(slot_id) {
            return Some((Some(res), None, false, None));
        }
        let icon = self.get_pixels(slot_id)?;
        if let Some(IconSource::Resource(res)) = icon.original
            && !icon.reports_zero_size
            && icon.ref_state.is_none()
        {
            return Some((Some(res), None, false, None));
        }
        let bytes = if icon.width == 0 || icon.height == 0 {
            Vec::new()
        } else {
            icon.file_bytes()
        };
        Some((None, Some(bytes), icon.reports_zero_size, icon.ref_state.clone()))
    }

    pub(crate) fn import_pixels(
        &self,
        res: Option<u32>,
        bytes: Option<&[u8]>,
        reports_zero_size: bool,
        ref_state: Option<String>,
    ) -> Result<Val, String> {
        let icon = if let Some(res_id) = res {
            self.decode_resource(res_id)?
                .ok_or_else(|| format!("cannot decode icon resource {res_id}"))?
        } else {
            let raw = bytes.unwrap_or(&[]);
            let mut decoded = if raw.is_empty() {
                Icon::empty()
            } else {
                Icon::decode(raw)?
            };
            decoded.reports_zero_size = reports_zero_size;
            decoded.ref_state = ref_state;
            Rc::new(decoded)
        };
        let mut icons = self.icons.borrow_mut();
        let id = icons.len() as u32;
        icons.push(icon);
        Ok(Val { tag: PIXELS, data: id })
    }
}

fn dmi_states(metadata: &str) -> Result<(usize, usize, Vec<State>), String> {
    let (mut width, mut height) = (32, 32);
    let mut states: Vec<State> = Vec::new();
    for line in metadata.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        let number = || {
            value
                .parse::<usize>()
                .map_err(|_| format!("invalid DMI value {value:?}"))
        };
        // The engine applies width, height, dirs and frames only when the
        // value is above 0; 0, a negative or an unreadable value leaves the
        // default (32 for the size, 1 for a state's dirs and frames), and
        // the state is kept (byondcore FUN_100a59c0).
        let positive = || value.parse::<i64>().ok().filter(|&n| n > 0).map(|n| n as usize);
        match key.trim() {
            "width" => width = positive().unwrap_or(width),
            "height" => height = positive().unwrap_or(height),
            "state" => {
                let name = value
                    .strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                    .ok_or("invalid DMI state name")?;
                states.push(State::new(name.to_owned()));
            }
            "dirs" => {
                let state = states.last_mut().ok_or("DMI dirs without state")?;
                state.directions = positive().unwrap_or(state.directions);
            }
            "frames" => {
                let state = states.last_mut().ok_or("DMI frames without state")?;
                state.frames = positive().unwrap_or(state.frames);
            }
            "movement" => {
                states
                    .last_mut()
                    .ok_or("DMI movement without state")?
                    .moving = number()? != 0
            }
            "delay" => {
                if let Some(state) = states.last_mut() {
                    state.delay = Some(value.to_owned());
                }
            }
            "version" => {}
            other => {
                if let Some(state) = states.last_mut() {
                    state.extra.push((other.to_owned(), value.to_owned()));
                }
            }
        }
    }
    Ok((width, height, states))
}

impl Icon {
    fn atlas_layout(info: &png::Info<'_>) -> Result<(usize, usize, Vec<State>), String> {
        for chunk in &info.compressed_latin1_text {
            if chunk.keyword == "Description" {
                let text = chunk.get_text().map_err(|e| format!("DMI metadata: {e}"))?;
                if text.starts_with("# BEGIN DMI") { return dmi_states(&text); }
            }
        }
        Ok((info.width as usize, info.height as usize, vec![State::new(String::new())]))
    }

    /// Frame size for spatial visibility, independent of the number of
    /// directions and animation frames packed into the PNG atlas.
    pub(crate) fn frame_dimensions(bytes: &[u8]) -> Option<[u32; 2]> {
        let reader = png::Decoder::new(Cursor::new(bytes)).read_info().ok()?;
        let (width, height, _) = Self::atlas_layout(reader.info()).ok()?;
        Some([u32::try_from(width).ok()?, u32::try_from(height).ok()?])
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, String> {
        let mut decoder = png::Decoder::new(Cursor::new(bytes));
        decoder.set_transformations(png::Transformations::normalize_to_color8());
        let mut reader = decoder.read_info().map_err(|e| format!("icon PNG: {e}"))?;
        let mut output = vec![0; reader.output_buffer_size()];
        let info = reader
            .next_frame(&mut output)
            .map_err(|e| format!("icon PNG: {e}"))?;
        let (sheet_width, sheet_height) = (info.width as usize, info.height as usize);
        let (width, height, mut states) = Self::atlas_layout(reader.info())?;
        if width == 0 || height == 0 || sheet_width % width != 0 || sheet_height % height != 0 {
            return Err("DMI dimensions do not divide the atlas".into());
        }
        let columns = sheet_width / width;
        let channels = info.color_type.samples();
        let mut tile = 0;
        for state in &mut states {
            if !matches!(state.directions, 1 | 4 | 8) || state.frames == 0 {
                return Err("invalid DMI direction or frame count".into());
            }
            let count = state
                .frames
                .checked_mul(state.directions)
                .ok_or("DMI size overflow")?;
            for _ in 0..count {
                if tile / columns >= sheet_height / height {
                    return Err("DMI state falls outside the atlas".into());
                }
                let (x, y) = (tile % columns * width, tile / columns * height);
                let mut pixels = Vec::with_capacity(width * height);
                for row in y..y + height {
                    let start = row * info.line_size + x * channels;
                    let row = &output[start..start + width * channels];
                    if channels == 4 {
                        pixels.extend_from_slice(row.as_chunks::<4>().0);
                        continue;
                    }
                    for pixel in row.chunks_exact(channels) {
                        pixels.push(match pixel {
                            [r, g, b] => [*r, *g, *b, 255],
                            [gray, a] => [*gray, *gray, *gray, *a],
                            [gray] => [*gray, *gray, *gray, 255],
                            _ => return Err("unsupported PNG pixel layout".into()),
                        });
                    }
                }
                state.tiles.push(pixels);
                tile += 1;
            }
        }
        Ok(Self {
            width,
            height,
            reports_zero_size: false,
            states,
            original: None,
            ref_state: None,
        })
    }

    /// An unmodified south-facing frame for offline map previews, in PNG row order.
    pub(crate) fn still_frame(&self, name: &str) -> Option<(usize, usize, &[[u8; 4]])> {
        let state = self.states.iter().find(|s| !s.moving && s.name == name)?;
        Some((self.width, self.height, state.tile(2, 1)?))
    }

    /// `icon(file, state, dir, frame, moving)`: the first state named `name` of
    /// each movement flag, or of the flag `moving` gives (which is then cleared).
    /// The kept states lose their name, so a later Blend pairs "" with ""
    /// (byondcore extractIcon).
    fn select(self: &Rc<Self>, name: &str, moving: Option<bool>, dir: i32, frame: usize) -> Result<Rc<Self>, String> {
        // dd.exe does not runtime when `icon(file, state)` names a state the DMI
        // does not contain: it leaves the icon as the whole file. TG relies on
        // this for mask states that only exist in some icon revisions.
        if !self.states.iter().any(|state| state.name == name) {
            return Ok(Rc::clone(self));
        }
        let flags: &[bool] = match moving {
            Some(moving) => if moving { &[true] } else { &[false] },
            None => &[false, true],
        };
        let mut kept: Vec<&State> = self.states.iter()
            .filter(|state| state.name == name && flags.contains(&state.moving))
            .collect();
        let mut seen = Vec::new();
        kept.retain(|state| if seen.contains(&state.moving) { false } else { seen.push(state.moving); true });
        let mut states = Vec::new();
        for original in kept {
            // A state without that direction or frame is dropped.
            let dir_index = DIRECTIONS.iter().position(|&value| value == dir);
            if (dir != 0 && dir_index.is_none_or(|index| index >= original.directions))
                || (frame != 0 && frame > original.frames)
            {
                continue;
            }
            let mut state = self.select_state(original, dir, frame)?;
            state.moving = moving.is_none() && original.moving;
            states.push(state);
        }
        Ok(Rc::new(Self {
            width: self.width,
            height: self.height,
            reports_zero_size: self.reports_zero_size,
            states,
            original: None,
            ref_state: Some(name.to_owned()),
        }))
    }

    fn select_state(&self, original: &State, dir: i32, frame: usize) -> Result<State, String> {
        let mut state = State::new(String::new());
        state.frames = if frame == 0 { original.frames } else { 1 };
        state.directions = if dir == 0 { original.directions } else { 1 };
        if state.frames > 1 {
            state.delay = original.delay.clone();
            state.extra = original.extra.clone();
        }
        let direction = original.direction(dir).ok_or("invalid icon direction")?;
        for f in 0..state.frames {
            for d in 0..state.directions {
                let index = (frame.max(1) - 1 + f) * original.directions + direction + d;
                state.tiles.push(
                    original
                        .tiles
                        .get(index)
                        .ok_or("invalid icon frame")?
                        .clone(),
                );
            }
        }
        Ok(state)
    }
}


/// The engine's alpha table: `a * b / 255`, rounded half up (byondcore
/// InitAlphaTable). Every icon-with-icon blend scales channels through it.
fn alpha_mul(a: u8, b: u8) -> u8 {
    ((f32::from(b) * (f32::from(a) / 255.0) + 0.5) as u32).min(255) as u8
}

/// The per-pixel operation of an icon-with-icon `Blend`. DM's `ICON_AND` is the
/// same operation as `ICON_ADD` (byondcore: one function serves both).
#[derive(Clone, Copy, PartialEq)]
enum IconOp {
    Add,
    Subtract,
    Multiply,
    Or,
    Overlay,
    Underlay,
}

impl IconOp {
    /// DM's `ICON_*` function number. Anything else leaves the icon unchanged.
    fn from_function(function: u8) -> Option<Self> {
        Some(match function {
            0 | 4 => Self::Add,
            1 => Self::Subtract,
            2 => Self::Multiply,
            3 => Self::Overlay,
            5 => Self::Or,
            6 => Self::Underlay,
            _ => return None,
        })
    }

    /// Blending with a colour `c` (byondcore addIconCol, subIconCol,
    /// multIconCol, orIconCol, overlayIconCol, underlayIconCol). Add, subtract
    /// and multiply change every pixel's colour and scale its alpha by the
    /// colour's, and a fully transparent colour clears the icon; the other three
    /// treat the colour as a solid icon of that colour.
    fn apply_color(self, s: &mut Pixel, c: Pixel) {
        match self {
            Self::Add | Self::Subtract | Self::Multiply => {
                if c[3] == 0 {
                    *s = [0, 0, 0, 0];
                    return;
                }
                for i in 0..3 {
                    s[i] = match self {
                        Self::Add => s[i].saturating_add(c[i]),
                        Self::Subtract => s[i].saturating_sub(c[i]),
                        _ => alpha_mul(s[i], c[i]),
                    };
                }
                s[3] = alpha_mul(c[3], s[3]);
            }
            _ => self.apply(s, c),
        }
    }

    /// `s` is the blended icon's pixel, `m` the other icon's.
    fn apply(self, s: &mut Pixel, m: Pixel) {
        let add = |a: u8, b: u8| a.saturating_add(b);
        let inverse = |a: u8, b: u8| 255 - alpha_mul(255 - a, 255 - b);
        match self {
            Self::Add | Self::Subtract | Self::Multiply => {
                // Transparent pixels stay; where the other icon is
                // transparent the result is its (transparent) pixel.
                if s[3] == 0 {
                    return;
                }
                if m[3] == 0 {
                    *s = m;
                    return;
                }
                for i in 0..3 {
                    s[i] = match self {
                        Self::Add => add(s[i], m[i]),
                        Self::Subtract => s[i].saturating_sub(m[i]),
                        _ => alpha_mul(s[i], m[i]),
                    };
                }
                s[3] = alpha_mul(s[3], m[3]);
            }
            Self::Or => {
                if m[3] == 0 {
                    return;
                }
                if s[3] == 0 {
                    *s = m;
                    return;
                }
                for i in 0..3 {
                    s[i] = add(s[i], m[i]);
                }
                s[3] = inverse(s[3], m[3]);
            }
            Self::Overlay => {
                if m[3] == 0 {
                    return;
                }
                if s[3] == 0 || m[3] == 255 {
                    *s = m;
                    return;
                }
                let a = m[3];
                for i in 0..3 {
                    s[i] = add(alpha_mul(255 - a, s[i]), alpha_mul(a, m[i]));
                }
                s[3] = inverse(a, s[3]);
            }
            Self::Underlay => {
                if s[3] == 0 {
                    *s = m;
                    return;
                }
                if m[3] == 0 || s[3] == 255 {
                    return;
                }
                let a = s[3];
                for i in 0..3 {
                    s[i] = add(alpha_mul(a, s[i]), alpha_mul(255 - a, m[i]));
                }
                s[3] = inverse(a, m[3]);
            }
        }
    }
}

/// The other icon's state a blended state pairs with: the last state scanned
/// decides. A state with the same movement flag and name ends the scan; one with
/// the same flag but another name clears the choice (remembering it when it is
/// unnamed); one with the other flag becomes the choice. With no choice left the
/// last unnamed same-flag state is used, else the first state (byondcore
/// FUN_10095880).
fn paired_state<'s>(states: &'s [State], state: &State) -> Option<&'s State> {
    let mut chosen = None;
    let mut unnamed = None;
    for other in states {
        chosen = Some(other);
        if other.moving == state.moving {
            if other.name == state.name {
                break;
            }
            chosen = None;
            if other.name.is_empty() {
                unnamed = Some(other);
            }
        }
    }
    chosen.or(unnamed).or_else(|| states.first())
}

/// Give `state` at least `dirs` directions and `frames` frames. New directions
/// copy each frame's first direction; new frames repeat the existing ones in
/// order (byondcore FUN_10095880).
fn grow_state(state: &mut State, dirs: usize, frames: usize) {
    let (old_dirs, old_frames) = (state.directions, state.frames);
    let (dirs, frames) = (dirs.max(old_dirs), frames.max(old_frames));
    if old_dirs == 0 || old_frames == 0
        || (dirs, frames) == (old_dirs, old_frames) || state.tiles.len() < old_dirs * old_frames
    {
        return;
    }
    let mut tiles = Vec::with_capacity(dirs * frames);
    for frame in 0..frames {
        let from = frame % old_frames;
        for dir in 0..dirs {
            let dir = if dir < old_dirs { dir } else { 0 };
            tiles.push(state.tiles[from * old_dirs + dir].clone());
        }
    }
    if frames > old_frames {
        let delays: Vec<String> = state.delay.as_deref()
            .map(|delay| delay.split(',').map(str::to_owned).collect())
            .unwrap_or_default();
        state.delay = (!delays.is_empty()).then(|| {
            (0..frames).map(|f| delays[f % delays.len()].as_str()).collect::<Vec<_>>().join(",")
        });
    }
    state.tiles = tiles;
    state.directions = dirs;
    state.frames = frames;
}

/// `base.Blend(other, function, x, y)` with an icon operand. Each state of
/// `base` pairs with one state of `other` (`paired_state`) and is first grown to
/// that state's directions and frames. Frame f takes the other state's frame
/// f mod its frame count, direction d its direction d (its first one when it
/// has fewer). The other icon's lower-left pixel lands at 0-based column `x`,
/// row `y` from the bottom; it is clipped, never scaled, and pixels outside it
/// are untouched (byondcore FUN_10095880). `op` None blends nothing.
fn blend_icons(base: &mut Icon, other: &Icon, op: Option<IconOp>, x: i64, y: i64) {
    if other.states.is_empty() {
        return;
    }
    let (width, height) = (base.width, base.height);
    for state in &mut base.states {
        let Some(mask) = paired_state(&other.states, state) else { continue };
        if state.directions < mask.directions || state.frames < mask.frames {
            grow_state(state, mask.directions, mask.frames);
        }
        let Some(op) = op else { continue };
        for frame in 0..state.frames {
            let mask_frame = frame % mask.frames.max(1);
            for dir in 0..state.directions {
                let mask_dir = if dir < mask.directions { dir } else { 0 };
                let Some(overlay) = mask.tiles.get(mask_frame * mask.directions + mask_dir) else {
                    continue;
                };
                let Some(pixels) = state.tiles.get_mut(frame * state.directions + dir) else {
                    continue;
                };
                for sy in 0..other.height {
                    let dy = y + sy as i64;
                    if !(0..height as i64).contains(&dy) {
                        continue;
                    }
                    for sx in 0..other.width {
                        let dx = x + sx as i64;
                        if !(0..width as i64).contains(&dx) {
                            continue;
                        }
                        let m = overlay[(other.height - sy - 1) * other.width + sx];
                        op.apply(&mut pixels[(height - dy as usize - 1) * width + dx as usize], m);
                    }
                }
            }
        }
    }
}

/// The parameters of `image()` and `new /image()`, in order.
const IMAGE_ARGS: [&str; 7] = ["icon", "loc", "icon_state", "layer", "dir", "pixel_x", "pixel_y"];
const IMAGE_DIR_ARG: usize = 4;

impl Vm<'_> {
    pub(crate) fn is_icon(&self, value: Val) -> bool {
        match value.tag {
            PIXELS => true,
            0x0c => self.icon_store.resource(value.data)
                .is_some_and(|bytes| bytes.starts_with(b"\x89PNG\r\n\x1a\n")),
            0x29 => self.heap().class_of(value.data)
                .and_then(|class| self.class_paths.get(class as usize))
                .is_some_and(|path| path == "/icon"),
            _ => false,
        }
    }

    /// The DMI bytes represented by a native icon value or an `/icon` datum.
    /// fcopy() and fcopy_rsc() both use these bytes; isfile() on the icon itself
    /// stays false, matching dd.exe.
    pub(crate) fn icon_file_bytes(&self, value: Val) -> Option<Vec<u8>> {
        match value.tag {
            PIXELS => self.icon_store.get_pixels(value.data).and_then(|icon| match &icon.original {
                Some(IconSource::Resource(id)) => self.icon_store.resource(*id).map(Cow::into_owned),
                Some(IconSource::File(bytes)) => Some(bytes.to_vec()),
                None => Some(icon.file_bytes()),
            }),
            0x29 => {
                let inner = self.heap().get(value.data, self.icon_field);
                if let Some(inner) = inner.filter(|inner| inner.tag == PIXELS) {
                    return self.icon_file_bytes(inner);
                }
                self.zero_sized_icon(value).then(|| base64_decode(EMPTY_ICON_BASE64))
            }
            _ => None,
        }
    }

    /// The short DDMI reference dd.exe returns from `fcopy_rsc(icon)`.
    pub(crate) fn icon_ref_bytes(&self, value: Val) -> Option<Vec<u8>> {
        match value.tag {
            PIXELS => self.icon_store.get_pixels(value.data)
                .map(|icon| icon.ref_bytes()),
            0x29 => {
                let inner = self.heap().get(value.data, self.icon_field);
                if let Some(inner) = inner.filter(|inner| inner.tag == PIXELS) {
                    return self.icon_ref_bytes(inner);
                }
                self.zero_sized_icon(value).then(|| {
                    let icon = Icon::empty();
                    icon.ref_bytes()
                })
            }
            _ => None,
        }
    }

    /// Whether this icon has an empty pixel atlas. This changes after Insert,
    /// even for an icon that still reports zero from Width() and Height().
    pub(crate) fn zero_sized_icon(&self, value: Val) -> bool {
        if value.tag == PIXELS {
            return self.icon_store.get_pixels(value.data)
                .is_some_and(|icon| icon.width == 0 && icon.height == 0);
        }
        self.empty_icon_object(value)
    }

    fn empty_icon_object(&self, value: Val) -> bool {
        if value.tag != 0x29 {
            return false;
        }
        let has_pixels = self.heap().get(value.data, self.icon_field)
            .is_some_and(|inner| inner.tag == PIXELS);
        if has_pixels {
            return false;
        }
        self.heap().class_of(value.data)
            .and_then(|class| self.class_paths.get(class as usize))
            .is_some_and(|path| path == "/icon")
    }

    /// The arguments of `image()` / `new /image()` by `IMAGE_ARGS` slot. A text
    /// second argument is the icon_state (loc omitted).
    fn image_args(
        &self,
        f: &Frame,
        argv: &[Val],
        arglist: Val,
        extra_named: &[(String, Val)],
    ) -> Result<[Option<Val>; 7], String> {
        const NAMES: [&str; 7] = IMAGE_ARGS;
        // An arglist's keyed items are named arguments; the rest are positional.
        let list_store = f.lists();
        let named: Vec<(Val, Val)> = if arglist.tag == 0x28 { list_store.values_of(arglist.data) } else { Vec::new() };
        let argv: Vec<Val> = if arglist.tag == 0x28 {
            list_store.items(arglist.data).into_iter()
                .filter(|item| list_store.get(arglist.data, *item).is_none())
                .collect()
        } else {
            argv.to_vec()
        };
        let mut positional = [None; NAMES.len()];
        for (slot, value) in positional.iter_mut().zip(argv.iter().copied()) {
            *slot = Some(value);
        }
        let mut values = [None; NAMES.len()];
        let omitted_loc = positional[1].is_some_and(|value| value.tag == 0x06);
        for (index, value) in positional.into_iter().enumerate() {
            let slot = index + usize::from(index > 0 && omitted_loc);
            if let Some(target) = values.get_mut(slot) {
                *target = value;
            }
        }
        let named = named.into_iter().map(|(key, value)| (self.render_val(&key), value))
            .chain(extra_named.iter().cloned());
        for (name, value) in named {
            let slot = NAMES
                .iter()
                .position(|&param| param == name)
                .ok_or_else(|| format!("bad arg name '{name}'"))?;
            values[slot] = Some(value);
        }
        values[0] = values[0].map(|icon| self.appearance_icon(icon));
        Ok(values)
    }

    /// `image(source, ...)` with an atom, image, mutable appearance or appearance as
    /// the source: the image takes its whole appearance, then the explicit
    /// icon_state, layer, dir and pixel arguments (dd.exe, the DM reference).
    fn image_take_source(&self, f: &Frame, image: u32, values: &[Option<Val>; 7]) {
        if let Some(source) = values[0] {
            let is_source = source.tag == super::appearance::APPEARANCE
                || (source.tag == 0x29 && self.has_appearance_var(f, source));
            if is_source {
                self.image_from_appearance(f, image, source);
                let explicit: Vec<(u32, Val)> = IMAGE_ARGS.iter().enumerate().skip(2)
                    .filter_map(|(index, name)| Some((self.alloc_name(*name), values[index]?)))
                    .collect();
                for (id, value) in explicit {
                    f.heap().set(image, id, value);
                }
            }
        }
        // A resource-backed icon source is itself a visible appearance: dd.exe's
        // maybe_Appearance__InternFromId sets Appearance+0x48 to 4 when it turns
        // a cache item into an appearance. A mutable appearance built from an
        // icon keeps that bit; one built with no source still has none, so
        // source-less overlays stay equal to source-less mutable appearances.
        if values[0].is_some_and(|source| matches!(source.tag, 0x0c | 0x27 | PIXELS)) {
            self.world.dir_set.set_visible(image);
            // dd.exe: `image(icon(...))` built from a runtime `/icon` inherits a
            // blank appearance's null `mouse_drop_pointer` (matching `new /mutable_appearance(icon)`),
            // whereas `image('file.dmi')` keeps `/image`'s default `MOUSE_ACTIVE_POINTER` (1).
            if values[0].is_some_and(|s| s.tag == PIXELS || (s.tag == 0x0c && s.data & DYNAMIC_RESOURCE != 0)) {
                f.heap().set(image, self.alloc_name("mouse_drop_pointer"), Val::null());
            }
        }
        // An explicit dir sets both bits, even when there was no appearance
        // source. A dir of 0 clears them (maybe_GetObjItile).
        if let Some(dir) = values[IMAGE_DIR_ARG] {
            self.world.dir_set.set_explicit_dir(image, dir.as_f32() != 0.0);
        }
    }

    /// `new /image(icon, loc, icon_state, layer, dir)` with no `New` of its own (or
    /// `..()` from one): the supplied arguments, positional or named, on the image
    /// just created. Unsupplied ones keep the class defaults (dd.exe,
    /// tests/probes_diff/imagevars and overlays).
    pub(crate) fn apply_image_args(
        &self,
        f: &Frame,
        image: u32,
        argv: &[Val],
        named: &[(String, Val)],
    ) -> Result<(), String> {
        if argv.is_empty() && named.is_empty() {
            return Ok(());
        }
        let values = self.image_args(f, argv, Val::null(), named)?;
        let supplied: Vec<(u32, Val)> = IMAGE_ARGS.iter().enumerate()
            .filter_map(|(index, name)| Some((self.alloc_name(*name), values[index]?)))
            .collect();
        for (id, value) in supplied {
            f.heap().set(image, id, value);
        }
        self.image_take_source(f, image, &values);
        Ok(())
    }

    pub(crate) fn new_image(&self, f: &Frame, argv: &[Val], arglist: Val) -> Result<Val, String> {
        const NAMES: [&str; 7] = IMAGE_ARGS;
        let values = self.image_args(f, argv, arglist, &[])?;
        let class_id = self
            .class_paths
            .iter()
            .position(|path| path == "/image")
            .ok_or("DMB is missing its /image class")? as u32;
        let mut fields: std::collections::HashMap<_, _> = std::collections::HashMap::new();
        fields.insert(
            self.type_field,
            Val {
                tag: 0x3f,
                data: class_id,
            },
        );
        let donor = values[0].filter(|v| v.tag == 0x29 && v.data < f.heap().arena_len());
        let defaults = [
            Val::null(),
            Val::null(),
            Val::null(),
            Val::num(-1.0),
            Val::num(2.0),
            Val::num(0.0),
            Val::num(0.0),
        ];
        for (index, name) in NAMES.iter().enumerate() {
            if let Some(id) = self
                .strings
                .iter()
                .position(|s| s == name)
                .map(|id| id as u32)
            {
                let mut supplied = values[index];
                if let Some(donor) = donor.filter(|_| index != 1) {
                    if index == 0 {
                        supplied = None;
                    }
                    let inherited = f.heap().get(donor.data, id);
                    supplied = supplied.or(inherited);
                }
                fields.insert(id, supplied.unwrap_or(defaults[index]));
            }
        }
        self.image_defaults(class_id, &mut fields);
        let fields: Vec<_> = fields.into_iter().collect();
        let id = f.heap().alloc(class_id, &fields);
        f.world.dir_set.init_image_family(id, class_id);
        self.image_take_source(f, id, &values);
        Ok(Val::object(id))
    }

    fn icon_pixels(&self, value: Val) -> Result<Rc<Icon>, String> {
        if value.tag == PIXELS {
            return self.icon_store.get_pixels(value.data)
                .ok_or_else(|| "invalid icon pixel value".into());
        }
        if value.tag == 0x29 {
            let inner = self.heap().get(value.data, self.icon_field);
            if let Some(inner) = inner.filter(|inner| inner.tag == PIXELS) {
                return self.icon_pixels(inner);
            }
            if self.zero_sized_icon(value) {
                return Ok(Rc::new(Icon::empty()));
            }
        }
        Err(format!(
            "expected an icon with pixel data (tag {:#x}, value {})",
            value.tag, value.data
        ))
    }

    fn read_icon(&self, value: Val) -> Result<Rc<Icon>, String> {
        // Compiled/dynamic resource ids are immutable byte identities. Reuse the
        // decoded base icon; the returned Rc is copy-on-write for every mutating
        // icon proc, so sharing is not visible to DM.
        if value.tag == 0x0c {
            return self.icon_store.decode_resource(value.data)?
                .ok_or_else(|| format!("cannot read icon resource {}", self.render_val(&value)));
        }
        if matches!(value.tag, 0x06 | 0x27) {
            let bytes = self
                .file_bytes(value)
                .ok_or_else(|| format!("cannot read icon resource {}", self.render_val(&value)))?;
            let mut icon = Icon::decode(&bytes)?;
            icon.original = Some(IconSource::File(bytes.into_owned().into()));
            return Ok(Rc::new(icon));
        }
        self.icon_pixels(value)
    }

    pub(crate) fn icon_new(&self, args: &[Val]) -> Result<Val, String> {
        let arg = |i| args.get(i).copied().unwrap_or_else(Val::null);
        let source = arg(0);
        let state = arg(1);
        if state.tag == 0 {
            return Ok(self.store_icon(self.read_icon(source)?));
        }
        let moving = (arg(4).tag != 0).then(|| self.truthy(&arg(4)));
        let dir = arg(2).as_f32() as i32;
        let frame = arg(3).as_f32() as usize;
        // Resource IDs and string IDs have immutable meanings. File paths and
        // mutable icon handles must read their current contents on each call.
        let key = (source.tag == 0x0c && state.tag == 0x06).then_some(ResourceSelection {
            resource: source.data, state_string: state.data, moving, dir, frame,
        });
        if let Some(key) = key
            && let Some(pixels) = self.icon_store.decoded.borrow_mut().selection(key)
        {
            return Ok(self.store_icon(pixels));
        }
        let pixels = self.read_icon(source)?.select(&self.render_val(&state), moving, dir, frame)?;
        if let Some(key) = key {
            self.icon_store.decoded.borrow_mut().remember_selection(key, &pixels);
        }
        Ok(self.store_icon(pixels))
    }

    /// A freshly constructed `/icon()` with no source is a real zero-sized icon
    /// value, not a datum-like object. The bytecode treats icon values as
    /// `PIXELS` internally; returning an object here makes Width/Scale read a
    /// null receiver.
    pub(crate) fn new_empty_icon(&self) -> Val {
        self.store_icon(Rc::new(Icon::empty()))
    }

    /// Method-call form of the icon built-ins. Some DM call sites use the
    /// dedicated opcodes (`Width`, `Scale`, ...), but a `var/icon` receiver can
    /// also compile to an ordinary proc call. A native icon value has no DMB
    /// class for that call to dispatch through, so handle it here.
    pub(crate) fn icon_method_call(
        &self,
        f: &Frame,
        target: Val,
        name: &str,
        argv: &[Val],
    ) -> Option<Result<Val, String>> {
        if target.tag != PIXELS {
            return None;
        }
        let mut args = Vec::with_capacity(argv.len() + 1);
        args.push(target);
        args.extend_from_slice(argv);
        let arg = |i| args.get(i).copied().unwrap_or_else(Val::null);
        let temporary_start = self.icon_store.icons.borrow().len();
        // Every other /icon proc changes the icon in place and returns null
        // (tests/probes_diff/iconproc T33-T35).
        let result = match name {
            "Width" => return Some(self.icon_size(target, Val::num(1.0))),
            "Height" => return Some(self.icon_size(target, Val::num(2.0))),
            "GetPixel" => return Some(self.icon_pixel(&args)),
            "IconStates" => {
                return Some(self.icon_states(target).map(|states| Val {
                    tag: 0x28,
                    data: f.push_list(states),
                }));
            }
            "Scale" => self.scale_icon(target, arg(1).as_f32() as i32, arg(2).as_f32() as i32),
            "Shift" => self.shift_icon(
                target,
                arg(1).as_f32() as i32,
                arg(2).as_f32() as i32,
                self.truthy(&arg(3)),
            ),
            "Crop" => self.crop_icon(
                target,
                [
                    arg(1).as_f32() as i32,
                    arg(2).as_f32() as i32,
                    arg(3).as_f32() as i32,
                    arg(4).as_f32() as i32,
                ],
            ),
            "Blend" => self.icon_blend(target, arg(1), arg(2), arg(3), arg(4)),
            "Flip" => self.flip_icon(target, arg(1).as_f32() as i32),
            "Turn" => self.turn_icon_mode(f, target, arg(1), self.truthy(&arg(2))),
            "SwapColor" => self.swap_icon_color(target, arg(1), arg(2)),
            "DrawBox" => self.draw_box(target, arg(1), [arg(2), arg(3), arg(4), arg(5)]),
            "SetIntensity" => self.set_intensity(target, arg(1), arg(2), arg(3)),
            "Insert" => self.insert_icon(&args),
            "MapColors" => self.map_icon_colors(&args),
            _ => return None,
        };
        Some(result.map(|changed| {
            self.icon_in_place_since(target, changed, temporary_start);
            Val::null()
        }))
    }

    fn store_icon(&self, icon: Rc<Icon>) -> Val {
        let mut icons = self.icon_store.icons.borrow_mut();
        let id = icons.len() as u32;
        icons.push(icon);
        Val {
            tag: PIXELS,
            data: id,
        }
    }

    pub(crate) fn delete_icon(&self, id: u32) -> bool {
        self.icon_store.icons.borrow_mut().delete(id)
    }

    pub(crate) fn icon_blend(
        &self,
        base: Val,
        source: Val,
        mode: Val,
        x: Val,
        y: Val,
    ) -> Result<Val, String> {
        let mode = if mode.tag == 0 { 0.0 } else { mode.as_f32() };
        if !(0.0..=6.0).contains(&mode) || mode.fract() != 0.0 {
            return Err(format!("unsupported IconBlend mode {mode}"));
        }
        if self.zero_sized_icon(base) {
            return Ok(base);
        }
        let base = self.icon_pixels(base)?;
        let op = IconOp::from_function(mode as u8);
        let change = if source.tag == 0x06 {
            // Blend accepts the same colour strings as the rest of DM: #rgb,
            // #rgba, #rrggbb, #rrggbbaa and HTML colour names.
            let text = self.string_of(source.data);
            let (rgb, alpha) =
                super::colors::parse(text.as_ref()).ok_or("invalid icon blend color")?;
            let [_, r, g, b] = rgb.to_be_bytes();
            Change::Color(op, [r, g, b, alpha.unwrap_or(255)])
        } else {
            // The opcode hands x and y over as 16-bit numbers; a missing one reads
            // as 0 (`icon.Blend(I, f)` compiles to 0x0e0, which passes 1,1).
            let (x, y) = (
                i64::from(x.as_f32() as i32 as i16) - 1,
                i64::from(y.as_f32() as i32 as i16) - 1,
            );
            Change::Icon(op, self.read_icon(source)?, x, y)
        };
        Ok(self.store_icon(self.recolor(base, change)))
    }

    fn recolor(&self, icon: Rc<Icon>, change: Change) -> Rc<Icon> {
        self.icon_store.decoded.borrow_mut().recolored.change(icon, change)
    }

    pub(crate) fn shift_icon(
        &self,
        value: Val,
        direction: i32,
        amount: i32,
        wrap: bool,
    ) -> Result<Val, String> {
        if self.zero_sized_icon(value) {
            return Ok(value);
        }
        let icon = self.icon_pixels(value)?;
        let (dx, dy, _) = super::state::dir_delta(direction);
        let dx = i64::from(dx) * i64::from(amount);
        let dy = i64::from(dy) * i64::from(amount);
        let (width, height) = (icon.width as i64, icon.height as i64);
        let shifted = transform_tiles(&icon, icon.width, icon.height, |tile, x, y| {
            let (mut sx, mut sy) = (x as i64 - dx, y as i64 + dy);
            if wrap {
                sx = sx.rem_euclid(width);
                sy = sy.rem_euclid(height);
            }
            sample(tile, sx, sy, width, height)
        })?;
        Ok(self.store_icon(Rc::new(shifted)))
    }

    pub(crate) fn scale_icon(&self, value: Val, width: i32, height: i32) -> Result<Val, String> {
        if self.zero_sized_icon(value) {
            return Ok(value);
        }
        if width <= 0 || height <= 0 || width > 4096 || height > 4096 {
            return Err("bad icon operation".into());
        }
        let icon = self.icon_pixels(value)?;
        let scaled = Self::scale_pixels(&icon, width as usize, height as usize)?;
        Ok(self.store_icon(Rc::new(scaled)))
    }

    fn scale_pixels(icon: &Icon, width: usize, height: usize) -> Result<Icon, String> {
        transform_tiles(icon, width, height, |tile, x, y| {
            let mut rgb = [0u128; 3];
            let mut alpha = 0u128;
            let mut color_weight = 0u128;
            let mut total_weight = 0u128;
            for (sy, wy) in scale_samples(y, icon.height, height) {
                for (sx, wx) in scale_samples(x, icon.width, width) {
                    let weight = wx as u128 * wy as u128;
                    let pixel = tile[sy * icon.width + sx];
                    if pixel[3] != 0 {
                        for i in 0..3 {
                            rgb[i] += u128::from(pixel[i]) * weight;
                        }
                        color_weight += weight;
                    }
                    alpha += u128::from(pixel[3]) * weight;
                    total_weight += weight;
                }
            }
            let [r, g, b] = rgb.map(|channel| (channel / color_weight.max(1)) as u8);
            [r, g, b, (alpha / total_weight) as u8]
        })
    }

    pub(crate) fn insert_icon(&self, args: &[Val]) -> Result<Val, String> {
        let arg = |i| args.get(i).copied().unwrap_or_else(Val::null);
        let base = arg(0);
        let new_icon = arg(1);
        let name = if arg(2).tag == 0 {
            String::new()
        } else {
            self.render_val(&arg(2))
        };
        let dir = arg(3).as_f32() as i32;
        let frame = (arg(4).as_f32() as usize).max(1);
        let moving = self.truthy(&arg(5));
        // An empty source atlas has no pixels to copy.
        // A zero-sized source that still has state metadata records the requested
        // name on the destination without changing its pixels.
        if self.zero_sized_icon(new_icon) {
            if self.read_icon(new_icon)?.states.is_empty() {
                return Ok(base);
            }
            let mut pixels = self.icon_pixels(base)?;
            let icon = Icon::edit(&mut pixels);
            if !icon.states.iter().any(|state| state.name == name && state.moving == moving) {
                let mut state = State::new(name);
                state.moving = moving;
                icon.states.push(state);
            }
            return Ok(self.store_icon(pixels));
        }
        let source = self.read_icon(new_icon)?;
        let incoming = source.states.first().ok_or("bad icon operation")?;
        let tile = incoming.tiles.first().ok_or("bad icon operation")?;
        let mut result = self.icon_pixels(base)?;
        if (result.width, result.height) != (source.width, source.height) {
            result = Rc::new(Self::scale_pixels(&result, source.width, source.height)?);
        }
        let icon = Icon::edit(&mut result);
        let index = match icon
            .states
            .iter()
            .position(|state| state.name == name && state.moving == moving)
        {
            Some(index) => index,
            None if dir == 0 && arg(4).as_f32() == 0.0 && arg(6).as_f32() == 0.0 => {
                // Inserting a complete state retains its animation and directional frames.
                let mut state = incoming.clone();
                state.name = name;
                state.moving = moving;
                icon.states.push(state);
                return Ok(self.store_icon(result));
            }
            None => {
                let mut state = State::new(name);
                state.moving = moving;
                icon.states.push(state);
                icon.states.len() - 1
            }
        };
        let state = &mut icon.states[index];
        // Invalid direction values are "unspecified", like 0.
        let direction = if dir == 0 {
            0
        } else {
            DIRECTIONS
                .iter()
                .position(|&value| value == dir)
                .unwrap_or(0)
        };
        let directions = state.directions.max(if direction >= 4 {
            8
        } else if direction > 0 {
            4
        } else {
            1
        });
        let frames = state.frames.max(frame);
        let pixel_count = icon.width * icon.height;
        if frames
            .checked_mul(directions)
            .and_then(|count| count.checked_mul(pixel_count))
            .is_none_or(|pixels| pixels > 64 * 1024 * 1024)
        {
            return Err("bad icon operation".into());
        }
        if directions != state.directions {
            let mut tiles = vec![Vec::new(); frames * directions];
            for (index, existing) in state.tiles.drain(..).enumerate() {
                tiles[index / state.directions * directions + index % state.directions] = existing;
            }
            state.tiles = tiles;
        }
        state.tiles.resize_with(frames * directions, Vec::new);
        state.tiles[(frame - 1) * directions + direction].clone_from(tile);
        for pixels in &mut state.tiles {
            pixels.resize(pixel_count, [0; 4]);
        }
        state.frames = frames;
        state.directions = directions;
        Ok(self.store_icon(result))
    }

    pub(crate) fn map_icon_colors(&self, args: &[Val]) -> Result<Val, String> {
        let (&base, values) = args.split_first().ok_or("bad icon operation")?;
        if self.zero_sized_icon(base) {
            return Ok(base);
        }
        let mut matrix = [[0.0f32; 4]; 5];
        matrix[3][3] = 1.0;
        match values.len() {
            4 | 5 => {
                for (index, value) in values.iter().enumerate() {
                    if value.tag == 0x06 {
                        let (color, alpha) =
                            super::colors::parse(self.string_of(value.data).as_ref())
                                .ok_or("bad icon operation")?;
                        let row = if values.len() == 4 && index == 3 {
                            4
                        } else {
                            index
                        };
                        let [_, r, g, b] = color.to_be_bytes();
                        for (channel, component) in [r, g, b].into_iter().enumerate() {
                            matrix[row][channel] = f32::from(component) / 255.0;
                        }
                        if values.len() == 5 {
                            matrix[row][3] = f32::from(alpha.unwrap_or(255)) / 255.0;
                        }
                    } else {
                        // A non-text colour operand is the transparent colour: clear
                        // that row (the 5-argument alpha row included).
                        let row = if values.len() == 4 && index == 3 {
                            4
                        } else {
                            index
                        };
                        matrix[row] = [0.0; 4];
                    }
                }
            }
            12 => {
                for (index, value) in values.iter().enumerate() {
                    let row = index / 3;
                    matrix[if row == 3 { 4 } else { row }][index % 3] = value.as_f32();
                }
            }
            20 => {
                for (index, value) in values.iter().enumerate() {
                    matrix[index / 4][index % 4] = value.as_f32();
                }
            }
            _ => return Err("bad icon operation".into()),
        }
        Ok(self.store_icon(self.recolor(self.icon_pixels(base)?, Change::Matrix(matrix))))
    }

    /// icon.DrawBox(rgb, x1, y1, x2 = x1, y2 = y1): fill the rectangle (corners in
    /// either order, 1,1 at the lower left, clipped to the icon) in every state,
    /// direction and frame. The colour replaces the pixels, alpha included; null
    /// clears them (DM reference; dd.exe, probe `iconops`).
    pub(crate) fn draw_box(&self, value: Val, color: Val, corners: [Val; 4]) -> Result<Val, String> {
        if self.zero_sized_icon(value) {
            return Ok(value);
        }
        let paint: Pixel = match color.tag {
            0x00 => [0; 4],
            0x06 => {
                let text = self.string_of(color.data);
                if text.is_empty() {
                    [0; 4]
                } else {
                    let (rgb, alpha) = super::colors::parse(&text)
                        .ok_or("bad icon operation")?;
                    let [_, r, g, b] = rgb.to_be_bytes();
                    [r, g, b, alpha.unwrap_or(255)]
                }
            }
            // A non-text colour is the transparent colour; the box is still drawn.
            _ => [0; 4],
        };
        let [x1, y1, x2, y2] = corners;
        let (x1, y1) = (x1.as_f32() as i64, y1.as_f32() as i64);
        let x2 = if x2.tag == 0 { x1 } else { x2.as_f32() as i64 };
        let y2 = if y2.tag == 0 { y1 } else { y2.as_f32() as i64 };
        let mut result = self.icon_pixels(value)?;
        let icon = Icon::edit(&mut result);
        let (width, height) = (icon.width as i64, icon.height as i64);
        let (xa, xb) = (x1.min(x2).max(1), x1.max(x2).min(width));
        let (ya, yb) = (y1.min(y2).max(1), y1.max(y2).min(height));
        for state in &mut icon.states {
            for tile in &mut state.tiles {
                for y in ya..=yb {
                    for x in xa..=xb {
                        let index = ((height - y) * width + (x - 1)) as usize;
                        if let Some(pixel) = tile.get_mut(index) {
                            *pixel = paint;
                        }
                    }
                }
            }
        }
        Ok(self.store_icon(result))
    }

    /// icon.SetIntensity(r, g = r, b = r): scale each pixel's red, green and blue
    /// (rounded, clamped to 255); alpha is kept (DM reference; dd.exe, probe `iconops`).
    /// The built-in `/icon/proc/SetIntensity` passes -1 for an omitted g or b, which
    /// means "same as r".
    pub(crate) fn set_intensity(&self, value: Val, r: Val, g: Val, b: Val) -> Result<Val, String> {
        if self.zero_sized_icon(value) {
            return Ok(value);
        }
        let r = r.as_f32();
        // A negative or NaN red factor makes the engine leave the icon unchanged.
        if r.is_nan() || r < 0.0 {
            return Ok(value);
        }
        let factor = |v: Val| if v.tag == 0 || v.as_f32() < 0.0 { r } else { v.as_f32() };
        let factors = [r, factor(g), factor(b)];
        Ok(self.store_icon(self.recolor(self.icon_pixels(value)?, Change::Intensity(factors))))
    }

    pub(crate) fn crop_icon(&self, value: Val, [x1, y1, x2, y2]: [i32; 4]) -> Result<Val, String> {
        if self.zero_sized_icon(value) {
            return Ok(value);
        }
        let icon = self.icon_pixels(value)?;
        let width = x1.abs_diff(x2) as usize + 1;
        let height = y1.abs_diff(y2) as usize + 1;
        if width > 4096 || height > 4096 {
            return Err("bad icon operation".into());
        }
        let (left, top) = (
            i64::from(x1.min(x2)) - 1,
            icon.height as i64 - i64::from(y1.max(y2)),
        );
        let cropped = transform_tiles(&icon, width, height, |tile, x, y| {
            sample(
                tile,
                left + x as i64,
                top + y as i64,
                icon.width as i64,
                icon.height as i64,
            )
        })?;
        Ok(self.store_icon(Rc::new(cropped)))
    }

    /// `icon.Turn(angle)`: rotate every frame clockwise about its centre. A non-square
    /// icon is left unchanged. Right angles permute pixels exactly (iconproc T1, T38).
    ///
    /// Other angles are not dd.exe's sampling, which is not a nearest-pixel inverse
    /// rotation for any centre or rounding rule measured (tests/probes_icon/turnmap).
    /// This takes, for each destination pixel centre, the source pixel under it rotated
    /// back (`floor` of the offset from the centre, plus half a pixel on odd sizes), and
    /// leaves it transparent when that point is more than half a pixel outside the icon.
    /// Against the turnmap measurements about 4% of pixels differ (none at 10 or 135
    /// degrees on 8x8, more at 30 and 45 degrees), so each such call prints a
    /// `[rustyond]` diagnostic.
    pub(crate) fn turn_icon(&self, f: &Frame, value: Val, angle: f32) -> Result<Val, String> {
        if self.zero_sized_icon(value) {
            return Ok(value);
        }
        let icon = self.icon_pixels(value)?;
        if icon.width != icon.height {
            return Ok(value);
        }
        let n = icon.width;
        let turns = angle.rem_euclid(360.0);
        let right = (turns / 90.0).fract() == 0.0;
        if !right {
            self.diagnose(f, format!("icon Turn({angle}) at a non-right angle does not sample pixels as dd.exe does"));
        }
        let (c, s) = {
            let t = -f64::from(angle).to_radians();
            (t.cos(), t.sin())
        };
        let half = n as f64 / 2.0;
        let turned = transform_tiles(&icon, n, n, |tile, x, y| {
            let (sx, sy) = if right {
                match turns as u32 {
                    90 => (y, n - 1 - x),
                    180 => (n - 1 - x, n - 1 - y),
                    270 => (n - 1 - y, x),
                    _ => (x, y),
                }
            } else {
                let (px, py) = (x as f64 + 0.5 - half, y as f64 + 0.5 - half);
                let (rx, ry) = (c * px - s * py, s * px + c * py);
                if rx.abs() > half + 0.5 || ry.abs() > half + 0.5 {
                    return [0; 4];
                }
                let odd = if n % 2 == 1 { 0.5 } else { 0.0 };
                let clamp = |v: f64| (((v + odd).floor() + (n / 2) as f64).max(0.0) as usize).min(n - 1);
                (clamp(rx), clamp(ry))
            };
            tile[sy * n + sx]
        })?;
        Ok(self.store_icon(Rc::new(turned)))
    }

    /// The `icon_store` slot an icon value holds its pixels in: a `PIXELS` value, or an
    /// `/icon` object's inner pixels.
    fn icon_slot(&self, value: Val) -> Option<u32> {
        match value.tag {
            PIXELS => Some(value.data),
            0x29 => self.heap().class_of(value.data)
                .filter(|&class| self.class_paths.get(class as usize).is_some_and(|path| path == "/icon"))
                .and_then(|_| self.heap().get(value.data, self.icon_field))
                .filter(|inner| inner.tag == PIXELS)
                .map(|inner| inner.data),
            _ => None,
        }
    }

    pub(super) fn forget_datum(&self, id: u32, class: u32) -> smallvec::SmallVec<[Val; 4]> {
        if self.class_paths.get(class as usize).is_some_and(|p| p == "/icon")
            && let Some(inner) = self.heap().own(id, self.icon_field).filter(|v| v.tag == PIXELS) {
            self.icon_store.icons.borrow_mut().retire(inner.data);
        }
        self.forget_object(id)
    }

    /// The value an `/icon` proc leaves in the variable it was called on. dd.exe changes
    /// the /icon itself, so every reference to it sees the new pixels and `A == B` stays
    /// true (tests/probes_diff/iconproc T33-T35): `result`'s pixels go into `base`'s slot
    /// and `base` is kept. A `base` with no slot of its own (a file, null) takes `result`.
    pub(crate) fn icon_in_place(&self, base: Val, result: Val) -> Val {
        let (Some(target), Some(source)) = (self.icon_slot(base), self.icon_slot(result)) else {
            return result;
        };
        self.icon_store.replace_pixels(target, source, None);
        base
    }

    pub(crate) fn icon_in_place_since(&self, base: Val, result: Val, temporary_start: usize) -> Val {
        let (Some(target), Some(source)) = (self.icon_slot(base), self.icon_slot(result)) else {
            return result;
        };
        self.icon_store.replace_pixels(target, source, Some(temporary_start));
        base
    }

    /// The value an appearance's `icon` keeps for `value`. An `/icon` is dumped
    /// into the resource cache and the holder keeps that cache file, so later
    /// changes to the /icon don't reach it and `A.icon == I` is false (DM
    /// reference, atom icon var; byondcore IconMath::AddToCache). Every dynamic
    /// cache file used this way is queued for the clients.
    pub(crate) fn appearance_icon(&self, value: Val) -> Val {
        let value = if let Some(slot) = self.icon_slot(value) {
            let mut icons = self.icon_store.icons.borrow_mut();
            if let Some(resource) = icons.resource(slot) {
                let Ok(Some(mut pixels)) = self.icon_store.decode_resource(resource) else { return value };
                self.icon_store.pixel_resource(&mut pixels)
            } else {
                let Some(pixels) = icons.get_mut(slot) else { return value };
                self.icon_store.pixel_resource(pixels)
            }
        } else if value.tag == 0x29 && self.is_icon(value) {
            let Ok(mut pixels) = self.icon_pixels(value) else { return value };
            self.icon_store.pixel_resource(&mut pixels)
        } else {
            value
        };
        if value.tag == 0x0c {
            self.icon_store.want_on_client(value.data);
        }
        value
    }


    /// `Turn(angle, antialias)`: /icon/proc/Turn runs TurnOrFlipIcon mode 5, or mode 9
    /// with antialias set. dd.exe 516 gives the same pixels either way
    /// (tests/probes_icon/turnmap T11, T12), so the flag changes nothing here.
    pub(crate) fn turn_icon_mode(&self, f: &Frame, value: Val, angle: Val, _antialias: bool) -> Result<Val, String> {
        self.turn_icon(f, value, angle.as_f32())
    }

    /// `icon.Flip(dir)`: mirror every frame. NORTH/SOUTH flip top to bottom,
    /// EAST/WEST left to right; a diagonal mirrors across the other diagonal and needs
    /// a square icon. Anything else leaves the icon unchanged (dd.exe).
    pub(crate) fn flip_icon(&self, value: Val, dir: i32) -> Result<Val, String> {
        if self.zero_sized_icon(value) {
            return Ok(value);
        }
        let icon = self.icon_pixels(value)?;
        let (w, h) = (icon.width, icon.height);
        let square = w == h;
        let map: fn(usize, usize, usize, usize) -> (usize, usize) = match dir {
            1 | 2 => |x, y, _, h| (x, h - 1 - y),
            4 | 8 => |x, y, w, _| (w - 1 - x, y),
            5 | 10 if square => |x, y, _, _| (y, x),
            9 | 6 if square => |x, y, w, _| (w - 1 - y, w - 1 - x),
            _ => return Ok(value),
        };
        let flipped = transform_tiles(&icon, w, h, |tile, x, y| {
            let (sx, sy) = map(x, y, w, h);
            tile[sy * w + sx]
        })?;
        Ok(self.store_icon(Rc::new(flipped)))
    }

    /// `icon.SwapColor(old, new)` (dd.exe, tests/probes_diff/iconops). An old colour
    /// with alpha matches that exact RGBA and is replaced by `new` (opaque when it has
    /// no alpha); an old colour without alpha matches the RGB at any alpha and keeps
    /// each pixel's alpha, unless `new` is fully transparent. A null old colour matches
    /// transparent pixels, and a null new colour is transparent.
    pub(crate) fn swap_icon_color(&self, value: Val, old: Val, new: Val) -> Result<Val, String> {
        if self.zero_sized_icon(value) {
            return Ok(value);
        }
        let color = |v: Val| -> Result<Option<(Pixel, bool)>, String> {
            if v.tag == 0 {
                return Ok(None);
            }
            let text = self.render_val(&v);
            let (rgb, alpha) = super::colors::parse(&text).ok_or("bad color")?;
            let [_, r, g, b] = rgb.to_be_bytes();
            Ok(Some(([r, g, b, alpha.unwrap_or(255)], alpha.is_some())))
        };
        let (old, new) = (color(old)?, color(new)?);
        let mut result = self.icon_pixels(value)?;
        for pixel in Icon::edit(&mut result).states.iter_mut().flat_map(|s| s.tiles.iter_mut()).flatten() {
            let keep_alpha = match old {
                None if pixel[3] == 0 => false,
                None => continue,
                // Every fully transparent pixel is the same colour here.
                Some((rgba, true)) if *pixel == rgba || (pixel[3] == 0 && rgba[3] == 0) => false,
                Some((rgba, false)) if pixel[..3] == rgba[..3] => true,
                _ => continue,
            };
            *pixel = match new {
                None => [0; 4],
                Some((rgba, _)) if keep_alpha && rgba[3] != 0 => [rgba[0], rgba[1], rgba[2], pixel[3]],
                Some(_) if keep_alpha => [0; 4],
                Some((rgba, _)) => rgba,
            };
        }
        Ok(self.store_icon(result))
    }

    pub(crate) fn icon_states(&self, icon: Val) -> Result<Vec<Val>, String> {
        let icon = self.read_icon(icon)?;
        let mut states = Vec::new();
        for state in &icon.states {
            let value = Val {
                tag: 0x06,
                data: self.alloc_string(state.name.clone()),
            };
            if !states.contains(&value) {
                states.push(value);
            }
        }
        Ok(states)
    }

    pub(crate) fn icon_size(&self, icon: Val, axis: Val) -> Result<Val, String> {
        let icon = self.icon_pixels(icon)?;
        let size = if icon.reports_zero_size {
            0
        } else if axis.as_f32() == 1.0 {
            icon.width
        } else {
            icon.height
        };
        Ok(Val::num(size as f32))
    }

    pub(crate) fn icon_pixel(&self, args: &[Val]) -> Result<Val, String> {
        let arg = |i| args.get(i).copied().unwrap_or_else(Val::null);
        let icon = self.icon_pixels(arg(0))?;
        let (x, y) = (arg(1).as_f32() as usize, arg(2).as_f32() as usize);
        if x == 0 || x > icon.width || y == 0 || y > icon.height {
            return Ok(Val::null());
        }
        let name = self.render_val(&arg(3));
        // The movement selector is FloatTos1c-clamped; a missing/null or negative
        // selector means "any movement state" (the engine skips the movement test).
        let selector = {
            let raw = arg(6);
            if raw.tag == 0x00 {
                -1
            } else {
                let f = raw.as_f32();
                if f.is_nan() {
                    -127
                } else if f > 127.0 {
                    127
                } else if f < -127.0 {
                    -127
                } else {
                    f as i32
                }
            }
        };
        let state = if selector < 0 {
            icon.states.iter().find(|state| state.name == name)
        } else {
            icon.states.iter().find(|state| state.name == name && state.moving == (selector != 0))
        };
        let Some(tile) = state
            .and_then(|state| {
                let dir = arg(4).as_f32() as i32;
                if state.directions == 1 && !matches!(dir, 0 | 2) {
                    return None;
                }
                state.tile(dir, arg(5).as_f32() as usize)
            })
        else {
            return Ok(Val::null());
        };
        let [r, g, b, a] = tile[(icon.height - y) * icon.width + x - 1];
        if a == 0 {
            return Ok(Val::null());
        }
        let text = if a == 255 {
            format!("#{r:02x}{g:02x}{b:02x}")
        } else {
            format!("#{r:02x}{g:02x}{b:02x}{a:02x}")
        };
        Ok(Val {
            tag: 0x06,
            data: self.alloc_string(text),
        })
    }
}

fn sample(tile: &[Pixel], x: i64, y: i64, width: i64, height: i64) -> Pixel {
    if (0..width).contains(&x) && (0..height).contains(&y) {
        tile[(y * width + x) as usize]
    } else {
        [0; 4]
    }
}

fn transform_tiles(
    icon: &Icon,
    width: usize,
    height: usize,
    pixel: impl Fn(&[Pixel], usize, usize) -> Pixel,
) -> Result<Icon, String> {
    let area = width.checked_mul(height).ok_or("bad icon operation")?;
    let mut states = Vec::with_capacity(icon.states.len());
    for state in &icon.states {
        let mut tiles = Vec::with_capacity(state.tiles.len());
        for old in &state.tiles {
            let mut next = Vec::new();
            next.try_reserve_exact(area)
                .map_err(|_| "bad icon operation")?;
            for y in 0..height {
                for x in 0..width {
                    next.push(pixel(old, x, y));
                }
            }
            tiles.push(next);
        }
        states.push(State {
            name: state.name.clone(),
            moving: state.moving,
            directions: state.directions,
            frames: state.frames,
            tiles,
            delay: state.delay.clone(),
            extra: state.extra.clone(),
        });
    }
    Ok(Icon {
        width,
        height,
        reports_zero_size: icon.reports_zero_size,
        states,
        original: None,
        ref_state: None,
    })
}

// Enlargement repeats a pixel. Reduction weights each overlapping source
// pixel by the fraction of its span that falls into the destination pixel.
fn scale_samples(index: usize, source: usize, dest: usize) -> impl Iterator<Item = (usize, usize)> {
    let (start, end, unit) = if source <= dest {
        let sample = index * source / dest;
        (sample, sample + 1, 1)
    } else {
        (index * source, (index + 1) * source, dest)
    };
    (start / unit..end.div_ceil(unit)).map(move |sample| {
        (
            sample,
            end.min((sample + 1) * unit) - start.max(sample * unit),
        )
    })
}

#[cfg(test)]
mod dmi_export_tests {
    use super::*;

    fn tile(seed: u32, width: usize, height: usize, colours: u32) -> Vec<Pixel> {
        (0..(width * height) as u32)
            .map(|i| {
                let c = (i * 7 + seed * 13) % colours;
                [(c & 0xff) as u8, ((c >> 8) & 0xff) as u8, (seed & 0xff) as u8, 255]
            })
            .collect()
    }

    fn round_trip(icon: &Icon) -> Icon {
        let bytes = icon.dmi_png().expect("export");
        Icon::decode(&bytes).expect("exported DMI decodes")
    }

    #[test]
    fn every_state_frame_and_direction_survives_export() {
        let (w, h) = (8, 8);
        let mut walk = State::new("walk".into());
        walk.directions = 4;
        walk.frames = 2;
        walk.delay = Some("1,2".into());
        walk.extra.push(("loop".into(), "1".into()));
        walk.tiles = (0..8).map(|i| tile(i, w, h, 40)).collect();
        let mut idle = State::new("idle".into());
        idle.tiles = vec![tile(99, w, h, 40)];
        let icon = Icon { width: w, height: h, reports_zero_size: false, states: vec![walk, idle], original: None, ref_state: None };
        let back = round_trip(&icon);
        assert_eq!(back.states.len(), 2);
        assert_eq!(back.states[0].name, "walk");
        assert_eq!((back.states[0].directions, back.states[0].frames), (4, 2));
        assert_eq!(back.states[0].delay.as_deref(), Some("1,2"));
        assert_eq!(back.states[0].extra, vec![("loop".to_owned(), "1".to_owned())]);
        for (a, b) in icon.states.iter().zip(&back.states) {
            assert_eq!(a.tiles, b.tiles, "state {}", a.name);
        }
    }

    #[test]
    fn more_than_256_colours_exports_as_rgba() {
        let (w, h) = (32, 32);
        let mut state = State::new(String::new());
        state.tiles = vec![tile(1, w, h, 1000)];
        let icon = Icon { width: w, height: h, reports_zero_size: false, states: vec![state], original: None, ref_state: None };
        let back = round_trip(&icon);
        assert_eq!(back.states[0].tiles, icon.states[0].tiles);
    }

    #[test]
    fn small_palette_icon_keeps_byond_stream_header() {
        let (w, h) = (4, 4);
        let mut state = State::new(String::new());
        state.tiles = vec![tile(1, w, h, 2)];
        let icon = Icon { width: w, height: h, reports_zero_size: false, states: vec![state], original: None, ref_state: None };
        let bytes = icon.dmi_png().unwrap();
        let idat = bytes.windows(4).position(|c| c == b"IDAT").unwrap();
        assert_eq!(&bytes[idat + 4..idat + 6], &[0x08, 0x99]);
        assert_eq!(round_trip(&icon).states[0].tiles, icon.states[0].tiles);
    }
}

#[cfg(test)]
mod client_ordinal_tests {
    use super::*;

    fn store() -> IconStore<'static> {
        IconStore {
            archive: PathBuf::new(), dmb: &[], large: false, resources: Default::default(),
            dynamic: Default::default(), resource_meta: Default::default(), icons: Default::default(),
            decoded: RefCell::new(DecodedIcons::with_limit(64 * 1024 * 1024)), appearance: Default::default(),
        }
    }

    fn pixels(colour: Pixel) -> Rc<Icon> {
        let mut state = State::new(String::new());
        state.tiles.push(vec![colour; 16]);
        Rc::new(Icon { width: 4, height: 4, reports_zero_size: false, states: vec![state], original: None, ref_state: None })
    }

    #[test]
    fn resource_digest_prefers_the_icon_reference_to_the_file() {
        let store = store();
        let id = store.cache_resource(String::new(), b"abc".to_vec()).data;
        assert_eq!(store.digest_resource(id, Vm::md5_text).as_deref(), Some("900150983cd24fb0d6963f7d28e17f72"));
        store.set_resource_meta(id, 0, Vec::new());
        assert_eq!(store.digest_resource(id, Vm::sha1_text).as_deref(), Some("da39a3ee5e6b4b0d3255bfef95601890afd80709"));
        assert!(store.digest_resource(id + 1, Vm::md5_text).is_none());
    }

    #[test]
    fn a_few_exported_icons_are_remembered_in_turn() {
        let store = store();
        let mut images: Vec<_> = (0..4).map(|i| pixels([i, 2, 3, 255])).collect();
        let exported: Vec<_> = images.iter_mut().map(|image| store.pixel_resource(image)).collect();
        assert_eq!(store.appearance.borrow().pixel_encodes, 4);
        for _ in 0..3 {
            for (image, resource) in images.iter_mut().zip(&exported) {
                assert_eq!(store.pixel_resource(image).data, resource.data);
            }
        }
        assert_eq!(store.appearance.borrow().pixel_encodes, 4);
        // An equal icon takes the place of the copy; the copy is known as well.
        let copy = Rc::new((*images[0]).clone());
        for _ in 0..2 {
            let mut given = Rc::clone(&copy);
            assert_eq!(store.pixel_resource(&mut given).data, exported[0].data);
        }
        assert_eq!(store.appearance.borrow().pixel_encodes, 5);
        for i in 0..40 {
            store.pixel_resource(&mut pixels([9, i, 3, 255]));
        }
        assert!(store.appearance.borrow().last_pixels.len() <= LAST_PIXELS);
        assert_eq!(store.pixel_resource(&mut images[0]).data, exported[0].data);
        assert_eq!(store.appearance.borrow().pixel_encodes, 46);
    }

    #[test]
    fn appearance_reuses_pixels_until_mutated() {
        let store = store();
        let mut image = pixels([1, 2, 3, 255]);
        let first = store.pixel_resource(&mut image);
        assert_eq!(store.pixel_resource(&mut image), first);
        Rc::make_mut(&mut image).states[0].tiles[0][0] = [9; 4];
        assert_ne!(store.pixel_resource(&mut image), first);
        assert_eq!(store.pixel_resource(&mut pixels([1, 2, 3, 255])), first);
        assert_eq!(store.dynamic.borrow().len(), 2);
    }

    #[test]
    fn repeated_resource_selections_have_independent_handles_and_shared_unmodified_pixels() {
        crate::runtime::state::multi_vm_tests::with_test_vm(|vm| {
            let mut source = pixels([11; 4]);
            Rc::make_mut(&mut source).states[0].name = "idle".into();
            let resource = vm.icon_store.cache_resource(String::new(), source.file_bytes());
            let idle = Val { tag: 6, data: vm.alloc_name("idle") };
            let missing = Val { tag: 6, data: vm.alloc_name("absent") };
            let a = vm.icon_new(&[resource, idle]).unwrap();
            let b = vm.icon_new(&[resource, idle]).unwrap();
            assert_ne!(a, b);
            assert!(Rc::ptr_eq(&vm.icon_pixels(a).unwrap(), &vm.icon_pixels(b).unwrap()));
            let base = vm.read_icon(resource).unwrap();
            let fallback = vm.icon_new(&[resource, missing]).unwrap();
            assert!(Rc::ptr_eq(&vm.icon_pixels(fallback).unwrap(), &base));
            let invalid_frame = vm.icon_new(&[resource, idle, Val::null(), Val::num(2.0)]).unwrap();
            assert!(vm.icon_pixels(invalid_frame).unwrap().states.is_empty());
            let checkpoint = vm.icon_store.icons.borrow().len();
            let new_pixels = vm.draw_box(a, Val::null(), [Val::num(1.0); 4]).unwrap();
            assert_eq!(vm.icon_in_place_since(a, new_pixels, checkpoint), a);
            assert_eq!(vm.icon_pixels(a).unwrap().states[0].tiles[0][12], [0; 4]);
            assert_eq!(vm.icon_pixels(b).unwrap().states[0].tiles[0][12], [11; 4]);
            let c = vm.icon_new(&[resource, idle]).unwrap();
            assert!(Rc::ptr_eq(&vm.icon_pixels(c).unwrap(), &vm.icon_pixels(b).unwrap()));
        });
    }

    #[test]
    fn live_resource_selections_survive_bucket_collisions() {
        let mut cache = DecodedIcons::with_limit(0);
        let first = ResourceSelection { resource: 1, state_string: 0, moving: None, dir: 0, frame: 1 };
        let second = (1..).map(|state_string| ResourceSelection { state_string, ..first })
            .find(|key| key.bucket() == first.bucket()).unwrap();
        let a = pixels([1; 4]);
        let b = pixels([2; 4]);
        cache.remember_selection(first, &a);
        cache.remember_selection(second, &b);
        assert!(Rc::ptr_eq(&cache.selection(first).unwrap(), &a));
        assert!(Rc::ptr_eq(&cache.selection(second).unwrap(), &b));
        drop(a);
        cache.remember_selection(second, &b);
        assert!(cache.selection(first).is_none());
        assert_eq!(cache.selections[second.bucket()].len(), 1);
    }

    #[test]
    fn repeated_exports_share_equal_pixels_and_preserve_distinct_savefile_metadata() {
        let store = store();
        let mut a = pixels([21; 4]);
        let mut b = pixels([21; 4]);
        let mut other = pixels([21; 4]);
        Rc::make_mut(&mut other).ref_state = Some("west".into());
        let resource = store.pixel_resource(&mut a);
        assert_eq!(store.pixel_resource(&mut b), resource);
        assert!(Rc::ptr_eq(&a, &b));
        assert_eq!(store.pixel_resource(&mut other), resource);
        assert!(!Rc::ptr_eq(&a, &other));
        assert_ne!(a.ref_bytes(), other.ref_bytes());
        let mut plain_again = pixels([21; 4]);
        assert_eq!(store.pixel_resource(&mut plain_again), resource);
        assert!(Rc::ptr_eq(&a, &plain_again));
        let mut west_again = pixels([21; 4]);
        Rc::make_mut(&mut west_again).ref_state = Some("west".into());
        assert_eq!(store.pixel_resource(&mut west_again), resource);
        assert!(Rc::ptr_eq(&other, &west_again));
        drop(plain_again);
        Rc::make_mut(&mut b).states[0].tiles[0][0] = [5; 4];
        assert_ne!(store.pixel_resource(&mut b), resource);
        assert_eq!(a.states[0].tiles[0][0], [21; 4]);
        let held = Rc::downgrade(&a);
        drop(a);
        assert!(held.upgrade().is_none());
    }

    #[test]
    fn colliding_resource_ordinals_keep_their_live_decoded_exports() {
        let store = store();
        let mut first = pixels([7; 4]);
        let first_id = store.pixel_resource(&mut first);
        for _ in 1..PIXEL_CACHE_SLOTS {
            store.cache_resource(String::new(), Vec::new());
        }
        let mut distant = pixels([8; 4]);
        let distant_id = store.pixel_resource(&mut distant);
        assert_eq!(distant_id.data - first_id.data, PIXEL_CACHE_SLOTS as u32);

        let mut repeated = pixels([7; 4]);
        assert_eq!(store.pixel_resource(&mut repeated), first_id);
        assert!(Rc::ptr_eq(&first, &repeated));
        assert!(!Rc::ptr_eq(&distant, &repeated));
    }

    #[test]
    fn in_place_mutation_reclaims_only_private_intermediates() {
        let store = store();
        for color in [[1; 4], [2; 4]] { store.icons.borrow_mut().push(pixels(color)); }
        for n in 0..10_000 {
            let start = store.icons.borrow().len();
            let previous = Rc::downgrade(&store.get_pixels(0).unwrap());
            store.icons.borrow_mut().push(pixels([n as u8; 4]));
            store.replace_pixels(0, start as u32, Some(start));
            assert!(previous.upgrade().is_none(), "old pixels must lose their owner");
            assert_eq!(store.icons.borrow().len(), 2);
            assert_eq!(store.get_pixels(0).unwrap().states[0].tiles[0][0], [n as u8; 4]);
            assert_eq!(store.get_pixels(1).unwrap().states[0].tiles[0][0], [2; 4]);
        }
        assert_eq!(store.retained_bytes().1, 128);
    }

    #[test]
    fn a_result_exposed_by_bytecode_keeps_its_slot() {
        let store = store();
        for color in [[1; 4], [2; 4]] { store.icons.borrow_mut().push(pixels(color)); }
        store.replace_pixels(0, 1, None);
        assert_eq!(store.icons.borrow().len(), 2);
        assert!(Rc::ptr_eq(&store.get_pixels(0).unwrap(), &store.get_pixels(1).unwrap()));
    }

    #[test]
    fn discarded_and_returned_icon_opcode_results_have_different_lifetimes() {
        use crate::bytecode::AM_LOCAL;
        use crate::runtime::state::{Outcome, WORLD};
        crate::runtime::with_test_vm(|vm| {
            let mut f = vm.standalone_frame(WORLD, 0);
            let base = vm.store_icon(pixels([1; 4]));
            let other = vm.store_icon(pixels([2; 4]));
            f.locals.push(base);
            for (op, argc, args) in [
                (0x106, 2, vec![base, other]),
                (0x110, 4, vec![base, Val::null(), Val::null(), Val::null(), Val::null()]),
            ] {
                let before = vm.icon_store.icons.borrow().len();
                for _ in 0..8 {
                    vm.exec(&[op, argc, AM_LOCAL, 0, 0x51, 0], &mut f, 0, &mut args.clone(), 0).unwrap();
                    assert_eq!(f.locals[0], base);
                    assert_eq!(vm.icon_store.icons.borrow().len(), before);
                }
                let out = vm.exec(&[op, argc, AM_LOCAL, 0, 0x12], &mut f, 0, &mut args.clone(), 0).unwrap();
                let Outcome::Done(result) = out else { panic!("expected return") };
                assert_ne!(result, base);
                assert!(vm.icon_pixels(result).unwrap() == vm.icon_pixels(base).unwrap());
                assert_eq!(vm.icon_store.icons.borrow().len(), before + 1);
            }
        });
    }

    #[test]
    fn pixel_accounting_counts_shared_and_cache_only_allocations_once() {
        let store = store();
        let shared = pixels([1; 4]);
        for _ in 0..2 { store.icons.borrow_mut().push(Rc::clone(&shared)); }
        store.decoded.borrow_mut().insert(1, shared);
        store.decoded.borrow_mut().insert(2, pixels([2; 4]));
        assert_eq!(store.retained_bytes(), (2, 128, 0));
    }

    #[test]
    fn retired_resource_handles_reload_after_eviction_and_mutate_independently() {
        let store = store();
        let resource = store.cache_resource(String::new(), pixels([8; 4]).file_bytes());
        let base = store.decode_resource(resource.data).unwrap().unwrap();
        let original = Rc::downgrade(&base);
        let reference = base.ref_bytes();
        for _ in 0..2 { store.icons.borrow_mut().push(Rc::clone(&base)); }
        drop(base);
        for id in 0..2 { store.icons.borrow_mut().retire(id); }
        store.decoded.borrow_mut().remove(resource.data);
        assert!(original.upgrade().is_none());
        assert_eq!(store.get_pixels(0).unwrap().ref_bytes(), reference);
        store.icons.borrow_mut().push(pixels([9; 4]));
        store.replace_pixels(0, 2, Some(2));
        assert_eq!(store.get_pixels(0).unwrap().states[0].tiles[0][0], [9; 4]);
        assert_eq!(store.get_pixels(1).unwrap().ref_bytes(), reference);
    }

    #[test]
    fn sliced_pixel_packing_honors_reads_and_leaves_large_inputs_decoded() {
        let store = store();
        let mut slots = store.icons.borrow_mut();
        for side in [32, 128, 32] {
            let mut icon = pixels([7; 4]);
            let image = Rc::get_mut(&mut icon).unwrap();
            image.width = side;
            image.height = side;
            image.states[0].tiles[0].resize(side * side, [7; 4]);
            let id = slots.len() as u32;
            slots.push(icon);
            slots.retire(id);
        }
        let mut remaining = slots.pending_retirements();
        assert_eq!(remaining, 3);
        assert_eq!(slots.pack_retired(&mut remaining, std::time::Instant::now()), [0; 3]);
        assert_eq!(remaining, 3);
        drop(slots.get(0)); // A read cancels even after its temporary Rc is dropped.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let [packed, input, _] = slots.pack_retired(&mut remaining, deadline);
        assert_eq!((remaining, packed, input), (0, 1, 4096));
        assert_eq!(slots.get(1).unwrap().states[0].tiles[0][128 * 128 - 1], [7; 4]);
    }

    #[test]
    fn retired_pixel_slots_restore_exact_frames_metadata_and_independent_mutation() {
        let store = store();
        let mut state = State::new("glow".into());
        state.frames = 2;
        state.delay = Some("1,2".into());
        state.extra.push(("loop".into(), "3".into()));
        state.tiles = vec![vec![[13, 24, 35, 46]; 1024], vec![[124, 82, 31, 0]; 1024]];
        let icon = Rc::new(Icon { width: 32, height: 32, states: vec![state], ref_state: Some("selected".into()), original: None, reports_zero_size: false });
        let dmi = icon.file_bytes();
        let ddmi = icon.ref_bytes();
        store.icons.borrow_mut().push(icon);
        store.icons.borrow_mut().push(pixels([0; 4]));
        store.icons.borrow_mut().retire(0);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let mut remaining = store.icons.borrow().pending_retirements();
        let [packed, input, saved] = store.icons.borrow_mut().pack_retired(&mut remaining, deadline);
        assert_eq!(remaining, 0);
        assert_eq!((packed, input), (1, 8192));
        assert!(saved >= 4096);
        store.replace_pixels(1, 0, None);
        let a = store.get_pixels(0).unwrap();
        let b = store.get_pixels(1).unwrap();
        assert!(Rc::ptr_eq(&a, &b));
        assert_eq!(b.file_bytes(), dmi);
        assert_eq!(b.ref_bytes(), ddmi);
        assert_eq!(b.states[0].tiles[1][1023], [124, 82, 31, 0]);
        drop((a, b));
        store.icons.borrow_mut().retire(0);
        let mut remaining = store.icons.borrow().pending_retirements();
        assert_eq!(store.icons.borrow_mut().pack_retired(&mut remaining, deadline)[0], 0, "shared decoded allocations stay hot");
        store.icons.borrow_mut().push(pixels([9; 4]));
        store.replace_pixels(0, 2, Some(2));
        assert_eq!(store.get_pixels(1).unwrap().file_bytes(), dmi);
    }

    #[test]
    fn decoded_cache_evicts_least_recently_used_without_invalidating_live_icons() {
        let icon = pixels([3; 4]);
        let cost = decoded_storage_bytes(&icon);
        let mut cache = DecodedIcons::with_limit(cost * 2);
        cache.insert(1, Rc::clone(&icon));
        cache.insert(2, pixels([4; 4]));
        let held = cache.get(1).unwrap();
        cache.insert(3, pixels([5; 4]));
        assert!(cache.get(2).is_none());
        assert!(cache.get(1).is_some());
        assert!(cache.get(3).is_some());
        for id in 4..10_004 {
            cache.insert(id, pixels([id as u8; 4]));
            assert!(cache.bytes <= cache.limit);
            assert!(cache.entries.len() <= 2);
        }
        assert!(!cache.entries.contains_key(&1));
        assert!(Rc::ptr_eq(&cache.get(1).unwrap(), &held));
        assert_eq!(held.states[0].tiles[0][0], [3; 4]);
        assert_eq!(icon.states[0].tiles[0][0], [3; 4]);
    }

    #[test]
    fn large_decode_evicts_a_small_icon_working_set_in_lru_order() {
        let small = pixels([1; 4]);
        let cost = decoded_storage_bytes(&small);
        let mut cache = DecodedIcons::with_limit(cost * 1_000);
        for id in 0..1_000 { cache.insert(id, Rc::clone(&small)); }
        assert_eq!(cache.oldest, Some(0));
        assert_eq!(cache.newest, Some(999));
        cache.get(0);
        assert_eq!(cache.oldest, Some(1));
        assert_eq!(cache.newest, Some(0));
        let mut large = (*small).clone();
        large.states[0].tiles[0].resize((cache.limit - cost) / 4, [2; 4]);
        cache.insert(1_000, Rc::new(large));
        assert!(cache.bytes <= cache.limit);
        assert!(cache.entries.len() <= 2);
        assert_eq!(cache.newest, Some(1_000));
        assert!(cache.entries.capacity() <= 64);
        cache.insert(1_000, pixels([3; 4]));
        assert!(cache.get(1_000).is_some());
        assert_eq!(cache.newest, Some(1_000));
    }

    #[test]
    fn zero_budget_reuses_live_bases_without_retaining_dead_pixel_allocations() {
        let mut cache = DecodedIcons::with_limit(0);
        let icon = pixels([7; 4]);
        cache.insert(1, Rc::clone(&icon));
        let held = cache.get(1).unwrap();
        assert!(Rc::ptr_eq(&held, &icon));
        assert!(cache.entries.is_empty());
        drop(held);
        drop(icon);
        assert!(cache.get(1).is_none());
        for id in 2..10_002 { cache.insert(id, pixels([id as u8; 4])); }
        assert!(cache.live_bases.len() <= 256);
        assert_eq!(cache.bytes, 0);
    }

    #[test]
    fn oversized_and_disabled_decodes_do_not_flush_useful_cache_entries() {
        let small = pixels([1; 4]);
        let cost = decoded_storage_bytes(&small);
        let mut cache = DecodedIcons::with_limit(cost);
        cache.insert(1, small);
        let mut large = (*pixels([2; 4])).clone();
        large.states[0].tiles[0].resize(1024, [2; 4]);
        cache.insert(2, Rc::new(large));
        assert!(cache.get(1).is_some());
        assert!(cache.get(2).is_none());
        let mut disabled = DecodedIcons::with_limit(0);
        disabled.insert(1, pixels([1; 4]));
        assert_eq!(disabled.bytes, 0);
        assert!(disabled.entries.is_empty());
    }

    #[test]
    fn repeated_file_copies_share_bytes_and_identity() {
        let store = store();
        let a = store.cache_file_resource("one.wav".into(), vec![1, 2, 3]);
        let b = store.cache_file_resource("two.wav".into(), vec![1, 2, 3]);
        let c = store.cache_file_resource("three.wav".into(), vec![1, 2, 4]);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(store.dynamic.borrow().len(), 2);
    }

    #[test]
    fn a_missing_ordinal_is_queued_counted_and_shared() {
        let store = store();
        let id = store.cache_resource(String::new(), vec![1, 2, 3]).data;
        // No ordinal yet: queued once, counted on every miss.
        assert_eq!(store.client_ordinal(id), None);
        assert_eq!(store.client_ordinal(id), None);
        assert_eq!(store.missed_ordinals(), 2);
        let pending = store.take_client_pending();
        assert_eq!(pending.len(), 1);
        // The declared bytes are the store's own, not a copy.
        assert!(Arc::ptr_eq(&pending[0].1, &store.dynamic_bytes(id).unwrap()));
        store.set_client_ordinal(id, 9);
        assert_eq!(store.client_ordinal(id), Some(9));
        assert_eq!(store.missed_ordinals(), 2);
        // An entry with no bytes is not a miss the declaration could fix.
        assert_eq!(store.client_ordinal(id + 5), None);
        assert_eq!(store.missed_ordinals(), 2);
    }
}

#[cfg(test)]
mod dmi_header_tests {
    use super::*;

    #[test]
    fn non_positive_sizes_dirs_and_frames_keep_the_defaults() {
        let text = "# BEGIN DMI\nversion = 4.0\n\twidth = 0\n\theight = -3\nstate = \"a\"\n\tdirs = 0\n\tframes = 0\nstate = \"b\"\n\tdirs = -4\n\tframes = 3\n# END DMI\n";
        let (width, height, states) = dmi_states(text).unwrap();
        assert_eq!((width, height), (32, 32));
        assert_eq!((states[0].directions, states[0].frames), (1, 1));
        assert_eq!((states[1].directions, states[1].frames), (1, 3));
        // Growing such a state never divides by a zero count.
        let mut state = State::new("z".into());
        state.directions = 0;
        state.frames = 0;
        grow_state(&mut state, 4, 2);
        assert_eq!((state.directions, state.frames), (0, 0));
    }
}
