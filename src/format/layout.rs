//! Class, instance, and complete DMB layout parsing.

use crate::binary::{parse_grid, Header, Reader};

/// The compatibility version DD gates class-record fields on: the second number of
/// `min compatibility` for worlds built by GEN 494..=514 compilers, otherwise the first.
fn class_compat(h: &Header) -> u32 {
    if (494..=514).contains(&h.vgen) { h.rhs } else { h.lhs }
}

/// The world-settings block that follows the map-additional data. DD reads it in a
/// fixed order, with ids two or four bytes wide by the header's large-id flag and
/// fields gated on the file version (GEN) and the first compatibility number (LHS).
pub(crate) struct WorldSettings {
    pub(crate) mob: u32,
    pub(crate) turf: u32,
    pub(crate) area: u32,
    pub(crate) global_initializer: u32,
    /// String id of `world.domain`, which DD uses as the second login-key cipher.
    pub(crate) domain: u32,
    pub(crate) name: u32,
    pub(crate) hub: Option<u32>,
    pub(crate) status: Option<u32>,
    pub(crate) hub_password: Option<u32>,
    pub(crate) tick_millis: u32,
    /// String id of the compiled `/client/script`, if any.
    pub(crate) client_script: Option<u32>,
    pub(crate) control_freak: u16,
    /// `world.view` as `(width, height)` in tiles.
    pub(crate) view_size: (i32, i32),
    pub(crate) tile_w: u16,
    pub(crate) tile_h: u16,
    /// Raw `world.map_format`; bit 15 means icons are not drawn natively (tiled).
    pub(crate) map_format: u16,
    /// Offset of the cache-file table that follows the block.
    pub(crate) end: usize,
}

/// Read the world-settings block at `at`. `map_w` and `map_h` are the grid size:
/// with header flag 0x200 and a map smaller than 22x22 on both axes DD shrinks the
/// view to the map.
pub(crate) fn read_world_settings(data: &[u8], h: &Header, at: usize, map_w: u16, map_h: u16) -> WorldSettings {
    let ver = h.vgen;
    let large = h.large;
    let mut r = Reader::new(data, at);
    let mob = r.id(large);
    let turf = r.id(large);
    let area = r.id(large);
    r.id(large); // world procs
    let global_initializer = r.id(large);
    let domain = r.id(large);
    let name = r.id(large);
    if !large && ver < 0x170 {
        r.id(large);
    }
    let tick_millis = r.u32();
    r.id(large); // client type
    if large || ver >= 0x134 {
        r.id(large); // image type
    }
    if h.lhs >= 0x203 {
        r.u16();
        r.u16();
    }
    r.u8();
    r.u8();
    let control_freak = if large || ver >= 415 { r.u16() } else { 0 };
    r.u8();
    let mut client_script = None;
    if large || ver > 0xE5 {
        let id = r.id(large);
        if id != 0xFFFF && id != u32::MAX {
            client_script = Some(id);
        }
        if ver < 0x1FB {
            r.id(large);
        } else {
            let n = r.u16();
            for _ in 0..n {
                r.id(large);
            }
        }
    }
    // WorldSettings defaults to a radius-5 (11x11) view when the block has none.
    let mut view_size = (11, 11);
    if ver > 0xE7 {
        let raw = r.u16() as i16;
        view_size = if raw < 0x100 {
            // A radius: the view is a (2r+1) square.
            let side = i32::from(raw) * 2 + 1;
            (side, side)
        } else {
            (i32::from(raw >> 8), i32::from(raw & 0xFF))
        };
    }
    let mut hub = None;
    let mut status = None;
    let mut hub_password = None;
    if large {
        hub_password = Some(r.u32());
        status = Some(r.u32());
        r.u32();
        r.u32();
        r.u16();
        r.u32();
        r.u32();
        hub = Some(r.u32());
        r.u32();
        r.u32();
    } else {
        if (0xEB..0x170).contains(&ver) {
            r.u16();
        }
        if (0xEC..0x170).contains(&ver) {
            r.u16();
        }
        if ver > 0x154 {
            hub_password = Some(u32::from(r.u16()));
        }
        if ver > 0x109 {
            status = Some(u32::from(r.u16()));
            r.u32();
            r.u32();
        }
        if ver > 0x10F {
            r.u16();
            r.u16();
            r.u16();
        }
        if ver > 0x113 {
            hub = Some(u32::from(r.u16()));
        }
        if ver >= 0x131 {
            r.u16();
        }
        if ver >= 0x168 {
            r.u16();
        }
    }
    let (tile_w, tile_h, map_format) = if h.lhs >= 0x1C7 {
        (r.u16(), r.u16(), r.u16())
    } else {
        // Worlds built for older servers have no icon_size and use tiled icons.
        (32, 32, 0x8000)
    };
    if h.flags & 0x200 != 0 && map_w < 22 && map_h < 22 {
        view_size = (i32::from(map_w), i32::from(map_h));
    }
    WorldSettings {
        mob,
        turf,
        area,
        global_initializer,
        domain,
        name,
        hub: hub.filter(|&id| id != 0xffff && id != u32::MAX),
        status: status.filter(|&id| id != 0xffff && id != u32::MAX),
        hub_password: hub_password.filter(|&id| id != 0xffff && id != u32::MAX),
        tick_millis,
        client_script,
        control_freak,
        view_size,
        tile_w,
        tile_h,
        map_format,
        end: r.p,
    }
}

/// Eye/vision metadata from DMB sub-block 2 (the mob type table), one entry per mob
/// class. BYOND stores `sight`, `see_infrared`, `see_in_dark` and `see_invisible`
/// here rather than in any class var list.
#[derive(Clone, Copy, Debug)]
pub(crate) struct MobVision {
    /// The sight word: `sight` in the low 16 bits, `see_infrared` at bit 16.
    /// `initial(sight)` reads the whole word (dd.exe: 65540 for `sight = 4`
    /// with `see_infrared = 1`).
    pub(crate) word: u32,
    pub(crate) see_in_dark: u8,
    pub(crate) see_invisible: u8,
}

impl MobVision {
    pub(crate) fn sight(&self) -> u32 {
        self.word & 0xFFFF
    }
    pub(crate) fn see_infrared(&self) -> u32 {
        (self.word >> 16) & 1
    }
}

/// One class record of the DMB class table, in DD's field order (`docs/dmb-format.md`).
pub(crate) struct ClassInfo {
    pub(crate) name: u32,
    pub(crate) parent: u32,
    pub(crate) obj_name: u32,
    /// `desc` (string id, 0xFFFF for none).
    pub(crate) desc: u32,
    pub(crate) icon: u32,
    pub(crate) icon_state: u32,
    /// The class's `dir` (0 when the entry shape carries none).
    pub(crate) dir: u8,
    /// `text` (string id). The compiler writes the first letter of the name when the
    /// class doesn't set one.
    pub(crate) text: u32,
    /// `maptext` (string id, 0xFFFF for none).
    pub(crate) maptext: u32,
    /// `maptext_width`, `maptext_height` (class compat >= 494).
    pub(crate) maptext_size: Option<(i16, i16)>,
    /// `maptext_x`, `maptext_y` (class compat >= 508).
    pub(crate) maptext_offset: Option<(i16, i16)>,
    /// `suffix` (string id, 0xFFFF for none).
    pub(crate) suffix: u32,
    /// The low word of the class flags. Bits: 0x01 opacity, 0x02 density, 0x04
    /// visible (invisibility 0), 0x38 luminosity capped at 7, 0xC0 gender, 0x100
    /// mouse_drop_zone, 0x3000 mouse_opacity, 0xC000 animate_movement, 0x40000
    /// override, and `appearance_flags` from bit 21 on (continuing into `flags_hi`).
    /// The net layer sends this word as the appearance flags.
    pub(crate) flags: u32,
    /// The high word of the class flags (class compat >= 514).
    pub(crate) flags_hi: u32,
    /// Low byte of `flags`: 0x01 opacity, 0x02 density.
    pub(crate) atom_flags: u8,
    /// DMB list id of the verb procs compiled on this class (0xFFFF / u32::MAX if none).
    pub(crate) verbs: u32,
    pub(crate) layer: f32,
    /// A compiled `transform` (a..f), class compat >= 500.
    pub(crate) transform: Option<[f32; 6]>,
    /// A compiled colour-matrix `color`, 20 floats in list order, class compat >= 509.
    pub(crate) color_matrix: Option<[f32; 20]>,
    /// The generated initializer proc id: its code builds list-valued defaults and
    /// runs before `New()`.
    pub(crate) initializer: u32,
    /// DD's initialized-vars list: `u32 varsTableIndex` and a DM value, repeated. A
    /// subclass's assignments to vars declared in DM (`x = 7`).
    pub(crate) overrides: u32,
    /// DD's var table: pairs `(varsTableIndex, flag)` for the vars the class declares.
    pub(crate) var_list: u32,
    /// DD's overriding-vars list: a string id (the built-in var's name) and a DM value,
    /// repeated. Compiled overrides of built-in vars that have no class entry field
    /// (`luminosity`, `invisibility`, `plane`, `alpha`, `color`, `pixel_*`,
    /// `screen_loc`, `glide_size`, `step_size`, ...).
    pub(crate) builtin_overrides: u32,
    pub(crate) entry_off: usize,
}

impl ClassInfo {
    /// The 64-bit class flags word.
    pub(crate) fn flags64(&self) -> u64 {
        u64::from(self.flags) | (u64::from(self.flags_hi) << 32)
    }
}

/// One class record in DD's field order. Fields are gated on the file version and on
/// `class_compat`; ids are two or four bytes wide by the header's large-id flag. At
/// GEN 516 with class compat 514 this is a 56-byte record in small-id files and an
/// 88-byte one in large-id files, plus 4 when `dmSpecialType` is 0x0F, 24 with a
/// transform and 80 with a colour matrix.
fn parse_class(data: &[u8], h: &Header, r: &mut Reader) -> Option<ClassInfo> {
    let large = h.large;
    let compat = class_compat(h);
    let entry_off = r.p;
    let name = r.id(large);
    let parent = r.id(large);
    let obj_name = r.id(large);
    let desc = r.id(large);
    let icon = r.id(large);
    let icon_state = r.id(large);
    let dir = r.u8();
    if h.vgen >= 307 && r.u8() == 0x0F {
        r.u32();
    }
    let text = r.id(large);
    let (mut maptext, mut maptext_size, mut maptext_offset) = (0xFFFF, None, None);
    if compat >= 494 {
        maptext = r.id(large);
        maptext_size = Some((r.u16() as i16, r.u16() as i16));
        if compat >= 508 {
            maptext_offset = Some((r.u16() as i16, r.u16() as i16));
        }
    }
    let suffix = r.id(large);
    let (mut flags, flags_hi) = if h.vgen >= 306 {
        let low = r.u32();
        (low, if compat >= 514 { r.u32() } else { 0 })
    } else {
        (u32::from(r.u8()), 0)
    };
    // Files before GEN 318 had one bit where later ones have 0xC000.
    if h.vgen < 318 && flags & 0x400 != 0 {
        flags |= 0xC000;
    }
    let verbs = r.id(large);
    r.id(large); // procs
    let initializer = r.id(large);
    let overrides = r.id(large);
    let var_list = r.id(large);
    if compat >= 514 {
        r.id(large);
    }
    let layer = if h.vgen >= 267 { r.f32() } else { -1.0 };
    let transform = (compat >= 500 && r.u8() != 0).then(|| std::array::from_fn(|_| r.f32()));
    let color_matrix = (compat >= 509 && r.u8() != 0).then(|| std::array::from_fn(|_| r.f32()));
    let builtin_overrides = if h.vgen >= 306 { r.id(large) } else { 0xFFFF };
    if r.p > data.len() {
        return None;
    }
    Some(ClassInfo {
        name,
        parent,
        obj_name,
        desc,
        icon,
        icon_state,
        dir,
        text,
        maptext,
        maptext_size,
        maptext_offset,
        suffix,
        flags,
        flags_hi,
        atom_flags: flags as u8,
        verbs,
        layer,
        transform,
        color_matrix,
        initializer,
        overrides,
        var_list,
        builtin_overrides,
        entry_off,
    })
}

pub(crate) fn parse_classes(data: &[u8], h: &Header, off: usize) -> Option<(Vec<ClassInfo>, usize)> {
    let mut r = Reader::new(data, off);
    let n = r.id(h.large) as usize;
    if n == 0 || n > 1_000_000 {
        return None;
    }
    let mut out = Vec::with_capacity(n.min(65536));
    for _ in 0..n {
        out.push(parse_class(data, h, &mut r)?);
    }
    Some((out, r.p))
}

pub(crate) struct Layout {
    pub(crate) class_list: Vec<ClassInfo>,
    pub(crate) inst_list: Vec<(u8, u32)>,
    pub(crate) instance_initializers: Vec<u32>,
    pub(crate) classes: usize,
    pub(crate) class_count: usize,
    pub(crate) mobtypes: usize,
    pub(crate) mobtype_count: usize,
    pub(crate) mob_classes: Vec<u32>,
    /// Extended sight/see_in_dark/see_invisible values, indexed by class id.
    /// Only classes with DMB mob-type entries are present.
    pub(crate) mob_vision: Vec<Option<MobVision>>,
    pub(crate) mob_keys: Vec<Option<u32>>,
    pub(crate) strings: usize,
    pub(crate) string_count: usize,
    pub(crate) lists: usize,
    pub(crate) procs: usize,
    pub(crate) vars: usize,
    pub(crate) sb7: usize,
    /// DMB verb-argument proc ids, indexed by a c2s 0x003f / 0x0039 `Filter`.
    pub(crate) argprocs: Vec<u32>,
    pub(crate) instances: usize,
    pub(crate) instances_end: usize,
    pub(crate) map_add: Vec<(u16, u32)>,
    /// Index into `mob_classes` holding the DMB's `world.mob` default.
    pub(crate) world_mob: u32,
    pub(crate) view_size: (i32, i32),
    pub(crate) world_name: u32,
    pub(crate) world_hub: Option<u32>,
    pub(crate) world_status: Option<u32>,
    pub(crate) world_hub_password: Option<u32>,
    /// String id of `world.domain`, used to decode member login records.
    pub(crate) world_domain: u32,
    pub(crate) world_turf: u32,
    pub(crate) world_area: u32,
    pub(crate) global_initializer: u32,
    pub(crate) tick_millis: u32,
    /// String id of the `/client/script` text stored in the world-defaults tail.
    pub(crate) client_script: Option<u32>,
    pub(crate) control_freak: u16,
    /// Raw `world.icon_size` components from the world-defaults tail.
    pub(crate) tile_w: u16,
    pub(crate) tile_h: u16,
    /// Raw `world.map_format` from the world-defaults tail. `TILED_ICON_MAP`
    /// appears here as `0x8000`.
    pub(crate) map_format: u16,
    /// Offset of the cache-file table that ends the file (after the world block).
    /// The corpus test checks it lands exactly on the table.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) cache_table: usize,
}

pub(crate) fn skip_string_entry(data: &[u8], base: usize, p: &mut usize) -> Option<()> {
    let mut total = 0usize;
    loop {
        if *p + 2 > data.len() {
            return None;
        }
        let lp = *p;
        let raw = u16::from_le_bytes([data[*p], data[*p + 1]]);
        *p += 2;
        let len = (raw ^ (((lp - base) & 0xFFFF) as u16)) as usize;
        if len == 0xFFFF {
            total += 0xFFFF;
            continue;
        }
        total += len;
        break;
    }
    if *p + total > data.len() {
        return None;
    }
    *p += total;
    Some(())
}

pub(crate) fn compute_layout(data: &[u8], h: &Header) -> Option<Layout> {
    let debug = std::env::var_os("DM_DEBUG_LAYOUT").is_some();
    let (map_w, map_h, _, _, post_str) = parse_grid(data, h);
    if debug { eprintln!("[layout] post_str=0x{:x}", post_str); }
    let mut r = Reader::new(data, post_str);

    // classes
    let classes = r.p;
    let class_count = r.id(h.large) as usize;
    if class_count == 0 || class_count > 1_000_000 {
        return None;
    }
    let mut class_list: Vec<ClassInfo> = Vec::with_capacity(class_count.min(65536));
    for _ in 0..class_count {
        class_list.push(parse_class(data, h, &mut r)?);
    }

    if debug { eprintln!("[layout] classes_end=0x{:x}", r.p); }

    // mobtypes
    let mobtypes = r.p;
    let mobtype_count = r.id(h.large) as usize;
    if mobtype_count > 1_000_000 {
        return None;
    }
    let mut mob_classes = Vec::with_capacity(mobtype_count);
    let mut mob_vision = vec![None; class_list.len()];
    let mut mob_keys = vec![None; class_list.len()];
    for _ in 0..mobtype_count {
        let clazz = r.id(h.large);
        mob_classes.push(clazz);
        let key_str = r.id(h.large);
        if key_str != 0xFFFF && key_str != u32::MAX
            && let Some(entry) = mob_keys.get_mut(clazz as usize)
        {
            *entry = Some(key_str);
        }
        // DD: a byte; with bit 7 set a u32 sight word (its bit 7 cleared) and the
        // see_in_dark and see_invisible bytes follow. Without it see_in_dark is 2
        // and see_invisible is bit 1 of the byte (dd.exe: `sight = 2` reads
        // `see_invisible` 1).
        let sf = r.u8();
        let vision = if sf & 0x80 != 0 {
            let word = r.u32() & !0x80;
            let see_in_dark = r.u8();
            let see_invisible = r.u8();
            MobVision { word, see_in_dark, see_invisible }
        } else {
            MobVision { word: u32::from(sf), see_in_dark: 2, see_invisible: (sf >> 1) & 1 }
        };
        if let Some(entry) = mob_vision.get_mut(clazz as usize) {
            *entry = Some(vision);
        }
        if r.p > data.len() {
            return None;
        }
    }

    if debug { eprintln!("[layout] mobtypes_end=0x{:x} count={}", r.p, mobtype_count); }

    // strings
    let strings = r.p;
    let string_count = r.id(h.large) as usize;
    if string_count > 4_000_000 {
        return None;
    }
    let mut sp = r.p;
    for _ in 0..string_count {
        skip_string_entry(data, h.base, &mut sp)?;
    }
    if debug { eprintln!("[layout] strings_end=0x{:x} count={}", sp, string_count); }

    // string table hash
    if h.vgen >= 468 && sp + 4 <= data.len() {
        sp += 4;
    }

    // lists
    let lists = sp;
    if debug { eprintln!("[layout] lists=0x{:x}", lists); }
    let mut lr = Reader::new(data, lists);
    let list_count = lr.id(h.large) as usize;
    if list_count == 0 || list_count > 4_000_000 {
        return None;
    }
    for _ in 0..list_count {
        let n = lr.u16() as usize;
        for _ in 0..n {
            lr.id(h.large);
        }
        if lr.p > data.len() {
            return None;
        }
    }

    // procs
    let procs = lr.p;
    let mut pr = Reader::new(data, procs);
    let proc_count = pr.id(h.large) as usize;
    if proc_count == 0 || proc_count > 1_000_000 {
        return None;
    }
    for _ in 0..proc_count {
        if h.vgen >= 224 || h.large {
            pr.id(h.large);
        }
        pr.id(h.large);
        pr.id(h.large);
        pr.id(h.large);
        pr.u8();
        pr.u8();
        let flags = pr.u8();
        if flags >= 0x80 {
            pr.u32();
            pr.u8();
        }
        pr.id(h.large);
        pr.id(h.large);
        pr.id(h.large);
        if pr.p > data.len() {
            return None;
        }
    }

    // vars
    let vars = pr.p;
    let mut vr = Reader::new(data, vars);
    let var_count = vr.id(h.large) as usize;
    if var_count > 1_000_000 {
        return None;
    }
    for _ in 0..var_count {
        vr.u8();
        vr.u32();
        vr.id(h.large);
    }
    if h.vgen >= 512 && h.lhs >= 512 {
        vr.u32();
    }

    // sb7
    let sb7 = vr.p;
    let mut sr = Reader::new(data, sb7);
    let sb7_count = sr.id(h.large) as usize;
    if sb7_count > 1_000_000 {
        return None;
    }
    let mut argprocs = Vec::with_capacity(sb7_count.min(65536));
    for _ in 0..sb7_count {
        argprocs.push(sr.id(h.large));
    }

    // instances
    let instances = sr.p;
    let mut ir = Reader::new(data, instances);
    let inst_count = ir.id(h.large) as usize;
    if inst_count > 1_000_000 {
        return None;
    }
    let mut inst_list: Vec<(u8, u32)> = Vec::with_capacity(inst_count.min(65536));
    let mut instance_initializers = Vec::with_capacity(inst_count);
    for _ in 0..inst_count {
        let tag = ir.u8();
        let val = ir.u32();
        instance_initializers.push(ir.id(h.large));
        if ir.p > data.len() {
            return None;
        }
        let class_id = if tag == 0x08 {
            *mob_classes.get(val as usize)?
        } else {
            val
        };
        inst_list.push((tag, class_id));
    }

    let mut map_add: Vec<(u16, u32)> = Vec::new();
    let map_add_start = ir.p;
    let mut map_add_end = map_add_start;
    if map_add_start + 4 <= data.len() {
        let mut mr = Reader::new(data, map_add_start);
        let mac = mr.u32() as usize;
        if mac <= 4_000_000 {
            for _ in 0..mac {
                let off = mr.u16();
                let inst = mr.id(h.large);
                map_add.push((off, inst));
                if mr.p > data.len() {
                    map_add.clear();
                    break;
                }
            }
            map_add_end = mr.p;
        }
    }
    if debug { eprintln!("[layout] map_add_end=0x{:x}", map_add_end); }
    let world = read_world_settings(data, h, map_add_end, map_w, map_h);
    if debug {
        eprintln!(
            "[layout] view_size=({},{}) icon_size={}x{} map_format={} cache_table=0x{:x}",
            world.view_size.0, world.view_size.1, world.tile_w, world.tile_h, world.map_format, world.end
        );
    }
    Some(Layout {
        class_list,
        inst_list,
        instance_initializers,
        classes,
        class_count,
        mobtypes,
        mobtype_count,
        mob_classes,
        mob_vision,
        mob_keys,
        strings,
        string_count,
        lists,
        procs,
        vars,
        sb7,
        argprocs,
        instances,
        instances_end: ir.p,
        map_add,
        world_mob: world.mob,
        view_size: world.view_size,
        world_name: world.name,
        world_hub: world.hub,
        world_status: world.status,
        world_hub_password: world.hub_password,
        world_domain: world.domain,
        world_turf: world.turf,
        world_area: world.area,
        global_initializer: world.global_initializer,
        tick_millis: world.tick_millis,
        client_script: world.client_script,
        control_freak: world.control_freak,
        tile_w: world.tile_w,
        tile_h: world.tile_h,
        map_format: world.map_format,
        cache_table: world.end,
    })
}

/// Build a usable layout when the pre-string tables cannot be walked (GEN 516
/// small-ID worlds have an undocumented mobtype layout), but the string and
/// table boundaries were found by `--auto`. Only the tail after the list table
/// is parsed here; class records come from `parse_classes`.
pub(crate) fn compute_layout_from_offsets(
    data: &[u8],
    h: &Header,
    class_list: Vec<ClassInfo>,
    classes: usize,
    string_start: usize,
    string_count: usize,
    lists: usize,
    procs: usize,
) -> Option<Layout> {
    let debug = std::env::var_os("DM_DEBUG_LAYOUT").is_some();
    let mut lr = Reader::new(data, lists);
    let list_count = lr.id(h.large) as usize;
    if list_count == 0 || list_count > 4_000_000 {
        return None;
    }
    for _ in 0..list_count {
        let n = lr.u16() as usize;
        for _ in 0..n {
            lr.id(h.large);
        }
        if lr.p > data.len() {
            return None;
        }
    }

    let mut pr = Reader::new(data, procs);
    let proc_count = pr.id(h.large) as usize;
    if proc_count == 0 || proc_count > 1_000_000 {
        return None;
    }
    for _ in 0..proc_count {
        if h.vgen >= 224 || h.large {
            pr.id(h.large);
        }
        pr.id(h.large);
        pr.id(h.large);
        pr.id(h.large);
        pr.u8();
        pr.u8();
        let flags = pr.u8();
        if flags >= 0x80 {
            pr.u32();
            pr.u8();
        }
        pr.id(h.large);
        pr.id(h.large);
        pr.id(h.large);
        if pr.p > data.len() {
            return None;
        }
    }

    let vars = pr.p;
    let mut vr = Reader::new(data, vars);
    let var_count = vr.id(h.large) as usize;
    if var_count > 1_000_000 {
        return None;
    }
    for _ in 0..var_count {
        vr.u8();
        vr.u32();
        vr.id(h.large);
    }
    if h.vgen >= 512 && h.lhs >= 512 {
        vr.u32();
    }

    let sb7 = vr.p;
    let mut sr = Reader::new(data, sb7);
    let sb7_count = sr.id(h.large) as usize;
    if sb7_count > 1_000_000 {
        return None;
    }
    let mut argprocs = Vec::with_capacity(sb7_count.min(65536));
    for _ in 0..sb7_count {
        argprocs.push(sr.id(h.large));
    }

    let instances = sr.p;
    let mut ir = Reader::new(data, instances);
    let inst_count = ir.id(h.large) as usize;
    if inst_count > 1_000_000 {
        return None;
    }
    let mut inst_list = Vec::with_capacity(inst_count.min(65536));
    let mut instance_initializers = Vec::with_capacity(inst_count);
    for _ in 0..inst_count {
        let tag = ir.u8();
        let val = ir.u32();
        instance_initializers.push(ir.id(h.large));
        if ir.p > data.len() {
            return None;
        }
        // Without a mobtype table, a mob instance's `val` is already the class
        // id in the small-ID profile.
        inst_list.push((tag, val));
    }

    let mut map_add = Vec::new();
    let map_add_start = ir.p;
    let mut map_add_end = map_add_start;
    if map_add_start + 4 <= data.len() {
        let mut mr = Reader::new(data, map_add_start);
        let mac = mr.u32() as usize;
        if mac <= 4_000_000 {
            for _ in 0..mac {
                let off = mr.u16();
                let inst = mr.id(h.large);
                map_add.push((off, inst));
                if mr.p > data.len() {
                    map_add.clear();
                    break;
                }
            }
            map_add_end = mr.p;
        }
    }

    if debug { eprintln!("[layout] map_add_end=0x{:x}", map_add_end); }
    let id_bytes = if h.large { 4 } else { 2 };
    let (map_w, map_h, _, _, _) = parse_grid(data, h);
    let world = read_world_settings(data, h, map_add_end, map_w, map_h);
    if debug {
        eprintln!(
            "[layout] view_size=({},{}) icon_size={}x{} map_format={} cache_table=0x{:x}",
            world.view_size.0, world.view_size.1, world.tile_w, world.tile_h, world.map_format, world.end
        );
    }

    let class_count = class_list.len();
    Some(Layout {
        class_list,
        inst_list,
        instance_initializers,
        classes,
        class_count,
        mobtypes: 0,
        mobtype_count: 0,
        mob_classes: Vec::new(),
        mob_vision: Vec::new(),
        mob_keys: Vec::new(),
        strings: string_start.saturating_sub(id_bytes),
        string_count,
        lists,
        procs,
        vars,
        sb7,
        argprocs,
        instances,
        instances_end: ir.p,
        map_add,
        world_mob: world.mob,
        view_size: world.view_size,
        world_name: world.name,
        world_hub: world.hub,
        world_status: world.status,
        world_hub_password: world.hub_password,
        world_domain: world.domain,
        world_turf: world.turf,
        world_area: world.area,
        global_initializer: world.global_initializer,
        tick_millis: world.tick_millis,
        client_script: world.client_script,
        control_freak: world.control_freak,
        tile_w: world.tile_w,
        tile_h: world.tile_h,
        map_format: world.map_format,
        cache_table: world.end,
    })
}

#[cfg(test)]
mod tests {
    use super::{class_compat, parse_class, parse_classes, read_world_settings};
    use crate::binary::{Header, Reader};

    /// A GEN 516 class record in DD's order: 56 bytes with small ids, 88 with large
    /// ones, longer by 4 for a 0x0F special type and by 24 for a transform.
    fn class_516(large: bool, special: bool, transform: bool) -> Block {
        let mut b = Block(Vec::new(), large);
        for id in [10, 11, 12, 13, 14, 15] {
            b.id(id); // name, parent, objName, desc, icon, icon_state
        }
        b.u8(4); // dir
        if special {
            b.u8(0x0F).u32(7);
        } else {
            b.u8(1);
        }
        b.id(16).id(17).u16(64).u16(48).u16(0xFFFB).u16(6).id(18); // text, maptext, sizes, suffix
        b.u32(0x0100_515B).u32(1); // flags, high flags
        for id in [19, 20, 21, 22, 23, 24] {
            b.id(id); // verbs, procs, initializer, initialized vars, var table, extra
        }
        b.u32(5.0f32.to_bits()).u8(u8::from(transform));
        if transform {
            for _ in 0..6 {
                b.u32(1.0f32.to_bits());
            }
        }
        b.u8(0).id(25); // no colour matrix, overriding vars
        b
    }

    /// One class record laid out for `h`, with the optional fields DD's gates admit.
    /// Ids count up from 1 in record order so every read can be traced to its slot.
    fn class_record(h: &Header, transform: bool, colour: bool) -> Vec<u8> {
        let compat = class_compat(h);
        let mut b = Block(Vec::new(), h.large);
        let mut next = 0u32;
        let mut id = |b: &mut Block| {
            next += 1;
            b.id(next);
        };
        for _ in 0..6 {
            id(&mut b); // name parent obj_name desc icon icon_state
        }
        b.u8(4).u8(0x0F).u32(0x10); // dir, special type escape
        id(&mut b); // text
        if compat >= 494 {
            id(&mut b); // maptext
            b.u16(32).u16(32);
            if compat >= 508 {
                b.u16(0).u16(0);
            }
        }
        id(&mut b); // suffix
        b.u32(0x0402);
        if compat >= 514 {
            b.u32(0x8000_0000);
        }
        for _ in 0..5 {
            id(&mut b); // verbs procs initializer init_vars var_table
        }
        if compat >= 514 {
            b.id(0xFFFF);
        }
        b.u32(3.5f32.to_bits());
        if compat >= 500 {
            b.u8(transform as u8);
            if transform {
                for _ in 0..6 {
                    b.u32(1.0f32.to_bits());
                }
            }
        }
        if compat >= 509 {
            b.u8(colour as u8);
            if colour {
                for _ in 0..20 {
                    b.u32(0);
                }
            }
        }
        b.id(77); // var overrides
        b.0
    }

    #[test]
    fn class_records_for_every_compat_gate() {
        // (GEN, LHS, RHS): class compat is RHS for GEN 494..=514, else LHS.
        for (vgen, lhs, rhs, compat) in [
            (516, 514, 468, 514),
            (516, 516, 516, 516),
            (515, 514, 468, 514),
            (514, 514, 468, 468),
            (514, 514, 499, 499),
            (514, 514, 507, 507),
            (514, 514, 508, 508),
            (513, 513, 513, 513),
            (495, 468, 468, 468),
            (493, 514, 468, 514),
        ] {
            for large in [false, true] {
                let h = Header { vgen, lhs, rhs, large, ..Header::default() };
                assert_eq!(class_compat(&h), compat);
                let mut data = Block(Vec::new(), large);
                data.id(2);
                data.0.extend(class_record(&h, true, true));
                data.0.extend(class_record(&h, false, false));
                let end = data.0.len();
                data.0.extend([0xAA; 8]);
                let (classes, at) = parse_classes(&data.0, &h, 0).unwrap();
                assert_eq!(at, end, "GEN {vgen} {lhs} {rhs} large={large}");
                for c in &classes {
                    let k = if compat >= 494 { 1 } else { 0 };
                    assert_eq!((c.name, c.parent, c.obj_name, c.desc, c.icon, c.icon_state), (1, 2, 3, 4, 5, 6));
                    assert_eq!((c.text, c.suffix), (7, 8 + k));
                    assert_eq!((c.dir, c.flags, c.atom_flags), (4, 0x0402, 2));
                    assert_eq!((c.initializer, c.overrides, c.var_list), (11 + k, 12 + k, 13 + k));
                    assert_eq!(c.layer, 3.5);
                    assert_eq!(c.builtin_overrides, 77);
                }
            }
        }
    }

    #[test]
    fn old_class_records_widen_the_flag_bit() {
        // GEN 306..=317 files have one bit (0x400) for what later files store as 0xC000.
        let h = Header { vgen: 310, lhs: 300, rhs: 300, ..Header::default() };
        let mut b = Block(Vec::new(), false);
        b.u16(1);
        for _ in 0..6 {
            b.u16(1);
        }
        b.u8(0).u8(1).u16(1).u16(1).u32(0x400);
        for _ in 0..5 {
            b.u16(1);
        }
        b.u32(0).u16(0xFFFF);
        let (classes, at) = parse_classes(&b.0, &h, 0).unwrap();
        assert_eq!(at, b.0.len());
        assert_eq!(classes[0].flags, 0xC400);
    }

    #[test]
    fn class_records_516_both_widths() {
        for (large, base) in [(false, 56), (true, 88)] {
            let h = Header { vgen: 516, lhs: 516, rhs: 516, large, ..Header::default() };
            for (special, transform) in [(false, false), (true, false), (false, true)] {
                let b = class_516(large, special, transform);
                let mut r = Reader::new(&b.0, 0);
                let c = parse_class(&b.0, &h, &mut r).unwrap();
                let size = base + if special { 4 } else { 0 } + if transform { 24 } else { 0 };
                assert_eq!(r.p, size, "large={large} special={special} transform={transform}");
                assert_eq!((c.name, c.parent, c.obj_name, c.desc, c.icon, c.icon_state), (10, 11, 12, 13, 14, 15));
                assert_eq!((c.dir, c.text, c.maptext, c.suffix), (4, 16, 17, 18));
                assert_eq!((c.maptext_size, c.maptext_offset), (Some((64, 48)), Some((-5, 6))));
                assert_eq!((c.flags, c.flags_hi, c.atom_flags), (0x0100_515B, 1, 0x5B));
                assert_eq!((c.initializer, c.overrides, c.var_list, c.builtin_overrides), (21, 22, 23, 25));
                assert_eq!(c.layer, 5.0);
                assert_eq!(c.transform, transform.then_some([1.0; 6]));
            }
        }
    }

    /// Little-endian writer for synthetic world blocks.
    struct Block(Vec<u8>, bool);
    impl Block {
        fn u8(&mut self, v: u8) -> &mut Self { self.0.push(v); self }
        fn u16(&mut self, v: u16) -> &mut Self { self.0.extend_from_slice(&v.to_le_bytes()); self }
        fn u32(&mut self, v: u32) -> &mut Self { self.0.extend_from_slice(&v.to_le_bytes()); self }
        fn id(&mut self, v: u32) -> &mut Self { if self.1 { self.u32(v) } else { self.u16(v as u16) } }
    }

    /// The block in DD's field order for a GEN 516 file, up to and including the view.
    fn block_516(large: bool, lhs: u32, script: u32, view: u16) -> Block {
        let mut b = Block(Vec::new(), large);
        for id in [678, 21746, 22631, 31683, 80024, 0xFFFF, 707] {
            b.id(id);
        }
        b.u32(50).id(21966).id(23180);
        if lhs >= 0x203 {
            b.u16(516).u16(0);
        }
        b.u8(0).u8(1).u16(0x1234).u8(0).id(script).u16(0).u16(view);
        b
    }

    #[test]
    fn world_settings_large_block_like_tgstation() {
        let h = Header { vgen: 516, lhs: 516, rhs: 516, large: true, flags: 0x61E6_050D, ..Header::default() };
        let mut b = block_516(true, 516, 87808, 0x0F0F);
        b.u32(321705).u32(0xFFFF).u32(0).u32(0).u16(0).u32(0xFFFF).u32(0xFFFF).u32(706).u32(142).u32(1);
        b.u16(32).u16(32).u16(2);
        let end = b.0.len();
        b.u32(0);
        let w = read_world_settings(&b.0, &h, 0, 255, 255);
        assert_eq!(
            (w.mob, w.turf, w.area, w.global_initializer, w.domain, w.name),
            (678, 21746, 22631, 80024, 0xffff, 707)
        );
        assert_eq!(w.tick_millis, 50);
        assert_eq!(w.client_script, Some(87808));
        assert_eq!(w.control_freak, 0x1234);
        assert_eq!(w.hub, Some(706));
        assert_eq!(w.view_size, (15, 15));
        assert_eq!((w.tile_w, w.tile_h, w.map_format), (32, 32, 2));
        assert_eq!(w.end, end);
    }

    #[test]
    fn world_settings_narrow_block() {
        let h = Header { vgen: 516, lhs: 514, rhs: 468, ..Header::default() };
        // "19x13" is packed as width << 8 | height.
        let mut b = block_516(false, 514, 437, 0x130D);
        b.u16(0xFFFF).u16(0xFFFF).u32(0).u32(0).u16(30).u16(0xFFFF).u16(0xFFFF).u16(0xFFFF).u16(142).u16(0xFFFF);
        b.u16(48).u16(24).u16(2);
        let end = b.0.len();
        let w = read_world_settings(&b.0, &h, 0, 30, 30);
        assert_eq!(w.client_script, Some(437));
        assert_eq!(w.control_freak, 0x1234);
        assert_eq!(w.view_size, (19, 13));
        assert_eq!((w.tile_w, w.tile_h, w.map_format), (48, 24, 2));
        assert_eq!(w.end, end);

        let none = block_516(false, 514, 0xFFFF, 0x0B0B);
        assert_eq!(read_world_settings(&none.0, &h, 0, 30, 30).client_script, None);
    }

    #[test]
    fn world_settings_view_forms() {
        let h = Header { vgen: 516, lhs: 514, rhs: 468, ..Header::default() };
        // Below 0x100 the view is a radius.
        let radius = block_516(false, 514, 0xFFFF, 7);
        assert_eq!(read_world_settings(&radius.0, &h, 0, 30, 30).view_size, (15, 15));
        // Header flag 0x200 shrinks the view to a map smaller than 22x22.
        let shrink = Header { flags: 0x200, ..h };
        assert_eq!(read_world_settings(&radius.0, &shrink, 0, 10, 21).view_size, (10, 21));
        assert_eq!(read_world_settings(&radius.0, &shrink, 0, 10, 22).view_size, (15, 15));
    }

    #[test]
    fn world_settings_old_compatibility_defaults() {
        // LHS below 0x1C7 has no icon_size: 32x32 with tiled icons.
        let h = Header { vgen: 516, lhs: 454, rhs: 454, ..Header::default() };
        let b = block_516(false, 454, 0xFFFF, 0x0F0F);
        let w = read_world_settings(&b.0, &h, 0, 30, 30);
        assert_eq!((w.tile_w, w.tile_h, w.map_format), (32, 32, 0x8000));
        assert_eq!(w.view_size, (15, 15));
    }
}
