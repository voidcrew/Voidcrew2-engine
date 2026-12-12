//! DM writes to built-in vars with their own rules (`Vm::assign` calls these
//! before the plain store). Every rule is checked against dd.exe in
//! `tests/probes_diff/builtinwrites` and `tests/probes_diff/atomlists`:
//!
//! - Read-only vars raise `Cannot write to <kind>.<var>.` (`readonly_write_error`),
//!   whether written directly or through `vars[...]`.
//! - An appearance value is static: any write raises
//!   `Static appearances are not modifiable. (Attempted to assign appearance.<var>.)`.
//! - `L.len` on an alist only accepts 0; `V.len` on a vector only 2 or 3.
//! - An atom's `gender` takes only "neuter", "male", "female" or "plural".
//! - A turf, obj or mob's `contents` is a special list: `contents += A` moves A in,
//!   `contents -= A` moves A to null, `contents = L` makes L the contents. A
//!   non-movable value is "cannot append to list". No Enter/Entered runs.
//! - `vis_contents` keeps its own list of atoms and images, once each; anything
//!   else is dropped silently, and `vis_contents = L` copies L.
//! - `vis_locs = null` takes the atom out of every `vis_contents`.

use super::appearance::APPEARANCE;
use super::state::*;

/// Every var name some rule below (or `readonly_write_error`) applies to.
pub(super) fn is_rule_var(name: &str) -> bool {
    matches!(
        name,
        "contents" | "domain" | "cpu" | "turf" | "area" | "realtime" | "loop_checks" | "port"
            | "executor" | "byond_version" | "system_type" | "timeofday" | "internet_address"
            | "host" | "icon_size" | "map_format" | "reachable" | "byond_build" | "timezone"
            | "movement_mode" | "tick_usage" | "map_cpu" | "type" | "verbs" | "address" | "gender"
            | "vars" | "script" | "inactivity" | "authenticate" | "parent_type" | "virtual_eye"
            | "computer_id" | "connection" | "loc" | "x" | "y" | "z" | "screen_loc" | "locs"
            | "mouse_pointer_icon" | "mouse_over_pointer" | "mouse_drag_pointer" | "mouse_drop_pointer"
            | "group" | "vis_contents" | "vis_locs" | "fps" | "tick_lag" | "show_popup_menus" | "control_freak" | "show_verb_panel"
            | "perspective" | "tag" | "view" | "cache_lifespan"
            | "bound_width" | "bound_height" | "bound_x" | "bound_y" | "step_x" | "step_y"
    )
}

/// `client.fps` and `client.tick_lag` both reduce to a client frame duration in
/// milliseconds in `Client_WriteVar` (10174a70): `1000/fps` or `lag*100`. Zero
/// and negative values store `0`, which `FUN_101e1f60` replaces with the world
/// tick at send time.
fn client_frame_ms(name: &str, value: f32) -> u32 {
    // Client_WriteVar (10174a70): FloatTou4c/FloatTos4c truncate toward zero.
    // Rounding here made `client.fps = 60` send 17 ms instead of DD's 16 ms.
    let ms = if name == "fps" {
        if value == 0.0 { 0.0 } else { 1000.0 / value }
    } else {
        value * 100.0
    };
    if !ms.is_finite() || ms <= 0.0 { 0 } else { ms.clamp(0.0, u32::MAX as f32) as u32 }
}

/// Body of the live `0x0037`: `[world tick ms][client frame ms]`.
fn client_timing_body(name: &str, value: f32, world_tick_ms: u32) -> Vec<u8> {
    let frame_ms = match client_frame_ms(name, value) {
        0 => world_tick_ms,
        frame_ms => frame_ms,
    };
    let mut body = world_tick_ms.to_le_bytes().to_vec();
    body.extend_from_slice(&frame_ms.to_le_bytes());
    body
}

impl Vm<'_> {
    /// Apply a built-in write rule to `var`. `Ok(true)` means the write is done;
    /// `Ok(false)` leaves it to the ordinary store.
    pub(crate) fn builtin_assign(&self, f: &Frame, var: &Var, value: Val) -> Result<bool, String> {
        let (owner, id) = match *var {
            Var::Field(id) => {
                let cache = f.cache.get();
                let owner = if cache == WORLD || matches!(cache.tag, 0x29 | 0x28 | VEC_TAG | APPEARANCE) {
                    cache
                } else if let Some(object) = field_target(f) {
                    Val::object(object as u32)
                } else {
                    return Ok(false);
                };
                (owner, id)
            }
            Var::CacheIndex => {
                let list = f.cache.get();
                let key = f.cache_key.get();
                if list.tag != 0x28 || key.tag != 0x06 {
                    return Ok(false);
                }
                match f.world.vars_proxies.borrow().get(&list.data).copied() {
                    Some(VarProxy::World) => (WORLD, key.data),
                    Some(VarProxy::Obj(object)) => (Val::object(object), key.data),
                    Some(VarProxy::Global) => return self.global_var_write(f, key.data, value),
                    None => return Ok(false),
                }
            }
            _ => return Ok(false),
        };
        self.builtin_write(f, owner, id, value)
    }

    /// `D.vars[name] = value` (ListSet on a `vars` list): the same rules.
    pub(crate) fn builtin_vars_write(&self, f: &Frame, proxy: VarProxy, id: u32, value: Val) -> Result<bool, String> {
        if let VarProxy::Obj(object) = proxy {
            let cache = f.cache.replace(Val::object(object));
            let result = self.vis_assign(f, &Var::Field(id), value);
            f.set_cache(cache);
            if matches!(result?, super::vis::VisWrite::Done) {
                return Ok(true);
            }
        }
        let owner = match proxy {
            VarProxy::Global => return self.global_var_write(f, id, value),
            VarProxy::World => WORLD,
            VarProxy::Obj(object) => Val::object(object),
        };
        self.builtin_write(f, owner, id, value)
    }

    pub(crate) fn global_var_read(&self, f: &Frame, key: Val) -> Result<Val, String> {
        match key.tag {
            0x06 => {
                let i = f.world.global_vars.entries.binary_search_by_key(&key.data, |&(name, _, _)| name)
                    .map_err(|_| format!("Global var {} does not exist.", self.string_of(key.data)))?;
                let value = f.world.globals.borrow()[f.world.global_vars.entries[i].1];
                if let Some(p) = &f.world.region_profile { p.proxy(f, VarProxy::Global, key.data, value, false); }
                Ok(if value.tag == 0x52 { make_global_vars(f) } else { value })
            }
            0x2a => {
                let i = key.as_f32();
                if !(i >= 1.0) || i as usize > f.world.global_vars.entries.len() {
                    return Err("list index out of bounds".into());
                }
                Ok(Val { tag: 0x06, data: f.world.global_vars.entries[i as usize - 1].0 })
            }
            _ => Err("bad index".into()),
        }
    }

    pub(crate) fn global_index_write(&self, f: &Frame, key: Val, value: Val) -> Result<(), String> {
        match key.tag {
            0x06 => self.global_var_write(f, key.data, value).map(|_| ()),
            0x2a => Err("cannot write to indexed value in this type of list".into()),
            _ => Err("bad index".into()),
        }
    }

    fn global_var_write(&self, f: &Frame, id: u32, value: Val) -> Result<bool, String> {
        let name = self.string_of(id);
        let i = f.world.global_vars.entries.binary_search_by_key(&id, |&(name, _, _)| name)
            .map_err(|_| format!("Global var {name} does not exist."))?;
        let (_, slot, flags) = f.world.global_vars.entries[i];
        if flags & 2 != 0 { return Err(format!("Cannot modify {name}.")); }
        if let Some(p) = &f.world.region_profile { p.var(f, &Var::Global(slot), value, true); }
        let mut globals = f.world.globals.borrow_mut();
        super::refcount::counted::track_replace(&f.world.ref_counts, Some(globals[slot]), Some(value));
        super::refcount::RefCounts::guard_dirty_global(&f.world.ref_counts, slot);
        globals[slot] = value;
        Ok(true)
    }

    fn builtin_write(&self, f: &Frame, owner: Val, id: u32, value: Val) -> Result<bool, String> {
        let name = self.string_text(id);
        let name = name.as_ref();
        match owner.tag {
            APPEARANCE => {
                return Err(format!("Static appearances are not modifiable. (Attempted to assign appearance.{name}.)"));
            }
            0x28 if owner != WORLD_CONTENTS && id == f.world.len_id
                && (f.world.vars_proxies.borrow().contains_key(&owner.data)
                    || f.world.args_lists.borrow().contains(owner.data)) =>
            {
                return Err("special list may not be cut".into());
            }
            0x28 if owner != WORLD_CONTENTS && id == f.world.len_id && f.lists().is_alist(owner.data) => {
                if value.as_f32() != 0.0 {
                    return Err("length of strict associative list can only be set to 0".into());
                }
                f.lists().clear(owner.data);
                return Ok(true);
            }
            0x28 if owner != WORLD_CONTENTS && id == f.world.len_id
                && f.world.contents.borrow().atom_of_view(owner.data).is_some() =>
            {
                let (atom, kind) = f.world.contents.borrow().atom_of_view(owner.data).unwrap();
                let items = f.list_items(owner.data);
                let target = value.as_f32();
                if value.tag != 0x2A || !target.is_finite() || target < 0.0 || target as usize > items.len() {
                    return Err("list index out of bounds".into());
                }
                for item in &items[target as usize..] {
                    if item.tag != 0x29 {
                        continue;
                    }
                    if kind == 0x0b {
                        if object_tag(f, item.data) == 0x0a {
                            set_loc(f, item.data, Val::null());
                        }
                    } else if object_loc(f, item.data) == Some(atom) {
                        set_loc(f, item.data, Val::null());
                    }
                }
                return Ok(true);
            }
            VEC_TAG if id == f.world.len_id => {
                let n = value.as_f32();
                if value.tag != 0x2A || (n != 2.0 && n != 3.0) {
                    return Err("bad vector size".into());
                }
                return Ok(false);
            }
            0x28 | VEC_TAG => return Ok(false),
            _ => {}
        }
        // Most writes name an ordinary var; skip the lookups below for them.
        if !is_rule_var(name) {
            return Ok(false);
        }
        let class = (owner.tag == 0x29).then(|| f.heap().class_of(owner.data)).flatten();
        let is_client = class.is_some_and(|class| self.class_is_client(class));
        if let Some(error) = readonly_write_error(f, owner, name, is_client) {
            // `verbs += x` changes the list in place and then stores it again.
            let unchanged = value.tag == 0x28 && owner.tag == 0x29
                && f.heap().get(owner.data, id) == Some(value);
            if !unchanged {
                return Err(error);
            }
        }
        if is_client && name == "control_freak" {
            let requested = value.as_f32() as u16;
            // The sentinel is compared before the sender restores the compiled value.
            if self.field_by_name(owner, name).is_none_or(|old| old.as_f32() as u16 != requested) {
                let effective = if requested == u16::MAX { self.world.control_freak } else { requested };
                self.set_field_by_name(owner, name, Val::num(f32::from(effective)));
                self.outbound.borrow_mut().push(Outbound::ControlFreak { client: owner.data, value: effective });
            }
            return Ok(true);
        }
        if is_client && matches!(name, "show_popup_menus" | "show_verb_panel") {
            let enabled = self.truthy(&value);
            if self.field_by_name(owner, name).is_none_or(|old| self.truthy(&old) != enabled) {
                let effect = if name == "show_verb_panel" {
                    Outbound::VerbPanel { client: owner.data, enabled }
                } else {
                    Outbound::PopupMenus { client: owner.data, enabled }
                };
                self.outbound.borrow_mut().push(effect);
            }
            self.set_field_by_name(owner, name, Val::num(u8::from(enabled) as f32));
            return Ok(true);
        }
        if is_client && name == "perspective" {
            // DD calls `SetLinkEyePerspective` / `ServerSendClientFlags` on
            // every EYE_PERSPECTIVE bit flip, so same-tick toggles (e.g.
            // EYE_PERSPECTIVE -> MOB_PERSPECTIVE) send both 0x003b frames.
            let new_eye = (value.as_f32() as i32) & 1 != 0;
            let old_eye = self.field_by_name(owner, name)
                .is_some_and(|old| (old.as_f32() as i32) & 1 != 0);
            if new_eye != old_eye {
                self.outbound.borrow_mut().push(Outbound::Perspective {
                    client: owner.data,
                    eye: new_eye,
                });
            }
            return Ok(false);
        }
        if is_client && name == "mouse_pointer_icon" {
            let normalized = self.normalize_pointer(f, value);
            if self.field_by_name(owner, name).unwrap_or_else(Val::null) != normalized {
                self.queue_client_draws();
                self.set_field_by_name(owner, name, normalized);
                self.queue_client_mouse_pointer(owner.data, normalized);
            }
            return Ok(true);
        }
        if is_client && matches!(name, "fps" | "tick_lag") {
            // `Client_WriteVar` (10174a70) stores `fps` as 1000/fps and
            // `tick_lag` as lag*100 in the link's client-frame field, then
            // `FUN_101e1f60` sends a fresh 0x0037: `[world tick ms][client ms]`.
            // Both are writable and still stored as ordinary DM fields; only
            // the client's repaint/glide rate changes. This matters on TG,
            // where /client/New applies the 100-fps preference.
            let body = client_timing_body(name, value.as_f32(), crate::net::wire::tick_ms(self));
            self.outbound.borrow_mut().push(Outbound::Frame {
                clients: vec![owner.data],
                typ: 0x0037,
                body,
            });
            return Ok(false);
        }
        if owner.tag != 0x29 {
            return Ok(false);
        }
        let tag = object_tag(f, owner.data);
        match name {
            "tag" if value.tag == 0x06 && self.string_of(value.data).is_empty() => {
                if let Some(class) = class {
                    let mut frame = self.standalone_frame(owner, 0);
                    set_object_field(&mut frame, owner.data, class, id, Val::null(), None);
                }
                Ok(true)
            }
            "mouse_over_pointer" | "mouse_drag_pointer" | "mouse_drop_pointer" if matches!(tag, 0x08..=0x0b) => {
                let normalized = self.normalize_pointer(f, value);
                if normalized == value { return Ok(false); }
                let mut frame = self.standalone_frame(owner, 0);
                set_object_field(&mut frame, owner.data, class.unwrap(), id, normalized, None);
                Ok(true)
            }
            "gender" if matches!(tag, 0x08..=0x0B) || class.is_some_and(|c| self.is_image_family(c)) => {
                let text = (value.tag == 0x06).then(|| self.string_of(value.data));
                if !matches!(text.as_deref(), Some("neuter" | "male" | "female" | "plural")) {
                    return Err("bad gender".into());
                }
                Ok(false)
            }
            "bound_width" | "bound_height" | "bound_x" | "bound_y" | "step_x" | "step_y" if matches!(tag, 0x08 | 0x09) => {
                if let Some(class) = class {
                    let mut frame = self.standalone_frame(owner, 0);
                    set_object_field(&mut frame, owner.data, class, id, value, None);
                    sync_extra_locs(&frame, owner.data);
                }
                Ok(true)
            }
            "x" | "y" | "z" if matches!(tag, 0x08 | 0x09) => {
                // Writing x/y/z on a movable relocates it to locate(x, y, z).
                // When the movable is not currently on a turf (nullspace or inside
                // another atom), untouched axes default to 1; non-numeric or
                // out-of-bounds coordinates move it to null.
                let (mut x, mut y, mut z) = object_loc(f, owner.data)
                    .and_then(|loc| f.world.grid.borrow().positions.coords(loc))
                    .unwrap_or((1, 1, 1));
                let coord = if value.tag == 0x2A {
                    let n = value.as_f32();
                    if n.is_finite() { n.trunc() as i32 } else { 0 }
                } else {
                    0
                };
                match name {
                    "x" => x = coord,
                    "y" => y = coord,
                    _ => z = coord,
                }
                let dest = self.turf_at(x, y, z).map_or_else(Val::null, Val::object);
                set_loc(f, owner.data, dest);
                Ok(true)
            }
            "contents" if tag == 0x0b => {
                self.replace_area_contents(f, owner, value)?;
                Ok(true)
            }
            "contents" if matches!(tag, 0x08..=0x0A) => {
                self.replace_contents(f, owner.data, value)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// DD snapshots the source, detaches the previous turfs, then applies the
    /// source in order. A bad item stops at that item after the prefix landed.
    fn replace_area_contents(&self, f: &Frame, owner: Val, value: Val) -> Result<(), String> {
        let incoming = match value.tag {
            0x28 => f.list_keys(value.data),
            0x29 => f.contained_atoms(value.data),
            _ => Vec::new(),
        };
        let current = f.contained_atoms(owner.data);
        for turf in current {
            if object_tag(f, turf.data) == 0x0a {
                set_loc(f, turf.data, Val::null());
            }
        }
        self.append_area_members(f, owner, value, incoming)
    }

    /// A scalar += appends that atom itself. A full-field assignment instead
    /// enumerates the right-hand atom's contents before reaching this helper.
    pub(super) fn add_area_contents(&self, f: &Frame, owner: u32, value: Val) -> Result<(), String> {
        if value.tag != 0x28 {
            return self.append_area_members(f, Val::object(owner), value, std::iter::once(value));
        }
        self.append_area_members(f, Val::object(owner), value, f.list_keys(value.data))
    }

    fn append_area_members(&self, f: &Frame, owner: Val, value: Val, incoming: impl IntoIterator<Item = Val>) -> Result<(), String> {
        let associative = value.tag == 0x28 && f.lists().has_associations(value.data);
        for member in incoming {
            if member.tag != 0x29 || !matches!(object_tag(f, member.data), 0x08..=0x0a)
                || (associative && f.lists().get(value.data, member).is_some())
            {
                return Err("cannot append to list".into());
            }
            set_loc(f, member.data, owner);
        }
        Ok(())
    }

    pub(super) fn add_atom_contents(&self, f: &Frame, owner: u32, value: Val) -> Result<(), String> {
        let incoming: Vec<Val> = if value.tag == 0x28 {
            f.list_keys(value.data)
        } else {
            vec![value]
        };
        let associative = value.tag == 0x28 && f.lists().has_associations(value.data);
        for member in incoming {
            if member.tag != 0x29 || !matches!(object_tag(f, member.data), 0x08 | 0x09)
                || (associative && f.lists().get(value.data, member).is_some())
            {
                return Err("cannot append to list".into());
            }
            set_loc(f, member.data, Val::object(owner));
        }
        Ok(())
    }

    pub(super) fn remove_atom_contents(&self, f: &Frame, owner: u32, value: Val) -> usize {
        let targets: Vec<Val> = if value.tag == 0x28 {
            f.list_keys(value.data)
        } else {
            vec![value]
        };
        let mut removed = 0;
        for member in targets {
            if member.tag == 0x29
                && matches!(object_tag(f, member.data), 0x08 | 0x09)
                && object_loc(f, member.data) == Some(owner)
            {
                set_loc(f, member.data, Val::null());
                removed += 1;
            }
        }
        removed
    }

    /// `A.contents = value`: everything in value moves into A, everything else in
    /// A moves to null.
    pub(super) fn replace_contents(&self, f: &Frame, owner: u32, value: Val) -> Result<(), String> {
        let wanted: Vec<Val> = match value.tag {
            0x28 => f.list_items(value.data),
            0x00 => Vec::new(),
            _ => vec![value],
        };
        if wanted.iter().any(|v| v.tag != 0x29 || !matches!(object_tag(f, v.data), 0x08 | 0x09)) {
            return Err("cannot append to list".into());
        }
        let current: Vec<u32> = f.world.contents.borrow().get(owner).to_vec();
        for id in current {
            if !wanted.contains(&Val::object(id)) {
                set_loc(f, id, Val::null());
            }
        }
        for v in wanted {
            if object_loc(f, v.data) != Some(owner) {
                set_loc(f, v.data, Val::object(owner));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{client_frame_ms, client_timing_body, is_rule_var};

    #[test]
    fn control_freak_assignments_publish_the_effective_word_in_order() {
        use super::{Val, Outbound, BUILTIN_CLIENT_CLASS};
        crate::runtime::with_test_vm(|vm| {
            let client = Val::object(vm.heap().alloc(BUILTIN_CLIENT_CLASS, &[]));
            let frame = vm.standalone_frame(client, 0);
            let id = vm.alloc_name("control_freak");
            vm.set_field_by_name(client, "control_freak", Val::num(0.0));
            for (input, expected) in [
                (Val::num(258.9), 258), (Val::num(258.0), 258),
                (Val::num(-1.0), 0), (Val::num(12.0), 12),
                (Val { tag: 0x06, data: id }, 0), (Val::num(70000.0), 0),
            ] {
                assert!(vm.builtin_write(&frame, client, id, input).unwrap());
                assert_eq!(vm.field_by_name(client, "control_freak"), Some(Val::num(expected as f32)));
            }
            let words: Vec<_> = vm.outbound.borrow().iter().map(|effect| match effect {
                Outbound::ControlFreak { client: target, value } if *target == client.data => *value,
                _ => panic!("unexpected outbound event"),
            }).collect();
            assert_eq!(words, [258, 0, 12, 0, 0]);
        });
    }

    #[test]
    fn client_header_settings_have_null_dm_initial_values() {
        use super::{BUILTIN_CLIENT_CLASS, Val, Var, get_var};
        crate::runtime::with_test_vm(|vm| {
            let client = Val::object(vm.heap().alloc(BUILTIN_CLIENT_CLASS, &[]));
            let frame = vm.standalone_frame(client, 0);
            frame.set_cache(client);
            for name in ["control_freak", "show_verb_panel", "preload_rsc"] {
                let id = vm.alloc_name(name);
                vm.set_field_by_name(client, name, Val::num(1.0));
                assert_eq!(get_var(&frame, &Var::Initial(Box::new(Var::Field(id)))), Val::null());
            }
        });
    }

    #[test]
    fn client_timing_vars_reach_the_builtin_write_hook() {
        assert!(is_rule_var("fps"));
        assert!(is_rule_var("tick_lag"));
    }

    #[test]
    fn client_timing_matches_byond_conversion() {
        assert_eq!(client_frame_ms("fps", 100.0), 10);
        assert_eq!(client_frame_ms("fps", 20.0), 50);
        assert_eq!(client_frame_ms("fps", 60.0), 16);
        assert_eq!(client_frame_ms("fps", 59.94), 16);
        assert_eq!(client_frame_ms("fps", 0.0), 0);
        assert_eq!(client_frame_ms("fps", -1.0), 0);
        assert_eq!(client_frame_ms("tick_lag", 0.5), 50);
        assert_eq!(client_frame_ms("tick_lag", 1.0), 100);
        assert_eq!(client_frame_ms("tick_lag", 0.333), 33);
        assert_eq!(client_frame_ms("tick_lag", 0.0), 0);
    }

    #[test]
    fn a_zero_client_rate_follows_the_world_tick() {
        // FUN_101e1f60 (101e1f60.c:25-30) stores 0 for a zero/negative rate and
        // then sends the world's tick value in its place.
        assert_eq!(client_timing_body("fps", 100.0, 100), [100, 0, 0, 0, 10, 0, 0, 0]);
        assert_eq!(client_timing_body("fps", 20.0, 100), [100, 0, 0, 0, 50, 0, 0, 0]);
        assert_eq!(client_timing_body("fps", 0.0, 100), [100, 0, 0, 0, 100, 0, 0, 0]);
        assert_eq!(client_timing_body("fps", -1.0, 100), [100, 0, 0, 0, 100, 0, 0, 0]);
        assert_eq!(client_timing_body("tick_lag", 0.5, 100), [100, 0, 0, 0, 50, 0, 0, 0]);
        assert_eq!(client_timing_body("tick_lag", 0.0, 100), [100, 0, 0, 0, 100, 0, 0, 0]);
    }
}
