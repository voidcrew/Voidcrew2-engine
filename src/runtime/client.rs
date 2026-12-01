//! BYOND's built-in `/client` lifecycle.
//!
//! TG defines `/client/New(TopicData)` but not `/client/New`'s built-in parent,
//! and it does not define `/client/Login` at all. In dd.exe those built-ins create
//! the client's mob from `world.mob`, bind `mob.client`, and call the mob's
//! `Login()`. Doing that here lets the unmodified DMB own all of TG's GLOB,
//! preferences, tgui and persistent-client bookkeeping.

use super::state::*;
use std::collections::HashMap;

#[inline]
fn cached_tag_value(slot: &ObjSlot, ids: &[u32], defaults: &(usize, Vec<Option<Val>>)) -> Option<Val> {
    ids.iter().enumerate().find_map(|(index, field)| {
        slot.fields.get(field).copied().or_else(|| {
            (index < defaults.0).then(|| {
                defaults.1.get(slot.class_id as usize * defaults.0 + index).copied().flatten()
            }).flatten()
        })
    })
}

fn wire_log() -> bool {
    crate::net::trace("net")
}

impl<'a> Vm<'a> {
    /// Read a field by its DM name, including DMBs that intern the same name more
    /// than once. Returns the first populated binding.
    pub(crate) fn field_by_name(&self, object: Val, name: &str) -> Option<Val> {
        if object.tag != 0x29 {
            return None;
        }
        let ids = self.string_ids(name);
        let objects = self.objects.borrow();
        let slot = objects.get(object.data as usize)?;
        ids.into_iter().find_map(|id| {
            object_field_from(slot, id, &self.class_defaults, self.class_tags_rc.as_slice())
        })
    }

    /// The live object whose `tag` var is `tag`, or null. The name is resolved to
    /// its field ids once, so the scan costs one field lookup per object; resolving
    /// it per object made each call scan the whole string table that many times.
    /// TG's weakrefs use `REF()`'s tag form, so this runs hundreds of times a tick:
    /// a validated text -> id cache keeps stable tags O(1) while still following
    /// renames and deletes.
    pub(crate) fn locate_by_tag(&self, tag: &str) -> Val {
        let ids = self.world.tag_ids.get_or_init(|| self.string_ids("tag"));
        let defaults = self.tag_class_defaults.get_or_init(|| {
            let mut values = Vec::with_capacity(self.class_defaults.len() * ids.len());
            for class in 0..self.class_defaults.len() {
                for &field in ids {
                    values.push(class_default_value(&self.class_defaults,
                        &self.class_tags_rc, class as u32, field));
                }
            }
            (ids.len(), values)
        });

        if let Some(&id) = self.world.tag_cache.borrow().get(tag) {
            let objects = self.objects.borrow();
            let still_tagged = objects.get(id as usize)
                .filter(|slot| slot.class_id != DELETED_CLASS)
                .filter(|slot| self.class_tags_rc.get(slot.class_id as usize)
                    .is_some_and(|&class_tag| class_tag != 0))
                .and_then(|slot| cached_tag_value(slot, &ids, defaults))
                .is_some_and(|value| value.tag == 0x06 && self.string_of(value.data) == tag);
            if still_tagged {
                return Val::object(id);
            }
        }

        let objects = self.objects.borrow();
        for (id, slot) in objects.iter().enumerate() {
            if self.class_tags_rc.get(slot.class_id as usize).is_none_or(|&class_tag| class_tag == 0) {
                continue;
            }
            // As `field_by_name`: the first populated binding is the object's tag.
            let value = cached_tag_value(slot, &ids, defaults);
            if value.is_some_and(|v| v.tag == 0x06 && self.string_of(v.data) == tag) {
                self.world.tag_cache.borrow_mut().insert(tag.to_owned(), id as u32);
                return Val::object(id as u32);
            }
        }
        Val::null()
    }

    /// Write a field by DM name under every interned id. Some large DMBs carry
    /// duplicate string entries, and bytecode can use any of them.
    pub(crate) fn set_field_by_name(&self, object: Val, name: &str, value: Val) {
        if object.tag != 0x29 {
            return;
        }
        let mut ids = self.string_ids(name);
        if ids.is_empty() {
            ids.push(self.alloc_string(name.to_owned()));
        }
        let mut objects = self.objects.borrow_mut();
        if let Some(slot) = objects.get_mut(object.data as usize) {
            for id in ids {
                slot.fields.insert(id, value);
            }
        }
    }

    /// BYOND gives every client empty built-in `verbs` and `screen` lists even
    /// when the DMB has no class default for them. TG reads both during login,
    /// so seed them before running the DMB's `/client/New`.
    pub(crate) fn init_client_builtin_fields(&self, client: Val) {
        // Class defaults hold one shared `verbs` list. Give each client its own
        // copy so TG's per-client `add_verb` calls cannot leak across connections.
        if let Some(verbs) = self.field_by_name(client, "verbs")
            && verbs.tag == 0x28
        {
            let items = self.dmlists.borrow().get(verbs.data as usize).cloned().unwrap_or_default();
            let id = {
                let mut lists = self.dmlists.borrow_mut();
                let id = lists.len() as u32;
                for &item in &items {
                    super::refcount::track_add(item);
                }
                lists.push(items);
                self.assoc.borrow_mut().resize(lists.len(), Assoc::default());
                id
            };
            super::refcount::candidate(Val { tag: 0x28, data: id });
            self.set_field_by_name(client, "verbs", Val { tag: 0x28, data: id });
        }
        for name in ["verbs", "screen", "images"] {
            if self.field_by_name(client, name).is_some_and(|v| v.tag != 0x00) {
                continue;
            }
            let id = {
                let mut lists = self.dmlists.borrow_mut();
                let id = lists.len() as u32;
                lists.push(Vec::new());
                self.assoc.borrow_mut().resize(lists.len(), Assoc::default());
                id
            };
            super::refcount::candidate(Val { tag: 0x28, data: id });
            self.set_field_by_name(client, name, Val { tag: 0x28, data: id });
        }
        // `client.view` starts as `world.view` (DM reference, client.view).
        if self.field_by_name(client, "view").is_none_or(|v| v.tag == 0x00) {
            let view_id = self.alloc_string("view".to_owned());
            let world_view = self.world.get(view_id);
            if world_view.tag != 0x00 {
                self.set_field_by_name(client, "view", world_view);
            }
        }
        // Track this client's private verbs list so list mutations can refresh
        // the 0x0026 appearance after TG's runtime add_verb/remove_verb calls.
        if let Some(verbs) = self.field_by_name(client, "verbs")
            && verbs.tag == 0x28
        {
            self.verb_list_owners.borrow_mut().insert(verbs.data, client.data);
        }
        // `client.images` is a special list in dd.exe (image values only, no
        // duplicates); client_images.rs enforces that for this list.
        if let Some(images) = self.field_by_name(client, "images")
            && images.tag == 0x28
        {
            self.register_client_images(client.data, images.data);
        }
    }

    /// The built-in form of a client or mob lifecycle proc, reached through
    /// `..()` or an explicit call when the DMB has no override.
    pub(crate) fn client_builtin(
        &self,
        name: &str,
        src: Val,
        argv: &[Val],
        f: &Frame,
        depth: usize,
    ) -> Option<Result<Val, String>> {
        let class = self.objects.borrow().get(src.data as usize).map(|slot| slot.class_id)?;
        if self.class_is_client(class) {
            match name {
                "New" | "Login" => {
                    if wire_log() {
                        eprintln!("[client] built-in client {name} object={}", src.data);
                    }
                    let Some(mob) = self.client_mob(src, depth) else {
                        return Some(Ok(Val::null()));
                    };
                    let mob = match mob {
                        Ok(mob) => mob,
                        Err(error) => return Some(Err(error)),
                    };
                    let login = self.call_mob_login(src, mob, depth, f);
                    if name == "Login" {
                        return Some(login);
                    }
                    // A connection topic goes to `client.Topic(TopicData)`
                    // once the mob is bound.
                    if let Some(topic) = argv.first().filter(|v| v.tag == 0x06 && self.truthy(v)) {
                        if let Err(error) = &login {
                            return Some(Err(error.clone()));
                        }
                        if let Err(error) = self.call_connect_topic(src, mob, *topic, depth) {
                            return Some(Err(error));
                        }
                    }
                    // dd.exe's built-in `/client/New` returns the chosen mob
                    // (or null to reject the connection); TG does `. = ..()`
                    // and reads the result.
                    return Some(login.map(|_| mob));
                }
                "Del" => {
                    // BYOND's built-in `/client/Del` disconnects the client from
                    // its mob, calling `mob.Logout()` while the mob keeps its key
                    // (that is what a later reconnect matches on).
                    self.detach_client(src, depth);
                    return Some(Ok(Val::null()));
                }
                "Topic" => {
                    // BYOND's built-in `/client/Topic(href, href_list, hsrc, ...)`
                    // redirects the href to `hsrc.Topic(href, href_list)`. TG's
                    // override calls `..()` for exactly this behavior.
                    let href = argv.first().copied().unwrap_or(Val::null());
                    let href_list = argv.get(1).copied().unwrap_or(Val::null());
                    let hsrc = argv.get(2).copied().unwrap_or(Val::null());
                    if hsrc.tag != 0x29 || hsrc == src {
                        return Some(Ok(Val::null()));
                    }
                    let class = self.objects.borrow().get(hsrc.data as usize)
                        .map(|slot| slot.class_id as usize);
                    let Some(proc) = class.and_then(|class| self.class_method(class, "Topic")) else {
                        return Some(Ok(Val::null()));
                    };
                    if wire_log() {
                        eprintln!(
                            "[client] built-in Topic redirect client={} hsrc={} proc={}",
                            src.data, hsrc.data, proc
                        );
                    }
                    return Some(self.call_as(proc, vec![href, href_list], depth + 1, hsrc, f.usr));
                }
                "Click" | "DblClick" | "MouseDown" | "MouseUp" | "MouseEntered" | "MouseExited"
                | "MouseMove" | "MouseDrag" | "MouseDrop" | "MouseWheel" => {
                    // BYOND's default client mouse procs forward to the object, the
                    // first argument, with the rest: client.Click(O,L,C,P) ->
                    // O.Click(L,C,P); client.MouseDrag(src_object, over_object, ...)
                    // -> src_object.MouseDrag(over_object, ...); client.MouseWheel(O,
                    // dx, dy, ...) -> O.MouseWheel(dx, dy, ...) (DM reference).
                    let object = argv.first().copied().unwrap_or(Val::null());
                    if object.tag != 0x29 {
                        return Some(Ok(Val::null()));
                    }
                    let class = self.objects.borrow().get(object.data as usize).map(|slot| slot.class_id as usize);
                    let Some(proc) = class.and_then(|class| self.class_method(class, name)) else {
                        return Some(Ok(Val::null()));
                    };
                    return Some(self.call_as(proc, argv[1..].to_vec(), depth + 1, object, f.usr));
                }
                "North" | "South" | "East" | "West" | "Northeast" | "Northwest" | "Southeast"
                | "Southwest" => {
                    // The built-in direction procs call `src.Move()` one step
                    // from the mob in that direction (the DM reference's default
                    // action), so a `/client/Move` override still runs.
                    let dir = super::walk::client_proc_dir(name)?;
                    let Some(mob) = self.field_by_name(src, "mob").filter(|v| v.tag == 0x29) else {
                        return Some(Ok(Val::num(0.0)));
                    };
                    // ClientStep always calls `client.Move`, with null for a mob
                    // that is not on a turf (functions.c ClientStep).
                    let target = self.step_from_mob(mob, dir);
                    let args = vec![target, Val::num(f32::from(dir))];
                    return Some(match self.class_method(class as usize, "Move") {
                        Some(proc) => self.call_as(proc, args, depth + 1, src, f.usr),
                        None => self
                            .client_builtin("Move", src, &args, f, depth)
                            .unwrap_or(Ok(Val::null())),
                    });
                }
                "Move" => {
                    // BYOND's built-in `/client/Move(new_loc, dir)` forwards to the
                    // attached mob's `Move()`. TG's `/client/Move` override calls
                    // `..()` after its movement checks, so without this parent the
                    // whole keyLoop movement chain returns null and never moves.
                    // It calls `mob.Move` even for a null new_loc (ClientMoveProc).
                    let new_loc = argv.first().copied().unwrap_or(Val::null());
                    let dir = argv.get(1).copied().unwrap_or(Val::null());
                    let Some(mob) = self.field_by_name(src, "mob").filter(|v| v.tag == 0x29) else {
                        return Some(Ok(Val::null()));
                    };
                    return Some(self.call_hook(mob, "Move", vec![new_loc, dir], f, depth + 1));
                }
                "Logout" => return Some(Ok(Val::null())),
                // The built-in `client/Stat()` calls `statobj.Stat()`.
                "Stat" => return Some(self.client_builtin_stat(src, f, depth)),
                "MeasureText" => {
                    // dd.exe measures maptext on the client and parks the calling
                    // proc until it answers 0x00fc. TG relies on that sleep: its
                    // runechat queue drains one message per resumed proc. A local
                    // estimator returned instantly, so several messages landed in
                    // one tick and their animations were sent as a burst.
                    let Some(text_val) = argv.first().filter(|v| v.tag != 0x00) else {
                        return Some(Ok(Val { tag: 0x06, data: self.alloc_string(String::new()) }));
                    };
                    if !self.vm_clients.borrow().contains(&src.data) {
                        return Some(Ok(Val { tag: 0x06, data: self.alloc_string(String::new()) }));
                    }
                    let text = self.render_val(text_val);
                    let style = argv.get(1).map(|v| self.render_val(v)).unwrap_or_default();
                    let width = argv.get(2).map_or(0.0, Val::as_f32)
                        .clamp(0.0, f32::from(u16::MAX)) as u16;
                    let req = self.winget_next.get().wrapping_add(1);
                    self.winget_next.set(req);
                    self.outbound.borrow_mut().push(Outbound::MeasureText {
                        client: src.data, text, style, width, req,
                    });
                    // The caller's frame is appended by the opcode's suspended
                    // check; the client's `WxH` answer is pushed there on resume.
                    self.pending.borrow_mut().push(TaskState {
                        frames: Vec::new(),
                        wake: u64::MAX,
                        winget: None,
                        prompt: Some(PromptWait { id: req, choices: Vec::new() }),
                    });
                    self.exec.suspended.set(true);
                    return Some(Ok(Val::null()));
                }
                _ => return None,
            }
        }
        if name == "Login" && self.class_is_mob(class) {
            if wire_log() {
                eprintln!("[client] built-in mob Login object={}", src.data);
            }
            // `/mob/Login`'s built-in parent places a locationless mob and
            // points the stat panel at it (see `builtin_login_basics`).
            let client = self.field_by_name(src, "client").unwrap_or(Val::null());
            return Some(self.builtin_login_basics(client, src, f, depth).map(|()| Val::null()));
        }
        if name == "Logout" && self.class_is_mob(class) {
            // The default `mob/Logout()` does nothing (DM reference); the engine
            // clears `mob.client` itself before it calls Logout.
            return Some(Ok(Val::null()));
        }
        let _ = argv;
        None
    }

    /// BYOND's default `client/New` body: reuse `client.mob`, else the existing
    /// world mob with the player's ckey, else a prototype mob of a type whose
    /// `key` default matches, else a fresh `world.mob`.
    fn client_mob(&self, client: Val, depth: usize) -> Option<Result<Val, String>> {
        if let Some(mob) = self.field_by_name(client, "mob").filter(|v| v.tag == 0x29) {
            if wire_log() {
                eprintln!("[client] built-in New reusing client.mob object={}", mob.data);
            }
            return Some(Ok(mob));
        }
        if let Some(ckey) = self.client_ckey(client) {
            if let Some(mob) = self.find_mob_by_ckey(&ckey) {
                if wire_log() {
                    eprintln!("[client] built-in New reusing world mob object={}", mob.data);
                }
                self.bind_client_mob(client, mob);
                return Some(Ok(mob));
            }
            if let Some(class) = self.prototype_mob_class(&ckey) {
                if wire_log() {
                    eprintln!("[client] built-in New creating prototype mob class={class}");
                }
                let mob = match self.new_mob(class, depth) {
                    Some(Ok(mob)) => mob,
                    Some(Err(error)) => return Some(Err(error)),
                    None => return None,
                };
                self.bind_client_mob(client, mob);
                return Some(Ok(mob));
            }
        }
        let class = self.world_mob_class()?;
        if wire_log() {
            eprintln!("[client] built-in New creating mob from class={class}");
        }
        let mob = match self.new_mob(class, depth) {
            Some(Ok(mob)) => mob,
            Some(Err(error)) => return Some(Err(error)),
            None => return None,
        };
        // A fresh world.mob takes the player's key as its name and the key's
        // gender (DM reference, client/New; dd.exe names it after the key).
        for (from, to) in [("key", "name"), ("gender", "gender")] {
            if let Some(value) = self.field_by_name(client, from).filter(|v| v.tag == 0x06) {
                self.set_field_by_name(mob, to, value);
            }
        }
        self.bind_client_mob(client, mob);
        Some(Ok(mob))
    }

    fn bind_client_mob(&self, client: Val, mob: Val) {
        // `statobj` and `eye` default to the mob as well; `call_mob_login` sets
        // them just before running the DMB's `Login()`.
        self.set_field_by_name(client, "mob", mob);
    }

    /// The mob `client/New` should receive as `usr`: the existing world mob with
    /// this player's key, if one exists.
    pub(crate) fn login_mob_hint(&self, client: Val) -> Val {
        self.client_ckey(client)
            .and_then(|ckey| self.find_mob_by_ckey(&ckey))
            .unwrap_or_else(Val::null)
    }

    fn client_ckey(&self, client: Val) -> Option<String> {
        let ckey = self.field_by_name(client, "ckey")?;
        (ckey.tag == 0x06).then(|| self.string_of(ckey.data))
    }

    fn find_mob_by_ckey(&self, ckey: &str) -> Option<Val> {
        let objects = self.objects.borrow();
        for (i, slot) in objects.iter().enumerate() {
            if self.class_tags_rc.get(slot.class_id as usize) != Some(&0x08) {
                continue;
            }
            // Compare canonically: a mob may carry only a `key` (class default
            // or a savefile-created NPC waiting for its player).
            let matches = self.ckey_ids.iter().any(|id| {
                slot.fields
                    .get(id)
                    .is_some_and(|v| v.tag == 0x06 && self.string_of(v.data) == ckey)
            }) || self.key_ids.iter().any(|id| {
                slot.fields
                    .get(id)
                    .is_some_and(|v| v.tag == 0x06 && super::text::ckey(&self.string_of(v.data)) == ckey)
            });
            if matches {
                return Some(Val::object(i as u32));
            }
        }
        None
    }

    /// A mob type whose `key`/`ckey` class default carries this player's key.
    /// BYOND treats that as a prototype the player should log into.
    fn prototype_mob_class(&self, ckey: &str) -> Option<u32> {
        for (class, defaults) in self.class_defaults.iter().enumerate() {
            if !self.class_is_mob(class as u32) {
                continue;
            }
            let matches = defaults.iter().any(|(id, v)| {
                v.tag == 0x06
                    && ((self.ckey_ids.contains(id) && self.string_of(v.data) == ckey)
                        || (self.key_ids.contains(id)
                            && super::text::ckey(&self.string_of(v.data)) == ckey))
            });
            if matches {
                return Some(class as u32);
            }
        }
        None
    }

    fn call_mob_login(&self, client: Val, mob: Val, depth: usize, f: &Frame) -> Result<Val, String> {
        self.set_field_by_name(mob, "client", client);
        self.seed_mob_identity(mob, client);
        // dd.exe points the stat panel and the map at the new mob before
        // Login() runs, and does not wait for a sleeping Login(): the code that
        // triggered the login (client/New, a transfer) keeps running.
        self.set_field_by_name(client, "statobj", mob);
        self.stat_statobj_reset(client, mob);
        self.set_field_by_name(client, "eye", mob);
        let suspended = self.exec.suspended.replace(false);
        let result = self.finish_mob_login(client, mob, depth, f);
        self.exec.suspended.set(suspended);
        result
    }

    /// The body of BYOND's built-in `/mob/Login`. Nothing happens for a mob with
    /// no client. A locationless mob is placed "near (1,1,1)": the turfs are
    /// scanned in map order (x fastest, then y, then z, across every z level),
    /// dense turfs are skipped, and each candidate is tried with the mob's own
    /// `Move()`, so Enter/Entered and dense contents apply. The scan stops once
    /// a move succeeds or the mob has a location; if nothing takes the mob it
    /// stays in nullspace. Then `client.statobj = src`.
    fn builtin_login_basics(&self, client: Val, mob: Val, f: &Frame, depth: usize) -> Result<(), String> {
        if client.tag != 0x29 {
            return Ok(());
        }
        let unplaced = |vm: &Self| vm.field_by_name(mob, "loc").is_none_or(|v| v.tag == 0x00);
        if unplaced(self) {
            let turfs: Vec<u32> = self.world.grid.borrow().turfs.clone();
            for turf in turfs {
                if turf == u32::MAX || self.atom_flag(f, turf, self.density_id) {
                    continue;
                }
                let moved = self.call_hook(mob, "Move", vec![Val::object(turf)], f, depth)?;
                if self.truthy(&moved) || !unplaced(self) {
                    break;
                }
                if self.objects.borrow().get(mob.data as usize)
                    .is_none_or(|slot| slot.class_id == super::state::DELETED_CLASS)
                {
                    return Ok(());
                }
            }
        }
        self.set_field_by_name(client, "statobj", mob);
        Ok(())
    }

    fn finish_mob_login(&self, client: Val, mob: Val, depth: usize, f: &Frame) -> Result<Val, String> {
        let class = self.objects.borrow().get(mob.data as usize).map(|slot| slot.class_id as usize);
        let Some(proc) = class.and_then(|class| self.class_method(class, "Login")) else {
            self.builtin_login_basics(client, mob, f, depth)?;
            return Ok(Val::null());
        };
        if wire_log() {
            eprintln!("[client] calling mob Login proc={proc} mob={} client={}", mob.data, client.data);
        }
        self.call_as(proc, Vec::new(), depth + 1, mob, mob)
    }

    /// Apply BYOND's player linkage for a write to `mob.key`, `mob.ckey` or
    /// `mob.client`. Returns false when the field is none of those; the caller
    /// then stores it normally.
    pub(crate) fn assign_player_field(
        &self,
        f: &mut Frame,
        owner: u32,
        field: u32,
        value: Val,
        depth: usize,
    ) -> Result<bool, String> {
        let Some(class) = self.objects.borrow().get(owner as usize).map(|slot| slot.class_id) else {
            return Ok(false);
        };
        if self.class_is_client(class) {
            if self.mob_ids.contains(&field) {
                self.assign_client_mob(f, owner, value, depth)?;
                return Ok(true);
            }
            if self.string_of(field) == "screen" {
                let value = self.client_screen_assign(f, value);
                set_var(f, Var::Field(field), value);
                return Ok(true);
            }
            // `statobj`/`statpanel` also reset the stat panels; the value is stored as usual.
            let name = self.string_of(field);
            if matches!(name.as_str(), "statobj" | "statpanel") {
                self.stat_client_var_written(owner, &name, value);
            }
            return Ok(false);
        }
        if !self.class_is_mob(class) {
            return Ok(false);
        }
        let mob = Val::object(owner);
        if field == self.client_field {
            self.assign_mob_client(f, mob, value, depth)?;
            return Ok(true);
        }
        if self.key_ids.contains(&field) || self.ckey_ids.contains(&field) {
            self.assign_mob_key(f, mob, value, depth)?;
            return Ok(true);
        }
        Ok(false)
    }

    /// `mob.key = value` / `mob.ckey = value`: store the linked pair, then move
    /// the matching player's client onto this mob. An empty value kicks a
    /// client already attached here (dd.exe: the client reference goes null on
    /// the next statement and `Logout()` is not called).
    fn assign_mob_key(&self, f: &mut Frame, mob: Val, value: Val, depth: usize) -> Result<(), String> {
        let (key, ckey) = identity_values(f, value);
        let attached = self.mob_client(mob);
        if let Some(client) = attached
            && ckey.tag != 0x06
        {
            self.kick_client(mob, client);
            return Ok(());
        }
        self.store_mob_identity(mob, key, ckey);
        if attached.is_none()
            && ckey.tag == 0x06
            && let Some(client) = self.client_by_ckey(ckey)
        {
            self.transfer_client(f, client, mob, key, ckey, depth)?;
        }
        Ok(())
    }

    /// `mob.client = value`: connect that client to this mob. dd.exe ignores a
    /// null assignment on an already attached mob, so null is a no-op.
    fn assign_mob_client(&self, f: &mut Frame, mob: Val, value: Val, depth: usize) -> Result<(), String> {
        if value.tag != 0x29 {
            return Ok(());
        }
        let is_client = self
            .objects
            .borrow()
            .get(value.data as usize)
            .is_some_and(|slot| self.class_is_client(slot.class_id));
        if !is_client || self.mob_client(mob) == Some(value) {
            return Ok(());
        }
        let key = self.field_by_name(value, "key").unwrap_or(Val::null());
        let ckey = self.field_by_name(value, "ckey").unwrap_or(Val::null());
        self.transfer_client(f, value, mob, key, ckey, depth)
    }

    /// `client.mob = value`: connect the client to a mob through the same
    /// detach/attach sequence as `mob.client`. dd.exe clears the current mob
    /// and calls its `Logout()` for a null (or non-mob) write, but leaves
    /// `client.mob`, `statobj` and `eye` pointing at it.
    fn assign_client_mob(&self, f: &mut Frame, client: u32, value: Val, depth: usize) -> Result<(), String> {
        let client = Val::object(client);
        let current = self.field_by_name(client, "mob").filter(|v| v.tag == 0x29);
        let is_mob = value.tag == 0x29
            && self
                .objects
                .borrow()
                .get(value.data as usize)
                .is_some_and(|slot| self.class_is_mob(slot.class_id));
        if is_mob {
            if current == Some(value) {
                return Ok(());
            }
            let key = self.field_by_name(client, "key").unwrap_or(Val::null());
            let ckey = self.field_by_name(client, "ckey").unwrap_or(Val::null());
            return self.transfer_client(f, client, value, key, ckey, depth);
        }
        let Some(old) = current else {
            return Ok(());
        };
        if wire_log() {
            eprintln!("[client] client.mob=null Logout old={} client={}", old.data, client.data);
        }
        self.store_mob_identity(old, Val::null(), Val::null());
        self.set_field_by_name(old, "client", Val::null());
        self.call_mob_logout(old, depth);
        Ok(())
    }

    /// Move one client between mobs in dd.exe's order: the old mob is cleared
    /// before `Logout()`, the new mob owns its identity before `Login()`.
    fn transfer_client(
        &self,
        f: &mut Frame,
        client: Val,
        new_mob: Val,
        key: Val,
        ckey: Val,
        depth: usize,
    ) -> Result<(), String> {
        if let Some(old) = self.field_by_name(client, "mob").filter(|v| v.tag == 0x29) {
            if old == new_mob {
                self.store_mob_identity(new_mob, key, ckey);
                // A write to the already-bound mob is inert, but after
                // `client.mob = null` the dangling pointer stays set while the
                // mob is detached; assigning it again re-runs `Login()`.
                if self.mob_client(new_mob) == Some(client) {
                    return Ok(());
                }
            } else {
                set_mob_identity(
                    self.objects.as_ref(),
                    self.class_tags_rc.as_slice(),
                    self.key_ids.as_slice(),
                    self.ckey_ids.as_slice(),
                    old.data,
                    Val::null(),
                    Val::null(),
                );
                self.set_field_by_name(old, "client", Val::null());
                if wire_log() {
                    eprintln!("[client] transfer Logout old={} client={}", old.data, client.data);
                }
                self.call_mob_logout(old, depth);
            }
        }
        if wire_log() {
            eprintln!("[client] transfer Login mob={} client={}", new_mob.data, client.data);
        }
        self.store_mob_identity(new_mob, key, ckey);
        self.set_field_by_name(client, "mob", new_mob);
        self.call_mob_login(client, new_mob, depth, f).map(|_| ())
    }

    /// Setting a connected mob's `key`/`ckey` empty detaches the client and
    /// destroys it. dd.exe's order (round-3 oracle): clear `client.mob`, run
    /// `/client/Del` with `usr == null` and `statobj` still set, clear the mob's
    /// key/ckey/client, run `mob.Logout()`, then destroy the client. The wire
    /// connection is closed at the next outbound flush.
    fn kick_client(&self, mob: Val, client: Val) {
        if wire_log() {
            eprintln!("[client] kick mob={} client={}", mob.data, client.data);
        }
        self.set_field_by_name(client, "mob", Val::null());
        let class = self.objects.borrow().get(client.data as usize).map(|slot| slot.class_id);
        if let Some(proc) = class.and_then(|class| self.class_method(class as usize, "Del")) {
            let suspended = self.exec.suspended.replace(false);
            let _ = self.call_as(proc, Vec::new(), 0, client, Val::null());
            self.exec.suspended.set(suspended);
        }
        set_mob_identity(
            self.objects.as_ref(),
            self.class_tags_rc.as_slice(),
            self.key_ids.as_slice(),
            self.ckey_ids.as_slice(),
            mob.data,
            Val::null(),
            Val::null(),
        );
        self.set_field_by_name(mob, "client", Val::null());
        self.call_mob_logout(mob, 0);
        self.set_field_by_name(client, "statobj", Val::null());
        self.set_field_by_name(client, "eye", Val::null());
        self.outbound.borrow_mut().push(Outbound::Disconnect { client: client.data });
        self.forget_client_images(client.data);
        if let Some(slot) = self.objects.borrow_mut().get_mut(client.data as usize) {
            slot.class_id = DELETED_CLASS;
            slot.fields.clear();
            slot.fields = Default::default();
        }
        self.vm_clients.borrow_mut().retain(|&id| id != client.data);
    }

    /// Disconnect a client from its mob, calling the mob's `Logout()` while the
    /// mob keeps its key (a later reconnect matches on that key). dd.exe leaves
    /// `client.mob` pointing at the mob; only `statobj`, `eye` and the mob's
    /// `client` are cleared.
    pub(crate) fn detach_client(&self, client: Val, depth: usize) {
        let Some(mob) = self.field_by_name(client, "mob").filter(|v| v.tag == 0x29) else {
            return;
        };
        self.set_field_by_name(client, "statobj", Val::null());
        self.set_field_by_name(client, "eye", Val::null());
        if self.field_by_name(mob, "client") == Some(client) {
            self.set_field_by_name(mob, "client", Val::null());
            self.call_mob_logout(mob, depth);
        }
    }

    /// The built-in `client/New`'s connection topic: `client.Topic(href,
    /// href_list, hsrc, hsrc_command)` as for a topic link the client follows
    /// (hsrc and hsrc_command only when named, `crate::topic_args`).
    fn call_connect_topic(&self, client: Val, mob: Val, href: Val, depth: usize) -> Result<Val, String> {
        let class = self.objects.borrow().get(client.data as usize).map(|slot| slot.class_id as usize);
        let Some(proc) = class.and_then(|class| self.class_method(class, "Topic")) else {
            return Ok(Val::null());
        };
        let href_list = self.params2list(&self.string_of(href.data));
        self.call_as(proc, crate::topic_args(self, href, href_list), depth + 1, client, mob)
    }

    /// A wire connection went away: run the DMB's `/client/Del` (TG's cleanup),
    /// then the built-in detach, then destroy the VM client object.
    pub(crate) fn client_gone(&self, client: u32) {
        let object = Val::object(client);
        let class = self.objects.borrow().get(client as usize).map(|slot| slot.class_id);
        if class.is_none_or(|class| class == DELETED_CLASS) {
            return;
        }
        if let Some(proc) = class.and_then(|class| self.class_method(class as usize, "Del")) {
            // usr is a mob or null in DM, never the client (the kick path's
            // dd.exe oracle runs client/Del with usr null).
            let _ = self.call_as(proc, Vec::new(), 0, object, Val::null());
        }
        self.detach_client(object, 0);
        self.forget_client_images(client);
        if let Some(slot) = self.objects.borrow_mut().get_mut(client as usize) {
            slot.class_id = DELETED_CLASS;
            slot.fields.clear();
            slot.fields = Default::default();
        }
        self.vm_clients.borrow_mut().retain(|&id| id != client);
    }

    fn call_mob_logout(&self, mob: Val, depth: usize) {
        let class = self.objects.borrow().get(mob.data as usize).map(|slot| slot.class_id as usize);
        if let Some(proc) = class.and_then(|class| self.class_method(class, "Logout")) {
            // The engine does not wait for `Logout()`: a sleeping callback is
            // resumed later while the transfer/logout sequence moves on.
            let suspended = self.exec.suspended.replace(false);
            let _ = self.call_as(proc, Vec::new(), depth + 1, mob, mob);
            self.exec.suspended.set(suspended);
        }
    }

    fn store_mob_identity(&self, mob: Val, key: Val, ckey: Val) {
        set_mob_identity(
            self.objects.as_ref(),
            self.class_tags_rc.as_slice(),
            self.key_ids.as_slice(),
            self.ckey_ids.as_slice(),
            mob.data,
            key,
            ckey,
        );
    }

    fn mob_client(&self, mob: Val) -> Option<Val> {
        let client = self.field_by_name(mob, "client")?;
        if client.tag != 0x29 {
            return None;
        }
        let is_client = self
            .objects
            .borrow()
            .get(client.data as usize)
            .is_some_and(|slot| self.class_is_client(slot.class_id));
        is_client.then_some(client)
    }

    fn client_by_ckey(&self, ckey: Val) -> Option<Val> {
        if ckey.tag != 0x06 {
            return None;
        }
        let wanted = self.string_of(ckey.data);
        let clients = self.vm_clients.borrow().clone();
        let objects = self.objects.borrow();
        for client in clients.into_iter().rev() {
            let Some(slot) = objects.get(client as usize) else { continue };
            if slot.class_id == DELETED_CLASS {
                continue;
            }
            let matches = self.ckey_ids.iter().any(|id| {
                slot.fields
                    .get(id)
                    .is_some_and(|v| v.tag == 0x06 && self.string_of(v.data) == wanted)
            });
            if matches {
                return Some(Val::object(client));
            }
        }
        None
    }

    /// BYOND binds a mob's `key`/`ckey` to the client as part of the built-in
    /// login. TG reads `voter.ckey` (a mob var) for admin checks, so leaving the
    /// mob copy null makes `GLOB.admin_datums[voter.ckey]` miss.
    fn seed_mob_identity(&self, mob: Val, client: Val) {
        if mob.tag != 0x29 || client.tag != 0x29 {
            return;
        }
        // A reconnect reuses a mob that already owns its key text; BYOND only
        // seeds a fresh mob from the client's copy. A key set by a class
        // default still needs its canonical `ckey` companion.
        let existing_key = self.field_by_name(mob, "key").unwrap_or(Val::null());
        if existing_key.tag == 0x06 && !self.string_of(existing_key.data).is_empty() {
            let ckey = self.field_by_name(mob, "ckey").unwrap_or(Val::null());
            if ckey.tag == 0x06 && !self.string_of(ckey.data).is_empty() {
                return;
            }
            let ckey = Val {
                tag: 0x06,
                data: self.alloc_string(super::text::ckey(&self.string_of(existing_key.data))),
            };
            self.store_mob_identity(mob, existing_key, ckey);
            return;
        }
        let key = self.field_by_name(client, "key").unwrap_or(Val::null());
        let (key, ckey) = if key.tag == 0x06 {
            let text = self.string_of(key.data);
            if text.is_empty() {
                (Val::null(), Val::null())
            } else {
                let ckey = self
                    .field_by_name(client, "ckey")
                    .filter(|v| v.tag == 0x06)
                    .unwrap_or_else(|| Val {
                        tag: 0x06,
                        data: self.alloc_string(super::text::ckey(&text)),
                    });
                (key, ckey)
            }
        } else {
            (Val::null(), Val::null())
        };
        if wire_log() {
            let text = |v: Val| if v.tag == 0x06 { self.string_of(v.data) } else { String::new() };
            eprintln!(
                "[client] mob identity mob={} client={} key={:?} ckey={:?}",
                mob.data,
                client.data,
                text(key),
                text(ckey)
            );
        }
        set_mob_identity(
            self.objects.as_ref(),
            self.class_tags_rc.as_slice(),
            self.key_ids.as_slice(),
            self.ckey_ids.as_slice(),
            mob.data,
            key,
            ckey,
        );
    }

    fn world_mob_class(&self) -> Option<u32> {
        for id in self.string_ids("mob") {
            let value = self.world.get(id);
            if value.tag == 0 {
                continue;
            }
            if wire_log() {
                eprintln!("[client] world.mob candidate id={id} tag=0x{:02x} data={} path={:?}",
                    value.tag, value.data, self.class_paths.get(value.data as usize));
            }
            if matches!(value.tag, 0x08 | 0x09 | 0x0A | 0x0B | 0x20)
                && (value.data as usize) < self.class_paths.len()
            {
                return Some(value.data);
            }
            if value.tag == 0x06 {
                let path = self.string_of(value.data);
                if let Some(class) = self.class_paths.iter().position(|p| p == &path) {
                    return Some(class as u32);
                }
            }
        }
        // The engine seeds world.fields["mob"] from the DMB's mobtype index.
        // These are only defensive fallbacks for DMBs whose world header cannot
        // be read; prefer the known lobby mob over mobtypes[0], which is a
        // savefile-order entry rather than the default login type.
        for preferred in ["/mob/dead/new_player", "/mob/player", "/mob"] {
            if let Some(class) = self.class_paths.iter().position(|p| p == preferred) {
                if wire_log() {
                    eprintln!("[client] world.mob fallback preferred={preferred} class={class}");
                }
                return Some(class as u32);
            }
        }
        if let Some(&class) = self.mob_classes.first() {
            if (class as usize) < self.class_paths.len() {
                if wire_log() {
                    eprintln!("[client] world.mob fallback mobtypes[0]={class} path={:?}", self.class_paths.get(class as usize));
                }
                return Some(class);
            }
        }
        None
    }

    /// Allocate an object from DMB defaults, run its field initializers and its
    /// DM `New`, exactly as the VM's `new` opcode does for a mob.
    fn new_mob(&self, class: u32, depth: usize) -> Option<Result<Val, String>> {
        self.class_defaults.get(class as usize)?;
        // Inherited defaults stay in `class_defaults` and are resolved on read;
        // copying them per mob is the main source of RSS growth on TG.
        let mut fields: HashMap<u32, Val> = HashMap::new();
        let tag = class_type_tag(self.class_paths.get(class as usize).map_or("", String::as_str));
        fields.insert(self.type_field, Val { tag, data: class });
        fields.insert(self.loc_id_spatial, Val::null());
        let id = {
            let mut objects = self.objects.borrow_mut();
            let id = objects.len() as u32;
            objects.push(ObjSlot {
                class_id: class,
                fields: fields.into(),
                created: alloc_creation_seq(&self.world),
            });
            objects[id as usize].fields.set_owner(id);
            super::refcount::candidate(Val::object(id));
            id
        };
        let object = Val::object(id);
        if let Err(error) = self.run_initializers(class, object, depth, None) {
            return Some(Err(error));
        }
        if let Some(proc) = self.find_new_proc(class) {
            if let Err(error) = self.call(proc, Vec::new(), depth + 1, object) {
                return Some(Err(error));
            }
        }
        Some(Ok(object))
    }

    pub(crate) fn string_ids(&self, name: &str) -> Vec<u32> {
        let index = self.static_string_ids.get_or_init(|| {
            let mut index: HashMap<String, Vec<u32>> = HashMap::new();
            for (i, text) in self.strings.iter().enumerate() {
                index.entry(text.clone()).or_default().push(i as u32);
            }
            index
        });
        let mut out = index.get(name).cloned().unwrap_or_default();
        // Runtime strings are interned (`alloc_string`), so a name has at most
        // one dynamic id, and only when the DMB table doesn't spell it.
        let base = self.strings.len() as u32;
        if out.is_empty()
            && let Some(&id) = self.intern.borrow().get(name)
            && id >= base
        {
            out.push(id);
        }
        out
    }

    fn class_is_mob(&self, mut class: u32) -> bool {
        for _ in 0..64 {
            if self.class_paths.get(class as usize).is_some_and(|p| p == "/mob") {
                return true;
            }
            let Some(&parent) = self.class_parents.get(class as usize) else { break };
            if parent == class || parent == 0xFFFF {
                break;
            }
            class = parent;
        }
        false
    }
}

#[cfg(test)]
mod tag_default_tests {
    use super::*;

    #[test]
    fn cached_defaults_preserve_alias_order_nulls_and_live_writes() {
        let ids = [11, 12];
        let tags = [0x20, 0x0a];
        let rows = vec![vec![(11, Val::null()), (12, Val { tag: 0x06, data: 7 })],
            vec![(12, Val { tag: 0x3e, data: 0 })], vec![]];
        let mut values = Vec::new();
        for class in 0..rows.len() {
            for &field in &ids {
                values.push(class_default_value(&rows, &tags, class as u32, field));
            }
        }
        let cached = (ids.len(), values);
        for class_id in 0..rows.len() as u32 {
            let mut slot = ObjSlot { class_id, ..Default::default() };
            for (field, value) in [(12, Val { tag: 0x06, data: 20 }),
                (11, Val::null()), (11, Val { tag: 0x06, data: 21 }),
                (12, Val::null())]
            {
                let expected = ids.iter().find_map(|&id| object_field_from(&slot, id, &rows, &tags));
                assert_eq!(cached_tag_value(&slot, &ids, &cached), expected);
                slot.fields.insert(field, value);
            }
            assert_eq!(cached_tag_value(&slot, &ids, &cached),
                ids.iter().find_map(|&id| object_field_from(&slot, id, &rows, &tags)));
        }
    }

    #[test]
    fn runtime_tag_name_after_empty_cache_still_reads_instance_fields() {
        let cached = (0, Vec::new());
        let mut slot = ObjSlot::default();
        assert_eq!(cached_tag_value(&slot, &[99], &cached), None);
        let value = Val { tag: 0x06, data: 22 };
        slot.fields.insert(99, value);
        assert_eq!(cached_tag_value(&slot, &[99], &cached), Some(value));
    }
}
