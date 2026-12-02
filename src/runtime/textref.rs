//! BYOND text refs: `ref(x)` / `"\ref[x]"` and their inverse, `locate(text)` and
//! the `hsrc` of a Topic href.
//!
//! The engine prints a ref as `[0x` + the lowercase hex of `type << 24 | id` + `]`
//! (the FText value printer behind opcode 0x148 and `\ref`). The OR is done in 32
//! bits, so an id of 0x1000000 or more spills into the type byte; the engine has
//! a wider `[0x<type><8 hex digits>]` form only in its client-side id printer, never
//! for `ref()`.
//!
//! Reading one back (DDEngine::LocateTextRef and the value form used by `locate()`):
//! text starting `[0x` whose hex number (read as a C `long`, so it saturates at
//! 0x7fffffff) is followed by `]` names `(type, id)` directly. The value is returned
//! only when it is live (the engine's TestRef per type id); otherwise the result is
//! null, with no tag lookup. Anything after that `]` is ignored. Any other text
//! starting `[` drops its leading `[`s and looks up the tag up to the first `]`
//! (no `]`: null). Text not starting `[` is a tag for `locate()`, and null for the
//! Topic form (which requires a `]`). tests/probes_diff/locateref.

use super::state::*;
use std::collections::HashMap;
use std::cell::RefCell;

/// Datum ids lent to values that rustyond keeps outside the object table
/// (`/icon`s): the engine gives them a /datum id (0x21), and both kinds have to
/// share one id space so a ref names exactly one of them.
#[derive(Default)]
pub(crate) struct LentIds {
    by_icon: RefCell<HashMap<u32, u32>>,
    by_slot: RefCell<HashMap<u32, u32>>,
}

/// The `(type id, id)` of text that starts with a well-formed hex ref, and the
/// text after its `]`. None when the text is not of that form.
pub(crate) fn parse_text_ref(text: &str) -> Option<(u8, u32, &str)> {
    let hex = text.strip_prefix("[0x")?;
    let digits = hex.bytes().take_while(u8::is_ascii_hexdigit).count();
    if digits == 0 || hex.as_bytes().get(digits) != Some(&b']') {
        return None;
    }
    // strtol into a 32-bit long: an out-of-range number reads as LONG_MAX.
    let significant = hex[..digits].trim_start_matches('0');
    let value = if significant.len() > 8 {
        0x7fff_ffff
    } else {
        u64::from_str_radix(significant, 16).unwrap_or(0).min(0x7fff_ffff) as u32
    };
    Some(((value >> 24) as u8, value & 0x00ff_ffff, &hex[digits + 1..]))
}

/// Some callers distinguish a tombstone (including a lent icon id) from an
/// id outside the arena. Ordinary object access uses class_of or exists.
pub(super) fn allocated_class(heap: super::heap::Heap<'_>, id: u32) -> Option<u32> {
    heap.class_of(id).or_else(|| (id < heap.arena_len()).then_some(DELETED_CLASS))
}

impl Vm<'_> {
    /// The engine type id of an object instance: turf 0x01, obj 0x02, mob 0x03,
    /// area 0x04, client 0x05, image family 0x0d, anything else a /datum (0x21).
    pub(crate) fn instance_type_id(&self, id: u32) -> u8 {
        let Some(class) = self.heap().class_of(id) else { return 0x21 };
        match self.class_tags_rc.get(class as usize) {
            Some(0x0A) => 0x01,
            Some(0x09) => 0x02,
            Some(0x08) => 0x03,
            Some(0x0B) => 0x04,
            _ if self.class_is_client(class) => 0x05,
            _ if self.is_image_family(class) => 0x0d,
            _ => 0x21,
        }
    }

    /// The type id `ref()` prints for a value. TG's `GET_TYPEID()` reads it
    /// (`IS_NORMAL_LIST` tells a 0x0f list from a 0x55 alist; `isfilter()`
    /// compares a filter's 0x53).
    pub(crate) fn ref_type_id(&self, v: Val) -> u8 {
        if self.is_filter(v) {
            return 0x53;
        }
        match v.tag {
            0x29 => self.instance_type_id(v.data),
            0x28 if self.lists().is_alist(v.data) => 0x55,
            0x28 => 0x0f,
            super::icons::PIXELS => 0x21,
            tag => tag,
        }
    }

    pub(crate) fn ref_text(&self, v: Val) -> String {
        if v.tag == 0x29 && crate::engine::tiles::is_tile(v.data) {
            let grid = self.world.grid.borrow();
            if let Some((x,y,z)) = grid.positions.coords(v.data) {
                let (w,h,_) = grid.dimensions;
                let cell = ((z-1) as u32 * h as u32 + (y-1) as u32) * w as u32 + (x-1) as u32;
                return format!("[0x{:x}]", (1 << 24) | cell);
            }
        }
        let id = if v.tag == super::icons::PIXELS { self.lent_icon_id(v.data) } else { v.data };
        format!("[0x{:x}]", (u32::from(self.ref_type_id(v)) << 24) | id)
    }

    /// The datum id an icon's ref uses, lent from the object table on first use.
    fn lent_icon_id(&self, icon: u32) -> u32 {
        let lent = &self.world.lent_ids;
        if let Some(&slot) = lent.by_icon.borrow().get(&icon) {
            return slot;
        }
        let slot = self.heap().alloc(DELETED_CLASS, &[]);
        lent.by_icon.borrow_mut().insert(icon, slot);
        lent.by_slot.borrow_mut().insert(slot, icon);
        slot
    }

    /// The live value a `(type id, id)` pair names, or null (TestRef per type).
    pub(crate) fn ref_target(&self, type_id: u8, id: u32) -> Val {
        let live = match type_id {
            0x06 => (id as usize) < self.strings.len() + self.dyn_strings.borrow().len(),
            0x0e => id == 0,
            0x08..=0x0b | 0x20 => self.class_paths.get(id as usize)
                .is_some_and(|path| class_type_tag(path) == type_id),
            0x26 => (id as usize) < self.procs.len(),
            0x2a => true,
            0x0f | 0x55 => self.lists().is_live(id) && self.lists().is_alist(id) == (type_id == 0x55),
            0x0c => {
                // Resource values: `locate("[0xcXXXXXX]")` is how
                // /datum/asset/json/icon_ref_map discovers every compiled DMI.
                // Without this case the map is empty and TGUI DmIcon falls back.
                if self.icon_store.resource(id).is_some() {
                    return Val { tag: 0x0c, data: id };
                }
                return Val::null();
            }
            super::appearance::APPEARANCE => self.appearances.borrow().entries.get(id as usize).is_some(),
            0x01 if self.world.tiles.is_some() => {
                return self.turf_by_cell(id).map_or_else(Val::null, Val::object);
            }
            0x01..=0x05 | 0x0d | 0x21 | 0x53 => {
                if type_id == 0x21 && let Some(&icon) = self.world.lent_ids.by_slot.borrow().get(&id) {
                    return Val { tag: super::icons::PIXELS, data: icon };
                }
                let alive = self.heap().exists(id);
                return if alive && self.ref_type_id(Val::object(id)) == type_id {
                    Val::object(id)
                } else {
                    Val::null()
                };
            }
            _ => false,
        };
        match type_id {
            _ if !live => Val::null(),
            0x0f | 0x55 => Val { tag: 0x28, data: id },
            0x0e => WORLD,
            tag => Val { tag, data: id },
        }
    }

    /// `locate(text)` (`bare_tag`) or a Topic href's ref (not `bare_tag`): the value,
    /// and the text after the ref's `]` when the hex form named it.
    pub(crate) fn locate_text_ref<'t>(&self, text: &'t str, bare_tag: bool) -> (Val, Option<&'t str>) {
        if let Some((type_id, id, rest)) = parse_text_ref(text) {
            return (self.ref_target(type_id, id), Some(rest));
        }
        let tag = match text.strip_prefix('[') {
            Some(inner) => match inner.trim_start_matches('[').split_once(']') {
                Some((tag, _)) => tag,
                None => return (Val::null(), None),
            },
            None if bare_tag => text,
            None => return (Val::null(), None),
        };
        (self.locate_by_tag(tag), None)
    }
}

#[cfg(test)]
mod tests {
    use super::parse_text_ref;

    #[test]
    fn hex_refs_parse_up_to_the_first_bracket() {
        assert_eq!(parse_text_ref("[0x2100002a]"), Some((0x21, 0x2a, "")));
        assert_eq!(parse_text_ref("[0xe000000]cmd"), Some((0x0e, 0, "cmd")));
        assert_eq!(parse_text_ref("[0x0]"), Some((0, 0, "")));
        // Not hex refs: these fall to the tag lookup.
        assert_eq!(parse_text_ref("[0x]"), None);
        assert_eq!(parse_text_ref("[0xzz]"), None);
        assert_eq!(parse_text_ref("[0X21000001]"), None);
        assert_eq!(parse_text_ref("[0x21000001"), None);
        assert_eq!(parse_text_ref("0x21000001]"), None);
    }

    #[test]
    fn out_of_range_refs_saturate_like_strtol() {
        // A number past 0x7fffffff reads as LONG_MAX: type 0x7f, never live.
        assert_eq!(parse_text_ref("[0x80000000]"), Some((0x7f, 0xff_ffff, "")));
        assert_eq!(parse_text_ref("[0x2101000000]"), Some((0x7f, 0xff_ffff, "")));
        assert_eq!(parse_text_ref("[0x00000000000000000021000001]"), Some((0x21, 1, "")));
    }
}
