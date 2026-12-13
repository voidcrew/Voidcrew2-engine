//! BYOND's built-in `/client` lifecycle.
//!
//! TG defines `/client/New(TopicData)` but not `/client/New`'s built-in parent,
//! and it does not define `/client/Login` at all. In dd.exe those built-ins create
//! the client's mob from `world.mob`, bind `mob.client`, and call the mob's
//! `Login()`. Doing that here lets the unmodified DMB own all of TG's GLOB,
//! preferences, tgui and persistent-client bookkeeping.

use super::state::*;

#[inline]
pub(super) fn cached_tag_value(
    class: u32,
    ids: &[u32],
    defaults: &(usize, Vec<Option<Val>>),
    own: impl Fn(u32) -> Option<Val>,
) -> Option<Val> {
    ids.iter().enumerate().find_map(|(index, field)| {
        own(*field).or_else(|| {
            (index < defaults.0).then(|| {
                defaults.1.get(class as usize * defaults.0 + index).copied().flatten()
            }).flatten()
        })
    })
}

fn wire_log() -> bool {
    crate::net::trace("net")
}

impl<'a> Vm<'a> {
    /// The interpreter saves the caller's frame once the native call returns.
    pub(super) fn park_native_query(&self) -> u32 {
        let req = self.winget_next.get().wrapping_add(1);
        self.winget_next.set(req);
        self.pending.borrow_mut().push(TaskState {
            frames: Vec::new(),
            wake: u64::MAX,
            winget: None,
            prompt: Some(PromptWait { id: req, choices: Vec::new() }),
        });
        self.exec.suspended.set(true);
        req
    }

    pub(crate) fn playing_sounds(&self, channels: &[crate::net::messages::PlayingSound],
                                 mut file_for: impl FnMut(u32) -> Val) -> Val {
        let frame = self.standalone_frame(Val::null(), 0);
        let mut sounds = Vec::with_capacity(channels.len());
        for channel in channels {
            let args = [
                file_for(channel.resource), Val::num(f32::from(channel.repeat)),
                Val::num(channel.wait), Val::num(f32::from(channel.channel)),
            ];
            let sound = self.builtin_datum_new("/sound", &args, &frame).expect("built-in sound");
            self.set_field_by_name(sound, "offset", Val::num(channel.offset));
            self.set_field_by_name(sound, "len", Val::num(channel.length));
            self.set_field_by_name(sound, "status", Val::num(f32::from(channel.status)));
            sounds.push(sound);
        }
        Val { tag: 0x28, data: self.lists().create(sounds, false) }
    }

    /// Read a field by its DM name, including DMBs that intern the same name more
    /// than once. Returns the first populated binding.
    pub(crate) fn field_by_name(&self, object: Val, name: &str) -> Option<Val> {
        if object.tag != 0x29 {
            return None;
        }
        let heap = self.heap();
        let ids = self.static_field_ids(name);
        if ids.is_empty() {
            return self.dynamic_field_id(name).and_then(|id| heap.allocated_get(object.data, id));
        }
        ids.iter().find_map(|&id| heap.allocated_get(object.data, id))
    }

    pub(crate) fn locate_by_tag(&self, tag: &str) -> Val {
        if tag.is_empty() {
            return Val::null();
        }
        self.world.tag_index.borrow().get(tag).and_then(|ids| ids.first()).copied()
            .map_or_else(Val::null, Val::object)
    }

    /// Write a field by DM name under every interned id. Some large DMBs carry
    /// duplicate string entries, and bytecode can use any of them.
    pub(crate) fn set_field_by_name(&self, object: Val, name: &str, value: Val) {
        if object.tag != 0x29 {
            return;
        }
        let ids = self.static_field_ids(name);
        let heap = self.heap();
        if ids.is_empty() {
            let id = self.dynamic_field_id(name).unwrap_or_else(|| self.alloc_name(name));
            heap.allocated_set(object.data, id, value);
        }
        for &id in ids {
            heap.allocated_set(object.data, id, value);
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
            let lists = self.lists();
            let items = lists.positional_items(verbs.data);
            let id = lists.create_client_list(items);
            self.set_field_by_name(client, "verbs", Val { tag: 0x28, data: id });
        }
        for name in ["verbs", "screen", "images"] {
            if self.field_by_name(client, name).is_some_and(|v| v.tag != 0x00) {
                continue;
            }
            let id = self.lists().create_client_list(Vec::new());
            self.set_field_by_name(client, name, Val { tag: 0x28, data: id });
        }
        // `client.view` starts as `world.view` (DM reference, client.view).
        if self.field_by_name(client, "view").is_none_or(|v| v.tag == 0x00) {
            let view_id = self.alloc_name("view");
            let world_view = self.world.get(view_id);
            if world_view.tag != 0x00 {
                self.set_field_by_name(client, "view", world_view);
            }
        }
        // Track this client's private verbs list so list mutations can refresh
        // the 0x0026 appearance after TG's runtime add_verb/remove_verb calls,
        // and apply stock newest-first unique prepend semantics.
        if let Some(verbs) = self.field_by_name(client, "verbs")
            && verbs.tag == 0x28
        {
            self.verb_list_owners.borrow_mut().insert(verbs.data, client.data);
            self.world.verb_lists.borrow_mut().insert(verbs.data);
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
        let class = self.heap().class_of(src.data)?;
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
                    if name == "New" {
                        self.world.clients_in_new_pre_parent.borrow_mut().remove(&src.data);
                        self.outbound.borrow_mut().push(Outbound::ClientSelfRef {
                            client: src.data,
                            mob: mob.data,
                        });
                    }
                    let login = self.call_mob_login(src, mob, depth, f, false);
                    if name == "Login" {
                        return Some(login);
                    }
                    self.outbound.borrow_mut().push(Outbound::ClientBind {
                        client: src.data,
                        mob: mob.data,
                    });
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
                    let class = self.heap().class_of(hsrc.data).map(|class| class as usize);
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
                    let class = self.heap().class_of(object.data).map(|class| class as usize);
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
                    self.lifecycle.walks.borrow_mut().remove(&mob.data);
                    return Some(self.call_hook(mob, "Move", vec![new_loc, dir], f, depth + 1));
                }
                "Logout" => return Some(Ok(Val::null())),
                "AllowUpload" => return Some(Ok(Val::num(1.0))),
                // The built-in `client/Stat()` calls `statobj.Stat()`.
                "Stat" => return Some(self.client_builtin_stat(src, f, depth)),
                "Export" => {
                    if let [action, file, ..] = argv
                        && action.tag == 0x06 && self.string_of(action.data) == "##action=load_rsc"
                        && matches!(file.tag, 0x0c | 0x27)
                    {
                        let queued = self.queue_file_send(vec![src.data], *file, None, "##action=load_rsc".into());
                        if queued {
                            let req = self.park_native_query();
                            if let Some(Outbound::FileSend { completion, .. }) = self.outbound.borrow_mut().last_mut() {
                                *completion = Some(req);
                            }
                        }
                    }
                    return Some(Ok(Val::null()));
                }
                "SoundQuery" => {
                    if !self.vm_clients.borrow().contains(&src.data) {
                        return Some(Ok(Val::null()));
                    }
                    let req = self.park_native_query();
                    self.outbound.borrow_mut().push(Outbound::SoundQuery { client: src.data, req });
                    return Some(Ok(Val::null()));
                }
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
                    let req = self.park_native_query();
                    self.outbound.borrow_mut().push(Outbound::MeasureText {
                        client: src.data, text, style, width, req,
                    });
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
        let heap = self.heap();
        for mob in 0..heap.arena_len() {
            if heap.kind_of(mob) != 0x08 {
                continue;
            }
            // Compare canonically: a mob may carry only a `key` (class default
            // or a savefile-created NPC waiting for its player).
            let matches = self.world.ckey_ids.iter().any(|&field| {
                heap.own(mob, field)
                    .is_some_and(|v| v.tag == 0x06 && self.string_of(v.data) == ckey)
            }) || self.world.key_ids.iter().any(|&field| {
                heap.own(mob, field)
                    .is_some_and(|v| v.tag == 0x06 && super::text::ckey(&self.string_of(v.data)) == ckey)
            });
            if matches {
                return Some(Val::object(mob));
            }
        }
        None
    }

    /// A mob type whose `key`/`ckey` class default carries this player's key.
    /// BYOND treats that as a prototype the player should log into.
    fn prototype_mob_class(&self, ckey: &str) -> Option<u32> {
        for (class, defaults) in self.world.class_defaults.iter().enumerate() {
            if !self.class_is_mob(class as u32) {
                continue;
            }
            let matches = defaults.iter().any(|(id, v)| {
                v.tag == 0x06
                    && ((self.world.ckey_ids.contains(id) && self.string_of(v.data) == ckey)
                        || (self.world.key_ids.contains(id)
                            && super::text::ckey(&self.string_of(v.data)) == ckey))
            });
            if matches {
                return Some(class as u32);
            }
        }
        None
    }

    fn call_mob_login(&self, client: Val, mob: Val, depth: usize, f: &Frame, announce_statobj: bool) -> Result<Val, String> {
        self.set_field_by_name(mob, "client", client);
        self.seed_mob_identity(mob, client);
        // dd.exe points the stat panel and the map at the new mob before
        // Login() runs, and does not wait for a sleeping Login(): the code that
        // triggered the login (client/New, a transfer) keeps running.
        if announce_statobj {
            self.stat_statobj_announce(client, mob);
        }
        self.set_field_by_name(client, "statobj", mob);
        if !announce_statobj {
            self.stat_statobj_reset(client, mob);
        }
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
            let turfs: Vec<u32> = if let Some(tiles) = &self.world.tiles {
                tiles.ids().filter(|&id| tiles.class_of(id).is_some()).collect()
            } else {
                self.world.grid.borrow().turfs.clone()
            };
            for turf in turfs {
                if turf == u32::MAX || self.atom_flag(f, turf, self.density_id) {
                    continue;
                }
                let moved = self.call_hook(mob, "Move", vec![Val::object(turf)], f, depth)?;
                if self.truthy(&moved) || !unplaced(self) {
                    break;
                }
                if !self.heap().exists(mob.data) {
                    return Ok(());
                }
            }
        }
        self.set_field_by_name(client, "statobj", mob);
        Ok(())
    }

    fn finish_mob_login(&self, client: Val, mob: Val, depth: usize, f: &Frame) -> Result<Val, String> {
        let class = self.heap().class_of(mob.data).map(|class| class as usize);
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
        let Some(class) = self.heap().class_of(owner) else {
            return Ok(false);
        };
        if self.class_is_client(class) {
            if self.mob_ids.contains(&field) {
                self.assign_client_mob(f, owner, value, depth)?;
                return Ok(true);
            }
            if self.string_of(field) == "screen" {
                // `screen += x` and the other compound operators have edited the
                // client's own list by now, so there is nothing left to store.
                if self.heap().own(owner, field) == Some(value) && self.screen_edit_stands(value) { return Ok(true); }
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
        if self.world.key_ids.contains(&field) || self.world.ckey_ids.contains(&field) {
            let is_ckey = self.world.ckey_ids.contains(&field);
            self.assign_mob_key(f, mob, value, is_ckey, depth)?;
            return Ok(true);
        }
        Ok(false)
    }

    pub(crate) fn claim_mob_default_key(&self, f: &mut Frame, mob: Val, class: u32, depth: usize) -> Result<(), String> {
        let Some((key, ckey)) = f.world.mob_default_keys.get(class as usize).copied().flatten() else {
            return Ok(());
        };
        self.store_mob_identity(mob, key, ckey);
        if ckey.tag == 0x06
            && let Some(client) = self.client_by_ckey(ckey)
        {
            self.transfer_client(f, client, mob, key, ckey, depth)?;
        }
        Ok(())
    }

    /// `mob.key = value` / `mob.ckey = value`: store the linked pair, then move
    /// the matching player's client onto this mob. An empty value or a rewrite
    /// to a different ckey kicks a client already attached here, then connects
    /// any matching client.
    fn assign_mob_key(&self, f: &mut Frame, mob: Val, value: Val, is_ckey: bool, depth: usize) -> Result<(), String> {
        let (mut key, ckey) = identity_values(f, value);
        let same_ckey = |a: Val, b: Val| {
            a.tag == 0x06 && b.tag == 0x06
                && (a.data == b.data || self.string_of(a.data) == self.string_of(b.data))
        };
        // Writing `mob.ckey = existing_ckey` preserves the mob's display `key`.
        if is_ckey && ckey.tag == 0x06 {
            let current_ckey = self.field_by_name(mob, "ckey").unwrap_or_else(Val::null);
            if same_ckey(current_ckey, ckey)
                && let Some(current_key) = self.field_by_name(mob, "key").filter(|v| v.tag == 0x06)
            {
                key = current_key;
            }
        }
        let attached = self.mob_client(mob);
        if let Some(client) = attached {
            if ckey.tag != 0x06 {
                self.kick_client(mob, client);
                return Ok(());
            }
            let client_ckey = self.field_by_name(client, "ckey").unwrap_or_else(Val::null);
            if same_ckey(client_ckey, ckey) {
                self.store_mob_identity(mob, key, ckey);
                return Ok(());
            }
            self.kick_client(mob, client);
        }
        self.store_mob_identity(mob, key, ckey);
        if ckey.tag == 0x06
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
        let is_client = self.heap().class_of(value.data).is_some_and(|class| self.class_is_client(class));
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
            && self.heap().class_of(value.data).is_some_and(|class| self.class_is_mob(class));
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
                self.store_mob_identity(old, Val::null(), Val::null());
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
        self.call_mob_login(client, new_mob, depth, f, true).map(|_| ())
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
        let class = self.heap().class_of(client.data);
        if let Some(proc) = class.and_then(|class| self.class_method(class as usize, "Del")) {
            let suspended = self.exec.suspended.replace(false);
            let _ = self.call_as(proc, Vec::new(), 0, client, Val::null());
            self.exec.suspended.set(suspended);
        }
        self.store_mob_identity(mob, Val::null(), Val::null());
        self.set_field_by_name(mob, "client", Val::null());
        self.call_mob_logout(mob, 0);
        self.set_field_by_name(client, "statobj", Val::null());
        self.set_field_by_name(client, "eye", Val::null());
        self.outbound.borrow_mut().push(Outbound::Disconnect { client: client.data });
        self.forget_client_images(client.data);
        self.world.client_input_ticks.borrow_mut().remove(&client.data);
        self.world.clients_in_new_pre_parent.borrow_mut().remove(&client.data);
        let mut dead = class
            .map(|c| self.expire_owner_views(client.data, c, 0x20))
            .unwrap_or_default();
        self.heap().tombstone(client.data);
        self.vm_clients.borrow_mut().retain(|&id| id != client.data);
        self.world.screen_owners.borrow_mut().take();
        dead.push(client);
        self.scrub_deleted_refs(&dead);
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
        let class = self.heap().class_of(client.data).map(|class| class as usize);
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
        let Some(class) = self.heap().class_of(client) else { return };
        if let Some(proc) = self.class_method(class as usize, "Del") {
            // usr is a mob or null in DM, never the client (the kick path's
            // dd.exe oracle runs client/Del with usr null).
            let suspended = self.exec.suspended.replace(false);
            let _ = self.call_as(proc, Vec::new(), 0, object, Val::null());
            self.exec.suspended.set(suspended);
        }
        self.detach_client(object, 0);
        self.forget_client_images(client);
        self.world.client_input_ticks.borrow_mut().remove(&client);
        self.world.clients_in_new_pre_parent.borrow_mut().remove(&client);
        let mut dead = self.expire_owner_views(client, class, 0x20);
        self.heap().tombstone(client);
        self.vm_clients.borrow_mut().retain(|&id| id != client);
        self.world.screen_owners.borrow_mut().take();
        dead.push(object);
        self.scrub_deleted_refs(&dead);
    }

    fn call_mob_logout(&self, mob: Val, depth: usize) {
        let class = self.heap().class_of(mob.data).map(|class| class as usize);
        if let Some(proc) = class.and_then(|class| self.class_method(class, "Logout")) {
            // The engine does not wait for `Logout()`: a sleeping callback is
            // resumed later while the transfer/logout sequence moves on.
            let suspended = self.exec.suspended.replace(false);
            let _ = self.call_as(proc, Vec::new(), depth + 1, mob, mob);
            self.exec.suspended.set(suspended);
        }
    }

    fn store_mob_identity(&self, mob: Val, key: Val, ckey: Val) {
        self.heap().set_mob_identity(&self.world.key_ids, &self.world.ckey_ids, mob.data, key, ckey);
    }

    fn mob_client(&self, mob: Val) -> Option<Val> {
        let client = self.field_by_name(mob, "client")?;
        if client.tag != 0x29 {
            return None;
        }
        let is_client = self.heap().class_of(client.data).is_some_and(|class| self.class_is_client(class));
        is_client.then_some(client)
    }

    fn client_by_ckey(&self, ckey: Val) -> Option<Val> {
        if ckey.tag != 0x06 {
            return None;
        }
        let wanted = self.string_of(ckey.data);
        let clients = self.vm_clients.borrow().clone();
        let heap = self.heap();
        for client in clients.into_iter().rev() {
            if !heap.exists(client) {
                continue;
            }
            let matches = self.world.ckey_ids.iter().any(|&field| {
                heap.own(client, field)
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
        self.store_mob_identity(mob, key, ckey);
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
        // The engine seeds world.initial_fields["mob"] from the DMB's mobtype index.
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
        self.world.class_defaults.get(class as usize)?;
        // Inherited defaults stay in `class_defaults` and are resolved on read;
        // copying them per mob is the main source of RSS growth on TG.
        let tag = class_type_tag(self.class_paths.get(class as usize).map_or("", String::as_str));
        let id = self.heap().alloc(class, &[
            (self.type_field, Val { tag, data: class }),
            (self.world.loc_id_spatial, Val::null()),
        ]);
        let object = Val::object(id);
        let mut frame = self.standalone_frame(object, depth);
        if let Err(error) = self.claim_mob_default_key(&mut frame, object, class, depth) {
            return Some(Err(error));
        }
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

    fn static_field_ids(&self, name: &str) -> &[u32] {
        self.static_string_ids.get_or_init(|| super::strings::StaticNames::new(self.strings))
            .get(self.strings, name)
    }

    fn dynamic_field_id(&self, name: &str) -> Option<u32> {
        // Runtime strings are interned (`alloc_string`), so a name has at most
        // one dynamic id, and only when the DMB table doesn't spell it.
        let base = self.strings.len() as u32;
        self.world.dyn_strings.borrow().find(self.strings, name).filter(|&id| id >= base)
    }

    pub(crate) fn string_ids(&self, name: &str) -> Vec<u32> {
        let ids = self.static_field_ids(name);
        if ids.is_empty() {
            return self.dynamic_field_id(name).into_iter().collect();
        }
        ids.to_vec()
    }

    fn class_is_mob(&self, mut class: u32) -> bool {
        for _ in 0..64 {
            if self.class_paths.get(class as usize).is_some_and(|p| p == "/mob") {
                return true;
            }
            let Some(&parent) = self.world.class_parents.get(class as usize) else { break };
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
    use std::collections::HashMap;

    #[test]
    fn storing_a_clients_own_screen_list_keeps_it_unless_an_item_is_there_twice() {
        crate::runtime::with_test_vm(|vm| {
            let mut frame = vm.standalone_frame(Val::null(), 0);
            let client = Val::object(vm.heap().alloc(crate::runtime::BUILTIN_CLIENT_CLASS, &[]));
            vm.vm_clients.borrow_mut().push(client.data);
            frame.set_cache(client);
            let screen = Val { tag: 0x28, data: vm.lists().create(Vec::new(), false) };
            vm.set_field_by_name(client, "screen", screen);
            let field = vm.alloc_name("screen");
            let items: Vec<Val> = (0..3).map(|_| Val::object(vm.heap().alloc(0, &[]))).collect();
            vm.lists().append(screen.data, &items, &[]);
            let store = |frame: &mut Frame, value| assert!(vm.assign_player_field(frame, client.data, field, value, 0).unwrap());
            let now = || vm.field_by_name(client, "screen").unwrap();

            assert_eq!(vm.client_screen_owner(screen.data), Some(client.data));
            store(&mut frame, screen);
            assert_eq!(now(), screen);
            assert!(vm.world.screen_owners.borrow().is_some(), "the owner table was thrown away");

            // Another list, or the same one switched off, is stored as a copy.
            let other = Val { tag: 0x28, data: vm.lists().create(vec![items[2], items[0]], false) };
            store(&mut frame, other);
            let copy = now();
            assert!(copy != other && copy != screen);
            assert_eq!(vm.lists().items(copy.data), [items[2], items[0]]);
            crate::engine::with_feature_disabled("screen_edit_in_place", || store(&mut frame, copy));
            assert_ne!(now(), copy);

            // An index write can leave an object on the list twice. The next store still drops it.
            let twice = now();
            vm.lists().append(twice.data, &[items[0]], &[]);
            assert!(!vm.screen_edit_stands(twice));
            store(&mut frame, twice);
            let kept = now();
            assert_eq!(vm.lists().items(kept.data).iter().filter(|v| **v == items[0]).count(),
                if matches!(vm.heap().kind_of(items[0].data), 0x08 | 0x09) { 1 } else { 2 });
        });
    }

    #[test]
    fn screen_owner_tracks_replacement_shared_defaults_and_disconnect() {
        crate::runtime::with_test_vm(|vm| {
            let a = Val::object(vm.heap().alloc(BUILTIN_CLIENT_CLASS, &[]));
            let b = Val::object(vm.heap().alloc(BUILTIN_CLIENT_CLASS, &[]));
            let first = Val { tag: 0x28, data: vm.lists().create_client_list(Vec::new()) };
            let second = Val { tag: 0x28, data: vm.lists().create_client_list(Vec::new()) };
            vm.vm_clients.borrow_mut().extend([a.data, b.data]);
            vm.set_field_by_name(a, "screen", first);
            vm.set_field_by_name(b, "screen", first);
            assert_eq!(vm.client_screen_owner(first.data), Some(a.data));
            assert_eq!(vm.client_screen_owner(second.data), None);
            vm.set_field_by_name(a, "screen", second);
            assert_eq!(vm.client_screen_owner(first.data), Some(b.data));
            assert_eq!(vm.client_screen_owner(second.data), Some(a.data));
            vm.client_gone(a.data);
            assert_eq!(vm.client_screen_owner(second.data), None);
            assert_eq!(vm.client_screen_owner(first.data), Some(b.data));
        });
    }

    #[test]
    fn inactivity_counts_elapsed_ticks_at_the_current_world_rate() {
        crate::runtime::with_test_vm(|vm| {
            let a = Val::object(vm.heap().alloc(BUILTIN_CLIENT_CLASS, &[]));
            let b = Val::object(vm.heap().alloc(BUILTIN_CLIENT_CLASS, &[]));
            let f = vm.standalone_frame(a, 0);
            let id = vm.world.inactivity_id;
            vm.world.client_input_ticks.borrow_mut().extend([(a.data, 5), (b.data, 2)]);
            vm.now.set(9);
            vm.world.tick_lag.set(0.5);
            f.set_cache(a);
            assert_eq!(get_var(&f, &Var::Field(id)), Val::num(2.0));
            vm.world.tick_lag.set(2.0);
            f.set_cache(b);
            assert_eq!(get_var(&f, &Var::Field(id)), Val::num(14.0));
        });
    }

    #[test]
    fn list_form_winset_escapes_like_list2params_and_keeps_null_keys_bare() {
        crate::runtime::with_test_vm(|vm| {
            let text = |s: &str| Val { tag: 0x06, data: vm.alloc_string(s.into()) };
            let lists = vm.lists();
            let list = lists.create(Vec::new(), false);
            lists.set(list, text("title"), text("A+B&C=D;E"));
            lists.set(list, text("tag"), Val::null());
            lists.set(list, text("parent"), text(""));
            lists.set(list, text("browser-options"), text("+devtools"));
            assert_eq!(
                vm.winset_text(&vm.standalone_frame(WORLD, 0), Val { tag: 0x28, data: list }).unwrap(),
                "title=A%2bB%26C%3dD%3bE&tag&parent=&browser-options=%2bdevtools",
            );
            // tests/live/client_parity.dme sends the first two entries: stock's
            // frame carried 27 bytes of params for them.
            assert_eq!("title=A%2bB%26C%3dD%3bE&tag".len(), 27);
            // Text is already in the caller's own encoding and passes through.
            assert_eq!(vm.winset_text(&vm.standalone_frame(WORLD, 0), text("title=A+B;tag")).unwrap(), "title=A+B;tag");
            assert_eq!(vm.winset_text(&vm.standalone_frame(WORLD, 0), Val::null()).unwrap(), "");
        });
    }

    #[test]
    fn output_clears_a_control_and_shows_a_file_as_its_contents() {
        crate::runtime::with_test_vm(|vm| {
            let text = |s: &str| Val { tag: 0x06, data: vm.alloc_string(s.into()) };
            let page = vm.icon_store.cache_file_resource("page.html".into(), b"<b>fixture</b>".to_vec());
            assert_eq!(page.tag, 0x0c);
            vm.queue_browse(WORLD, page, text("window=a;size=180x90"));
            vm.queue_output(WORLD, page, text("rdpicture"));
            // output(null, ctl) is the clear frame, not an empty line.
            vm.queue_output(WORLD, Val::null(), text("rdpicture"));
            // Ordinary text, and a null with no control, are as before.
            vm.queue_output(WORLD, text("hello"), text("rdpicture"));
            vm.queue_output(WORLD, Val::null(), Val::null());
            let sent = vm.take_outbound();
            assert_eq!(sent.len(), 5);
            for (action, expected) in sent.iter().zip([
                "##action=browse_file;options=window%3da%3bsize%3d180x90",
                "##action=output_file;window=rdpicture",
            ]) {
                assert!(matches!(action, Outbound::FileSend { params, name, data, .. }
                    if params == expected && name == "page.html" && data == b"<b>fixture</b>"));
            }
            assert!(matches!(&sent[2], Outbound::Frame { typ: 0x00b4, body, .. } if body == b"rdpicture\0"));
            assert!(matches!(&sent[3], Outbound::WinOutput { text, control, .. }
                if text == "hello" && control == "rdpicture"));
            assert!(matches!(&sent[4], Outbound::WinOutput { text, control, .. }
                if text.is_empty() && control.is_empty()));
        });
    }

    #[test]
    fn client_dir_changes_become_frames_for_that_client() {
        crate::runtime::with_test_vm(|vm| {
            let client = vm.heap().alloc(BUILTIN_CLIENT_CLASS, &[]);
            let dir = vm.string_ids("dir")[0];
            let mut frame = vm.standalone_frame(Val::object(client), 0);
            // client.dir = EAST through the shared var-write path; the same
            // value again is not a change.
            set_object_field(&mut frame, client, BUILTIN_CLIENT_CLASS, dir, Val::num(4.0), None);
            set_object_field(&mut frame, client, BUILTIN_CLIENT_CLASS, dir, Val::num(4.0), None);
            assert_eq!(*vm.world.client_draws.borrow(), vec![(client, ClientDraw::Dir)]);
            let sent = vm.take_outbound();
            assert_eq!(sent.len(), 1);
            assert!(matches!(&sent[0], Outbound::Frame { clients, typ: 0x0070, body }
                if clients == &[client] && body == &[4u8]));
            // A direction a client cannot take sends nothing.
            set_object_field(&mut frame, client, BUILTIN_CLIENT_CLASS, dir, Val::num(5.0), None);
            assert!(vm.take_outbound().is_empty());
            assert!(vm.world.client_draws.borrow().is_empty());
        });
    }

    #[test]
    fn color_write_queues_a_private_appearance_refresh() {
        crate::runtime::with_test_vm(|vm| {
            let client = vm.heap().alloc(BUILTIN_CLIENT_CLASS, &[]);
            let mut frame = vm.standalone_frame(Val::object(client), 0);
            let value = Val { tag: 6, data: vm.alloc_name("#88aaff") };
            set_object_field(&mut frame, client, BUILTIN_CLIENT_CLASS, vm.string_ids("color")[0], value, None);
            assert!(matches!(vm.take_outbound().as_slice(), [Outbound::ClientColor { client: target, .. }] if *target == client));
        });
    }

    #[test]
    fn mouse_pointer_and_verbs_emit_ordered_outbound_per_change() {
        crate::runtime::with_test_vm(|vm| {
            let client = vm.heap().alloc(BUILTIN_CLIENT_CLASS, &[]);
            let owner = Val::object(client);
            vm.init_client_builtin_fields(owner);
            let pointer_id = vm.alloc_name("mouse_pointer_icon");
            let cursor = vm.icon_store.cache_resource("examine_pointer.dmi".into(), Vec::new());
            let mut frame = vm.standalone_frame(owner, 0);
            frame.set_cache(owner);

            // Initial assignment to cursor queues one MousePointer; repeating the
            // same value is a no-op.
            assert_eq!(vm.builtin_assign(&frame, &Var::Field(pointer_id), cursor), Ok(true));
            assert_eq!(vm.builtin_assign(&frame, &Var::Field(pointer_id), cursor), Ok(true));
            assert_eq!(vm.field_by_name(owner, "mouse_pointer_icon"), Some(cursor));
            assert!(matches!(
                vm.take_outbound().as_slice(),
                [Outbound::MousePointer { client: target, value, .. }] if *target == client && *value == cursor
            ));

            // Same-tick reset-then-restore (mob.update_mouse_pointer() with Shift held):
            // stock emits both bindings in DM order; cached appid reuse avoids 0x0026.
            assert_eq!(vm.builtin_assign(&frame, &Var::Field(pointer_id), Val::null()), Ok(true));
            assert_eq!(vm.field_by_name(owner, "mouse_pointer_icon"), Some(Val::null()));
            assert_eq!(vm.builtin_assign(&frame, &Var::Field(pointer_id), cursor), Ok(true));
            assert_eq!(vm.field_by_name(owner, "mouse_pointer_icon"), Some(cursor));
            assert!(matches!(
                vm.take_outbound().as_slice(),
                [
                    Outbound::MousePointer { client: c1, value: v1, .. },
                    Outbound::MousePointer { client: c2, value: v2, .. },
                ] if *c1 == client && *v1 == Val::null() && *c2 == client && *v2 == cursor
            ));

            // Interleaved winset and verbs mutations preserve exact DM order and
            // snapshot each intermediate verb list (initialize_menus()).
            let verbs = vm.field_by_name(owner, "verbs").unwrap();
            vm.outbound.borrow_mut().push(Outbound::WinSet {
                clients: vec![client], control: "a".into(), params: "parent=menu".into(),
            });
            vm.dm_add_inplace(&frame, verbs, Val { tag: 0x26, data: 10 });
            vm.outbound.borrow_mut().push(Outbound::WinSet {
                clients: vec![client], control: "b".into(), params: "parent=menu".into(),
            });
            vm.dm_add_inplace(&frame, verbs, Val { tag: 0x26, data: 11 });
            let sent = vm.take_outbound();
            assert_eq!(sent.len(), 4);
            assert!(matches!(&sent[0], Outbound::WinSet { control, .. } if control == "a"));
            assert!(matches!(&sent[1], Outbound::ClientVerbs { client: c, verbs: v, cursor: cur }
                if *c == client && v == &[10] && *cur == cursor));
            assert!(matches!(&sent[2], Outbound::WinSet { control, .. } if control == "b"));
            assert!(matches!(&sent[3], Outbound::ClientVerbs { client: c, verbs: v, cursor: cur }
                if *c == client && v == &[11, 10] && *cur == cursor));
        });
    }

    #[test]
    fn client_export_preloads_the_supplied_compiled_file() {
        crate::runtime::with_test_vm(|vm| {
            let client = Val::object(vm.heap().alloc(BUILTIN_CLIENT_CLASS, &[]));
            let action = Val { tag: 6, data: vm.alloc_name("##action=load_rsc") };
            let sound = vm.icon_store.cache_file_resource("fixture.wav".into(), vec![1, 2, 3]);
            let frame = vm.standalone_frame(client, 0);
            assert_eq!(vm.client_builtin("Export", client, &[action, sound], &frame, 0), Some(Ok(Val::null())));
            assert!(vm.exec.suspended.get());
            assert!(matches!(vm.take_outbound().as_slice(), [Outbound::FileSend { clients, params, data, completion: Some(_), .. }]
                if clients == &[client.data] && params == "##action=load_rsc" && data == &[1, 2, 3]));
        });
    }

    #[test]
    fn native_allow_upload_returns_one_for_small_and_large_files() {
        crate::runtime::with_test_vm(|vm| {
            let client = Val::object(vm.heap().alloc(BUILTIN_CLIENT_CLASS, &[]));
            let frame = vm.standalone_frame(client, 0);
            let filename = Val { tag: 6, data: vm.alloc_name("sample.txt") };
            for size in [1.0, 6_000_000.0] {
                let answer = vm.client_builtin("AllowUpload", client, &[filename, Val::num(size)], &frame, 0);
                assert_eq!(answer, Some(Ok(Val::num(1.0))));
            }
        });
    }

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
            let mut own = HashMap::new();
            for (field, value) in [(12, Val { tag: 0x06, data: 20 }),
                (11, Val::null()), (11, Val { tag: 0x06, data: 21 }),
                (12, Val::null())]
            {
                let expected = ids.iter().find_map(|&id| {
                    own.get(&id).copied().or_else(|| class_default_value(&rows, &tags, class_id, id))
                });
                assert_eq!(cached_tag_value(class_id, &ids, &cached, |id| own.get(&id).copied()), expected);
                own.insert(field, value);
            }
            assert_eq!(cached_tag_value(class_id, &ids, &cached, |id| own.get(&id).copied()),
                ids.iter().find_map(|&id| {
                    own.get(&id).copied().or_else(|| class_default_value(&rows, &tags, class_id, id))
                }));
        }
    }

    #[test]
    fn runtime_tag_name_after_empty_cache_still_reads_instance_fields() {
        let cached = (0, Vec::new());
        let mut own = HashMap::new();
        assert_eq!(cached_tag_value(0, &[99], &cached, |id| own.get(&id).copied()), None);
        let value = Val { tag: 0x06, data: 22 };
        own.insert(99, value);
        assert_eq!(cached_tag_value(0, &[99], &cached, |id| own.get(&id).copied()), Some(value));
    }

    #[test]
    fn rewriting_key_on_occupied_mob_kicks_old_client_and_transfers_matching_client() {
        crate::runtime::with_test_vm(|vm| {
            let mob_class = vm.class_paths.iter().position(|p| p == "/mob").unwrap() as u32;
            let mob_a = Val::object(vm.heap().alloc(mob_class, &[]));
            let mob_b = Val::object(vm.heap().alloc(mob_class, &[]));
            let client_a = Val::object(vm.heap().alloc(BUILTIN_CLIENT_CLASS, &[]));
            let client_b = Val::object(vm.heap().alloc(BUILTIN_CLIENT_CLASS, &[]));
            let text = |s: &str| Val { tag: 0x06, data: vm.alloc_string(s.to_owned()) };
            vm.set_field_by_name(client_a, "key", text("Alice Smith"));
            vm.set_field_by_name(client_a, "ckey", text("alicesmith"));
            vm.set_field_by_name(client_b, "key", text("Bob Jones"));
            vm.set_field_by_name(client_b, "ckey", text("bobjones"));
            vm.vm_clients.borrow_mut().extend([client_a.data, client_b.data]);

            let mut frame = vm.standalone_frame(mob_a, 0);
            vm.assign_mob_key(&mut frame, mob_a, text("Alice Smith"), false, 0).unwrap();
            vm.assign_mob_key(&mut frame, mob_b, text("Bob Jones"), false, 0).unwrap();
            assert_eq!(vm.mob_client(mob_a), Some(client_a));
            assert_eq!(vm.mob_client(mob_b), Some(client_b));

            // Rewriting ckey to the same ckey keeps client_a and preserves display key.
            vm.assign_mob_key(&mut frame, mob_a, text("alicesmith"), true, 0).unwrap();
            assert_eq!(vm.mob_client(mob_a), Some(client_a));
            assert_eq!(vm.field_by_name(mob_a, "key").map(|v| vm.string_of(v.data)), Some("Alice Smith".into()));

            // Rewriting key on occupied mob_a to Bob kicks client_a and moves client_b onto mob_a.
            vm.assign_mob_key(&mut frame, mob_a, text("Bob Jones"), false, 0).unwrap();
            assert!(!vm.heap().exists(client_a.data));
            assert_eq!(vm.mob_client(mob_a), Some(client_b));
            assert_eq!(vm.field_by_name(client_b, "mob"), Some(mob_a));
            assert_eq!(vm.field_by_name(mob_a, "key").map(|v| vm.string_of(v.data)), Some("Bob Jones".into()));
            assert_eq!(vm.field_by_name(mob_b, "client"), Some(Val::null()));
        });
    }

    #[test]
    fn winget_and_winexists_return_empty_synchronously_before_client_new_parent() {
        crate::runtime::with_test_vm(|vm| {
            let mob_class = vm.class_paths.iter().position(|p| p == "/mob").unwrap() as u32;
            let mob = Val::object(vm.heap().alloc(mob_class, &[]));
            let client = Val::object(vm.heap().alloc(BUILTIN_CLIENT_CLASS, &[]));
            vm.set_field_by_name(client, "mob", mob);
            vm.vm_clients.borrow_mut().push(client.data);
            vm.world.clients_in_new_pre_parent.borrow_mut().insert(client.data);

            let text = |s: &str| Val { tag: 0x06, data: vm.alloc_string(s.to_owned()) };
            let ctl = text("browseroutput");
            let prop = text("size");
            let mut frame = vm.standalone_frame(client, 0);

            // Before built-in /client/New ..(): winexists and winget return ""
            // without pushing Outbound::WinGet or parking.
            let mut stack = vec![client, ctl];
            let res = vm.exec(&[0x118, 0x12], &mut frame, 0, &mut stack, 0).unwrap();
            assert!(matches!(res, Outcome::Done(v) if v.tag == 0x06 && vm.string_of(v.data).is_empty()));
            assert!(vm.take_outbound().is_empty());

            let mut stack = vec![client, ctl, prop];
            let res = vm.exec(&[0x10d, 0x12], &mut frame, 0, &mut stack, 0).unwrap();
            assert!(matches!(res, Outcome::Done(v) if v.tag == 0x06 && vm.string_of(v.data).is_empty()));
            assert!(vm.take_outbound().is_empty());

            // Built-in /client/New ..() clears the pre-parent gate and queues
            // ClientSelfRef + ClientBind.
            assert!(matches!(
                vm.client_builtin("New", client, &[], &frame, 0),
                Some(Ok(v)) if v == mob
            ));
            assert!(!vm.world.clients_in_new_pre_parent.borrow().contains(&client.data));
            let login_out = vm.take_outbound();
            assert!(matches!(
                login_out.as_slice(),
                [Outbound::ClientSelfRef { client: c1, mob: m1 }, Outbound::ClientBind { client: c2, mob: m2 }]
                if *c1 == client.data && *m1 == mob.data && *c2 == client.data && *m2 == mob.data
            ));

            // After ..(): winexists and winget send Outbound::WinGet and yield.
            let mut stack = vec![client, ctl];
            assert!(matches!(vm.exec(&[0x118, 0x12], &mut frame, 0, &mut stack, 0), Ok(Outcome::Yielded)));
            assert!(matches!(
                vm.take_outbound().as_slice(),
                [Outbound::WinGet { client: c, control, prop, flag: 1, .. }]
                if *c == client.data && control == "browseroutput" && prop.is_empty()
            ));

            let mut stack = vec![client, ctl, prop];
            assert!(matches!(vm.exec(&[0x10d, 0x12], &mut frame, 0, &mut stack, 0), Ok(Outcome::Yielded)));
            assert!(matches!(
                vm.take_outbound().as_slice(),
                [Outbound::WinGet { client: c, control, prop, flag: 0, .. }]
                if *c == client.data && control == "browseroutput" && prop == "size"
            ));
        });
    }
}
