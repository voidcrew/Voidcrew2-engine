//! The desktop `0x0026` appearance record.
//!
//! [`AppearanceRecord`] holds every field the record carries, in the order
//! DreamDaemon writes them: id, name, suffix, icon, icon_state, text, maptext
//! and its box, dir, the appearance word, the three mouse-pointer slots, a u32
//! icon reference, the verb ids, the overlay and underlay ids, layer,
//! screen_loc, then the variable tail ([`AppearanceVars`]): a mask followed by
//! one payload per set bit in ascending bit order.
//!
//! The captured minimal-world records in `world.rs` still serve as the
//! defaults for each atom kind (their word, pointer slots and tail are what a
//! built-in atom of that kind has), so a builder decodes the template, sets
//! the fields it knows from the live atom and encodes. [`appearance`] is the
//! short form for callers that only change the head.

use std::sync::atomic::{AtomicBool, Ordering};

use super::bytes::{Reader, Writer};

/// DreamDaemon writes verb ids as 4 bytes only when the world uses large ids
/// and has at least 0xffff procs; otherwise as 2 bytes. It is a single
/// process-wide switch decided when the DMB loads, so it is one here too.
static WIDE_VERB_IDS: AtomicBool = AtomicBool::new(false);

/// Decide the verb id width for the loaded world (`large_ids` and proc count).
pub fn set_wide_verb_ids(large_ids: bool, proc_count: usize) {
    WIDE_VERB_IDS.store(large_ids && proc_count >= 0xffff, Ordering::Relaxed);
}

pub fn wide_verb_ids() -> bool {
    WIDE_VERB_IDS.load(Ordering::Relaxed)
}

/// One mouse-pointer slot (`mouse_over_pointer`, `mouse_drag_pointer`,
/// `mouse_drop_pointer`): a small number, or tag 2 plus the appearance id of
/// the pointer icon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pointer {
    Number(u8),
    Appearance(u32),
}

/// One `filters` entry as the record carries it. The record writes the
/// filter type, a flag byte, a u32 id, a parameter mask and one payload per
/// set bit; the slots are named by the bit they travel under.
///
/// `wire::filters_any` fills these from the live DM `filters` list. The type
/// numbering, per-type slot sets and this layout follow the engine's writer
/// (maybe_Appearance__WriteToMsg): the flag byte is the filter's tag and the
/// u32 its `name` string id (0 without one). The slot values are the filter
/// object's (tests/probes_diff/filterdefaults pins the defaults).
#[derive(Clone, Debug, PartialEq)]
pub struct FilterRecord {
    /// Filter type, 1..=14. 0 writes the single "no filter" byte.
    pub kind: u8,
    pub flags: u8,
    pub id: u32,
    pub num_1: Option<f32>,
    pub color_2: Option<u32>,
    pub num_4: Option<f32>,
    pub num_8: Option<f32>,
    pub num_10: Option<f32>,
    pub flags_20: Option<u16>,
    pub num_40: Option<f32>,
    pub icon_100: Option<u32>,
    pub name_200: Option<String>,
    /// Bit 0x400: a colour matrix; `Some(None)` writes the identity matrix.
    pub matrix_400: Option<Option<[f32; 20]>>,
    pub num_800: Option<f32>,
    pub num_1000: Option<f32>,
    pub byte_2000: Option<u8>,
    /// Bit 0x4000: a transform; `Some(None)` writes only the absent marker.
    pub transform_4000: Option<Option<[f32; 6]>>,
}

impl FilterRecord {
    #[allow(dead_code)] // the hook for the filters package
    pub fn new(kind: u8) -> Self {
        FilterRecord {
            kind, flags: 0, id: 0, num_1: None, color_2: None, num_4: None, num_8: None,
            num_10: None, flags_20: None, num_40: None, icon_100: None, name_200: None,
            matrix_400: None, num_800: None, num_1000: None, byte_2000: None, transform_4000: None,
        }
    }

    fn mask(&self) -> u32 {
        let mut mask = 0;
        let mut set = |present: bool, bit: u32| if present { mask |= bit };
        set(self.num_1.is_some(), 0x1);
        set(self.color_2.is_some(), 0x2);
        set(self.num_4.is_some(), 0x4);
        set(self.num_8.is_some(), 0x8);
        set(self.num_10.is_some(), 0x10);
        set(self.flags_20.is_some(), 0x20);
        set(self.num_40.is_some(), 0x40);
        set(self.icon_100.is_some(), 0x100);
        set(self.name_200.is_some(), 0x200);
        set(self.matrix_400.is_some(), 0x400);
        set(self.num_800.is_some(), 0x800);
        set(self.num_1000.is_some(), 0x1000);
        set(self.byte_2000.is_some(), 0x2000);
        set(self.transform_4000.is_some(), 0x4000);
        mask
    }

    pub fn write(&self, w: &mut Writer) {
        w.u8(self.kind);
        if self.kind == 0 {
            return;
        }
        w.u8(self.flags).u32le(self.id);
        write_mask(w, self.mask());
        let num = |w: &mut Writer, v: Option<f32>| if let Some(v) = v { w.f32le(v); };
        num(w, self.num_1);
        if let Some(c) = self.color_2 { w.u32le(c); }
        num(w, self.num_4);
        num(w, self.num_8);
        num(w, self.num_10);
        if let Some(f) = self.flags_20 { w.u16le(f); }
        num(w, self.num_40);
        if let Some(icon) = self.icon_100 { w.u32le(icon); }
        if let Some(name) = &self.name_200 { w.cstr_wire(name); }
        if let Some(matrix) = self.matrix_400 {
            for v in matrix.unwrap_or(IDENTITY_COLOR_MATRIX) { w.f32le(v); }
        }
        num(w, self.num_800);
        num(w, self.num_1000);
        if let Some(b) = self.byte_2000 { w.u8(b); }
        if let Some(transform) = self.transform_4000 {
            match transform {
                Some(m) => {
                    w.u8(1);
                    for v in m { w.f32le(v); }
                }
                None => { w.u8(0); }
            }
        }
    }

    fn read(r: &mut Reader<'_>) -> Option<Self> {
        let kind = r.u8()?;
        let mut f = Self::new(kind);
        if kind == 0 {
            return Some(f);
        }
        f.flags = r.u8()?;
        f.id = r.u32le()?;
        let mask = read_mask(r)?;
        if mask & !0x7f7f != 0 {
            return None;
        }
        let f32_at = |r: &mut Reader<'_>| r.u32le().map(f32::from_bits);
        if mask & 0x1 != 0 { f.num_1 = Some(f32_at(r)?); }
        if mask & 0x2 != 0 { f.color_2 = Some(r.u32le()?); }
        if mask & 0x4 != 0 { f.num_4 = Some(f32_at(r)?); }
        if mask & 0x8 != 0 { f.num_8 = Some(f32_at(r)?); }
        if mask & 0x10 != 0 { f.num_10 = Some(f32_at(r)?); }
        if mask & 0x20 != 0 { f.flags_20 = Some(r.u16le()?); }
        if mask & 0x40 != 0 { f.num_40 = Some(f32_at(r)?); }
        if mask & 0x100 != 0 { f.icon_100 = Some(r.u32le()?); }
        if mask & 0x200 != 0 { f.name_200 = Some(r.cstr_lossy()?); }
        if mask & 0x400 != 0 {
            let mut m = [0.0; 20];
            for slot in &mut m { *slot = f32_at(r)?; }
            f.matrix_400 = Some(Some(m));
        }
        if mask & 0x800 != 0 { f.num_800 = Some(f32_at(r)?); }
        if mask & 0x1000 != 0 { f.num_1000 = Some(f32_at(r)?); }
        if mask & 0x2000 != 0 { f.byte_2000 = Some(r.u8()?); }
        if mask & 0x4000 != 0 {
            f.transform_4000 = Some(if r.u8()? != 0 {
                let mut m = [0.0; 6];
                for slot in &mut m { *slot = f32_at(r)?; }
                Some(m)
            } else {
                None
            });
        }
        Some(f)
    }
}

/// The 4x5 identity colour matrix (RGBA rows, then the constant row).
pub const IDENTITY_COLOR_MATRIX: [f32; 20] = [
    1.0, 0.0, 0.0, 0.0,
    0.0, 1.0, 0.0, 0.0,
    0.0, 0.0, 1.0, 0.0,
    0.0, 0.0, 0.0, 1.0,
    0.0, 0.0, 0.0, 0.0,
];

pub const IDENTITY_TRANSFORM: [f32; 6] = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0];

/// A mask is one byte when it fits in seven bits, else a u32 with bit 0x80
/// set as the width marker (0x80 carries no payload of its own).
fn write_mask(w: &mut Writer, mask: u32) {
    if mask < 0x80 {
        w.u8(mask as u8);
    } else {
        w.u32le(mask | 0x80);
    }
}

fn read_mask(r: &mut Reader<'_>) -> Option<u32> {
    let first = *r.take(1)?.first()?;
    if first & 0x80 == 0 {
        return Some(u32::from(first));
    }
    r.p -= 1;
    Some(r.u32le()? & !0x80)
}

/// The variable tail of a `0x0026` record. A payload is sent exactly when its
/// value differs from the built-in default, in this bit order:
/// 0x1 infra_luminosity, 0x2 luminosity, 0x4 invisibility, 0x8 pixel_x/y/w/z,
/// 0x10 glide_size, 0x20 transform, 0x40 colour word (RGBA, alpha in the
/// fourth byte), 0x100 blend_mode, 0x200 plane, 0x400 colour matrix,
/// 0x800 filters, 0x1000 render_source then render_target, 0x2000 vis_flags,
/// 0x4000 the second flag word (bit 0 = TILE_MOVER), 0x8000 icon_w/icon_z.
#[derive(Clone, Debug, PartialEq)]
pub struct AppearanceVars {
    pub infra_luminosity: u8,
    pub luminosity: i8,
    pub invisibility: u8,
    /// `pixel_x`, `pixel_y`, `pixel_w`, `pixel_z`.
    pub pixel: [i16; 4],
    pub glide_size: f32,
    /// The six DM matrix components (a..f); `None` is the identity.
    pub transform: Option<[f32; 6]>,
    /// RGBA bytes. Opaque white is the default and is not sent.
    pub color: [u8; 4],
    pub blend_mode: u8,
    pub plane: i16,
    /// A colour matrix that does not reduce to a plain colour.
    pub color_matrix: Option<[f32; 20]>,
    /// `None` when the atom has no filters.
    pub filters: Option<Vec<FilterRecord>>,
    pub render_source: String,
    pub render_target: String,
    pub vis_flags: u16,
    /// Second flag word: `appearance_flags` bit 11 (TILE_MOVER) moves to bit 0.
    pub flags2: u32,
    pub icon_wz: [i16; 2],
}

impl Default for AppearanceVars {
    fn default() -> Self {
        AppearanceVars {
            infra_luminosity: 0,
            luminosity: 0,
            invisibility: 0,
            pixel: [0; 4],
            glide_size: 0.0,
            transform: None,
            color: [255; 4],
            blend_mode: 0,
            plane: 0,
            color_matrix: None,
            filters: None,
            render_source: String::new(),
            render_target: String::new(),
            vis_flags: 0,
            flags2: 0,
            icon_wz: [0; 2],
        }
    }
}

impl AppearanceVars {
    pub fn mask(&self) -> u32 {
        let mut mask = 0u32;
        let mut set = |present: bool, bit: u32| if present { mask |= bit };
        set(self.infra_luminosity != 0, 0x0001);
        set(self.luminosity != 0, 0x0002);
        set(self.invisibility != 0, 0x0004);
        set(self.pixel != [0; 4], 0x0008);
        set(self.glide_size != 0.0, 0x0010);
        set(self.transform.is_some(), 0x0020);
        set(self.color != [255; 4], 0x0040);
        set(self.blend_mode != 0, 0x0100);
        set(self.plane != 0, 0x0200);
        set(self.color_matrix.is_some(), 0x0400);
        set(self.filters.is_some(), 0x0800);
        set(!self.render_source.is_empty() || !self.render_target.is_empty(), 0x1000);
        set(self.vis_flags != 0, 0x2000);
        set(self.flags2 != 0, 0x4000);
        set(self.icon_wz != [0; 2], 0x8000);
        mask
    }

    pub fn write(&self, w: &mut Writer) {
        let mask = self.mask();
        write_mask(w, mask);
        if mask & 0x1 != 0 { w.u8(self.infra_luminosity); }
        if mask & 0x2 != 0 { w.u8(self.luminosity as u8); }
        if mask & 0x4 != 0 { w.u8(self.invisibility); }
        if mask & 0x8 != 0 {
            for value in self.pixel { w.u16le(value as u16); }
        }
        if mask & 0x10 != 0 { w.f32le(self.glide_size); }
        if let Some(transform) = self.transform {
            for value in transform { w.f32le(value); }
        }
        if mask & 0x40 != 0 { w.raw(&self.color); }
        if mask & 0x100 != 0 { w.u8(self.blend_mode); }
        if mask & 0x200 != 0 { w.u16le(self.plane as u16); }
        if let Some(matrix) = self.color_matrix {
            for value in matrix { w.f32le(value); }
        }
        if let Some(filters) = &self.filters {
            w.u8(filters.len().min(255) as u8);
            for filter in filters.iter().take(255) {
                filter.write(w);
            }
        }
        if mask & 0x1000 != 0 {
            w.cstr_wire(&self.render_source).cstr_wire(&self.render_target);
        }
        if mask & 0x2000 != 0 { w.u16le(self.vis_flags); }
        if mask & 0x4000 != 0 { w.u32le(self.flags2); }
        if mask & 0x8000 != 0 {
            w.u16le(self.icon_wz[0] as u16).u16le(self.icon_wz[1] as u16);
        }
    }

    /// Decode a variable tail, including attached filter records.
    fn read(r: &mut Reader<'_>) -> Option<Self> {
        let mask = read_mask(r)?;
        let mut v = AppearanceVars::default();
        let f32_at = |r: &mut Reader<'_>| r.u32le().map(f32::from_bits);
        if mask & 0x1 != 0 { v.infra_luminosity = r.u8()?; }
        if mask & 0x2 != 0 { v.luminosity = r.u8()? as i8; }
        if mask & 0x4 != 0 { v.invisibility = r.u8()?; }
        if mask & 0x8 != 0 {
            for slot in &mut v.pixel { *slot = r.u16le()? as i16; }
        }
        if mask & 0x10 != 0 { v.glide_size = f32_at(r)?; }
        if mask & 0x20 != 0 {
            let mut m = [0.0; 6];
            for slot in &mut m { *slot = f32_at(r)?; }
            v.transform = Some(m);
        }
        if mask & 0x40 != 0 { v.color.copy_from_slice(r.take(4)?); }
        if mask & 0x100 != 0 { v.blend_mode = r.u8()?; }
        if mask & 0x200 != 0 { v.plane = r.u16le()? as i16; }
        if mask & 0x400 != 0 {
            let mut m = [0.0; 20];
            for slot in &mut m { *slot = f32_at(r)?; }
            v.color_matrix = Some(m);
        }
        if mask & 0x800 != 0 {
            let count = usize::from(r.u8()?);
            let mut filters = Vec::with_capacity(count);
            for _ in 0..count {
                filters.push(FilterRecord::read(r)?);
            }
            v.filters = Some(filters);
        }
        if mask & 0x1000 != 0 {
            v.render_source = r.cstr_lossy()?;
            v.render_target = r.cstr_lossy()?;
        }
        if mask & 0x2000 != 0 { v.vis_flags = r.u16le()?; }
        if mask & 0x4000 != 0 { v.flags2 = r.u32le()?; }
        if mask & 0x8000 != 0 {
            v.icon_wz = [r.u16le()? as i16, r.u16le()? as i16];
        }
        Some(v)
    }
}

/// Every field of one `0x0026` record.
#[derive(Clone, Debug, PartialEq)]
pub struct AppearanceRecord {
    pub id: u32,
    pub name: Vec<u8>,
    pub suffix: String,
    pub icon: u32,
    pub icon_state: String,
    pub text: String,
    pub maptext: String,
    /// `maptext_width`, `maptext_height`; 0 is sent as the world icon size.
    pub maptext_size: [u16; 2],
    pub maptext_offset: [i16; 2],
    pub dir: u8,
    /// The appearance word: bit 0 opacity, 1 density, 2 visible, 3-5
    /// luminosity, 6-7 gender, 9 dir-valid, 12-13 mouse_opacity - 1, 14-15
    /// animate_movement with bit 0x400 marking a zero value, 17
    /// preserve-explicit-dir, 21-31 appearance_flags bits 0-10.
    pub word: u32,
    pub pointers: [Pointer; 3],
    pub icon_ref: u32,
    pub verbs: Vec<u32>,
    /// `None` follows [`wide_verb_ids`].
    pub wide_verbs: Option<bool>,
    /// Appearance ids, sorted by layer by the caller; each must already have
    /// been sent to the client.
    pub overlays: Vec<u32>,
    pub underlays: Vec<u32>,
    pub layer: f32,
    pub screen_loc: String,
    pub vars: AppearanceVars,
}

fn put_pointer(w: &mut Writer, pointer: Pointer) {
    match pointer {
        Pointer::Number(2) => { w.u8(2).u32le(0xffff); }
        Pointer::Number(n) => { w.u8(n); }
        Pointer::Appearance(id) => { w.u8(2).u32le(id); }
    }
}

fn read_pointer(r: &mut Reader<'_>) -> Option<Pointer> {
    Some(match r.u8()? {
        2 => match r.u32le()? {
            0xffff => Pointer::Number(2),
            id => Pointer::Appearance(id),
        },
        n => Pointer::Number(n),
    })
}

/// Borrowed wire fields up to the variable tail. Walking member IDs for a
/// publication does not need to allocate a copy of the atom's name or maptext.
struct AppearanceHead<'a> {
    id: u32,
    name: &'a [u8],
    suffix: &'a [u8],
    icon: u32,
    icon_state: &'a [u8],
    text: &'a [u8],
    maptext: &'a [u8],
    maptext_size: [u16; 2],
    maptext_offset: [i16; 2],
    dir: u8,
    word: u32,
    pointers: [Pointer; 3],
    icon_ref: u32,
    verbs: &'a [u8],
    overlays: &'a [u8],
    underlays: &'a [u8],
    layer: f32,
    screen_loc: &'a [u8],
}

impl<'a> AppearanceHead<'a> {
    fn read(r: &mut Reader<'a>, wide_verbs: bool) -> Option<Self> {
        fn array<'b>(r: &mut Reader<'b>, width: usize) -> Option<&'b [u8]> {
            let count = usize::from(r.u16le()?);
            r.take(count * width)
        }
        Some(Self {
            id: r.u32le()?, name: r.cstr()?, suffix: r.cstr()?,
            icon: r.u32le()?, icon_state: r.cstr()?, text: r.cstr()?, maptext: r.cstr()?,
            maptext_size: [r.u16le()?, r.u16le()?],
            maptext_offset: [r.u16le()? as i16, r.u16le()? as i16],
            dir: r.u8()?, word: r.u32le()?,
            pointers: [read_pointer(r)?, read_pointer(r)?, read_pointer(r)?],
            icon_ref: r.u32le()?, verbs: array(r, if wide_verbs { 4 } else { 2 })?,
            overlays: array(r, 4)?, underlays: array(r, 4)?,
            layer: f32::from_bits(r.u32le()?), screen_loc: r.cstr()?,
        })
    }

    fn members(&self) -> impl Iterator<Item = u32> + '_ {
        wire_ids(self.overlays).chain(wire_ids(self.underlays))
    }
}

fn wire_ids(bytes: &[u8]) -> impl Iterator<Item = u32> + '_ {
    bytes.chunks_exact(4).map(|id| u32::from_le_bytes([id[0], id[1], id[2], id[3]]))
}

/// Inspect the ID and low eleven DM appearance flags without copying the
/// arbitrary strings and overlay lists into an owned appearance record.
pub(super) fn appearance_flags(body: &[u8]) -> Option<(u32, u32)> {
    let head = AppearanceHead::read(&mut Reader::new(body), wide_verb_ids())?;
    Some((head.id, head.word >> 21))
}

impl AppearanceRecord {
    fn decode_prefix(body: &[u8], wide_verbs: bool) -> Option<(Self, usize)> {
        let mut r = Reader::new(body);
        let h = AppearanceHead::read(&mut r, wide_verbs)?;
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        let verbs = if wide_verbs {
            wire_ids(h.verbs).collect()
        } else {
            h.verbs.chunks_exact(2).map(|id| u32::from(u16::from_le_bytes([id[0], id[1]]))).collect()
        };
        Some((Self {
            id: h.id, name: h.name.to_vec(), suffix: text(h.suffix), icon: h.icon,
            icon_state: text(h.icon_state), text: text(h.text), maptext: text(h.maptext),
            maptext_size: h.maptext_size, maptext_offset: h.maptext_offset, dir: h.dir,
            word: h.word, pointers: h.pointers, icon_ref: h.icon_ref, verbs, wide_verbs: Some(wide_verbs),
            overlays: wire_ids(h.overlays).collect(), underlays: wire_ids(h.underlays).collect(),
            layer: h.layer, screen_loc: text(h.screen_loc), vars: AppearanceVars::default(),
        }, r.p))
    }

    /// Decode a record. Verb ids are read at the given width.
    pub fn decode(body: &[u8], wide_verbs: bool) -> Option<Self> {
        let (mut record, tail) = Self::decode_prefix(body, wide_verbs)?;
        let mut r = Reader::new(body);
        r.p = tail;
        record.vars = AppearanceVars::read(&mut r)?;
        if !r.is_empty() {
            return None;
        }
        Some(record)
    }

    /// Decode only the fixed fields. Unlike [`Self::decode`] this accepts a tail
    /// containing fields we cannot read, so overlay references stay discoverable.
    pub fn decode_head(body: &[u8], wide_verbs: bool) -> Option<Self> {
        Self::decode_prefix(body, wide_verbs).map(|(record, _)| record)
    }

    /// A captured template as the defaults for a new record. Its verb width
    /// is left to the world.
    pub fn template(template: &[u8]) -> Option<Self> {
        let mut record = Self::decode(template, false)?;
        record.wide_verbs = None;
        Some(record)
    }

    /// Encode. `default_maptext_size` is the world icon size, which replaces a
    /// 0 maptext width or height.
    pub fn encode(&self, default_maptext_size: [u16; 2]) -> Vec<u8> {
        let wide = self.wide_verbs.unwrap_or_else(wide_verb_ids);
        let mut w = Writer::with_capacity(
            64 + self.name.len() + self.icon_state.len() + self.verbs.len() * 4
                + (self.overlays.len() + self.underlays.len()) * 4,
        );
        w.u32le(self.id).raw(&self.name).u8(0).cstr_wire(&self.suffix).u32le(self.icon)
            .cstr_wire(&self.icon_state).cstr_wire(&self.text).cstr_wire(&self.maptext);
        for (size, default) in self.maptext_size.into_iter().zip(default_maptext_size) {
            w.u16le(if size == 0 { default } else { size });
        }
        w.u16le(self.maptext_offset[0] as u16).u16le(self.maptext_offset[1] as u16)
            .u8(self.dir).u32le(self.word);
        for pointer in self.pointers {
            put_pointer(&mut w, pointer);
        }
        w.u32le(self.icon_ref);
        let verbs = &self.verbs[..self.verbs.len().min(usize::from(u16::MAX))];
        w.u16le(verbs.len() as u16);
        for &verb in verbs {
            if wide { w.u32le(verb); } else { w.u16le(verb as u16); }
        }
        for list in [&self.overlays, &self.underlays] {
            let list = &list[..list.len().min(usize::from(u16::MAX))];
            w.u16le(list.len() as u16);
            for &id in list {
                w.u32le(id);
            }
        }
        // Any negative layer (FLOAT_LAYER and friends) goes out as -1.
        w.f32le(if self.layer < 0.0 { -1.0 } else { self.layer });
        w.cstr_wire(&self.screen_loc);
        self.vars.write(&mut w);
        w.into_vec()
    }
}

#[derive(Clone, Debug, Default)]
pub struct AppearanceParams<'a> {
    pub template: &'a [u8],
    pub id: u32,
    pub name: &'a str,
    pub raw_name: Option<&'a [u8]>,
    /// The atom's `suffix`, the cstring DD writes right after `name`.
    pub suffix: &'a str,
    pub icon: u32,
    pub icon_state: &'a str,
    /// The `text` string (the map label).
    pub short: &'a str,
    pub dir: u8,
    pub layer: Option<f32>,
    /// Verb proc ids advertised in the appearance's verb list.
    pub verbs: &'a [u32],
    /// Override the template's appearance word.
    pub aflags: Option<u32>,
    /// `opacity`: bit 0 of the appearance word (DS computes line of sight from it).
    pub opaque: bool,
    /// Override the template's empty `screen_loc`.
    pub screen_loc: Option<&'a str>,
    /// Replace the template's variable tail.
    pub vars: Option<&'a AppearanceVars>,
    /// `(appid, layer)` of each overlay, in the atom's list order. The record
    /// sorts them by layer itself; every one must reach the client first. A null
    /// entry is `(0xffff, NaN)`.
    pub overlays: &'a [(u32, f32)],
    /// `(appid, layer)` of each underlay, in the atom's list order.
    pub underlays: &'a [(u32, f32)],
}

/// One overlay or underlay id list in the order DD writes it: ascending layer.
/// DD bubble-sorts a copy of the list, swapping only on a strictly lower layer,
/// so equal layers keep their order; the underlay copy is taken back to front
/// before sorting. A NaN layer (a null entry) never compares lower.
pub fn sort_layered(items: &[(u32, f32)], reversed: bool) -> Vec<u32> {
    let mut ids: Vec<(u32, f32)> = items.to_vec();
    if reversed {
        ids.reverse();
    }
    loop {
        let mut moved = false;
        for i in (1..ids.len()).rev() {
            if ids[i].1 < ids[i - 1].1 {
                ids.swap(i, i - 1);
                moved = true;
            }
        }
        if !moved {
            break;
        }
    }
    ids.into_iter().map(|(id, _)| id).collect()
}

/// Stock declares cursor appearances, overlays and underlays before their parent.
pub fn referenced_appids(body: &[u8]) -> Vec<u32> {
    let Some(head) = AppearanceHead::read(&mut Reader::new(body), wide_verb_ids()) else {
        return Vec::new();
    };
    head.pointers.iter().filter_map(|pointer| match pointer {
        Pointer::Appearance(id) => Some(*id),
        Pointer::Number(_) => None,
    }).chain(head.members()).collect()
}

/// Stock declares cursor appearances, overlays, underlays, and verb definitions
/// before the appearance that names them (`ServerSendAppearanceMsg`).
pub fn referenced_appids_and_verbs(body: &[u8]) -> (Vec<u32>, Vec<u32>) {
    let wide = wide_verb_ids();
    let Some(head) = AppearanceHead::read(&mut Reader::new(body), wide) else {
        return (Vec::new(), Vec::new());
    };
    let appids = head.pointers.iter().filter_map(|pointer| match pointer {
        Pointer::Appearance(id) => Some(*id),
        Pointer::Number(_) => None,
    }).chain(head.members()).collect();
    let verbs = if wide {
        wire_ids(head.verbs).collect()
    } else {
        head.verbs.chunks_exact(2)
            .map(|id| u32::from(u16::from_le_bytes([id[0], id[1]])))
            .collect()
    };
    (appids, verbs)
}

/// Verb proc IDs listed in a `0x0026` appearance record.
pub fn referenced_verb_ids(body: &[u8]) -> Vec<u32> {
    let wide = wide_verb_ids();
    let Some(head) = AppearanceHead::read(&mut Reader::new(body), wide) else {
        return Vec::new();
    };
    if wide {
        wire_ids(head.verbs).collect()
    } else {
        head.verbs.chunks_exact(2)
            .map(|id| u32::from(u16::from_le_bytes([id[0], id[1]])))
            .collect()
    }
}

/// Build one 0x0026 body from a captured stock template plus head fields.
pub fn appearance(p: &AppearanceParams<'_>) -> Option<Vec<u8>> {
    let mut record = AppearanceRecord::template(p.template)?;
    let template_maptext = record.maptext_size;
    record.id = p.id;
    record.name = p.raw_name.map(<[u8]>::to_vec)
        .unwrap_or_else(|| crate::runtime::text_macro_bytes(p.name));
    record.suffix = p.suffix.to_owned();
    record.icon = p.icon;
    record.icon_state = p.icon_state.to_owned();
    record.text = p.short.to_owned();
    record.dir = p.dir;
    if let Some(layer) = p.layer {
        record.layer = layer;
    }
    record.verbs = p.verbs.to_vec();
    if let Some(word) = p.aflags {
        record.word = word;
    }
    if p.opaque {
        record.word |= 1;
    }
    if let Some(screen_loc) = p.screen_loc {
        record.screen_loc = screen_loc.to_owned();
    }
    if let Some(vars) = p.vars {
        record.vars = vars.clone();
    }
    if !p.overlays.is_empty() || !p.underlays.is_empty() {
        record.overlays = sort_layered(p.overlays, false);
        record.underlays = sort_layered(p.underlays, true);
    }
    Some(record.encode(template_maptext))
}

/// The `text` DS draws for an atom without an icon, when the atom does not
/// set `text` itself.
///
/// Mob records use the icon state when it exists; turf, area and obj records
/// use the atom's name. This is why a turf named `alpha` with `icon_state =
/// "floor"` is labelled `a`, while a mob named `Astelyth` with `icon_state =
/// "player"` is labelled `p`.
pub fn short_label(kind: u8, icon_state: &str, name: &str) -> String {
    let source = if kind == 0x08 && !icon_state.is_empty() {
        icon_state
    } else if !name.is_empty() {
        name
    } else {
        icon_state
    };
    source.chars().next().map(|c| c.to_string()).unwrap_or_default()
}

/// One entry of a DM colour-matrix list, as `color = list(...)` holds it.
#[derive(Clone, Debug, PartialEq)]
pub enum MatrixEntry {
    Num(f32),
    /// A colour string, parsed: RGB and the alpha byte when the string had one.
    Color(Option<([u8; 3], Option<u8>)>),
    /// A nested list of numbers (one row).
    Row(Vec<f32>),
    /// Anything else (reads as 0 where a number is expected).
    Other,
}

/// The colour matrix a `color = list(...)` assignment produces, starting from
/// the atom's current plain colour `rgba`, or `None` when the list is not a
/// colour matrix (or reduces to a plain colour).
///
/// - 9 to 12 numbers fill the RGB rows (rr rg rb, gr gg gb, br bg bb) and then
///   the RGB constants; alpha keeps the current alpha.
/// - 16 or more numbers fill the full 20-entry matrix in order.
/// - 3 to 5 entries are rows: a colour string gives r, g, b (and a, if the
///   string has alpha) divided by 255; a number n zeroes the row and puts
///   n/255 on its diagonal; a nested list gives up to four values.
pub fn color_matrix(entries: &[MatrixEntry], rgba: [u8; 4]) -> Option<ColorValue> {
    let mut m = [0.0f32; 20];
    for i in 0..4 {
        m[i * 5] = f32::from(rgba[i]) / 255.0;
    }
    let num = |e: &MatrixEntry| match e {
        MatrixEntry::Num(n) => *n,
        _ => 0.0,
    };
    let n = entries.len();
    if n == 1 {
        return None;
    }
    if n >= 16 {
        for (slot, e) in m.iter_mut().zip(entries) {
            *slot = num(e);
        }
    } else if (9..=12).contains(&n) {
        let mut at = 0usize;
        for e in entries {
            if at & 3 == 3 {
                at += 1;
            }
            if at == 12 {
                at = 16;
            }
            m[at] = num(e);
            at += 1;
        }
        m[15] = f32::from(rgba[3]) / 255.0;
    } else if (3..=5).contains(&n) {
        for (row, e) in entries.iter().enumerate() {
            let at = row * 4;
            match e {
                MatrixEntry::Num(v) => {
                    m[at..at + 4].fill(0.0);
                    if row < 4 {
                        m[at + row] = v / 255.0;
                    }
                }
                MatrixEntry::Row(values) => {
                    for (k, v) in values.iter().take(4).enumerate() {
                        m[at + k] = *v;
                    }
                }
                MatrixEntry::Color(Some((rgb, alpha))) => {
                    for k in 0..3 {
                        m[at + k] = f32::from(rgb[k]) / 255.0;
                    }
                    if let Some(a) = alpha {
                        m[at + 3] = f32::from(*a) / 255.0;
                    }
                }
                MatrixEntry::Color(None) | MatrixEntry::Other => {}
            }
        }
    } else {
        return None;
    }
    Some(reduce_matrix(m))
}

/// A colour value after a matrix assignment.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ColorValue {
    Plain([u8; 4]),
    Matrix([f32; 20]),
}

/// A matrix with only diagonal entries, each a whole multiple of 1/255, and
/// no constants is a plain colour.
///
/// [rustyond] The engine's exact reduction test (tolerance, out-of-range
/// diagonals) is not settled; this exact-multiple rule is ours.
fn reduce_matrix(m: [f32; 20]) -> ColorValue {
    let mut rgba = [0u8; 4];
    for (i, &v) in m.iter().enumerate() {
        let (row, col) = (i / 4, i % 4);
        if row < 4 && row == col {
            let scaled = v * 255.0;
            let byte = scaled.round();
            if !(0.0..=255.0).contains(&byte) || (scaled - byte).abs() > 1e-3 {
                return ColorValue::Matrix(m);
            }
            rgba[row] = byte as u8;
        } else if v != 0.0 {
            return ColorValue::Matrix(m);
        }
    }
    ColorValue::Plain(rgba)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::world;

    fn check(template: &[u8], id: u32, name: &str, icon: u32, state: &str, short: &str, dir: u8, layer: f32) {
        let got = appearance(&AppearanceParams {
            template, id, name, icon, icon_state: state, short, dir, layer: Some(layer), verbs: &[],
            ..Default::default()
        }).unwrap();
        assert_eq!(got.as_slice(), template, "id {id} name {name:?}");
    }

    #[test]
    fn appearance_name_keeps_article_markers_and_real_replacement_characters() {
        for name in [b"\xff\x15Mothman".to_vec(), b"\xff\x16Mothman".to_vec(),
            "Мотылёк".as_bytes().to_vec(), "�\u{16}Mothman".as_bytes().to_vec()]
        {
            let mut record = AppearanceRecord::template(crate::net::world::APP_MOB).unwrap();
            record.name = name.clone();
            let body = record.encode([32, 32]);
            assert_eq!(&body[4..4 + name.len()], name.as_slice());
            assert_eq!(AppearanceRecord::decode(&body, wide_verb_ids()).unwrap().name, name);
        }
    }

    #[test]
    fn rebuilds_captured_appearances() {
        check(world::APP_MOB, 7, "Astelyth", 1, "player", "p", 2, 4.0);
        check(world::APP_CLIENT, 4, "client", 0xffff, "", "c", 2, 0.0);
        check(world::APP_FLOOR, 2, "floor", 0, "floor", "f", 2, 2.0);
        check(world::APP_AREA, 1, "area", 0xffff, "", "a", 2, 1.0);
        check(world::APP_OBSTACLE, 3, "player", 1, "player", "p", 2, 3.0);
    }

    #[test]
    fn captured_records_round_trip() {
        for template in [
            world::APP_MOB, world::APP_CLIENT, world::APP_FLOOR, world::APP_AREA,
            world::APP_OBSTACLE, world::APP_DIR_EAST, world::APP_DIR_SOUTH,
            world::APP_DIR_WEST, world::APP_DIR_NORTH,
        ] {
            let record = AppearanceRecord::decode(template, false).unwrap();
            assert_eq!(record.encode([32, 32]), template);
        }
        // The area template's tail is luminosity 1 (mask 0x2).
        let area = AppearanceRecord::decode(world::APP_AREA, false).unwrap();
        assert_eq!(area.vars.luminosity, 1);
        assert_eq!(area.pointers, [Pointer::Number(0), Pointer::Number(0), Pointer::Number(1)]);
    }

    #[test]
    fn direction_frames_only_change_direction() {
        check(world::APP_DIR_EAST, 6, "Astelyth", 1, "player", "p", 4, 4.0);
        check(world::APP_DIR_SOUTH, 8, "Astelyth", 1, "player", "p", 2, 4.0);
        check(world::APP_DIR_WEST, 9, "Astelyth", 1, "player", "p", 8, 4.0);
        check(world::APP_DIR_NORTH, 10, "Astelyth", 1, "player", "p", 1, 4.0);
    }

    #[test]
    fn hud_appearance_carries_screen_loc() {
        let got = appearance(&AppearanceParams {
            template: world::APP_OBSTACLE,
            id: 8,
            name: "test",
            icon: 0,
            icon_state: "floor",
            short: "f",
            dir: 2,
            layer: Some(20.0),
            aflags: Some(0x204),
            screen_loc: Some("1,1"),
            ..Default::default()
        }).unwrap();
        assert!(got.ends_with(&[0x00, 0x00, 0xa0, 0x41, b'1', b',', b'1', 0x00, 0x00]));
    }

    #[test]
    fn var_tail_widths_and_order() {
        let vars = AppearanceVars {
            luminosity: 3,
            color: [255, 255, 255, 0x80],
            flags2: 1,
            icon_wz: [-2, 5],
            ..Default::default()
        };
        let got = appearance(&AppearanceParams {
            template: world::APP_OBSTACLE,
            id: 3,
            name: "rock",
            suffix: "x",
            icon: 1,
            icon_state: "",
            short: "r",
            dir: 2,
            layer: Some(-5.0),
            opaque: true,
            vars: Some(&vars),
            ..Default::default()
        }).unwrap();
        // The suffix is a cstring right after the name.
        assert_eq!(&got[4..11], b"rock\0x\0");
        // Mask 0x2 | 0x40 | 0x4000 | 0x8000 (u32 form with 0x80), then the
        // payloads in bit order: luminosity byte, RGBA, high flags word, icon_w/z.
        let mask = 0x0002u32 | 0x0040 | 0x4000 | 0x8000 | 0x80;
        let mut tail = mask.to_le_bytes().to_vec();
        tail.push(3);
        tail.extend_from_slice(&[255, 255, 255, 0x80]);
        tail.extend_from_slice(&1u32.to_le_bytes());
        tail.extend_from_slice(&(-2i16).to_le_bytes());
        tail.extend_from_slice(&5i16.to_le_bytes());
        assert!(got.ends_with(&tail));
        // A negative layer goes out as -1, just before the empty screen_loc.
        let at = got.len() - tail.len() - 1 - 4;
        assert_eq!(&got[at..at + 4], &(-1.0f32).to_le_bytes());
        // Opacity is bit 0 of the flags word (obstacle template word 0x06).
        let text_end = 4 + 5 + 2 + 4 + 1 + 2;
        assert_eq!(got[text_end + 10], 0x07);
    }

    #[test]
    fn overlays_are_layer_sorted_and_parsed_back() {
        let overlays = [(20, 5.0), (21, -1.0), (22, 5.0), (23, -2.0)];
        let underlays = [(30, 1.0), (31, 1.0), (32, 0.5)];
        let got = appearance(&AppearanceParams {
            template: world::APP_OBSTACLE,
            id: 9,
            name: "player",
            icon: 1,
            icon_state: "player",
            short: "p",
            dir: 2,
            layer: Some(3.0),
            verbs: &[7],
            overlays: &overlays,
            underlays: &underlays,
            ..Default::default()
        }).unwrap();
        // Stable by layer; underlays are taken back to front first.
        assert_eq!(referenced_appids(&got), vec![23, 21, 20, 22, 32, 31, 30]);
        let plain = appearance(&AppearanceParams {
            template: world::APP_OBSTACLE,
            id: 9,
            name: "player",
            icon: 1,
            icon_state: "player",
            short: "p",
            dir: 2,
            layer: Some(3.0),
            verbs: &[7],
            ..Default::default()
        }).unwrap();
        assert!(referenced_appids(&plain).is_empty());
        assert_eq!(got.len(), plain.len() + 7 * 4);
        // The layer, screen_loc and var mask follow the lists unchanged.
        assert!(got.ends_with(&plain[plain.len() - 6..]));
    }

    #[test]
    fn wide_verb_ids_round_trip_in_appearance_record() {
        let mut record = AppearanceRecord::template(world::APP_OBSTACLE).unwrap();
        record.wide_verbs = Some(true);
        record.verbs = vec![7, 67_730, 70_805, 75_640];
        let body = record.encode([32, 32]);
        let decoded = AppearanceRecord::decode(&body, true).unwrap();
        assert_eq!(decoded.verbs, vec![7, 67_730, 70_805, 75_640]);
    }

    #[test]
    fn vis_flags_ride_after_render_targets() {
        // Mask bits are written in order: 0x1000 render_source/target, then 0x2000
        // vis_flags as a u16 (Fugue `dec_s2c_0026_appearance.cpp` varWidth).
        let vars = AppearanceVars { render_target: "t".into(), vis_flags: 0x81, ..Default::default() };
        let mut w = Writer::new();
        vars.write(&mut w);
        assert_eq!(w.into_vec(), vec![0x80, 0x30, 0x00, 0x00, 0x00, b't', 0x00, 0x81, 0x00]);
    }

    #[test]
    fn short_label_matches_stock() {
        assert_eq!(short_label(0x08, "player", "Astelyth"), "p");
        assert_eq!(short_label(0x08, "", "client"), "c");
        assert_eq!(short_label(0x0a, "floor", "alpha"), "a");
        assert_eq!(short_label(0x0b, "", "area"), "a");
    }

    #[test]
    fn verb_id_width_follows_the_world() {
        let mut record = AppearanceRecord::template(world::APP_CLIENT).unwrap();
        record.verbs = vec![0x1234, 0x5678];
        // The tail starts at byte 19 in APP_CLIENT, so the verb count is at 40.
        record.wide_verbs = Some(true);
        let wide = record.encode([32, 32]);
        assert_eq!(&wide[40..42], &2u16.to_le_bytes());
        assert_eq!(&wide[42..50], &[0x34, 0x12, 0x00, 0x00, 0x78, 0x56, 0x00, 0x00]);
        assert_eq!(wide.len(), world::APP_CLIENT.len() + 8);
        record.wide_verbs = Some(false);
        let narrow = record.encode([32, 32]);
        assert_eq!(&narrow[42..46], &[0x34, 0x12, 0x78, 0x56]);
        assert_eq!(narrow.len(), world::APP_CLIENT.len() + 4);
        assert_eq!(AppearanceRecord::decode(&narrow, false).unwrap().verbs, vec![0x1234, 0x5678]);
    }

    #[test]
    fn head_fields_in_order() {
        let mut record = AppearanceRecord::template(world::APP_OBSTACLE).unwrap();
        record.suffix = "x".into();
        record.maptext = "<b>hi</b>".into();
        record.maptext_size = [0, 64];
        record.maptext_offset = [-4, 8];
        record.pointers[0] = Pointer::Appearance(77);
        record.overlays = vec![10, 11];
        record.underlays = vec![12];
        record.layer = -2.5;
        let body = record.encode([32, 32]);
        let back = AppearanceRecord::decode(&body, false).unwrap();
        assert_eq!(back.suffix, "x");
        assert_eq!(back.maptext, "<b>hi</b>");
        // A zero width is sent as the world icon size.
        assert_eq!(back.maptext_size, [32, 64]);
        assert_eq!(back.maptext_offset, [-4, 8]);
        assert_eq!(back.pointers[0], Pointer::Appearance(77));
        assert_eq!(back.overlays, vec![10, 11]);
        assert_eq!(back.underlays, vec![12]);
        assert_eq!(back.layer, -1.0);
    }

    #[test]
    fn appearance_text_fields_keep_text_macro_bytes() {
        let mut record = AppearanceRecord::template(world::APP_MOB).unwrap();
        record.maptext = "<span>\u{fffd}\u{16}Corporate Showroom</span>".into();
        record.suffix = "\u{fffd}\u{15}Widget".into();
        let body = record.encode([32, 32]);
        assert!(body.windows(b"\xff\x16Corporate Showroom".len())
            .any(|w| w == b"\xff\x16Corporate Showroom"));
        assert!(body.windows(b"\xff\x15Widget".len())
            .any(|w| w == b"\xff\x15Widget"));
        // Decoding is lossy for raw 0xFF, so the internal marker form survives.
        let back = AppearanceRecord::decode(&body, false).unwrap();
        assert_eq!(back.maptext, "<span>\u{fffd}\u{16}Corporate Showroom</span>");
        assert_eq!(back.suffix, "\u{fffd}\u{15}Widget");
    }

    #[test]
    fn var_tail_order_and_widths() {
        let vars = AppearanceVars {
            infra_luminosity: 3,
            luminosity: 2,
            invisibility: 60,
            pixel: [1, -2, 3, -4],
            glide_size: 8.0,
            transform: Some([2.0, 0.0, 0.0, 0.0, 2.0, 0.0]),
            color: [0x10, 0x20, 0x30, 0x80],
            blend_mode: 2,
            plane: -7,
            color_matrix: Some(IDENTITY_COLOR_MATRIX),
            filters: Some(vec![]),
            render_source: "src".into(),
            render_target: "*tgt".into(),
            vis_flags: 0x0102,
            flags2: 1,
            icon_wz: [5, -6],
        };
        let mut w = Writer::new();
        vars.write(&mut w);
        let b = w.into_vec();
        assert_eq!(&b[..4], &(0xff7fu32 | 0x80).to_le_bytes());
        let mut at = 4;
        let mut take = |n: usize| { let s = b[at..at + n].to_vec(); at += n; s };
        assert_eq!(take(3), [3, 2, 60]);
        assert_eq!(take(8), [1, 0, 0xfe, 0xff, 3, 0, 0xfc, 0xff]);
        assert_eq!(take(4), 8.0f32.to_le_bytes());
        assert_eq!(take(24)[..4], 2.0f32.to_le_bytes());
        assert_eq!(take(4), [0x10, 0x20, 0x30, 0x80]);
        assert_eq!(take(1), [2]);
        assert_eq!(take(2), (-7i16).to_le_bytes());
        assert_eq!(take(80)[..4], 1.0f32.to_le_bytes());
        assert_eq!(take(1), [0]);
        assert_eq!(take(9), *b"src\0*tgt\0");
        assert_eq!(take(2), [2, 1]);
        assert_eq!(take(4), [1, 0, 0, 0]);
        assert_eq!(take(4), [5, 0, 0xfa, 0xff]);
        assert_eq!(at, b.len());
        // Alpha alone travels in the colour word, not in bit 0x1.
        let alpha = AppearanceVars { color: [255, 255, 255, 0x40], ..Default::default() };
        let mut w = Writer::new();
        alpha.write(&mut w);
        assert_eq!(w.into_vec(), [0x40, 0xff, 0xff, 0xff, 0x40]);
    }

    #[test]
    fn filter_record_layout() {
        let mut f = FilterRecord::new(4);
        f.flags = 1;
        f.id = 9;
        f.num_1 = Some(2.0);
        f.name_200 = Some("n".into());
        f.transform_4000 = Some(None);
        let mut w = Writer::new();
        f.write(&mut w);
        let b = w.into_vec();
        assert_eq!(&b[..6], &[4, 1, 9, 0, 0, 0]);
        assert_eq!(&b[6..10], &(0x4201u32 | 0x80).to_le_bytes());
        assert_eq!(&b[10..14], &2.0f32.to_le_bytes());
        assert_eq!(&b[14..], &[b'n', 0, 0]);
        let mut w = Writer::new();
        FilterRecord::new(0).write(&mut w);
        assert_eq!(w.into_vec(), [0]);
    }

    #[test]
    fn appearance_record_round_trips_filters_and_trailing_vars() {
        let mut blur = FilterRecord::new(1);
        blur.flags = 1;
        blur.num_1 = Some(8.0);
        let mut rich = FilterRecord::new(7);
        rich.flags = 1;
        rich.id = 42;
        rich.num_1 = Some(1.5);
        rich.color_2 = Some(0x11223344);
        rich.num_4 = Some(-4.0);
        rich.num_8 = Some(7.0);
        rich.num_10 = Some(2.0);
        rich.flags_20 = Some(3);
        rich.num_40 = Some(0.5);
        rich.icon_100 = Some(123);
        rich.name_200 = Some("mask".into());
        rich.matrix_400 = Some(Some(IDENTITY_COLOR_MATRIX));
        rich.num_800 = Some(9.0);
        rich.num_1000 = Some(10.0);
        rich.byte_2000 = Some(2);
        rich.transform_4000 = Some(Some([1.0, 0.0, 4.0, 0.0, 1.0, -4.0]));
        let mut empty_tf = FilterRecord::new(4);
        empty_tf.flags = 1;
        empty_tf.transform_4000 = Some(None);

        let mut record = AppearanceRecord::template(world::APP_OBSTACLE).unwrap();
        record.vars.plane = -4;
        record.vars.transform = Some([1.35, 0.0, 0.0, 0.0, 1.35, 0.0]);
        record.vars.color = [255, 255, 255, 0];
        record.vars.filters = Some(vec![blur, rich, empty_tf, FilterRecord::new(0)]);
        record.vars.render_source = "*src".into();
        record.vars.render_target = "*tgt".into();
        record.vars.vis_flags = 0x80;
        record.vars.flags2 = 1;
        record.vars.icon_wz = [3, -5];

        let body = record.encode([32, 32]);
        let back = AppearanceRecord::decode(&body, false).expect("filtered appearance decodes");
        assert_eq!(back.vars, record.vars);
        assert_eq!(back.encode([32, 32]), body);
    }

    #[test]
    fn color_matrix_forms() {
        let n = |v: &[f32]| v.iter().map(|&x| MatrixEntry::Num(x)).collect::<Vec<_>>();
        let white = [255; 4];
        // A 9-entry identity reduces back to the plain colour.
        assert_eq!(
            color_matrix(&n(&[1., 0., 0., 0., 1., 0., 0., 0., 1.]), white),
            Some(ColorValue::Plain(white)),
        );
        // Greyscale keeps the current alpha in aa and puts constants in row 5.
        let grey = color_matrix(&n(&[0.3, 0.3, 0.3, 0.6, 0.6, 0.6, 0.1, 0.1, 0.1, 0.5, 0.5, 0.5]),
            [255, 255, 255, 128]).unwrap();
        let ColorValue::Matrix(m) = grey else { panic!() };
        assert_eq!(&m[..4], &[0.3, 0.3, 0.3, 0.0]);
        assert_eq!(m[15], 128.0 / 255.0);
        assert_eq!(&m[16..], &[0.5, 0.5, 0.5, 0.0]);
        // Row strings: red row only, others from the current colour.
        let rows = vec![
            MatrixEntry::Color(Some(([0, 255, 0], None))),
            MatrixEntry::Color(Some(([255, 0, 0], None))),
            MatrixEntry::Num(255.0),
        ];
        let ColorValue::Matrix(m) = color_matrix(&rows, white).unwrap() else { panic!() };
        assert_eq!(&m[..8], &[0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0]);
        assert_eq!(&m[8..12], &[0.0, 0.0, 1.0, 0.0]);
        assert_eq!(color_matrix(&n(&[1., 2.]), white), None);
    }
}
