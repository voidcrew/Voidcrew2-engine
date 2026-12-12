//! Command-line entry point and orchestration for the BYOND DMB runtime.

#[macro_use]
mod vm_counters;
#[cfg(all(windows, feature = "heap-sites"))]
mod heap_sites;
mod engine {
    #[path = "mod.rs"]
    mod systems;
    pub(crate) use systems::*;
    pub(crate) mod tiles;
}
mod crash_record;
mod binary;
mod bytecode;
mod commands;
mod serve_samples;
mod slow_tick;
mod tick_gate;
mod latency;
mod load_client;
mod tgui_trace;
use engine::metrics;
use engine::tiles::{self, Proto, TileMap};
mod input_trace;
mod profiler;
mod lifecycle;
mod format;
mod net;
mod opcodes;
mod planet_preview;
mod runtime;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::env;
use std::fs;
use std::rc::Rc;

use binary::*;
use bytecode::*;
use format::*;
use metrics::{Stage, Timer};
use runtime::animate::clear_last_target;
use runtime::*;

#[cfg(all(windows, feature = "heap-sites"))]
#[global_allocator]
static GLOBAL: heap_sites::Allocator = heap_sites::Allocator;

#[cfg(all(feature = "vm-counters", not(all(windows, feature = "heap-sites"))))]
#[global_allocator]
static GLOBAL: vm_counters::allocator::Allocator = vm_counters::allocator::Allocator;

#[cfg(not(any(feature = "vm-counters", all(windows, feature = "heap-sites"))))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn parse_listen_addr(s: &str) -> Option<std::net::SocketAddr> {
    let normalized = if s.starts_with(':') {
        format!("127.0.0.1{s}")
    } else if !s.contains(':') {
        format!("127.0.0.1:{s}")
    } else {
        s.to_string()
    };
    normalized.parse().ok()
}

fn option_values<'a>(args: &'a [String], name: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    for (i, a) in args.iter().enumerate() {
        if a == name {
            if let Some(v) = args.get(i + 1) {
                out.push(v.as_str());
            }
        }
    }
    out
}

/// A bad start-up option: one clear line and exit code 2, never a panic.
fn bad_option(message: impl std::fmt::Display) -> ! {
    eprintln!("[rustyond] {message}");
    exit_world(2, "invalid command line");
}

/// The value after `name`, if `name` is given; a missing value is a start-up error.
fn required_value<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    let i = args.iter().position(|a| a == name)?;
    match args.get(i + 1) {
        Some(value) => Some(value.as_str()),
        None => bad_option(format_args!("{name} requires a value")),
    }
}

/// Parses the value after `name`, if given; a missing or malformed value is a start-up error.
fn parsed_value<T>(args: &[String], name: &str, what: &str, parse: impl FnOnce(&str) -> Option<T>) -> Option<T> {
    required_value(args, name).map(|raw| parse(raw).unwrap_or_else(|| bad_option(format_args!("{name} requires {what}, got {raw:?}"))))
}

fn hex(raw: &str) -> Option<usize> {
    usize::from_str_radix(raw.trim_start_matches("0x"), 16).ok()
}

fn numbers<T: std::str::FromStr>(raw: &str) -> Vec<T> {
    raw.split(',').filter_map(|t| t.trim().parse().ok()).collect()
}

fn option_value<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map(|s| s.as_str())
}

fn load_server_skin(path: &std::path::Path, args: &[String]) -> String {
    if let Some(p) = option_value(args, "--skin") {
        if let Ok(s) = fs::read_to_string(p) {
            return s;
        }
        eprintln!("[net] cannot read skin {p:?}");
        return String::new();
    }
    let dmf = path.with_extension("dmf");
    fs::read_to_string(dmf).unwrap_or_default()
}

fn load_server_resources(
    path: &std::path::Path,
    dmb: &MappedFile,
    args: &[String],
) -> Vec<net::server::ResourceFile> {
    use net::resource::{kind_for_name, parse_rsc, RscResource};
    use std::collections::{HashMap, HashSet};

    let sibling = path.with_extension("rsc");
    let dynamic = path.with_extension("dyn.rsc");

    let mut static_records: Vec<RscResource> = Vec::new();
    let mut extra_records: Vec<RscResource> = Vec::new();
    let load = |archive: &std::path::Path, into: &mut Vec<RscResource>| {
        match fs::read(archive).map_err(|e| e.to_string()).and_then(|b| parse_rsc(&b)) {
            Ok(records) => into.extend(records),
            Err(e) => eprintln!("[net] cannot load rsc {:?}: {e}", archive),
        }
    };
    if sibling.exists() {
        load(&sibling, &mut static_records);
    }
    if dynamic.exists() {
        load(&dynamic, &mut extra_records);
    }
    for a in option_values(args, "--rsc") {
        load(std::path::Path::new(a), &mut extra_records);
    }

    // Stock DreamSeeker numbers manifest entries (and appearance icon fields)
    // by the DMB cache table, not by the physical .rsc archive order. The
    // dynamic archive is appended after the cached entries.
    let mut cache_keys: Vec<(u32, u8)> = Vec::new();
    if sibling.exists() {
        let header = binary::parse_header(dmb.as_slice());
        if let Ok(resources) = format::resources::Resources::open(&sibling, dmb.as_slice(), header.large) {
            cache_keys = resources.cache_entries().to_vec();
        }
    }

    let mut by_key: HashMap<(u32, u8), &RscResource> = HashMap::new();
    for r in static_records.iter().chain(extra_records.iter()) {
        by_key.entry((r.id, r.kind)).or_insert(r);
    }

    let mut out: Vec<net::server::ResourceFile> = Vec::new();
    let mut seen: HashSet<u32> = HashSet::new();
    let mut push = |id: u32, kind: u8, name: String, data: Vec<u8>| {
        if seen.insert(id) {
            out.push(net::server::ResourceFile { id, kind, name, data_crc: crc32fast::hash(&data), data: data.into() });
        }
    };
    let mut push_key = |key: (u32, u8)| {
        if let Some(r) = by_key.get(&key) {
            push(r.id, r.kind, r.name.clone(), r.data.clone());
        }
    };

    if cache_keys.is_empty() {
        for r in static_records.iter().chain(extra_records.iter()) {
            push_key((r.id, r.kind));
        }
    } else {
        for key in cache_keys {
            push_key(key);
        }
        for r in &extra_records {
            push_key((r.id, r.kind));
        }
    }

    // Extra loose files (icons, sounds, skins referenced by browse()).
    for a in option_values(args, "--asset") {
        match fs::read(std::path::Path::new(a)) {
            Ok(data) => {
                let name = std::path::Path::new(a)
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| a.to_string());
                let id = net::resource::res_id(&data);
                push(id, kind_for_name(&name), name, data);
            }
            Err(e) => eprintln!("[net] cannot read asset {a:?}: {e}"),
        }
    }

    out
}

fn parse_u32_arg(s: &str) -> Option<u32> {
    let t = s.trim_start_matches("0x").trim_start_matches("0X");
    u32::from_str_radix(t, 16).ok().or_else(|| s.parse().ok())
}

/// Stock DreamSeeker creates the client's mob on login. For the wire server we
/// create the equivalent VM object before taking the snapshot so the desktop
/// player is a real `/mob` from the DMB instead of a synthetic center fallback.
/// Create the atoms the compiled map placed: run every one's field initializers,
/// then `New()` in dd.exe's order (tests/probes_diff/lifecycle2 T4): the areas
/// with no arguments, the turfs with no arguments from the last map cell back to
/// the first (z, then y, then x, all descending), then the objs and mobs in map
/// order with their turf as `loc`. This runs after the global initializers and
/// `/world/Genesis` and before `/world/New`. A sleeping `New()` does not hold up
/// the map load.
fn construct_mapped_atoms(vm: &Vm<'_>, instances: &[(u32, u32, u32)], areas: &[(u32, u32, u32)]) {
    vm.boot_progress("mapped_atom_initializers", true, None);
    for &(id, class_id, init) in instances {
        if let Err(error) = vm.run_initializers(class_id, Val::object(id), 0, None) {
            eprintln!("BOOT mapped atom initializer error: {error}");
        }
        // A DMB instance carries a generated init proc for the var overrides
        // written on that map atom (DMM `{ ... }`). BYOND runs it with src set
        // to the atom, after class initializers and before New(); TG's docking
        // ports get `json_key` and `roundstart_template` this way.
        if init != 0xFFFF && init != u32::MAX && (init as usize) < vm.procs.len() {
            if let Err(error) = vm.call_as(init as usize, Vec::new(), 0, Val::object(id), Val::null()) {
                eprintln!("BOOT mapped atom instance init error: {error}");
            }
        }
    }
    vm.boot_progress("mapped_atom_constructors", true, None);
    let tag_of = |class_id: u32| vm.world.class_tags.get(class_id as usize).copied().unwrap_or(0x20);
    let turfs = instances.iter().rev().filter(|&&(_, class, _)| tag_of(class) == 0x0A);
    let movables = instances.iter().filter(|&&(_, class, _)| matches!(tag_of(class), 0x08 | 0x09));
    let calls = areas.iter().chain(turfs).map(|&(id, class, _)| (id, class, false))
        .chain(movables.map(|&(id, class, _)| (id, class, true)));
    for (id, class_id, with_loc) in calls {
        let Some(new) = vm.find_new_proc(class_id) else { continue };
        let atom = Val::object(id);
        let args = if with_loc { vec![vm.field_by_name(atom, "loc").unwrap_or(Val::null())] } else { Vec::new() };
        let suspended = vm.exec.suspended.replace(false);
        if let Err(error) = vm.call(new, args, 0, atom) {
            eprintln!("BOOT mapped atom New error: {error}");
        }
        vm.exec.suspended.set(suspended);
    }
}

/// DMB records name one another before a VM exists. Assign ids in file order,
/// then install the records once, before either execution mode runs DM.
#[derive(Default)]
struct BootStorage {
    atoms: Vec<(Val, Option<u32>)>,
    matrices: Vec<Vec<(u32, Val)>>,
    lists: Vec<Vec<Val>>,
}

impl BootStorage {
    fn new() -> Self {
        // Reserve list slot 0 for the `/list` typepath sentinel (`LIST_TYPE`) so no
        // boot or runtime list (`world.params`, class defaults, `list()`) aliases it.
        Self { lists: vec![Vec::new()], ..Default::default() }
    }

    fn atom(&mut self, ty: Val, loc: Option<u32>) -> u32 {
        let id = self.atoms.len() as u32;
        self.atoms.push((ty, loc));
        id
    }

    fn matrix(&mut self, fields: Vec<(u32, Val)>) -> u32 {
        let id = (self.atoms.len() + self.matrices.len()) as u32;
        self.matrices.push(fields);
        id
    }

    fn list(&mut self, items: Vec<Val>) -> u32 {
        let id = self.lists.len() as u32;
        self.lists.push(items);
        id
    }

    fn install(self, world: &mut WorldState, type_field: u32) {
        let reserve_slot_zero = !self.lists.is_empty();
        world.lists().install_boot_positions(self.lists);
        if reserve_slot_zero {
            world.ref_counts.borrow_mut().pin_list(0);
        }
        let heap = world.heap();
        if world.class_tags.len() >= 4096 { heap.set_boot_prefix(); }
        let alloc = |class, fields: &[(u32, Val)]| {
            // Boot fields are counted, but boot objects never had a creation zero-check.
            let id = heap.alloc(DELETED_CLASS, &[]);
            heap.replace(id, class, fields);
        };
        for (ty, loc) in self.atoms {
            let identity = (type_field, ty);
            match loc {
                Some(loc) => alloc(ty.data, &[identity, (world.loc_id_spatial, Val::object(loc))]),
                None => alloc(ty.data, &[identity]),
            }
        }
        for fields in self.matrices {
            alloc(0, &fields);
        }
        // The existing index constructor accepts the unpublished slot slice. Frames
        // and the optional second execution mode share this arena only after install.
        let slots = world.objects.get_mut();
        let mut index = ContentsIndex::from_objects(slots, world.loc_id_spatial);
        if let Some(tiles) = &world.tiles {
            index.tiles = Some(tiles.clone());
            for (&loc, members) in index.members_iter() {
                if tiles::is_tile(loc) {
                    let count = members.iter().filter(|&&id| {
                        matches!(world.class_tags.get(slots.get(id as usize).expect("indexed boot atom").class_id as usize), Some(0x08 | 0x09))
                    }).count();
                    tiles.set_movables(loc, count as u32);
                }
            }
        }
        *world.contents.get_mut() = index;
    }
}

/// dd.exe reports a rectangular compile-time `world.view` or `world.icon_size`
/// as `"WxH"` text. The DMB need not intern that text, so the world vars are set
/// once the VM exists and can allocate it.
fn initialize_world_fields(vm: &Vm<'_>, fields: &[(u32, String)], params_id: u32, params: Option<&str>) {
    if let Some(text) = params && params_id != 0xffff {
        vm.world.set(params_id, vm.params2list(text));
    }
    for (field, text) in fields {
        let id = vm.alloc_string(text.clone());
        vm.world.set(*field, Val { tag: 0x06, data: id });
    }
}

/// Create an object from its DMB class defaults and run its field initializers,
/// without calling New. The engine uses this for the `/client` instance before
/// invoking the DMB's real `/client/New`.
fn make_object(vm: &Vm<'_>, class_id: u32) -> Option<u32> {
    vm.world.class_defaults.get(class_id as usize)?;
    let tag = vm.world.class_tags.get(class_id as usize).copied().unwrap_or(0x20);
    let id = vm.heap().alloc(class_id, &[(vm.type_field, Val { tag, data: class_id })]);
    if let Err(error) = vm.run_initializers(class_id, Val::object(id), 0, None) {
        let path = vm.class_paths.get(class_id as usize).map_or("?", String::as_str);
        eprintln!("[net] initializer error for {path}: {error}");
    }
    Some(id)
}


/// Start a real per-connection client. Only the fields BYOND itself supplies
/// are written here; every TG datum and piece of GLOB bookkeeping is created by
/// the unmodified `/client/New` in the DMB.
fn start_client(
    server: &mut net::server::Server,
    vm: &Vm<'_>,
    login: &net::server::ClientLogin,
    door_verified: bool,
) -> Option<u32> {
    let _timer = serve_samples::WireStage::ClientLogin.time();
    // A world that never declares `/client` has no class for it; BYOND still
    // creates a built-in client, which this id stands for.
    let client_class = vm.class_paths.iter().position(|p| p == "/client")
        .map_or(runtime::BUILTIN_CLIENT_CLASS, |index| index as u32);
    let client_id = if client_class == runtime::BUILTIN_CLIENT_CLASS {
        // Tag 0x3B with data 0 is the built-in `/client` type path.
        vm.heap().alloc(client_class, &[(vm.type_field, Val { tag: 0x3b, data: 0 })])
    } else {
        make_object(vm, client_class)?
    };
    let client = Val::object(client_id);
    vm.init_client_builtin_fields(client);
    vm.world.client_input_ticks.borrow_mut().insert(client_id, vm.now.get());
    vm.set_field_by_name(client, "inactivity", Val::num(0.0));
    if vm.field_by_name(client, "mouse_pointer_icon").is_some_and(|v| v.tag != 0) {
        vm.note_client_mouse_pointer(client_id);
    }
    if client_class == runtime::BUILTIN_CLIENT_CLASS {
        vm.set_field_by_name(client, "preload_rsc", Val::num(f32::from(vm.world.preload_rsc)));
        vm.set_field_by_name(client, "control_freak", Val::num(f32::from(vm.world.control_freak)));
        vm.set_field_by_name(client, "show_verb_panel", Val::num(f32::from(vm.world.show_verb_panel)));
    }
    vm.set_field_by_name(client, "show_popup_menus", Val::num(u8::from(server.default_show_popup_menus()) as f32));
    let text = |s: &str| Val { tag: 0x06, data: vm.alloc_string(s.to_owned()) };
    for (name, value) in [
        // BYOND normalizes ckey to lowercase alphanumerics. TG indexes
        // GLOB.directory by ckey(), so leaving the guest ckey as "Guest" made
        // is_banned_from() miss the connected client and hit the SQL fallback.
        ("ckey", text(&runtime::ckey(&login.key))),
        ("key", text(&login.key)),
        ("gender", text(&login.gender)),
        ("connection", text("seeker")),
        ("address", text(&login.addr.ip().to_string())),
        ("computer_id", text(&login.computer_id)),
        ("byond_version", Val::num(login.version as f32)),
        ("byond_build", Val::num(login.build as f32)),
    ] {
        vm.set_field_by_name(client, name, value);
    }
    if door_verified && net::door::events_enabled() {
        let matched = vm.field_by_name(client, "key").is_some_and(|v| v.tag == 0x06 && vm.string_of(v.data) == login.key)
            && vm.field_by_name(client, "ckey").is_some_and(|v| v.tag == 0x06 && vm.string_of(v.data) == runtime::ckey(&login.key));
        eprintln!("[door] VM identity match={matched}");
    }
    vm.vm_clients.borrow_mut().push(client_id);
    vm.world.clients_in_new_pre_parent.borrow_mut().insert(client_id);
    vm.world.screen_owners.borrow_mut().take();
    // BYOND hands `/client/New` the existing world mob with this key as `usr`,
    // so a reconnect can tell it is reusing an old mob.
    let usr = vm.login_mob_hint(client);
    let new_proc = vm.proc_index.get("/client/New")
        .or_else(|| vm.proc_index.get("/client/proc/New"))
        .copied()
        .or_else(|| vm.find_new_proc(client_class));
    // Without a DM `/client/New`, BYOND's built-in one still binds the mob and
    // calls its `Login()`.
    // `client/New(TopicData)`: the connect URL's query, or null without one.
    let topic_data = if login.topic.is_empty() { Val::null() } else { text(&login.topic) };
    let result = match new_proc {
        Some(proc) => vm.call_as(proc, vec![topic_data], 0, client, usr),
        None => {
            let mut frame = vm.standalone_frame(client, 0);
            frame.usr = usr;
            vm.client_builtin("New", client, &[topic_data], &frame, 0)
                .unwrap_or(Ok(Val::null()))
        }
    };
    match result {
        Ok(_) => server.log_peer_event(login.addr, "client_new", || format!(
            "[net] /client/New started connection={} object={client_id}", login.connection)),
        Err(error) => server.log_peer_event(login.addr, "client_new_error", || format!("[net] /client/New error: {error}")),
    }
    Some(client_id)
}
/// BYOND's c2s ref decoder takes z from the link avatar's current value. The
/// link follows `client.eye`, or the mob when `eye` is unset. A nullspace or
/// non-turf avatar has no LocZ, so BYOND rejects a kind-3 ref instead of
/// falling back to the mob's own z or to an earlier view.
fn link_avatar_z(vm: &Vm<'_>, client: Val) -> Option<u16> {
    let mob = vm.field_by_name(client, "mob").filter(|v| v.tag == 0x29);
    let eye = vm.field_by_name(client, "eye").filter(|v| v.tag == 0x29).or(mob)?;
    outermost_turf(vm, eye.data).map(|(_, _, z)| z)
}

/// A kind-3 verb src packs the same zero-based x/y as a mouse click. The mouse
/// parser already split those words; only the verb src arrives whole.
fn unpack_turf_ref(ref_id: u32) -> (u16, u16) {
    ((ref_id & 0xffff) as u16, (ref_id >> 16) as u16)
}

/// Turn the client's x/y words and current avatar z into VM turf coordinates.
/// `None` z is nullspace: BYOND's `LocZ` returns -1 and `XYZLoc` rejects it.
fn kind3_coords(x: u16, y: u16, z: Option<u16>) -> Option<(i32, i32, i32)> {
    Some((x as i32 + 1, y as i32 + 1, i32::from(z?) + 1))
}

/// Resolve an atom a client named in input. Obj (kind 1) and mob (kind 2) refs
/// go through the table refs this connection holds; a ref it was never sent
/// resolves to null instead of being read as a raw VM object id, so a client
/// cannot name arbitrary datums. Turf refs (kind 3) carry wire coordinates;
/// their z comes from the link avatar's live turf, not the mob's field or the
/// last view frame sent to the client.
fn wire_atom_val(
    vm: &Vm<'_>,
    kind: u8,
    ref_id: u32,
    x: u16,
    y: u16,
    link_z: Option<u16>,
    refs: &net::wire::WireRefMap,
) -> Val {
    if kind == 3 {
        let Some((x, y, z)) = kind3_coords(x, y, link_z) else { return Val::null() };
        return vm.turf_at(x, y, z)
            .map(Val::object)
            .unwrap_or(Val::null());
    }
    if kind == 7 {
        // `in world` verbs name a turf by its flat cell id, not coordinates.
        return vm
            .turf_by_cell(ref_id)
            .map(Val::object)
            .unwrap_or(Val::null());
    }
    if kind == 4 {
        // An area resolved by a runtime list is named by its VM object id
        // (NetRef_EncodeTypeId's wire type 4), not by an atom-table ref.
        let class = vm.heap().class_of(ref_id);
        let area = class.is_some_and(|class| {
            vm.class_paths.get(class as usize).is_some_and(|path| class_type_tag(path) == 0x0B)
        });
        return if area { Val::object(ref_id) } else { Val::null() };
    }
    let Some(table) = net::ids::Table::for_input_kind(kind) else { return Val::null() };
    match refs.get(&(table, ref_id)) {
        Some(&object_id) if vm.heap().exists(object_id) => Val::object(object_id),
        _ => Val::null(),
    }
}

/// DD's `0x0039` reply encodes the matched DM value, so an `in world` pick
/// names the atom by its VM object id in the final verb frame. A picked atom
/// still in the client's table sends that table ref instead, as Point To does.
/// Try the table first, then that direct ref when it names the same atom kind.
fn verb_arg_atom_val(
    vm: &Vm<'_>,
    kind: u8,
    ref_id: u32,
    x: u16,
    y: u16,
    link_z: Option<u16>,
    refs: &net::wire::WireRefMap,
) -> Val {
    let value = wire_atom_val(vm, kind, ref_id, x, y, link_z, refs);
    if value.tag != 0x00 || !matches!(kind, 1 | 2) {
        return value;
    }
    let expected_type = if kind == 1 { 0x09 } else { 0x08 };
    let Some(class) = vm.heap().class_of(ref_id) else { return Val::null() };
    let direct = vm.class_paths.get(class as usize)
        .is_some_and(|path| class_type_tag(path) == expected_type);
    if direct { Val::object(ref_id) } else { Val::null() }
}

/// A verb's `src`: kinds `0x08`/`0x00` name the client, and a mob src that is
/// the connection's own self ref is a client verb shown on the mob. A turf src
/// carries packed x/y rather than a table ref. Anything else must be an atom
/// this connection holds.
fn verb_ref_val(
    vm: &Vm<'_>,
    kind: u8,
    ref_id: u32,
    self_ref: u32,
    link_z: Option<u16>,
    client: Val,
    refs: &net::wire::WireRefMap,
) -> Val {
    if kind == 0x08 || kind == 0x00 || (kind == 0x02 && ref_id == self_ref) {
        return client;
    }
    if kind == 3 {
        let (x, y) = unpack_turf_ref(ref_id);
        return wire_atom_val(vm, kind, 0, x, y, link_z, refs);
    }
    wire_atom_val(vm, kind, ref_id, 0, 0, link_z, refs)
}

/// The verb's real src for an argproc request. Fugue's `encodeVerbExpansionRequest`
/// sends the verb's src, so a mob naming its own self ref is the player mob, not
/// the client object. TG's `view(client.view, src)` argproc reads `src.client.view`
/// first; with the client as src that field read errors on `/client/var/client`
/// before `view()` is even called.
fn verb_list_src_val(
    vm: &Vm<'_>,
    kind: u8,
    ref_id: u32,
    link_z: Option<u16>,
    client: Val,
    refs: &net::wire::WireRefMap,
) -> Val {
    if kind == 0x08 || kind == 0x00 {
        return client;
    }
    if kind == 3 {
        let (x, y) = unpack_turf_ref(ref_id);
        return wire_atom_val(vm, kind, 0, x, y, link_z, refs);
    }
    wire_atom_val(vm, kind, ref_id, 0, 0, link_z, refs)
}

/// Read a string value from a `params2list` result by its key.
fn topic_list_value(vm: &Vm<'_>, list: Val, key: &str) -> Option<String> {
    if list.tag != 0x28 {
        return None;
    }
    let key = Val { tag: 0x06, data: vm.alloc_name(key) };
    vm.lists().get(list.data, key)
        .filter(|value| value.tag == 0x06)
        .map(|value| vm.string_of(value.data))
}

/// The arguments of `client.Topic()` for an href (Client_CallTopic): `href,
/// href_list`, then `hsrc` when one is named, then `hsrc_command` when the href's
/// leading ref named it. An href starting `[ref]` names hsrc through the same
/// text-ref reader as `locate()` (any type id, or a `[tag]`), and the text after
/// its first `]` is the command. Otherwise `src` in href_list is read the same way,
/// with no command. `_src_` aliases are the world's own business (TG's
/// `/client/Topic`). tests/live/topic_ref.py.
pub(crate) fn topic_args(vm: &Vm<'_>, href: Val, href_list: Val) -> Vec<Val> {
    let text = vm.string_of(href.data);
    let leading = params_decode(text.strip_prefix('?').unwrap_or(&text));
    let mut hsrc = Val::null();
    let mut command = None;
    if leading.starts_with('[') && let Some(end) = leading.find(']') {
        hsrc = vm.locate_text_ref(&leading, false).0;
        if hsrc.tag != 0 {
            command = Some(Val { tag: 0x06, data: vm.alloc_string(leading[end + 1..].to_string()) });
        }
    }
    if hsrc.tag == 0 && let Some(src) = topic_list_value(vm, href_list, "src") {
        hsrc = vm.locate_text_ref(&src, false).0;
    }
    let mut args = vec![href, href_list];
    if hsrc.tag != 0 {
        args.push(hsrc);
        args.extend(command);
    }
    args
}

/// Deliver c2s `0x0081` topics to the real DMB `/client/Topic`. `src` is the
/// bound client and `usr` its mob, which is the guard TG uses at entry.
fn dispatch_topics(
    vm: &Vm<'_>,
    topics: Vec<net::server::TopicInvocation>,
    server: &mut net::server::Server,
) {
    let _timer = serve_samples::WireStage::TopicDispatch.time();
    let _stage = profiler::stage("topic execution");
    for topic in topics {
        let conn = topic.connection;
        server.dispatch_shared(conn, "client/Topic", |server| {
            let Some(client_id) = server.vm_client_for(topic.connection) else {
                server.log_link_diag(topic.connection, net::DiagKind::TopicNoClient, || {
                    format!("[topic] connection={} has no VM client", topic.connection)
                });
                return;
            };
            let client = Val::object(client_id);
            // A client without a mob still gets its Topic, with usr null
            // (Client_CallTopic does not depend on the mob).
            let player = vm.field_by_name(client, "mob").filter(|v| v.tag == 0x29)
                .unwrap_or(Val::null());
            let class = vm.heap().class_of(client_id).map(|class| class as usize);
            let proc = class.and_then(|class| vm.class_method(class, "Topic"));
            let href = Val { tag: 0x06, data: vm.alloc_string(topic.href.clone()) };
            let href_list = vm.params2list(&topic.href);
            let args = topic_args(vm, href, href_list);
            if net::trace("ui") {
                let hsrc = args.get(2).copied().unwrap_or(Val::null());
                let proc_name = proc
                    .and_then(|proc| vm.proc_paths.get(proc))
                    .map_or("<built-in>", String::as_str);
                let hsrc_id = if hsrc.tag == 0x29 { hsrc.data as i64 } else { -1 };
                if net::wire_log_secrets() {
                    let cmd = args.get(3).map(|cmd| net::escape_log_text(&vm.string_of(cmd.data)));
                    eprintln!(
                        "[topic] client={} proc={} href={} hsrc={} cmd={}",
                        client_id,
                        proc_name,
                        net::escape_log_text(&topic.href),
                        hsrc_id,
                        cmd.as_deref().unwrap_or("None"),
                    );
                } else {
                    let cmd_len = args.get(3).map(|cmd| vm.string_of(cmd.data).len());
                    eprintln!(
                        "[topic] client={} proc={} href_len={} hsrc={} cmd_len={cmd_len:?}",
                        client_id,
                        proc_name,
                        topic.href.len(),
                        hsrc_id,
                    );
                }
            }
            let result = match proc {
                Some(proc) => vm.call_as(proc, args, 0, client, player),
                // No DM override: the built-in redirects to `hsrc.Topic()`.
                None => {
                    let mut frame = vm.standalone_frame(client, 0);
                    frame.usr = player;
                    vm.client_builtin("Topic", client, &args, &frame, 0).unwrap_or(Ok(Val::null()))
                }
            };
            net::server::topic_result(conn, &topic.href, result.is_ok());
            if let Err(error) = result {
                eprintln!("[topic] /client/Topic error: {}", net::sanitize_single_line(&error));
            }
            tgui_trace::after_topic(vm, conn, client, &topic.href);
        });
    }
}

/// Run client commands the queue released, in order, then let the procs they
/// woke run.
fn serve_timing_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("RUSTYOND_SERVE_TIMING").is_some())
}

fn run_commands(
    vm: &Vm<'_>,
    server: &mut net::server::Server,
    resources: &[net::server::ResourceFile],
    ready: Vec<commands::Command>,
) {
    if ready.is_empty() {
        return;
    }
    let started = serve_timing_enabled().then(std::time::Instant::now);
    let _timer = serve_samples::WireStage::CommandDispatch.time();
    let count = ready.len();
    let execution = profiler::stage("command execution");
    let _pressure = serve_samples::Phase::Vm.enter();
    for command in ready {
        let received = command.received_at();
        let connection = command.connection();
        let trace = command.trace();
        let label = match &command {
            commands::Command::Move(_) => Some("move"),
            commands::Command::Verb(verb) => vm.proc_paths.get(verb.id as usize).map(String::as_str),
        };
        if let Some(trace) = trace { trace.record("dispatch_start", None, 0, Some(vm.now.get()), label); }
        let kind = match &command {
            commands::Command::Move(_) => "input -> move flush",
            commands::Command::Verb(_) => "input -> verb flush",
        };
        let msg_type = match &command {
            commands::Command::Move(_) => "move",
            commands::Command::Verb(_) => "verb",
        };
        if let Some(received) = received {
            latency::record("input -> dispatch", received.elapsed());
        }
        let dispatch_started = std::time::Instant::now();
        server.dispatch_shared(connection, msg_type, |server| {
            match command {
                commands::Command::Move(step) => dispatch_moves(vm, vec![step], server, resources),
                commands::Command::Verb(verb) => dispatch_verbs(vm, vec![verb], server),
            }
        });
        latency::record("command dispatch", dispatch_started.elapsed());
        if let Some(trace) = trace { trace.record("dispatch_end", Some(dispatch_started.elapsed()), 0, Some(vm.now.get()), label); }
        if let Some(received) = received {
            server.note_command_dispatched(connection, received, kind, trace);
        }
    }
    drop(execution);
    {
        let _tail = serve_samples::WireStage::CommandDrain.time();
        measured_drain(vm);
    }
    if let Some(started) = started {
        eprintln!("[serve-stage] commands={count} elapsed_us={}", started.elapsed().as_micros());
    }
}

/// Move the commands decoded by the last poll into the per-client queue.
/// `instant` verbs bypass the one-regular-command-per-tick slot.
fn queue_server_commands(
    vm: &Vm<'_>,
    server: &mut net::server::Server,
    commands: &mut commands::CommandQueue,
) {
    for command in server.take_commands() {
        let instant = match &command {
            commands::Command::Verb(verb) => {
                vm.procs.get(verb.id as usize).is_some_and(ProcInfo::is_instant)
            }
            commands::Command::Move(_) => false,
        };
        let connection = command.connection();
        if !commands.push(command, instant) {
            if profiler::active() {
                profiler::command_dropped();
            }
            server.log_link_diag(connection, net::DiagKind::CommandBacklogDropped, || {
                format!(
                    "[rustyond] connection={connection}: more than {} commands waiting; command dropped",
                    commands::MAX_BACKLOG
                )
            });
        }
    }
}

/// Run decoded arrow-key steps through the VM's real movement chain, then tell
/// each client where its mob actually ended up.
fn dispatch_moves(
    vm: &Vm<'_>,
    moves: Vec<net::server::MoveIntent>,
    server: &mut net::server::Server,
    resources: &[net::server::ResourceFile],
) {
    for step in moves {
        let Some(client_id) = server.vm_client_for(step.connection) else {
            continue;
        };
        let client = Val::object(client_id);
        let Some(mob) = vm.field_by_name(client, "mob").filter(|v| v.tag == 0x29) else {
            continue;
        };
        match vm.walk_client_mob(client, mob, step.dir) {
            Ok(Some((mob, turf))) => {
                // TG recomputes glide_size inside /client/Move. Publish the live
                // eye and own-mob appearance before the movement frame so the
                // client interpolates this step with the new value, not the one
                // cached by the previous tick's view resync. The facing comes
                // from the VM after the verb chain: TG's diagonal Move() splits
                // into cardinal steps and leaves a cardinal `mob.dir`.
                let dir = net::server::published_move_dir(vm, mob.data, step.dir);
                let mut no_window = false;
                flush_immediate_outbound(server, vm, &mut no_window);
                server.prepare_moved_mob(vm, resources, step.connection, mob.data, dir);
                server.apply_moved_mob(vm, step.connection, mob.data, turf, dir);
            }
            Ok(None) => {}
            Err(error) => eprintln!("[move] client={client_id} dir={} error: {}", step.dir, net::sanitize_single_line(&error)),
        }
    }
}

/// Keep the desktop's self/player identity in step with `client.mob`.
///
/// Login publishes one mob appearance from the boot snapshot. TG replaces that
/// mob during setup (observer, human, ghost, respawn), and without a fresh
/// `0x0026` + `0x0009` pair DreamSeeker keeps showing the lobby mob in right
/// click menus, VV and admin href sources even though the viewport follows the
/// new body. The body is interned before publication: a changed live look must
/// get a new appid, not overwrite the boot id the client already cached.
fn sync_player_identities(
    vm: &Vm<'_>,
    server: &mut net::server::Server,
    resources: &[net::server::ResourceFile],
) {
    for (connection, client_id) in server.active_vm_clients() {
        sync_player_identity(vm, server, resources, connection, client_id);
    }
}

fn sync_player_identity(
    vm: &Vm<'_>, server: &mut net::server::Server, resources: &[net::server::ResourceFile],
    connection: u64, client_id: u32,
) {
    let client = Val::object(client_id);
    let Some(mob) = vm.field_by_name(client, "mob").filter(|value| value.tag == 0x29) else {
        return;
    };
    let dir = vm.field_by_name(mob, "dir")
        .map_or(net::wire::DIR_SOUTH, |value| value.as_f32() as u8);
    // A step already published this connection's own stepped appearance.
    // Rebuilding on every tick would send a second `0x0026` and rebind
    // `0x0009` to the unstepped look, cancelling the turn. When the same mob
    // is still bound, refresh its current identity with the same body check
    // the appearance tree uses.
    let moved = server.client_identity_for(connection, mob.data)
        .is_some_and(|(_, old_dir, flagged)| old_dir != dir || flagged);
    let digest = net::wire::atom_appearance_digest(vm, mob.data);
    if server.identity_matches_digest(connection, mob.data, dir, moved, digest) {
        return;
    }
    let missed = vm.icon_store.missed_ordinals();
    let Some(body) = server.own_mob_body(vm, resources, mob.data, 0, dir, moved) else {
        return;
    };
    if let Some(appid) = server.set_live_player_identity(connection, mob.data, body) {
        if vm.icon_store.missed_ordinals() == missed {
            server.record_identity_cache(connection, mob.data, appid, dir, moved, digest);
        }
    }
}

/// The outermost turf holding `atom`, in wire coordinates. BYOND's eye sees
/// from the turf a contained mob is inside (a locker, a mech, a body bag);
/// `None` is nullspace.
fn outermost_turf(vm: &Vm<'_>, atom: u32) -> Option<(u16, u16, u16)> {
    let mut current = atom;
    for _ in 0..64 {
        match net::wire::live_object_kind(vm, current)? {
            0x0a => {
                let (x, y, z) = vm.world.grid.borrow().positions.coords(current)?;
                if x < 1 || y < 1 || z < 1 {
                    return None;
                }
                return Some(((x - 1) as u16, (y - 1) as u16, (z - 1) as u16));
            }
            0x0b => return None,
            _ => {
                let loc = vm.field_by_name(Val::object(current), "loc").filter(|v| v.tag == 0x29)?;
                current = loc.data;
            }
        }
    }
    None
}

/// `client.view` as a diameter. TG changes it at runtime (square/widescreen,
/// zoom); `(0, 0)` keeps the DMB default.
fn client_view_diameter(vm: &Vm<'_>, client: Val) -> (u16, u16) {
    let Some(value) = vm.field_by_name(client, "view") else { return (0, 0) };
    let clamp = |n: f32| -> u16 {
        if !n.is_finite() || n < 1.0 { 0 } else { (n as u64).min(0x7fff) as u16 }
    };
    match value.tag {
        0x06 | 0x0d => {
            let text = vm.string_of(value.data).to_ascii_lowercase();
            let (w, h) = text.split_once('x').unwrap_or((&text, &text));
            (clamp(w.trim().parse::<f32>().unwrap_or(0.0)), clamp(h.trim().parse::<f32>().unwrap_or(0.0)))
        }
        // A numeric view is a radius: 5 means 11x11 (DM reference, client.view).
        0x2a if value.as_f32() >= 0.0 => {
            let n = clamp(value.as_f32().trunc() * 2.0 + 1.0);
            (n, n)
        }
        _ => (0, 0),
    }
}

/// Where a client's view should be: its own mob, the eye atom (`client.eye`,
/// else the mob), and the outermost turf holding the eye. A mob in a container
/// or in nullspace still has a target, so login never waits on it.
fn client_view_target(vm: &Vm<'_>, client_id: u32) -> Option<net::view::ViewTarget> {
    let client = Val::object(client_id);
    let mob = vm.field_by_name(client, "mob").filter(|v| v.tag == 0x29)?;
    let eye = vm.field_by_name(client, "eye").filter(|v| v.tag == 0x29).unwrap_or(mob);
    let pos = outermost_turf(vm, eye.data);
    let dir = vm.field_by_name(mob, "dir").map_or(2, |v| v.as_f32() as u8);
    let perspective = vm.field_by_name(client, "perspective")
        .map_or(0, |v| v.as_f32() as u32);
    Some(net::view::ViewTarget {
        mob: mob.data,
        eye: eye.data,
        mob_mapped: net::wire::mob_has_map_appearance(vm, mob.data),
        pos,
        dir,
        view: client_view_diameter(vm, client),
        eye_perspective: perspective & 1 != 0,
    })
}

/// Follow each client's bound mob after VM work. Movement sends its own update;
/// this catches spawn, teleport, z changes, admin jumps and mob swaps.
fn sync_client_views(
    vm: &Vm<'_>,
    server: &mut net::server::Server,
    resources: &[net::server::ResourceFile],
) {
    let _stage = profiler::stage("client views");
    let _pressure = serve_samples::Phase::Views.enter();
    let _wire = serve_samples::WireStage::Views.time();
    let _send = serve_samples::SendTimer::start(false);
    server.trace_sync("views", vm);
    sync_player_identities(vm, server, resources);
    for (connection, client_id) in server.active_vm_clients() {
        if let Some(target) = client_view_target(vm, client_id) {
            server.resync_view(vm, connection, target);
        }
    }
    server.map_checkpoint("views", vm);
}

/// Regenerate each client's live `/client/screen` snapshot after VM work and
/// send only the changed frames. Without this, stock DreamSeeker keeps the
/// login HUD forever even when TG swaps icons, states or screen locations.
fn refresh_client_huds(
    vm: &Vm<'_>,
    server: &mut net::server::Server,
    resources: &[net::server::ResourceFile],
) {
    let _stage = profiler::stage("HUD");
    let _pressure = serve_samples::Phase::Hud.enter();
    let _wire = serve_samples::WireStage::Hud.time();
    let _send = serve_samples::SendTimer::start(false);
    server.declare_vm_resources(vm);
    let screens = slow_tick::span("hud_screens");
    server.refresh_client_huds(vm, resources);
    drop(screens);
    let images = slow_tick::span("hud_client_images");
    server.refresh_client_images(vm, resources);
    drop(images);
    server.map_checkpoint("hud", vm);
}

fn dispatch_verbs(
    vm: &Vm<'_>,
    verbs: Vec<net::server::VerbInvocation>,
    server: &mut net::server::Server,
) {
    for verb in verbs {
        let Some(client_id) = server.vm_client_for(verb.connection) else {
            server.log_link_diag(verb.connection, net::DiagKind::VerbNoClient, || {
                format!("[verb] connection={} has no VM client", verb.connection)
            });
            continue;
        };
        let client = Val::object(client_id);
        let link_z = link_avatar_z(vm, client);
        let player = vm.field_by_name(client, "mob").filter(|v| v.tag == 0x29)
            .unwrap_or(Val::null());
        // The client's verb list is generated from this DMB, so the id it sends
        // is already the VM proc index.
        let proc_id = verb.id as usize;
        let Some(path) = vm.proc_paths.get(proc_id).cloned() else {
            server.log_link_diag(verb.connection, net::DiagKind::VerbBadId, || {
                format!("[verb] id={} outside DMB proc table", verb.id)
            });
            continue;
        };
        // Any proc can be a verb: the engine checks no flag, category or path,
        // only that src (or the client) has it in `verbs` (MobCommand runs it by
        // name from src's verbs list), which `resolve_verb_src` enforces.
        let sent_src = verb_ref_val(
            vm,
            verb.src_kind,
            verb.src_ref,
            verb.self_ref,
            link_z,
            client,
            &verb.refs,
        );
        // dd.exe runs a verb only on a src that has it in `verbs` and that its
        // `set src` setting allows. A `set src = usr` verb (the mob default)
        // takes usr as src whatever the command names; the wire ref is often
        // the lobby mob the client cached the verb from.
        let src = match vm.resolve_verb_src(proc_id, sent_src, client, player) {
            Ok(src) => src,
            Err(why) => {
                server.log_link_diag(verb.connection, net::DiagKind::VerbSrcRefused, || {
                    format!(
                        "[verb] client={} id={} {path} refused: {why} (src ref {:#x} kind {})",
                        verb.client, verb.id, verb.src_ref, verb.src_kind
                    )
                });
                continue;
            }
        };
        // Each argument must match its `as` type and `in` clause.
        let descs: Vec<Vec<u32>> = vm.procs.get(proc_id)
            .and_then(|info| vm.lists.get(info.args))
            .map(|words| words.chunks_exact(4).map(<[u32]>::to_vec).collect())
            .unwrap_or_default();
        let mut args = Vec::with_capacity(verb.args.len());
        let mut refused = None;
        for (i, arg) in verb.args.iter().enumerate() {
            let sent = match arg {
                net::messages::VerbArg::Text(text) => runtime::ticker::SentArg::Text(
                    Val { tag: 0x06, data: vm.alloc_string(text.clone()) },
                ),
                net::messages::VerbArg::Number(number) => runtime::ticker::SentArg::Number(*number),
                net::messages::VerbArg::Atom { kind, ref_id, x, y } => runtime::ticker::SentArg::Atom(
                    verb_arg_atom_val(vm, *kind, *ref_id, *x, *y, link_z, &verb.refs),
                ),
            };
            let Some(desc) = descs.get(i) else {
                // dd.exe's handling of surplus arguments is not pinned; they are
                // passed through as sent.
                args.push(match sent {
                    runtime::ticker::SentArg::Text(v) | runtime::ticker::SentArg::Atom(v) => v,
                    runtime::ticker::SentArg::Number(n) => Val::num(n),
                });
                continue;
            };
            match vm.convert_verb_arg(desc, sent, player) {
                Ok(v) => args.push(v),
                Err(why) => {
                    refused = Some(format!("argument {}: {why}", i + 1));
                    break;
                }
            }
        }
        if let Some(why) = refused {
            server.log_link_diag(verb.connection, net::DiagKind::VerbArgRefused, || {
                format!("[verb] client={} id={} {path} refused: {why}", verb.client, verb.id)
            });
            continue;
        }
        if net::trace("ui") {
            let ready = vm.field_by_name(client, "fully_created")
                .map(|v| v.truthy())
                .unwrap_or(false);
            eprintln!(
                "[verb] client={} id={} src_kind={} src_ref={:#x} fully_created={ready} mob_tag={:#x} -> {proc_id}:{path}",
                verb.client, verb.id, verb.src_kind, verb.src_ref, player.tag
            );
        }
        // The checks above use the sent proc's settings; what runs is src's own
        // verb of that name (MobCommand calls it by name on src).
        let Some(run) = vm.verb_to_run(src, proc_id) else {
            server.log_link_diag(verb.connection, net::DiagKind::VerbNoSuchOnSrc, || {
                format!("[verb] client={} id={} {path}: src has no verb of that name", verb.client, verb.id)
            });
            continue;
        };
        match vm.call_as(run, args, 0, src, player) {
            Ok(_) => {}
            Err(error) => eprintln!("[verb] {path} error: {}", net::sanitize_single_line(&error)),
        }
    }
}

/// A list value as c2s DMValue `(kind, value)`, following DD's
/// `NetRef_EncodeTypeId`. The client sends exactly this pair inside the final
/// c2s 0x0002 verb frame after a 0x0039 resolution.
fn dm_wire_ref(vm: &Vm<'_>, value: Val) -> (u8, u32) {
    match value.tag {
        0x00 => (0x00, 0x0000_ffff),
        0x29 => {
            let class = vm.heap().class_of(value.data);
            let type_tag = class.and_then(|class| vm.class_paths.get(class as usize))
                .map_or(0, |path| class_type_tag(path));
            match type_tag {
                0x08 => (0x02, value.data),
                0x09 => (0x01, value.data),
                0x0A => {
                    // A turf has no atom-table ref: DS names it by its flat
                    // wire cell id, the same number `turf_by_cell` reads.
                    let grid = vm.world.grid.borrow();
                    grid.positions.coords(value.data)
                        .and_then(|(x, y, z)| {
                            let (maxx, maxy, _) = grid.dimensions;
                            (x >= 1 && y >= 1 && z >= 1)
                                .then(|| (((z - 1) * maxy + (y - 1)) * maxx + (x - 1)) as u32)
                        })
                        .map_or((0x09, (0x29u32 << 24) | value.data), |cell| (0x07, cell))
                }
                0x0B => (0x04, value.data),
                _ => (0x09, (0x29u32 << 24) | value.data),
            }
        }
        0x2A => (0x0A, value.data),
        tag => (0x09, (tag as u32) << 24 | value.data),
    }
}

/// `dm_wire_ref` names obj/mob atoms by their VM object id, which is only the
/// wire value after a verb is already running. An argproc list reply must use
/// the atom-table ref the client holds, since DS appends that ref to the picked
/// name; the `in world` popup has no such suffix and uses `dm_wire_ref` directly.
fn held_ref_for(table: net::ids::Table, object: u32, refs: &net::wire::WireRefMap) -> Option<u32> {
    refs.iter()
        .find(|&((held_table, _), held_object)| *held_table == table && *held_object == object)
        .map(|((_, reference), _)| *reference)
}

fn client_dm_wire_ref(
    vm: &Vm<'_>,
    value: Val,
    refs: &net::wire::WireRefMap,
) -> (u8, u32) {
    let (kind, object) = dm_wire_ref(vm, value);
    match kind {
        0x01 | 0x02 => {
            let table = if kind == 0x02 { net::ids::Table::Mob } else { net::ids::Table::Obj };
            held_ref_for(table, object, refs).map_or((kind, object), |reference| (kind, reference))
        }
        _ => (kind, object),
    }
}

/// Type bit corresponding to a DM value for verb `as` masks.
fn verb_val_type_bit(vm: &Vm<'_>, value: Val) -> u32 {
    use runtime::ticker::arg_type;
    match value.tag {
        0x00 => arg_type::NULL,
        0x06 => arg_type::TEXT | arg_type::MESSAGE,
        0x2A => arg_type::NUM,
        0x29 => {
            let class = vm.heap().class_of(value.data);
            class.and_then(|class| vm.class_paths.get(class as usize))
                .map_or(0, |path| match class_type_tag(path) {
                    0x08 => arg_type::MOB,
                    0x09 => arg_type::OBJ,
                    0x0A => arg_type::TURF,
                    0x0B => arg_type::AREA,
                    _ => 0,
                })
        }
        _ => 0,
    }
}

fn verb_type_mask_accepts_bit(mask: u32, bit: u32) -> bool {
    if mask == 0 || mask & runtime::ticker::arg_type::ANYTHING != 0 {
        return true;
    }
    bit != 0 && mask & bit != 0
}

/// Which DMB list entries the argproc's type mask lets this client choose.
fn verb_type_mask_accepts(vm: &Vm<'_>, mask: u32, value: Val) -> bool {
    verb_type_mask_accepts_bit(mask, verb_val_type_bit(vm, value))
}

fn verb_list_value(vm: &Vm<'_>, arg: &net::messages::VerbArg, link_z: Option<u16>, refs: &net::wire::WireRefMap) -> Val {
    match arg {
        net::messages::VerbArg::Text(text) => Val { tag: 0x06, data: vm.alloc_string(text.clone()) },
        net::messages::VerbArg::Number(number) => Val::num(*number),
        net::messages::VerbArg::Atom { kind, ref_id, x, y } => {
            verb_arg_atom_val(vm, *kind, *ref_id, *x, *y, link_z, refs)
        }
    }
}

/// Evaluate the argproc named by a 0x003f/0x0039 `Filter`. DD appends the
/// request's text as one more DM string only when that is the proc's next
/// declared argument (`GetArgList`); otherwise it calls the proc with just the
/// arguments the client already supplied.
fn call_verb_argproc(
    vm: &Vm<'_>,
    invocation: &net::server::VerbListInvocation,
    src: Val,
    player: Val,
    link_z: Option<u16>,
) -> Option<Val> {
    use net::messages::{unescape_verb_text, verb_argproc_wants_text};
    let request = &invocation.request;
    let proc_id = *vm.argprocs.get(request.filter as usize)? as usize;
    let mut args: Vec<Val> = request.args.iter()
        .map(|arg| verb_list_value(vm, arg, link_z, &invocation.refs))
        .collect();
    let declared = vm.procs.get(proc_id)
        .and_then(|info| vm.lists.get(info.args))
        .map_or(0, |words| words.len() / 4);
    if verb_argproc_wants_text(declared, request.args.len()) {
        let text = unescape_verb_text(&request.text).to_owned();
        args.push(Val { tag: 0x06, data: vm.alloc_string(text) });
    }
    match vm.call_as(proc_id, args, 0, src, player) {
        Ok(value) => Some(value),
        Err(error) => {
            if net::trace("ui") {
                eprintln!("[verb-list] argproc {proc_id} error: {error}");
            }
            None
        }
    }
}

fn verb_list_items(vm: &Vm<'_>, value: Val) -> Vec<Val> {
    if value.tag == 0x28 { vm.lists().items(value.data) } else { vec![value] }
}

fn verb_choice_name(vm: &Vm<'_>, value: Val) -> String {
    strip_text_markers(&vm.render_val(&value)).into_owned()
}

/// `for (x in world)` in DD's order: mobs, objs, areas, then turfs, each in
/// creation order. The c2s 0x007c popup and plain-name 0x002d resolve use this
/// same atom set, without calling a DMB argproc.
fn world_arg_atoms(vm: &Vm<'_>) -> Vec<Val> {
    vm.standalone_frame(Val::null(), 0).list_items(runtime::WORLD_CONTENTS.data)
}

/// Answer c2s 0x003f with the names in the argproc's filtered list, and c2s
/// 0x0039 with the list value the typed or picked name resolves to. Both run
/// on the VM tick because the list can be any DM expression.
fn dispatch_verb_list_requests(
    vm: &Vm<'_>,
    expands: Vec<net::server::VerbListInvocation>,
    resolves: Vec<net::server::VerbListInvocation>,
    server: &mut net::server::Server,
) {
    use net::messages::{
        atom_arg_ref_from_text, contains_full_word, input_choices, input_resolved,
        verb_choice_text, verb_list_choice_text, words_equal, S2C_INPUT_CHOICES,
        S2C_INPUT_RESOLVED,
    };
    for (invocation, resolving) in expands.into_iter().map(|i| (i, false))
        .chain(resolves.into_iter().map(|i| (i, true)))
    {
        let conn = invocation.connection;
        let msg_type = if resolving { "verb-list resolve" } else { "verb-list expand" };
        server.dispatch_shared(conn, msg_type, |server| {
            let Some(client_id) = server.vm_client_for(invocation.connection) else {
                server.log_link_diag(invocation.connection, net::DiagKind::VerbListNoClient, || {
                    format!("[verb-list] connection={} has no VM client", invocation.connection)
                });
                return;
            };
            let client = Val::object(client_id);
            let player = vm.field_by_name(client, "mob").filter(|v| v.tag == 0x29)
                .unwrap_or(Val::null());
            let link_z = link_avatar_z(vm, client);
            // A resolve can name any atom the client holds; the request's `refs`
            // only carries its src and supplied args, so use the full held map.
            let wire_refs = server.client_held_refs(invocation.connection);
            let src = verb_list_src_val(
                vm,
                invocation.request.src_kind,
                invocation.request.src_ref,
                link_z,
                client,
                &invocation.refs,
            );
            let Some(list) = call_verb_argproc(vm, &invocation, src, player, link_z) else {
                let body = if resolving { input_resolved(0, 0xffff) } else { input_choices(&[]) };
                let typ = if resolving { S2C_INPUT_RESOLVED } else { S2C_INPUT_CHOICES };
                server.send_to_connection(invocation.connection, typ, &body);
                return;
            };
            let items = verb_list_items(vm, list);
            if resolving {
                let text = verb_list_choice_text(&invocation.request.text);
                let suffix_ref = atom_arg_ref_from_text(&invocation.request.text);
                let listed: Vec<(Val, String, (u8, u32))> = items.iter().copied()
                    .map(|value| (value, verb_choice_name(vm, value), client_dm_wire_ref(vm, value, &wire_refs)))
                    .collect();
                // DS appends a unique atom ref to every picked name. Two atoms in
                // view() can share a name, so prefer that exact ref over the name.
                let found = suffix_ref.and_then(|want| {
                    listed.iter().find(|(value, _, wire)| {
                        verb_type_mask_accepts(vm, invocation.request.type_mask, *value)
                            && *wire == want
                    }).map(|(value, _, _)| *value)
                }).or_else(|| {
                    listed.iter().find(|(value, name, _)| {
                        verb_type_mask_accepts(vm, invocation.request.type_mask, *value)
                            && words_equal(text, name)
                    }).map(|(value, _, _)| *value)
                });
                let (kind, value) = found.map_or((0, 0xffff), |value| {
                    client_dm_wire_ref(vm, value, &wire_refs)
                });
                if net::trace("ui") {
                    let listed_dbg: Vec<(u32, &str, (u8, u32))> = listed.iter()
                        .map(|(value, name, wire)| (value.data, name.as_str(), *wire))
                        .collect();
                    eprintln!(
                        "[verb-list] resolve filter={} proc={:?} mask={:#x} req_src={:#x}/{:#x} src={:#x}/{} player={:#x}/{} text={} name={} ref={:?} listed={:?} -> {}:{}",
                        invocation.request.filter,
                        vm.argprocs.get(invocation.request.filter as usize),
                        invocation.request.type_mask,
                        invocation.request.src_kind,
                        invocation.request.src_ref,
                        src.tag,
                        src.data,
                        player.tag,
                        player.data,
                        net::escape_log_text(&invocation.request.text),
                        net::escape_log_text(text),
                        suffix_ref,
                        listed_dbg,
                        kind,
                        value,
                    );
                }
                server.send_to_connection(
                    invocation.connection,
                    S2C_INPUT_RESOLVED,
                    &input_resolved(kind, value),
                );
            } else {
                let mut seen = std::collections::HashSet::new();
                let mut choices = Vec::new();
                for value in items {
                    if !verb_type_mask_accepts(vm, invocation.request.type_mask, value) {
                        continue;
                    }
                    let name = verb_choice_name(vm, value);
                    if seen.insert(name.clone()) && contains_full_word(&invocation.request.text, &name) {
                        choices.push(verb_choice_text(&name));
                    }
                }
                server.send_to_connection(
                    invocation.connection,
                    S2C_INPUT_CHOICES,
                    &input_choices(&choices),
                );
            }
        });
    }
}

const WORLD_ARG_ATOM_MASK: u32 = runtime::ticker::arg_type::MOB
    | runtime::ticker::arg_type::OBJ
    | runtime::ticker::arg_type::TURF
    | runtime::ticker::arg_type::AREA;

/// Atom-type bitmask that `proc_id`'s `in world` argument(s) permit.
fn proc_world_arg_mask(vm: &Vm<'_>, proc_id: usize) -> u32 {
    let Some(info) = vm.procs.get(proc_id) else {
        return 0;
    };
    let Some(args) = vm.lists.get(info.args) else {
        return 0;
    };
    let mut allowed = 0u32;
    for arg in args.chunks_exact(4) {
        let clause_kind = (arg[1] & 0xff) as u8;
        if clause_kind != runtime::ticker::src_kind::WORLD {
            continue;
        }
        let mask = arg[0];
        if mask == 0 || (mask & runtime::ticker::arg_type::ANYTHING) != 0 {
            allowed |= WORLD_ARG_ATOM_MASK;
        } else {
            allowed |= mask & WORLD_ARG_ATOM_MASK;
        }
    }
    allowed
}

/// The stock world popup names a mask, not its verb or source. Check live
/// installations and the same source rules as invocation before indexing.
fn client_has_world_arg_verb(vm: &Vm<'_>, server: &net::server::Server, connection: u64, client_id: u32, type_mask: u32) -> bool {
    let required = if type_mask == 0 || (type_mask & runtime::ticker::arg_type::ANYTHING) != 0 {
        WORLD_ARG_ATOM_MASK
    } else {
        type_mask & WORLD_ARG_ATOM_MASK
    };
    if required == 0 {
        return false;
    }
    let client = Val::object(client_id);
    let mob = vm.field_by_name(client, "mob").filter(|v| v.tag == 0x29).unwrap_or(Val::null());
    let mut allowed = 0;
    let mut check = |id| {
        let object = Val::object(id);
        let Some(list) = vm.field_by_name(object, "verbs").filter(|v| v.tag == 0x28) else { return false };
        let candidates = vm.lists().with_positions(list.data, |items| {
            items.iter().filter(|v| v.tag == 0x26).filter_map(|v| {
                let proc = v.data as usize;
                let mask = proc_world_arg_mask(vm, proc);
                (mask & required & !allowed != 0).then_some((proc, mask))
            }).collect::<Vec<_>>()
        });
        for (proc, mask) in candidates {
            if let Ok(src) = vm.resolve_verb_src(proc, object, client, mob)
                && let Some(current) = vm.verb_to_run(src, proc) {
                allowed |= mask & proc_world_arg_mask(vm, current);
                if required & !allowed == 0 { return true; }
            }
        }
        false
    };
    if check(client_id) { return true; }
    if mob.tag != 0x29 { return false; }
    if check(mob.data) { return true; }
    if vm.world.contents.borrow().get(mob.data).iter().copied().any(&mut check) { return true; }
    server.any_map_verb_source(connection, vm, check)
}

/// Per-tick cache for `in world` expand/resolve (`0x007c` / plain `0x002d`).
/// Builds the global atom index once per VM tick and fills names lazily for
/// requested types. Resolve rechecks the selected name against the live VM.
#[derive(Default)]
struct WorldArgCache {
    tick: Option<u64>,
    entries: Option<Vec<(Val, u32, Option<String>)>>,
    index_builds: u64,
    name_renders: u64,
}

impl WorldArgCache {
    fn sync_tick(&mut self, tick: u64) {
        if self.tick != Some(tick) {
            self.tick = Some(tick);
            self.entries = None;
        }
    }

    fn ensure_entries(&mut self, vm: &Vm<'_>) -> &mut Vec<(Val, u32, Option<String>)> {
        if self.entries.is_none() {
            self.index_builds += 1;
            let entries = world_arg_atoms(vm)
                .into_iter()
                .map(|value| (value, verb_val_type_bit(vm, value), None))
                .collect();
            self.entries = Some(entries);
        }
        self.entries.as_mut().unwrap()
    }
}

/// Answer c2s 0x007c with the world atoms whose names contain the typed text,
/// and c2s 0x002d plain names with the world atom DD's `Verb_MatchNameInList`
/// would choose. Unlike 0x003f, neither goes through a DMB argproc: the `in
/// world` descriptor's high filter byte has no argproc entry.
///
/// Served only for an admitted link with a VM client that owns a verb with a
/// matching `in world` argument. Expand and resolve share one configurable
/// intake budget per link and use the same tick's global name index.
fn dispatch_world_arg_requests(
    vm: &Vm<'_>,
    requests: Vec<net::server::WorldArgInvocation>,
    server: &mut net::server::Server,
    cache: &mut WorldArgCache,
) {
    use net::messages::{
        contains_full_word, input_choices, input_resolved, verb_choice_text, words_equal,
        S2C_INPUT_CHOICES, S2C_INPUT_RESOLVED,
    };
    if requests.is_empty() { return; }
    cache.sync_tick(vm.now.get());
    for invocation in requests {
        let resolving = invocation.resolving;
        let operation = if resolving { "world-arg resolve" } else { "world-arg expand" };
        server.dispatch_shared(invocation.connection, operation, |server| {
            let Some(client_id) = server.vm_client_for(invocation.connection) else {
                server.note_world_arg_refused(
                    invocation.connection,
                    "world_arg_no_client",
                    "refused in-world arg request without VM client",
                );
                return;
            };
            if !client_has_world_arg_verb(vm, server, invocation.connection, client_id, invocation.type_mask) {
                server.note_world_arg_refused(
                    invocation.connection,
                    "world_arg_no_verb",
                    "refused in-world arg request (client has no matching in-world verb)",
                );
                return;
            }
            cache.ensure_entries(vm);
            let entries = cache.entries.as_mut().unwrap();
            let name_renders = &mut cache.name_renders;
            if resolving {
                let mut found = None;
                for (value, bit, cached_name) in entries.iter_mut() {
                    if !verb_type_mask_accepts_bit(invocation.type_mask, *bit) {
                        continue;
                    }
                    let name = cached_name.get_or_insert_with(|| {
                        *name_renders += 1;
                        verb_choice_name(vm, *value)
                    });
                    if words_equal(&invocation.text, name) && vm.heap().exists(value.data)
                        && words_equal(&invocation.text, &verb_choice_name(vm, *value)) {
                        found = Some(*value);
                        break;
                    }
                }
                // DD's `0x0039` reply sends the matched DM value through
                // `NetRef_EncodeTypeId`, not a client-held table ref.
                let (kind, value) = found.map_or((0, 0xffff), |value| dm_wire_ref(vm, value));
                if net::trace("ui") {
                    eprintln!(
                        "[world-arg] resolve mask={:#x} text={} -> {}:{}",
                        invocation.type_mask, net::escape_log_text(&invocation.text), kind, value
                    );
                }
                server.send_to_connection(
                    invocation.connection,
                    S2C_INPUT_RESOLVED,
                    &input_resolved(kind, value),
                );
            } else {
                let mut seen = std::collections::HashSet::new();
                let mut choices = Vec::new();
                for (value, bit, cached_name) in entries.iter_mut() {
                    if !verb_type_mask_accepts_bit(invocation.type_mask, *bit) {
                        continue;
                    }
                    let name = cached_name.get_or_insert_with(|| {
                        *name_renders += 1;
                        verb_choice_name(vm, *value)
                    });
                    if contains_full_word(&invocation.text, name) && seen.insert(name.as_str()) {
                        choices.push(verb_choice_text(name));
                        if choices.len() == u16::MAX as usize { break; }
                    }
                }
                if net::trace("ui") {
                    eprintln!(
                        "[world-arg] expand mask={:#x} text={} choices={:?}",
                        invocation.type_mask, net::escape_log_text(&invocation.text), choices
                    );
                }
                server.send_to_connection(
                    invocation.connection,
                    S2C_INPUT_CHOICES,
                    &input_choices(&choices),
                );
            }
        });
    }
}

fn mouse_value_val(
    vm: &Vm<'_>,
    value: net::messages::MouseValue,
    self_ref: u32,
    link_z: Option<u16>,
    refs: &net::wire::WireRefMap,
) -> Val {
    match value {
        net::messages::MouseValue::Text(text) => Val { tag: 0x06, data: vm.alloc_string(text) },
        net::messages::MouseValue::Number(number) => Val::num(number),
        net::messages::MouseValue::Atom { kind, ref_id, x, y } => {
            let _ = self_ref;
            wire_atom_val(vm, kind, ref_id, x, y, link_z, refs)
        }
    }
}

fn atom_mouse_proc(
    vm: &Vm<'_>,
    name: &str,
    object: Val,
    args: Vec<Val>,
    usr: Val,
) -> Result<Val, String> {
    if object.tag != 0x29 {
        return Ok(Val::null());
    }
    let class = vm.heap().class_of(object.data).map(|class| class as usize);
    let Some(proc) = class.and_then(|class| vm.class_method(class, name)) else {
        return Ok(Val::null());
    };
    vm.call_as(proc, args, 0, object, usr)
}

/// The hover report (`c2s 0x0002` subtype 8) names one atom, but stock DD turns
/// it into MouseEntered/MouseExited/MouseMove by comparing it with the previous
/// report from the same connection. Keep both the wire identity and the resolved
/// object so an exit can still name the old atom after an appearance refresh.
#[derive(Clone, Debug)]
struct HoverState {
    over: net::messages::MouseValue,
    object: Val,
    control: String,
}

fn mouse_value_is_null(value: &net::messages::MouseValue) -> bool {
    matches!(value, net::messages::MouseValue::Atom { kind: 0, .. })
}

fn same_mouse_value(
    left: &net::messages::MouseValue,
    right: &net::messages::MouseValue,
) -> bool {
    use net::messages::MouseValue;
    match (left, right) {
        (MouseValue::Atom { kind: lk, ref_id: lr, x: lx, y: ly },
         MouseValue::Atom { kind: rk, ref_id: rr, x: rx, y: ry }) => {
            lk == rk && lr == rr && lx == rx && ly == ry
        }
        (MouseValue::Number(l), MouseValue::Number(r)) => l.to_bits() == r.to_bits(),
        (MouseValue::Text(l), MouseValue::Text(r)) => l == r,
        _ => false,
    }
}

/// Call the client mouse proc when the DMB defines one; its default action is
/// the atom proc, which we invoke directly when there is no client override.
fn call_mouse_proc(
    vm: &Vm<'_>,
    client_id: u32,
    player: Val,
    name: &str,
    object: Val,
    location: Val,
    control: &str,
    params: &str,
) -> Result<Val, String> {
    let client = Val::object(client_id);
    let args = vec![
        object.clone(),
        location.clone(),
        Val { tag: 0x06, data: vm.alloc_string(control.to_owned()) },
        Val { tag: 0x06, data: vm.alloc_string(params.to_owned()) },
    ];
    let client_class = vm.heap().class_of(client_id).map(|class| class as usize);
    if let Some(proc) = client_class.and_then(|class| vm.class_method(class, name)) {
        vm.call_as(proc, args, 0, client, player)
    } else {
        atom_mouse_proc(vm, name, object, args[1..].to_vec(), player)
    }
}

fn report_mouse_result(
    vm: &Vm<'_>,
    client: Val,
    client_id: u32,
    name: &str,
    result: &Result<Val, String>,
) {
    if net::trace("ui") {
        let ready = vm.field_by_name(client, "fully_created")
            .map(|v| v.truthy())
            .unwrap_or(false);
        eprintln!("[mouse] client={client_id} {name} fully_created={ready} result={result:?}");
    }
    if let Err(error) = result {
        eprintln!("[mouse] {name} error: {}", net::sanitize_single_line(&error));
    }
}

fn dispatch_mouse(
    vm: &Vm<'_>,
    mouse: Vec<net::server::MouseInvocation>,
    server: &mut net::server::Server,
    hover: &mut HashMap<u64, HoverState>,
) {
    let _stage = profiler::stage("mouse execution");
    for invocation in mouse {
        let conn = invocation.connection;
        server.dispatch_shared(conn, "mouse", |server| {
            let Some(client_id) = server.vm_client_for(invocation.connection) else {
                hover.remove(&invocation.connection);
                server.log_link_diag(invocation.connection, net::DiagKind::MouseNoClient, || {
                    format!("[mouse] connection={} has no VM client", invocation.connection)
                });
                return;
            };
            let client = Val::object(client_id);
            let link_z = link_avatar_z(vm, client);
            let player = vm.field_by_name(client, "mob").filter(|v| v.tag == 0x29)
                .unwrap_or(Val::null());
            let command = invocation.command;
            let over = mouse_value_val(
                vm,
                command.over.clone(),
                invocation.self_ref,
                link_z,
                &invocation.refs,
            );
            let location = mouse_value_val(
                vm,
                command.location,
                invocation.self_ref,
                link_z,
                &invocation.refs,
            );
            let control = command.control;
            let params = command.params;

            if command.sub == 8 {
                let previous = hover.get(&invocation.connection).cloned();
                let same = previous.as_ref().is_some_and(|state| {
                    same_mouse_value(&state.over, &command.over) && state.control == control
                });
                if same {
                    let state = previous.as_ref().unwrap();
                    if !mouse_value_is_null(&command.over) {
                        let result = call_mouse_proc(
                            vm, client_id, player, "MouseMove", state.object.clone(),
                            location, &control, &params,
                        );
                        report_mouse_result(vm, client, client_id, "MouseMove", &result);
                    }
                    if let Some(state) = hover.get_mut(&invocation.connection) {
                        state.object = over;
                    }
                } else {
                    if let Some(state) = previous {
                        let result = call_mouse_proc(
                            vm, client_id, player.clone(), "MouseExited", state.object,
                            location.clone(), &control, &params,
                        );
                        report_mouse_result(vm, client, client_id, "MouseExited", &result);
                    }
                    if mouse_value_is_null(&command.over) {
                        hover.remove(&invocation.connection);
                    } else {
                        let result = call_mouse_proc(
                            vm, client_id, player, "MouseEntered", over.clone(),
                            location, &control, &params,
                        );
                        report_mouse_result(vm, client, client_id, "MouseEntered", &result);
                        hover.insert(invocation.connection, HoverState {
                            over: command.over,
                            object: over,
                            control,
                        });
                    }
                }
                return;
            }

            let name = match command.sub {
                3 => "Click",
                4 => "DblClick",
                5 => "MouseUp",
                6 => "MouseDown",
                other => {
                    if net::trace("ui") {
                        eprintln!("[mouse] unhandled subtype {other:#x}");
                    }
                    return;
                }
            };
            // A click naming an obj/mob this connection does not hold is dropped
            // rather than delivered with a null or foreign object.
            if let net::messages::MouseValue::Atom { kind: 1 | 2, ref_id, .. } = command.over {
                if over.tag != 0x29 {
                    server.log_link_diag(invocation.connection, net::DiagKind::MouseRefused, || {
                        format!("[mouse] client={client_id} {name} refused: unknown ref {ref_id:#x}")
                    });
                    return;
                }
            }
            let result = call_mouse_proc(
                vm, client_id, player, name, over, location, &control, &params,
            );
            report_mouse_result(vm, client, client_id, name, &result);
        });
    }
}

/// c2s 0x0002 subtype 7: MouseDrag / MouseDrop / MouseWheel with the
/// client's own argument list. A `/client` override gets every argument; the
/// built-in default forwards to the first argument's atom proc with the rest,
/// as DD's client mouse defaults do.
fn dispatch_mouse_ext(
    vm: &Vm<'_>,
    calls: Vec<net::server::MouseExtInvocation>,
    server: &mut net::server::Server,
) {
    let _stage = profiler::stage("extended mouse execution");
    for invocation in calls {
        let conn = invocation.connection;
        server.dispatch_shared(conn, "mouse-ext", |server| {
            let Some(client_id) = server.vm_client_for(invocation.connection) else {
                return;
            };
            let Some(name) = invocation.command.proc_name() else {
                let proc_id = invocation.command.proc_id;
                server.log_link_diag(invocation.connection, net::DiagKind::MouseExtUnmapped, || {
                    format!(
                        "[rustyond] mouse subtype 7 names proc {proc_id:#x}, which rustyond does not map; dropped"
                    )
                });
                return;
            };
            let client = Val::object(client_id);
            let link_z = link_avatar_z(vm, client);
            let player = vm.field_by_name(client, "mob").filter(|v| v.tag == 0x29)
                .unwrap_or(Val::null());
            let args: Vec<Val> = invocation.command.args.iter().cloned()
                .map(|value| mouse_value_val(vm, value, invocation.self_ref, link_z, &invocation.refs))
                .collect();
            let object = args.first().copied().unwrap_or(Val::null());
            if let Some(net::messages::MouseValue::Atom { kind: 1 | 2, ref_id, .. }) = invocation.command.args.first() {
                if object.tag != 0x29 {
                    let ref_id = *ref_id;
                    server.log_link_diag(invocation.connection, net::DiagKind::MouseRefused, || {
                        format!("[mouse] client={client_id} {name} refused: unknown ref {ref_id:#x}")
                    });
                    return;
                }
            }
            let client_class = vm.heap().class_of(client_id).map(|class| class as usize);
            let result = if let Some(proc) = client_class.and_then(|class| vm.class_method(class, name)) {
                vm.call_as(proc, args, 0, client, player)
            } else {
                atom_mouse_proc(vm, name, object, args.get(1..).unwrap_or(&[]).to_vec(), player)
            };
            report_mouse_result(vm, client, client_id, name, &result);
        });
    }
}

/// Apply VM map/appearance mutations to the long-lived wire scene. This is the
/// only path that patches geometry after boot; it never rescans the VM into a
/// full `WireWorld`.
///
/// Every network pass starts in `refresh_client_huds`, here, or in
/// `flush_outbound` (the login path declares on its own first), and each starts
/// by declaring the run-time icons the VM queued when it assigned them
/// (`Vm::appearance_icon`), so no build in the pass names one without an
/// ordinal. Only a build that converts an icon itself can still miss; a map
/// record built so is journaled again (`net::server::map_body`) and rebuilt
/// here once, after a second declaration.
fn flush_map_mutations(
    server: &mut net::server::Server,
    vm: &Vm<'_>,
    resources: &[net::server::ResourceFile],
) {
    let _stage = profiler::stage("map mutations");
    let _pressure = serve_samples::Phase::Mutations.enter();
    let _wire = serve_samples::WireStage::Mutations.time();
    let _send = serve_samples::SendTimer::start(false);
    #[cfg(feature = "vm-counters")]
    let _scope = crate::vm_counters::scopes::publication(&vm.exec, vm.now.get());
    let _timer = Timer::start(Stage::MapFlush);
    for _ in 0..2 {
        server.declare_vm_resources(vm);
        let mutations = vm.take_map_mutations();
        if mutations.is_empty() {
            break;
        }
        let missed = vm.icon_store.missed_ordinals();
        let trace = net::trace("map");
        for mutation in mutations {
            if trace {
                eprintln!("[journal] {mutation:?}");
            }
            // The server reads positions from the live VM, so initial placement,
            // detachment and repeated moves all converge on the current state;
            // a step whose movement frames were already sent is skipped there.
            server.apply_map_mutation(vm, resources, mutation);
        }
        if vm.icon_store.missed_ordinals() == missed {
            break;
        }
    }
    server.flush_liquid_visuals(vm);
    server.flush_vm_object_deltas(vm);
    server.flush_vis_contents(vm);
    server.flush_particles(vm);
    server.clear_key_moves();
    server.map_checkpoint("map-mutations", vm);
}

/// Deliver the VM's queued client messages (browse, winset, output, ...) to the
/// wire, then feed any winget/prompt answers back into parked procs. Image adds
/// and animation frames go out last, after those resumed procs have queued their
/// own effects. Runs between VM quiescence and the next poll, on the VM thread.
fn flush_outbound(server: &mut net::server::Server, vm: &Vm<'_>) {
    publish_outbound(server, vm, false);
}

fn trace_outbound(action: &Outbound) {
    let preview = |s: &str| -> String {
        let mut t: String = s.chars().take(160).collect();
        if t.len() < s.len() {
            t.push('…');
        }
        net::escape_log_text(&t)
    };
    match action {
        Outbound::Output { clients, text, control } => {
            eprintln!("[out] output ctl={control:?} targets={:?} text={}", clients, preview(text));
        }
        Outbound::WinOutput { clients, text, control } => {
            eprintln!("[out] winoutput ctl={control:?} targets={clients:?} text={}", preview(text));
        }
        Outbound::Browse { clients, body, options, close } => {
            eprintln!("[out] browse opts={options:?} close={close} targets={clients:?} body={}", preview(body));
        }
        Outbound::BrowseRsc { clients, data, name } => {
            eprintln!("[out] browse_rsc name={name:?} bytes={} targets={clients:?}", data.len());
        }
        Outbound::WinSet { clients, control, params } => {
            eprintln!("[out] winset ctl={control:?} targets={clients:?} params={}", preview(params));
        }
        Outbound::ControlFreak { client, value } => {
            eprintln!("[out] control_freak={value} target={client}");
        }
        Outbound::MousePointer { client, verbs, value } => {
            eprintln!("[out] mouse pointer={value:?} verbs={} target={client}", verbs.len());
        }
        Outbound::ClientVerbs { client, verbs, cursor } => {
            eprintln!("[out] client verbs={} cursor={cursor:?} target={client}", verbs.len());
        }
        Outbound::ClientColor { client, .. } => {
            eprintln!("[out] client color target={client}");
        }
        Outbound::PopupMenus { client, enabled } => {
            eprintln!("[out] popup menus enabled={enabled} target={client}");
        }
        Outbound::VerbPanel { client, enabled } => {
            eprintln!("[out] verb panel enabled={enabled} target={client}");
        }
        Outbound::WinGet { client, control, prop, req, flag } => {
            eprintln!("[out] winget ctl={control:?} prop={prop:?} req={req} flag={flag} target={client}");
        }
        Outbound::MeasureText { client, text, style, width, req } => {
            eprintln!("[out] measure req={req} width={width} style={} text={} target={client}",
                preview(style), preview(text));
        }
        Outbound::SoundQuery { client, req } => {
            eprintln!("[out] sound query req={req} target={client}");
        }
        Outbound::Disconnect { client } => {
            eprintln!("[out] disconnect target={client}");
        }
        Outbound::InputPrompt { client, id, title, default, message, mask, filter, filter_kind, choices } => {
            eprintln!(
                "[out] input id={id} title={} default={} message={} mask={:#x} filter={filter} kind={filter_kind} choices={} target={client}",
                preview(title), preview(default), preview(message), mask, choices.len()
            );
        }
        Outbound::AlertRequest { client, id, message, title, buttons } => {
            eprintln!(
                "[out] alert id={id} title={} message={} buttons={:?} target={client}",
                preview(title), preview(message), buttons
            );
        }
        Outbound::Sound { clients, sound } => {
            eprintln!(
                "[out] sound res={:#x} channel={} volume={} targets={clients:?}",
                sound.resource_id, sound.channel, sound.volume
            );
        }
        Outbound::Frame { clients, typ, body } => {
            eprintln!("[out] frame type={typ:#06x} len={} targets={clients:?}", body.len());
        }
        Outbound::FileSend { clients, name, params, data, .. } => {
            eprintln!(
                "[out] file name={} params={} len={} targets={clients:?}",
                preview(name), preview(params), data.len()
            );
        }
        Outbound::Flick { clients, object, kind, .. } => {
            eprintln!("[out] flick kind={kind} object={object} targets={clients:?}");
        }
        Outbound::StatPanel { client, frame } => {
            eprintln!(
                "[out] stat flags={:#x} token={} tabs={:?} selected={:?} rows={} clears={:?} target={client}",
                frame.flags, frame.token, frame.tabs, frame.selected, frame.rows.len(), frame.clears
            );
        }
        Outbound::Perspective { client, eye } => {
            eprintln!("[out] perspective eye={eye} target={client}");
        }
        Outbound::ProfileRunning { running } => {
            eprintln!("[out] profile running={running}");
        }
        Outbound::ClientContents { client } => {
            eprintln!("[out] contents sync target={client}");
        }
        Outbound::ClientSelfRef { client, mob } => {
            eprintln!("[out] client_selfref client={client} mob={mob}");
        }
        Outbound::ClientBind { client, mob } => {
            eprintln!("[out] client_bind client={client} mob={mob}");
        }
    }
}

/// Deliver VM outbound messages that stock DD emits immediately during DM
/// execution (winset, output, sound, client cursor/verb/color binds, queries)
/// before HUD/map/view sync. Map-dependent actions (`Flick`, `StatPanel`,
/// `Disconnect`) remain queued for `publish_outbound` after map sync.
fn flush_immediate_outbound(
    server: &mut net::server::Server,
    vm: &Vm<'_>,
    map_window: &mut bool,
) -> std::time::Duration {
    if !vm.has_outbound() {
        return std::time::Duration::ZERO;
    }
    let mut window_time = std::time::Duration::ZERO;
    let _wire = serve_samples::WireStage::Outbound.time();
    let _send = serve_samples::SendTimer::start(false);
    let _stage = profiler::stage("outbound messages");
    let _timer = Timer::start(Stage::Send);
    server.declare_vm_resources(vm);
    let trace = net::trace("ui");
    for action in vm.take_immediate_outbound() {
        if trace {
            trace_outbound(&action);
        }
        if let Outbound::WinGet { client, .. } = &action
            && server.needs_constructor_interface(*client)
            && std::mem::take(map_window)
        {
            let started = std::time::Instant::now();
            let _pressure = serve_samples::Phase::MapWorkers.enter();
            server.finish_map_tick(vm);
            window_time = started.elapsed();
        }
        deliver_outbound(server, vm, action);
    }
    window_time
}

/// A served tick can append the VM-free image/animation suffix to its map jobs.
/// A disconnect writes the socket, and a reply can resume DM. Join before
/// either can observe a link, then finish that pass synchronously.
fn publish_outbound(
    server: &mut net::server::Server,
    vm: &Vm<'_>,
    mut map_window: bool,
) -> std::time::Duration {
    let flush_empty = map_window;
    let mut window_time = std::time::Duration::ZERO;
    let _wire = serve_samples::WireStage::Outbound.time();
    let _send = serve_samples::SendTimer::start(false);
    let mut join = |server: &mut net::server::Server| {
        if std::mem::take(&mut map_window) {
            let started = std::time::Instant::now();
            let _pressure = serve_samples::Phase::MapWorkers.enter();
            server.finish_map_tick(vm);
            window_time = started.elapsed();
        }
    };
    let _stage = profiler::stage("outbound messages");
    let _timer = Timer::start(Stage::Send);
    // Opens a network pass when no map flush ran first (`flush_map_mutations`).
    server.declare_vm_resources(vm);
    let trace = net::trace("ui");
    for action in vm.take_outbound() {
        if trace {
            trace_outbound(&action);
        }
        if matches!(action, Outbound::Disconnect { .. }) {
            server.map_checkpoint("before-disconnect", vm);
            join(server);
        } else if let Outbound::WinGet { client, .. } = &action
            && server.needs_constructor_interface(*client)
        {
            join(server);
        }
        deliver_outbound(server, vm, action);
    }
    // A prompt answer can resume a proc that immediately queues more output or
    // another prompt, so drain/send until both queues are quiet.
    loop {
        let winget = server.take_winget_replies();
        let prompts = server.take_prompt_replies();
        if winget.is_empty() && prompts.is_empty() {
            break;
        }
        server.map_checkpoint("before-reply", vm);
        join(server);
        // The pass's view sync has already run: what the resumed proc changes waits for
        // the next one.
        server.trace_sync("replies_after_views", vm);
        for (req, value) in winget {
            vm.resolve_winget(req, &value);
        }
        for reply in prompts {
            vm.resolve_prompt(reply.id, prompt_value(vm, server, reply.answer));
        }
        for action in vm.take_outbound() {
            // Recursive delivery: the common case is a resumed proc with no new
            // frames; calling once more keeps this function the single send path.
            deliver_outbound(server, vm, action);
        }
    }
    if flush_empty {
        server.flush_empty_worldstates();
    }
    // Reconcile image and animation frames in VM order. A MeasureText answer
    // resumes TG's runechat callback here, so its old-message fades and new
    // image create must be flushed after the prompt drain, not before it.
    server.flush_images_then_animations(vm);
    server.map_checkpoint("outbound", vm);
    join(server);
    server.finish_overlay_publication();
    window_time
}

/// Translate a decoded wire answer into the VM's prompt result type.
fn prompt_value(vm: &Vm<'_>, server: &mut net::server::Server, answer: net::messages::PromptAnswer) -> PromptValue {
    match answer {
        net::messages::PromptAnswer::Text(text) => PromptValue::Text(text),
        net::messages::PromptAnswer::Num(number) => PromptValue::Num(number),
        net::messages::PromptAnswer::Sounds(channels) => {
            PromptValue::SoundList(vm.playing_sounds(&channels, |ordinal| server.sound_query_file(vm, ordinal)))
        }
        net::messages::PromptAnswer::Null => PromptValue::Null,
        net::messages::PromptAnswer::Index(index) => PromptValue::ListIndex(index),
        net::messages::PromptAnswer::Choice { .. } => PromptValue::Null,
    }
}

/// Flush outbound frames queued during `/client/New` before the world map
/// burst runs, keeping pre-`..()` UI, `0x0071`, `mob/Login()` UI,
/// `0x0009`/`0x0038`, and post-`..()` UI in exact DM order without draining
/// images/animations before `sent_refresh`.
fn flush_login_outbound(server: &mut net::server::Server, vm: &Vm<'_>) {
    server.declare_vm_resources(vm);
    for action in vm.take_outbound() {
        if matches!(action, Outbound::ClientBind { .. }) {
            server.flush_login_images(vm);
        }
        deliver_outbound(server, vm, action);
    }
}

/// Put one queued VM action on the wire. Kept separate so resumed prompt procs
/// can reuse the same path without duplicating the resource bookkeeping.
fn deliver_outbound(server: &mut net::server::Server, vm: &Vm<'_>, action: Outbound) {
    match action {
        Outbound::Output { clients, text, control } => {
            if let Some(control) = control {
                let body = net::messages::output(&text, &control);
                server.send_to_clients(&clients, net::messages::S2C_OUTPUT, &body);
            } else {
                let body = net::messages::output_text(&text);
                server.send_to_clients(&clients, net::messages::S2C_TEXT_OUTPUT, &body);
            }
        }
        Outbound::WinOutput { clients, text, control } => {
            let body = net::messages::output(&text, &control);
            server.send_to_clients(&clients, net::messages::S2C_OUTPUT, &body);
        }
        Outbound::Browse { clients, body, options, close } => {
            let frame = net::messages::browse(&body, &options, close);
            server.send_to_clients(&clients, net::messages::S2C_BROWSE, &frame);
        }
        Outbound::BrowseRsc { clients, data, name } => {
            let file = net::server::ResourceFile::new(&name, data);
            let ordinal = server.resource_ordinal(file.id)
                .unwrap_or_else(|| server.add_dynamic_resource(&file));
            server.send_browse_rsc(&clients, ordinal, &name);
        }
        Outbound::WinSet { clients, control, params } => {
            let body = net::messages::winset(&control, &params);
            server.send_to_clients(&clients, net::messages::S2C_WINSET, &body);
        }
        Outbound::WinGet { client, control, prop, req, flag } => {
            server.send_winget_query(client, &control, &prop, req, flag);
        }
        Outbound::MeasureText { client, text, style, width, req } => {
            server.send_measure_text_query(client, &text, &style, width, req);
        }
        Outbound::SoundQuery { client, req } => server.send_sound_query(client, req),
        Outbound::InputPrompt { client, id, title, default, message, mask, filter, filter_kind, choices } => {
            let wire = choices.into_iter().map(|(text, kind, value, _)| (text, kind, value)).collect::<Vec<_>>();
            server.send_input_prompt(client, id, &title, &default, &message, mask, filter, filter_kind, &wire);
        }
        Outbound::AlertRequest { client, id, message, title, buttons } => {
            server.send_alert_request(client, id, &message, &title, &buttons);
        }
        Outbound::Sound { clients, mut sound } => {
            for id in std::iter::once(&mut sound.resource_id).chain(sound.extra_files.iter_mut()) {
                if *id == net::messages::SOUND_NO_FILE {
                    continue;
                }
                let ordinal = if *id & 0x8000_0000 != 0 {
                    vm.icon_store.dynamic_bytes(*id).map(|data| {
                        let name = vm.icon_store.resource_name(*id).unwrap_or_default();
                        let mut file = net::server::ResourceFile::new(&name, data);
                        file.kind = net::messages::file_name_type(&name);
                        server.resource_ordinal(file.id)
                            .unwrap_or_else(|| server.add_dynamic_resource(&file))
                    })
                } else {
                    vm.icon_store.resources().ok().and_then(|r| r.cache_key(*id))
                        .and_then(|(crc, _)| server.resource_ordinal(crc))
                };
                let Some(ordinal) = ordinal else {
                    eprintln!("[rustyond] cannot send missing cached sound resource {id:#x}");
                    return;
                };
                server.remember_sound_file(ordinal, *id);
                *id = ordinal;
            }
            server.send_sound(&clients, &sound);
        }
        Outbound::Frame { clients, typ, body } => {
            if typ == net::messages::S2C_CLIENT_DIR && clients.len() == 1 && body.len() == 1 {
                server.set_client_dir(clients[0], body[0]);
            } else {
                server.send_to_clients(&clients, typ, &body);
            }
        }
        Outbound::ControlFreak { client, value } => server.set_control_freak(client, value),
        Outbound::MousePointer { client, verbs, value } => {
            server.refresh_client_appearance(vm, client, &verbs, value);
        }
        Outbound::ClientVerbs { client, verbs, cursor } => {
            let _wire = serve_samples::WireStage::Verbs.time();
            server.send_client_verb_definitions(client, &verbs);
            if let Some(appid) = server.refresh_client_appearance(vm, client, &verbs, cursor)
                && net::trace("net")
            {
                eprintln!("[verb] refreshed client={client} appid={appid} verbs={}", verbs.len());
            }
        }
        Outbound::ClientColor { client, verbs, cursor } => {
            server.refresh_client_color(vm, client, &verbs, cursor);
        }
        Outbound::PopupMenus { client, enabled } => server.set_popup_menus(client, enabled),
        Outbound::VerbPanel { client, enabled } => server.set_verb_panel(client, enabled),
        Outbound::Perspective { client, eye } => server.set_perspective(client, eye),
        Outbound::ProfileRunning { running } => server.set_profile_running(running),
        Outbound::FileSend { clients, completion, res_id, file_type, name, params, data } => {
            server.send_file(&clients, res_id, file_type, &name, &params, data, completion);
        }
        Outbound::Disconnect { client } => {
            server.disconnect_vm_client(client);
        }
        Outbound::Flick { clients, object, kind, mut effect } => {
            if let net::messages::FlickIcon::Resource(id) = &mut effect {
                let Some(ordinal) = server.icon_resource_ordinal(vm, *id) else { return };
                *id = ordinal;
            }
            server.send_flick(&clients, object, kind, &effect);
        }
        Outbound::StatPanel { client, frame } => {
            if !server.send_stat_frame(client, &frame) {
                vm.stat_frame_undelivered(client);
            }
        }
        Outbound::ClientContents { client } => {
            server.sync_client_contents(vm, client);
        }
        Outbound::ClientSelfRef { client, mob } => {
            server.emit_login_selfref(client, mob);
        }
        Outbound::ClientBind { client, mob } => {
            server.emit_login_bind(vm, client, mob);
        }
    }
}

/// Tab selections (`0x006b`) start a stat cycle for the new panel at once.
fn dispatch_stat_tabs(
    server: &mut net::server::Server,
    vm: &Vm<'_>,
) {
    let _timer = serve_samples::WireStage::ClientStat.time();
    for (client, index, token, name) in server.take_stat_tabs() {
        let Some(conn) = server.connection_for_vm_client(client) else {
            continue;
        };
        server.dispatch_shared(conn, "stat-tab", |_| {
            vm.stat_tab_selected(client, index, token, name.as_deref());
        });
    }
}

/// The 0x003b category field is a tri-state: an unset var has DM's built-in
/// `"Commands"` default, while an explicit `null` and an explicit `""` are
/// distinct (stock sends an extra is-null byte for both).
#[derive(Clone, Debug, PartialEq)]
enum ClientVerbCategory {
    Default,
    Null,
    Text(String),
}

impl ClientVerbCategory {
    fn for_wire(&self) -> Option<&str> {
        match self {
            Self::Default => Some("Commands"),
            Self::Null => None,
            Self::Text(text) => Some(text),
        }
    }
}

/// Read `/client/var/default_verb_category` from the class override list. DM
/// writes it as a TypeValue triple: `[var name string id, type, value]`. With no
/// override, stock DD uses DM's built-in `"Commands"` default.
fn client_default_verb_category(
    strings: &[String],
    string_raw: &[Vec<u8>],
    overrides: Option<&[u32]>,
) -> ClientVerbCategory {
    let Some(name_id) = strings.iter().position(|s| s == "default_verb_category") else {
        return ClientVerbCategory::Default;
    };
    let Some(overrides) = overrides else {
        return ClientVerbCategory::Default;
    };
    let mut i = 0usize;
    while i < overrides.len() {
        let var_id = overrides[i] as usize;
        i += 1;
        let value = decode_value_val(overrides, &mut i);
        if var_id != name_id {
            continue;
        }
        return match value.tag {
            0x00 => ClientVerbCategory::Null,
            0x06 | 0x0d => {
                if value.data == 0xffff {
                    ClientVerbCategory::Null
                } else {
                    let text = string_raw
                        .get(value.data as usize)
                        .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
                        .or_else(|| strings.get(value.data as usize).cloned())
                        .unwrap_or_default();
                    ClientVerbCategory::Text(text)
                }
            }
            _ => ClientVerbCategory::Default,
        };
    }
    ClientVerbCategory::Default
}

fn build_server_config(
    path: &str,
    dmb: &MappedFile,
    args: &[String],
    listen: &str,
    default_verb_category: ClientVerbCategory,
    login_domain_key: Vec<u8>,
    limits: net::limits::NetLimits,
) -> Option<net::server::ServerConfig> {
    let addr = match parse_listen_addr(listen) {
        Some(a) => a,
        None => {
            eprintln!("[net] invalid --listen address {listen:?}");
            return None;
        }
    };
    let dmb_path = std::path::Path::new(path);
    let mut config = net::server::ServerConfig::default();
    config.listen = addr;
    config.hold_loopback_constructor = addr.ip().is_loopback()
        && std::env::var("RUSTYOND_HOLD_LOOPBACK_CONSTRUCTOR").as_deref() == Ok("1");
    config.require_hub_cert = args.iter().any(|arg| arg == "--require-hub-cert");
    if let Some(v) = option_value(args, "--version").and_then(parse_u32_arg) {
        config.version = v;
    }
    if let Some(v) = option_value(args, "--world-flags").and_then(parse_u32_arg) {
        config.world_flags = v;
    }
    if let Some(h) = option_value(args, "--hub") {
        config.hub = h.to_string();
    }
    config.skin = load_server_skin(dmb_path, args);
    let resources = load_server_resources(dmb_path, dmb, args);
    if config.skin.is_empty() {
        if let Some(skin) = resources.iter().find(|r| r.name.ends_with(".dmf")) {
            config.skin = String::from_utf8_lossy(&skin.data).into_owned();
        }
    }
    // The client resolves the skin resource by this id, so take it from the
    // DMB's kind-0 `.dmf` cache entry rather than guessing from the archive.
    config.skin_id = resources
        .iter()
        .find(|r| r.kind == 0 && r.name.ends_with(".dmf"))
        .map_or(0xffff_ffff, |r| r.id);
    // Default the protocol flags to the DMB header plus DD's -invisible bit
    // (rustyond never publishes to the hub). `--world-flags` overrides it for probes.
    if option_value(args, "--world-flags").is_none() {
        config.world_flags = binary::parse_header(dmb.as_slice()).flags | net::messages::WORLD_INVISIBLE;
    }
    config.config_body = net::messages::world_config(
        config.world_flags,
        resources.len() as u32,
        net::messages::BYOND_BUILD,
        default_verb_category.for_wire(),
    );
    config.resources = resources;
    config.motd = option_values(args, "--motd").into_iter().map(str::to_string).collect();
    config.login_domain_key = login_domain_key;
    config.limits = limits;
    if let Err(err) = config.client_limits.apply_args(args) {
        eprintln!("[net] invalid limit option: {err}");
        return None;
    }
    Some(config)
}

fn cstr_append(out: &mut Vec<u8>, value: &str) {
    out.extend_from_slice(value.as_bytes());
    out.push(0);
}

/// Build stock `0x0011` verb frames from this DMB's `/verb/` proc metadata.
/// The proc id in each frame is the index the VM dispatches, so no name or
/// category remap is needed at click time. DreamSeeker uses the argument
/// descriptors to build the verb prompt and to include typed arguments in the
/// `0x0002` invocation.
fn build_verb_frames(
    proc_infos: &[runtime::ProcInfo],
    strings: &[String],
    lists: &[Vec<u32>],
    verb_proc_ids: &std::collections::HashSet<usize>,
    wide_ids: bool,
) -> Vec<Vec<u8>> {
    let mut frames = Vec::new();
    for (index, info) in proc_infos.iter().enumerate() {
        if !verb_proc_ids.contains(&index) {
            continue;
        }
        let id = if wide_ids {
            let Ok(id) = u32::try_from(index) else { continue };
            id
        } else {
            let Ok(id) = u16::try_from(index) else { continue };
            u32::from(id)
        };
        let name = strings.get(info.name as usize).map_or("", String::as_str);
        if name.is_empty() {
            continue;
        }
        let desc = if info.desc == 0xFFFF || info.desc == u32::MAX {
            ""
        } else {
            strings.get(info.desc as usize).map_or("", String::as_str)
        };
        let category = if info.verb_cat == 0xFFFF || info.verb_cat == u32::MAX {
            ""
        } else {
            strings.get(info.verb_cat as usize).map_or("", String::as_str)
        };
        let mut body = Vec::with_capacity(name.len() + desc.len() + category.len() + 12);
        // The proc id, 4 bytes in a wide-id world (DD's Put2or4c).
        if wide_ids {
            body.extend_from_slice(&id.to_le_bytes());
        } else {
            body.extend_from_slice(&(id as u16).to_le_bytes());
        }
        cstr_append(&mut body, name);
        cstr_append(&mut body, desc);
        cstr_append(&mut body, category);
        // `ProcInfo.args` is a list index, not a count. The argument
        // descriptor list stores four words per parameter.
        let argc = lists.get(info.args)
            .map_or(0, |v| v.len() / 4)
            .min(usize::from(u8::MAX));
        // The proc header carries the verb flags verbatim. `keyDown` and other
        // `set instant`/`set hidden` verbs set 0x80, which adds an extended flag
        // word; DreamSeeker uses it to decide that the verb is callable without
        // a popup argument prompt.
        body.extend_from_slice(&[info.head, info.src, info.flags]);
        if info.flags & 0x80 != 0 {
            body.extend_from_slice(&info.flags_ext.to_le_bytes());
            body.push(info.ext_byte);
        }
        body.push(argc as u8);
        let args = lists.get(info.args).map_or(&[][..], Vec::as_slice);
        for arg in args.chunks_exact(4).take(argc) {
            // Each DMB argument descriptor is four words; the first is the
            // client's type mask (`as text` = 4, `as num` = 8, atoms = 1/2/32).
            // The fourth carries the high 16 bits (`as color` = 0x20000,
            // `as command_text` = 0x10000), which the client needs for its
            // prompt. The second packs the `in` clause: high byte range, low byte
            // kind. Stock sends those bytes verbatim; TG's VV arg is `in world`
            // (0x7f10), not the default `in view()` (0x7d01). The clause tells
            // DreamSeeker how to encode a turf: coordinates for view(), a turf
            // ref id for world().
            body.extend_from_slice(&((arg[0] as u32) | ((arg[3] as u32) << 16)).to_le_bytes());
            let clause = arg[1];
            body.extend_from_slice(&[(clause >> 8) as u8, clause as u8]);
        }
        frames.push(body);
    }
    frames
}

#[cfg(test)]
mod verb_frame_tests {
    use super::build_verb_frames;
    use crate::runtime::ProcInfo;
    use std::collections::HashSet;

    fn key_down_info() -> ProcInfo {
        ProcInfo {
            boot: Default::default(),
            code: 0,
            locals: 0,
            // List index, not an argument count. Four words == one argument.
            args: 2,
            waitfor: false,
            name: 1,
            desc: 2,
            verb_cat: 3,
            head: 0xff,
            src: 0,
            flags: 0x80,
            flags_ext: 0x285,
            ext_byte: 0,
        }
    }

    #[test]
    fn generated_key_down_matches_stock_descriptor() {
        let strings = vec![
            String::new(),
            "keyDown".into(),
            String::new(),
            String::new(),
        ];
        // The five DMB argument descriptors from TG's `/client/verb/keyDown`.
        let args = [
            [4, 32001, 22808, 0],
            [8, 32001, 22809, 0],
            [8, 32001, 22810, 0],
            [8, 32001, 22811, 0],
            [8, 32001, 22812, 0],
        ]
        .concat();
        let lists = vec![Vec::new(), Vec::new(), args];
        let ids: HashSet<usize> = [0].into_iter().collect();
        let frames = build_verb_frames(&[key_down_info()], &strings, &lists, &ids, true);
        assert_eq!(frames.len(), 1);

        let mut expected = vec![
            0x00, 0x00, // proc id
            0x00, 0x00, // reserved
        ];
        expected.extend_from_slice(b"keyDown\0\0\0");
        expected.extend_from_slice(&[
            0xff, 0x00, 0x80, // head, src, flags
            0x85, 0x02, 0x00, 0x00, // flagsExt
            0x00, // extByte
            0x05, // argc
            0x04, 0x00, 0x00, 0x00, 0x7d, 0x01, // `_key as text`
            0x08, 0x00, 0x00, 0x00, 0x7d, 0x01, // mousepos_x
            0x08, 0x00, 0x00, 0x00, 0x7d, 0x01, // mousepos_y
            0x08, 0x00, 0x00, 0x00, 0x7d, 0x01, // sizex
            0x08, 0x00, 0x00, 0x00, 0x7d, 0x01, // sizey
        ]);
        assert_eq!(frames[0], expected);
    }

    #[test]
    fn generated_world_arg_matches_stock_descriptor() {
        let strings = vec![
            String::new(),
            "View Variables".into(),
            String::new(),
            String::new(),
        ];
        let mut info = key_down_info();
        info.flags = 0x24; // popup menu, no extended flags
        info.args = 2;
        // TG's __avd_debug_variables: `datum/thing in world`.
        let args = vec![0x123, 0x7f10, 0, 0];
        let lists = vec![Vec::new(), Vec::new(), args];
        let ids: HashSet<usize> = [0].into_iter().collect();
        let frames = build_verb_frames(&[info], &strings, &lists, &ids, false);
        assert_eq!(frames.len(), 1);
        assert!(
            frames[0].ends_with(&[0x24, 0x01, 0x23, 0x01, 0x00, 0x00, 0x7f, 0x10]),
            "wrong tail: {:02x?}",
            &frames[0][frames[0].len().saturating_sub(8)..]
        );
    }

    #[test]
    fn wide_verb_frame_above_u16_max_encodes_four_byte_id() {
        let strings = vec![String::new(), "Eject Contents".into(), String::new(), "Object".into()];
        let lists = vec![Vec::new(), Vec::new(), Vec::new()];
        let target = 70_805usize;
        let mut infos: Vec<ProcInfo> = (0..=target)
            .map(|_| ProcInfo {
                boot: Default::default(),
                code: 0,
                locals: 0,
                args: 0,
                waitfor: false,
                name: 0,
                desc: 0xFFFF,
                verb_cat: 0xFFFF,
                head: 0xff,
                src: 0,
                flags: 0,
                flags_ext: 0,
                ext_byte: 0,
            })
            .collect();
        infos[target].name = 1;
        infos[target].desc = 0xFFFF;
        infos[target].verb_cat = 3;
        let ids: HashSet<usize> = [target].into_iter().collect();

        let wide = build_verb_frames(&infos, &strings, &lists, &ids, true);
        assert_eq!(wide.len(), 1);
        assert_eq!(&wide[0][..4], &(target as u32).to_le_bytes());
        assert!(wide[0][4..].starts_with(b"Eject Contents\0\0Object\0"));

        // Narrow worlds cannot represent proc ids >= 65536.
        let narrow = build_verb_frames(&infos, &strings, &lists, &ids, false);
        assert!(narrow.is_empty());
    }
}

#[cfg(test)]
mod client_category_tests {
    use super::{client_default_verb_category, ClientVerbCategory};

    fn strings() -> Vec<String> {
        vec![
            "default_verb_category".into(),
            "Commands".into(),
            "Verbs".into(),
        ]
    }

    fn string_raw() -> Vec<Vec<u8>> {
        vec![b"".to_vec(), b"Commands".to_vec(), b"Verbs".to_vec()]
    }

    fn lookup(tag: u32, data: u32) -> ClientVerbCategory {
        let overrides = vec![0, tag, data];
        client_default_verb_category(&strings(), &string_raw(), Some(&overrides))
    }

    #[test]
    fn reads_string_default_from_dmb() {
        assert_eq!(
            lookup(6, 2),
            ClientVerbCategory::Text("Verbs".to_string())
        );
        assert_eq!(lookup(6, 0), ClientVerbCategory::Text(String::new()));
    }

    #[test]
    fn distinguishes_null_from_unset() {
        assert_eq!(lookup(0, 0), ClientVerbCategory::Null);
        assert_eq!(lookup(6, 0xffff), ClientVerbCategory::Null);
        assert_eq!(
            client_default_verb_category(&strings(), &string_raw(), None),
            ClientVerbCategory::Default
        );
    }
}

fn measured_drain(vm: &Vm<'_>) {
    let _pressure = serve_samples::Phase::Vm.enter();
    let _wire = serve_samples::WireStage::VmDrain.time();
    let _timer = Timer::start(Stage::Drain);
    vm.drain();
}

fn headless_tick(vm: &Vm<'_>, report: &mut Option<metrics::Reporter>) {
    // A pending headless shutdown exits inside drain, bypassing Rust destructors.
    if vm.shutdown_ready() && !vm.reboot_pending() {
        drop(report.take());
    }
    let _tick = Timer::start(Stage::Tick);
    measured_drain(vm);
    vm.world_tick();
    vm.advance_tick();
}

/// Explicit exits skip Rust destructors. Persist the reason before handing control to the OS.
fn exit_world(code: i32, reason: &str) -> ! {
    crash_record::record_exit(code, reason);
    std::process::exit(code)
}

fn main() {
    let mut args = env::args().skip(1);
    let command = args.next();
    #[cfg(all(windows, feature = "heap-sites"))]
    heap_sites::configure(command.as_deref());
    if command.as_deref() == Some("load-client") {
        if let Err(error) = load_client::run(args) {
            eprintln!("load-client: {error}");
            std::process::exit(1);
        }
        return;
    }
    if command.as_deref() == Some("planet-preview") {
        if let Err(error) = planet_preview::run(args) {
            eprintln!("planet-preview: {error}");
            std::process::exit(2);
        }
        return;
    }
    let world = command.as_deref().is_some_and(|cmd| cmd != "recipe-preview");
    if world {
        let job_log = env::var_os("RUSTYOND_JOB_LOG").map(std::path::PathBuf::from);
        crash_record::install(job_log.as_deref());
    }
    let door = net::door::Settings::from_args(&env::args().collect::<Vec<_>>()).unwrap_or_else(|error| {
        eprintln!("[net] {error}");
        exit_world(2, "invalid door settings");
    });
    // DM global initializers recurse much deeper than the default 8 MiB main
    // thread stack on a full tgstation world. The VM is non-Send, so instead
    // of moving it we run the entire program body on a large-stack worker.
    net::install_link_panic_hook();
    let worker = std::thread::Builder::new()
        .name("rustyond-vm".to_string())
        .stack_size(128 * 1024 * 1024)
        .spawn(move || {
            crash_record::thread_role("vm");
            let mut restart = RoundRestart::default();
            loop {
                restart.requested = false;
                let outcome = run(door.clone(), &mut restart);
                engine::handover::pool::request_stop();
                if !restart.requested { break outcome; }
                runtime::byondapi::end_world();
            }
        })
        .expect("spawn VM worker");
    let joined = worker.join();
    // Library threads still waiting on the world get an error instead of hanging.
    runtime::byondapi::end_world();
    let (code, reason) = joined.unwrap_or_else(|payload| {
        let msg = net::panic_payload_text(&*payload);
        eprintln!("[rustyond] fatal internal error on VM thread: {msg}");
        (1, "VM thread panicked")
    });
    if world {
        crash_record::record_exit(code, reason);
    }
    if code != 0 {
        std::process::exit(code);
    }
}

#[derive(Default)]
struct RoundRestart {
    requested: bool,
    links: Option<net::server::RebootLinks>,
    generation: u32,
}

thread_local! {
    /// The arguments of the world this thread runs, when they are not the process's own
    /// (the builder world of the hand-over spike).
    static WORLD_ARGS: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
}

fn world_args() -> Vec<String> {
    WORLD_ARGS.with(|args| args.borrow().clone()).unwrap_or_else(|| env::args().collect())
}

/// Start a second world of the same compiled game on its own thread, with no listener and
/// no players (WP-245 spike, `rd_ho_builder_start`). It takes the process arguments without
/// the listener and without the boot limits, which measure the whole process and stay with
/// the first world. It runs `ticks` world ticks after its Master finishes and then ends.
pub(crate) fn start_builder_world(ticks: u64) -> Result<(), String> {
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if STARTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return Err("a builder world was already started".into());
    }
    engine::handover::pool::note_builder_spawned();
    let mut args = Vec::new();
    let mut process = env::args();
    while let Some(arg) = process.next() {
        match arg.as_str() {
            "--listen" | "--boot-max-rss-mib" | "--boot-wall-limit" | "--jobs" | "--until-mc" | "--serve" => {
                process.next();
            }
            "--boot" => {}
            _ => args.push(arg),
        }
    }
    args.extend(["--jobs", "1", "--boot", "--until-mc", "400000", "--serve"].map(String::from));
    args.push(ticks.to_string());
    let spawned = std::thread::Builder::new()
        .name("rustyond-builder".to_string())
        .stack_size(128 * 1024 * 1024)
        .spawn(move || {
            #[cfg(windows)]
            unsafe {
                #[link(name = "kernel32")]
                unsafe extern "system" {
                    fn GetCurrentThread() -> *mut std::ffi::c_void;
                    fn SetThreadPriority(hThread: *mut std::ffi::c_void, nPriority: i32) -> i32;
                }
                const THREAD_PRIORITY_BELOW_NORMAL: i32 = -1;
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
            }
            crash_record::thread_role("builder");
            engine::handover::set_builder();
            WORLD_ARGS.with(|slot| *slot.borrow_mut() = Some(args));
            let started = std::time::Instant::now();
            let mut restart = RoundRestart::default();
            let (code, reason) = run(None, &mut restart);
            eprintln!("[builder] world ended after {:.1} s: {reason} ({code})", started.elapsed().as_secs_f64());
            STARTED.store(false, std::sync::atomic::Ordering::SeqCst);
        });
    if let Err(e) = spawned {
        STARTED.store(false, std::sync::atomic::Ordering::SeqCst);
        return Err(e.to_string());
    }
    Ok(())
}

fn run(door: Option<net::door::Settings>, restart: &mut RoundRestart) -> (i32, &'static str) {
    #[cfg(native_sampling)]
    let _samples = runtime::native_samples::Session::from_env();
    if std::env::args().nth(1).as_deref() == Some("recipe-preview") {
        if let Err(error) = engine::recipe::preview::command(&std::env::args().skip(2).collect::<Vec<_>>()) {
            eprintln!("{error}");
            std::process::exit(1);
        }
        return (0, "recipe preview complete");
    }
    #[cfg(feature = "vm-counters")]
    vm_counters::initialize();
    let started = std::time::Instant::now();
    let is_builder = engine::handover::is_builder();
    let mut tick_report = (!is_builder).then(metrics::Reporter::from_env).flatten();
    let mut census = (!is_builder).then(engine::memory::Census::from_env).flatten();
    let args: Vec<String> = world_args();
    if args.len() < 2 {
        eprintln!("usage: {} <world.dmb> [--listen host:port] [--jobs N] [options]", args[0]);
        eprintln!("       {} planet-preview --help", args[0]);
        eprintln!("       {} load-client --help", args[0]);
        return (0, "usage printed");
    }
    let path = &args[1];
    let workers = required_value(&args, "--jobs").map(str::to_string)
        .or_else(|| env::var("RUSTYOND_JOBS").ok())
        .map(|s| s.parse::<usize>().unwrap_or_else(|_| bad_option(format_args!("job worker count must be a nonnegative integer, got {s:?}"))))
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get().saturating_sub(2).max(1)));
    let listen = option_value(&args, "--listen").map(str::to_string);
    let net_limits = match net::limits::NetLimits::from_args(&args) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[net] {e}");
            exit_world(2, "invalid network limits");
        }
    };
    if args.iter().any(|a| a == "--wire-log-secrets") {
        net::enable_wire_log_secrets();
    }
    let explicit_isbanned_error = if args.iter().any(|a| a == "--isbanned-error") {
        let Some(raw) = option_value(&args, "--isbanned-error") else {
            eprintln!("[net] --isbanned-error requires a value ('deny' or 'allow')");
            exit_world(2, "missing login policy");
        };
        match lifecycle::IsBannedErrorPolicy::parse(raw) {
            Ok(policy) => Some(policy),
            Err(msg) => {
                eprintln!("{msg}");
                exit_world(2, "invalid network configuration");
            }
        }
    } else {
        None
    };
    let allow_debug_on_public = args.iter().any(|a| a == "--allow-debug-on-public");
    if let Some(listen_str) = listen.as_deref() {
        let Some(listen_addr) = parse_listen_addr(listen_str) else {
            eprintln!("[net] invalid --listen address {listen_str:?}");
            exit_world(2, "invalid listen address");
        };
        if let Err(msg) = net::check_public_debug_switches(
            listen_addr,
            net::wire_log_configured(),
            net::map_capture_configured(),
            allow_debug_on_public,
        ) {
            eprintln!("{msg}");
            exit_world(2, "invalid network configuration");
        }
    }
    let progress = progress::BootProgress::from_args(&args, started);
    let mut lists_off: usize = parsed_value(&args, "--lists", "a hex offset", hex).unwrap_or(0);
    let mut procs_off: usize = parsed_value(&args, "--procs", "a hex offset", hex).unwrap_or(0);
    let arg_floats: Vec<f32> = required_value(&args, "--args").map(numbers).unwrap_or_default();
    let exec_seq: Vec<usize> = required_value(&args, "--exec-seq").map(numbers).unwrap_or_default();
    runtime::security::configure(&args);
    // A live server should not spend its first seconds printing the entire DMB
    // disassembly. DMB inspection tools still get the dump unless `--quiet` or
    // server mode asks for silence; `--verbose` overrides both.
    let server_mode = args.iter().any(|a| a == "--listen");
    let quiet = (args.iter().any(|a| a == "--quiet") || server_mode)
        && !args.iter().any(|a| a == "--verbose");
    // A wire server must boot the DMB: desktop frames come from the VM, never
    // from captured fixtures.
    let boot = args.iter().any(|a| a == "--boot") || listen.is_some();
    let serve_ticks: usize = args
        .iter()
        .position(|a| a == "--serve")
        .and_then(|i| args.get(i + 1).and_then(|s| s.parse().ok()))
        .unwrap_or(0);
    let positive = |n: &str| n.parse::<u64>().ok().filter(|&n| n > 0);
    let mc_deadline = parsed_value(&args, "--until-mc", "a positive tick limit", positive);
    let queue_trace: Vec<u64> = parsed_value(&args, "--audit-queue", "a comma-separated tick list", |raw| {
        raw.split(',').map(|tick| tick.parse().ok()).collect()
    }).unwrap_or_default();
    let headless_round = parsed_value(&args, "--headless-round", "a positive setup tick limit", positive);
    let round_sim = parsed_value(&args, "--round-sim", "a tick count", |n| n.parse::<u64>().ok());
    for (given, needs, option, requirement) in [
        (mc_deadline.is_some(), boot, "--until-mc", "--boot"),
        (!queue_trace.is_empty(), boot, "--audit-queue", "--boot"),
        (headless_round.is_some(), mc_deadline.is_some(), "--headless-round", "--until-mc"),
        (round_sim.is_some(), headless_round.is_some(), "--round-sim", "--headless-round"),
    ] {
        if given && !needs {
            bad_option(format_args!("{option} requires {requirement}"));
        }
    }
    let lenient = args.iter().any(|a| a == "--lenient");
    let disasm_idx: Vec<usize> = required_value(&args, "--disasm").map(numbers).unwrap_or_default();
    let exec_idx: usize = required_value(&args, "--exec").and_then(|raw| raw.parse().ok()).unwrap_or(usize::MAX);

    if let Some(p) = &progress { p.report("read_dmb", true, || serde_json::Value::Null); }
    // DMB archives are immutable inputs. Keeping the file mapped avoids a private
    // heap copy of megabytes of strings, bytecode and cache records.
    let dmb_map = MappedFile::open(std::path::Path::new(path)).expect("read dmb");
    let data = dmb_map.as_slice();
    let base_dir = std::path::Path::new(path)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_string_lossy().into_owned())
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
        })
        .unwrap_or_default();
    if args.iter().any(|a| a == "--entropy") {
        let block = 4096usize;
        let mut out: Vec<(usize, f64)> = Vec::new();
        let mut off = 0usize;
        while off + block <= data.len() {
            let mut counts = [0usize; 256];
            for &b in &data[off..off + block] {
                counts[b as usize] += 1;
            }
            let n = block as f64;
            let mut e = 0.0f64;
            for &c in counts.iter() {
                if c > 0 {
                    let p = c as f64 / n;
                    e -= p * p.log2();
                }
            }
            out.push((off, e));
            off += block;
        }
        out.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap());
        for (o, e) in out.iter().take(20) {
            eprintln!("entropy block 0x{:x} = {:.2}", o, e);
        }
        return (0, "entropy report complete");
    }    let h = parse_header(&data);
    println!(
        "gen={} lhs={} rhs={} flags=0x{:08x} large={} base={}",
        h.vgen, h.lhs, h.rhs, h.flags, h.large, h.base
    );
    let (w, hgt, z, total_str, post_str) = parse_grid(&data, &h);
    println!("grid={}x{}x{} total_str={}", w, hgt, z, total_str);
    if args.iter().any(|a| a == "--findstrings") {
        let total = total_str as usize;
        let mut found = 0;
        for s in 0x30..data.len().saturating_sub(4) {
            let mut p = s;
            let mut sum = 0usize;
            let mut n = 0usize;
            let mut ok = true;
            while p + 2 <= data.len() && n < 2_000_000 {
                let k = ((p - h.base) & 0xFFFF) as u16;
                let raw = u16::from_le_bytes([data[p], data[p + 1]]);
                let mut len = (raw ^ k) as usize;
                p += 2;
                while len == 0xFFFF {
                    if p + 2 > data.len() {
                        ok = false;
                        break;
                    }
                    let k2 = ((p - h.base) & 0xFFFF) as u16;
                    let raw2 = u16::from_le_bytes([data[p], data[p + 1]]);
                    p += 2;
                    len = (raw2 ^ k2) as usize;
                    sum += 0xFFFF;
                }
                if !ok || len > 8192 || p + len > data.len() {
                    break;
                }
                p += len;
                sum += len + 1;
                n += 1;
                if sum > total + 1024 {
                    break;
                }
            }
            if n > 200 && sum >= total * 8 / 10 && sum <= total * 105 / 100 {
                println!("STRTABLE start=0x{s:x} n={n} sum={sum} end=0x{p:x}");
                found += 1;
                if found > 10 {
                    break;
                }
            }
        }
        if found == 0 {
            println!("STRTABLE not found");
        }
        return (0, "string table inspection complete");
    }

    if let Some((classes, cend)) = parse_classes(&data, &h, post_str) {
        println!("classes={} classes_end=0x{:x}", classes.len(), cend);
        for (i, c) in classes.iter().take(10).enumerate() {
            println!(
                "  class[{i}] name={} parent={} objName={} flags=0x{:x} builtinOverrides={}",
                c.name, c.parent, c.obj_name, c.flags, c.builtin_overrides
            );
        }
    }

    if let Some(p) = &progress { p.report("script_layout", true, || serde_json::Value::Null); }
    let mut layout = compute_layout(&data, &h);
    if let Some(l) = &layout {
        for (i, c) in l.class_list.iter().take(8).enumerate() {
            println!(
                "CLS[{i}] nameId={} builtinOverrides={} initVars={} initializer={}",
                c.name, c.builtin_overrides, c.overrides, c.initializer
            );
        }
        println!(
            "LAYOUT classes@0x{:x}/{}\n  mobtypes@0x{:x}/{}\n  strings@0x{:x}/{}\n  lists@0x{:x}\n  procs@0x{:x}\n  vars@0x{:x}\n  sb7@0x{:x}\n  instances@0x{:x} end=0x{:x}",
            l.classes, l.class_count, l.mobtypes, l.mobtype_count, l.strings, l.string_count,
            l.lists, l.procs, l.vars, l.sb7, l.instances, l.instances_end
        );
    } else {
        println!("LAYOUT failed");
    }

    let opt = |name: &str| -> usize {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1).and_then(|raw| hex(raw)))
            .unwrap_or(0)
    };
    let strings_off = opt("--strings");
    let str_count = opt("--str-count");
    let mut str_end = opt("--str-end");
    if str_end == 0 {
        str_end = data.len();
    }
    let mut strings: Vec<String> = Vec::new();
    let mut string_raw: Vec<Vec<u8>> = Vec::new();
    if strings_off > 0 && str_count > 0 {
        string_raw = parse_strings(&data, h.base, strings_off, str_count, str_end);
        strings = string_raw.iter().map(|b| String::from_utf8_lossy(b).into_owned()).collect();
        println!("strings={} (from 0x{:x}, end bound 0x{:x})", strings.len(), strings_off, str_end);
        for (i, s) in strings.iter().take(6).enumerate() {
            println!("  [{i}] {s:?}");
        }
    }

    if args.iter().any(|a| a == "--auto") {
        if let Some(l) = &layout {
            lists_off = l.lists;
            procs_off = l.procs;
        }
        let mut found = if lists_off != 0 { None } else { discover_by_strings(&data, &h) };
        if found.is_none() && lists_off == 0 && data.len() < (1 << 20) {
            found = discover(&data, &h);
        }
        if lists_off != 0 {
            println!(
                "AUTO layout lists@0x{:x} procs@0x{:x}",
                lists_off, procs_off
            );
        }
        match found {
            Some((off, ln, pn, vn, inn, iend)) => {
                println!(
                    "DISCOVER lists@0x{:x} lists={} procs={} vars={} instances={} end=0x{:x} rem={}",
                    off, ln, pn, vn, inn, iend, data.len() - iend
                );
                lists_off = off;
                procs_off = iend; // overwritten below by re-discovery of procs start
                // recompute procs offset as lists end
                if let Some((lend, _)) = parse_lists(&data, h.large, off) {
                    procs_off = lend;
                }
            }
            None => println!("DISCOVER failed"),
        }
    }
    if lists_off == 0 {
        println!("(pass --lists and --procs offsets to parse tables)");
        return (0, "table inspection complete");
    }
    let mut discovered_strings = None;
    if strings.is_empty() {
        if let Some(l) = &layout {
            let str_start = l.strings + if h.large { 4 } else { 2 };
            string_raw = parse_strings(&data, h.base, str_start, l.string_count, l.lists);
            strings = string_raw.iter().map(|b| String::from_utf8_lossy(b).into_owned()).collect();
            println!("AUTO strings start=0x{:x} n={}", str_start, strings.len());
        } else {
            let total_str = total_str as usize;
            if let Some((st, sn, se)) = find_string_table(&data, h.base, total_str) {
                string_raw = parse_strings(&data, h.base, st, sn, se + 1);
                strings = string_raw.iter().map(|b| String::from_utf8_lossy(b).into_owned()).collect();
                println!("AUTO strings start=0x{:x} n={}", st, strings.len());
                discovered_strings = Some((st, sn, se));
            }
        }
    }
    if std::env::var("DM_DEBUG_CLS").is_ok() && layout.is_none() {
        if let Some((classes, cend)) = parse_classes(&data, &h, post_str) {
            eprintln!("[cls-discover] class_end=0x{cend:x} count={}", classes.len());
            for (i, c) in classes.iter().enumerate() {
                eprintln!(
                    "[cls-discover] {i} name={:?} obj={:?} parent={} builtin_overrides={} init={} ivars={}",
                    strings.get(c.name as usize).map(String::as_str).unwrap_or("?"),
                    strings.get(c.obj_name as usize).map(String::as_str).unwrap_or("?"),
                    c.parent, c.builtin_overrides, c.initializer, c.overrides
                );
            }
        }
    }

    let globals = engine::phase::PhaseCell::new(Vec::new());
    let mut var_names: Vec<u32> = Vec::new();
    let mut global_var_entries = Vec::new();
    // The loader resolves ids in file order before the VM and its count table exist.
    let mut boot_storage = BootStorage::new();
    let class_paths: Vec<String> = layout
        .as_ref()
        .map(|l| {
            l.class_list
                .iter()
                .map(|c| strings.get(c.name as usize).cloned().unwrap_or_default())
                .collect()
        })
        .unwrap_or_default();
    // The DMB class record's initial object name. DD uses it when an instance has
    // no `name` var of its own; without it a map-loaded floor inherits `/turf`'s
    // "turf" rather than its own "floor"/"wall" initial.
    let class_obj_names: Vec<String> = layout
        .as_ref()
        .map(|l| {
            l.class_list
                .iter()
                .map(|c| strings.get(c.obj_name as usize).cloned().unwrap_or_default())
                .collect()
        })
        .unwrap_or_default();
    let class_parents: Vec<u32> = layout
        .as_ref()
        .map(|l| l.class_list.iter().map(|c| c.parent).collect())
        .unwrap_or_default();
    let mut proc_infos: Vec<ProcInfo> = Vec::new();
    let mut proc_paths: Vec<String> = Vec::new();
    let argprocs: Vec<u32> = layout.as_ref().map(|l| l.argprocs.clone()).unwrap_or_default();

    let mut lr = Reader::new(&data, lists_off);
    let list_count = lr.id(h.large);
    let mut lists: Vec<Vec<u32>> = Vec::with_capacity(list_count as usize);
    for _ in 0..list_count {
        let n = lr.u16();
        let mut v = Vec::with_capacity(n as usize);
        for _ in 0..n {
            v.push(lr.id(h.large));
        }
        lists.push(v);
    }
    println!("lists={} lists_end=0x{:x}", list_count, lr.p);
    if procs_off == 0 {
        return (0, "list inspection complete");
    }
    let mut pr = Reader::new(&data, procs_off);
    let proc_count = pr.id(h.large);
    println!("procs={}", proc_count);
    for i in 0..proc_count {
        let path_id = if h.vgen >= 224 || h.large { pr.id(h.large) } else { 0xFFFF };
        let name = pr.id(h.large);
        let desc = pr.id(h.large);
        let verb_cat = pr.id(h.large);
        let head_byte = pr.u8();
        let src = pr.u8();
        let flags = pr.u8();
        let mut flags_ext = 0;
        let mut ext_byte = 0;
        if flags & 0x80 != 0 {
            flags_ext = pr.u32();
            ext_byte = pr.u8();
        }
        let code = pr.id(h.large);
        let locals = pr.id(h.large);
        let args_ = pr.id(h.large);
        let words = lists.get(code as usize).map(|v| v.as_slice()).unwrap_or(&[]);
        let rp = strings.get(path_id as usize).cloned().unwrap_or_default();
        let boot_hook = runtime::progress::BootProc::from_path(&rp);
        let rn = strings.get(name as usize).cloned().unwrap_or_default();
        if !quiet {
            println!(
                "proc[{i}] path={} name={:?} desc={:?} cat={:?} head={head_byte:#04x} src={src:#04x} flags={flags:#04x} ext={flags_ext:#x}/{ext_byte:#04x} code={code} locals={locals} args={args_} len={}",
                if rp.is_empty() { format!("#{path_id}") } else { rp },
                if rn.is_empty() { format!("#{name}") } else { rn },
                strings.get(desc as usize).map_or("", String::as_str),
                strings.get(verb_cat as usize).map_or("", String::as_str),
                words.len()
            );
            // Four words per parameter: input-type mask, then the `in` clause.
            if let Some(desc) = lists.get(args_ as usize).filter(|d| !d.is_empty()) {
                println!("      argdesc={desc:x?}");
            }
        }
        if (i < 3 && !quiet) || disasm_idx.contains(&(i as usize)) {
            for line in disasm(words) {
                println!("      {line}");
            }
        }
        proc_paths.push(strings.get(path_id as usize).cloned().unwrap_or_default());
        proc_infos.push(ProcInfo {
            boot: boot_hook,
            code: code as usize,
            locals: locals as usize,
            args: args_ as usize,
            // `set background`/`set instant` move the settings into the
            // extended word, waitfor bit included.
            waitfor: ProcInfo::settings_of(flags, flags_ext) & runtime::proc_flags::WAITFOR != 0,
            name,
            desc,
            verb_cat,
            head: head_byte,
            src,
            flags,
            flags_ext,
            ext_byte,
        });
    }
    crash_record::set_proc_names(proc_paths.clone());
    let procs_end = pr.p;
    println!("procs_end=0x{:x}", procs_end);


    if let Some((vend, vn)) = parse_vars(&data, h.vgen, h.lhs, h.large, procs_end) {
        let mob_classes = layout.as_ref().map_or(&[][..], |l| l.mob_classes.as_slice());
        let mut vr = Reader::new(&data, pr.p);
        let _ = vr.id(h.large);
        let _ = &h;
        println!("vars={vn} vars_end=0x{vend:x}");
        for k in 0..vn {
            let ty = vr.u8();
            let val = vr.u32();
            let nm = vr.id(h.large);
            globals.borrow_mut().push(remap_mob_type(Val { tag: ty, data: val }, mob_classes));
            var_names.push(nm);
            if k < 12 {
                let resolved = strings.get(nm as usize).cloned().unwrap_or_default();
                println!("  var[{k}] type=0x{ty:02x} value={val} name={resolved:?}");
            }
        }
    }

    if h.vgen >= 512 && h.lhs >= 512 {
        let mut trailer = Reader::new(&data, procs_end);
        let count = trailer.id(h.large) as usize;
        for _ in 0..count { trailer.u8(); trailer.u32(); trailer.id(h.large); }
        if let Some(index) = lists.get(trailer.u32() as usize) {
            for pair in index.chunks_exact(2) {
                if let Some(&name) = var_names.get(pair[0] as usize) {
                    global_var_entries.push((name, pair[0] as usize, pair[1]));
                }
            }
            global_var_entries.sort_by_key(|&(name, _, _)| name);
        }
    }
    let global_vars = GlobalVars { entries: global_var_entries, list: Cell::new(None) };

    if layout.is_none() {
        if let (Some((classes, class_end)), Some((str_start, str_count, _))) =
            (parse_classes(&data, &h, post_str), discovered_strings)
        {
            if let Some(fallback) = compute_layout_from_offsets(
                &data,
                &h,
                classes,
                post_str,
                str_start,
                str_count,
                lists_off,
                procs_off,
            ) {
                println!(
                    "FALLBACK layout classes_end=0x{:x} lists@0x{:x} procs@0x{:x}",
                    class_end, lists_off, procs_off
                );
                layout = Some(fallback);
            }
        }
    }

    // world.system_type is text: "MS Windows" on Windows, "UNIX" elsewhere (checked against
    // dd.exe 516.1667; DM's MS_WINDOWS/UNIX constants expand to the same text). Make sure
    // the string table holds it so the world var below can reference it.
    let system_type_text = if cfg!(windows) { "MS Windows" } else { "UNIX" };
    if !strings.iter().any(|s| s == system_type_text) {
        strings.push(system_type_text.to_string());
        string_raw.push(system_type_text.as_bytes().to_vec());
    }
    // Engine defaults for built-in atom vars that the DMB doesn't carry as class
    // overrides. Appending keeps every compiled string id stable.
    for text in ["neuter", "male", "female", "plural", "32,32"] {
        if !strings.iter().any(|s| s == text) {
            strings.push(text.to_string());
            string_raw.push(text.as_bytes().to_vec());
        }
    }
    // Frames share the immutable string table and the dynamic-string interner, so
    // field-level built-ins (mob key/ckey) can canonicalize text without a Vm.
    let strings = Rc::new(strings);

    // DM_DUMP_CLASS=/obj/x[,/mob/y]: print the named classes' entry fields, raw entry
    // bytes and the lists they reference, decoded to names and values.
    if let (Ok(want), Some(l)) = (std::env::var("DM_DUMP_CLASS"), layout.as_ref()) {
        let want: Vec<&str> = want.split(',').collect();
        for (i, c) in l.class_list.iter().enumerate() {
            let path = class_paths.get(i).map_or("", String::as_str);
            if !want.contains(&path) {
                continue;
            }
            eprintln!(
                "[class] {i} {path} parent={} flags=0x{:x}:{:08x} layer={} dir={} text={:?} desc={:?} \
                 suffix={:?} maptext={:?} size={:?} offset={:?} init_proc={} overrides={} var_list={} \
                 builtin_overrides={} mob={:?}",
                c.parent, c.flags_hi, c.flags, c.layer, c.dir, strings.get(c.text as usize),
                strings.get(c.desc as usize), strings.get(c.suffix as usize), strings.get(c.maptext as usize),
                c.maptext_size, c.maptext_offset, c.initializer, c.overrides, c.var_list, c.builtin_overrides,
                l.mob_vision.get(i).copied().flatten()
            );
            let raw = data.get(c.entry_off..(c.entry_off + 0x60).min(data.len())).unwrap_or(&[]);
            let hex: Vec<String> = raw.chunks(16).enumerate()
                .map(|(row, b)| format!("{:02x}: {}", row * 16, b.iter().map(|x| format!("{x:02x}")).collect::<Vec<_>>().join(" ")))
                .collect();
            eprintln!("  entry bytes\n    {}", hex.join("\n    "));
            let mut seen = Vec::new();
            for (label, id) in [
                ("overrides", c.overrides),
                ("var_list", c.var_list),
                ("builtin_overrides", c.builtin_overrides),
            ] {
                if id == 0xFFFF || seen.contains(&id) {
                    continue;
                }
                seen.push(id);
                let words = lists.get(id as usize).cloned().unwrap_or_default();
                let var_name = |w: u32| var_names.get(w as usize).and_then(|&s| strings.get(s as usize));
                let mut named: Vec<String> = Vec::new();
                let mut k = 0usize;
                while k < words.len() {
                    let key = words[k];
                    k += 1;
                    // var_list pairs a vars-table index with a flag; the other two
                    // lists pair a key (vars-table index / string id) with a value.
                    let name = if label == "builtin_overrides" { strings.get(key as usize) } else { var_name(key) };
                    let name = name.map_or_else(|| format!("#{key}"), Clone::clone);
                    if label == "var_list" {
                        named.push(format!("{name}:{}", words.get(k).copied().unwrap_or(0)));
                        k += 1;
                        continue;
                    }
                    let v = decode_value_val(&words, &mut k);
                    let shown = match v.tag {
                        0x2A => format!("{}", v.as_f32()),
                        0x06 => format!("{:?}", strings.get(v.data as usize).map_or("?", String::as_str)),
                        0x00 => "null".to_string(),
                        t => format!("tag 0x{t:02x} {}", v.data),
                    };
                    named.push(format!("{name}={shown}"));
                }
                eprintln!("  {label} list {id}: [{}]", named.join(", "));
            }
        }
    }

    let mut defaults: Vec<Vec<(u32, Val)>> = Vec::new();
    // DMB encodes a list-valued class default as tag 0x3E carrying the class id of
    // its first element. Instances materialise the real list from the initializer;
    // a bare typepath read (and `initial()`) must expose an empty non-list sentinel
    // instead, matching dd.exe. Keep the field ids so the VM can tell the two apart.
    let mut list_defaults: Vec<Vec<(u32, u32)>> = Vec::new();
    let id_of = |name: &str| {
        strings.iter().position(|s| s == name).map_or(0xFFFF, |i| i as u32)
    };
    let density_id = id_of("density");
    let dir_id = id_of("dir");
    let alpha_id = id_of("alpha");
    let plane_id = id_of("plane");
    let name_id = id_of("name");
    let opacity_id = id_of("opacity");
    let icon_field = id_of("icon");
    let icon_state_id = id_of("icon_state");
    let layer_id = id_of("layer");
    let type_field = id_of("type");
    let verbs_id = id_of("verbs");
    // Built-in atom vars whose defaults come from the engine rather than the DMB.
    let neutral_gender = Val { tag: 0x06, data: id_of("neuter") };
    // The class flags word's gender field (bits 6-7).
    let control_freak = layout.as_ref().map_or(0, |l| l.control_freak);
    let control_freak_id = id_of("control_freak");
    let show_verb_panel = h.flags & net::messages::NO_VERB_PANEL == 0;
    let show_verb_panel_id = id_of("show_verb_panel");
    let preload_rsc = net::messages::compiled_preload_rsc(h.flags);
    let preload_rsc_id = id_of("preload_rsc");
    let genders = ["neuter", "male", "female", "plural"].map(|g| Val { tag: 0x06, data: id_of(g) });
    // Ids of the built-in vars read from a class entry's own fields.
    let entry_text_ids = ["text", "desc", "suffix", "maptext"].map(|n| id_of(n));
    let maptext_ids = ["maptext_width", "maptext_height", "maptext_x", "maptext_y"].map(|n| id_of(n));
    let flag_var_ids = ["mouse_opacity", "mouse_drop_zone", "appearance_flags", "animate_movement", "gender"]
        .map(|n| id_of(n));
    let vision_ids = ["sight", "see_infrared", "see_in_dark", "see_invisible"].map(|n| id_of(n));
    let color_id = id_of("color");
    let default_bounds = Val { tag: 0x06, data: id_of("32,32") };
    let engine_num_defaults: &[(&str, f32)] = &[
        ("invisibility", 0.0),
        ("pixel_x", 0.0),
        ("pixel_y", 0.0),
        ("pixel_z", 0.0),
        ("mouse_opacity", 1.0),
        // dd.exe, tests/probes_diff/builtinwrites T6 (maptext size is set below).
        ("appearance_flags", 0.0),
        ("blend_mode", 0.0),
        ("infra_luminosity", 0.0),
        ("pixel_w", 0.0),
        ("maptext_x", 0.0),
        ("maptext_y", 0.0),
        ("override", 0.0),
        ("mouse_drop_zone", 0.0),
        // MOUSE_ACTIVE_POINTER; mouse_over/drag_pointer are null (compiledbuiltins T5).
        ("mouse_drop_pointer", 1.0),
        ("icon_w", 0.0),
        ("icon_z", 0.0),
    ];
    // Mob-only built-ins (builtinwrites T7).
    let mob_num_defaults: &[(&str, f32)] = &[
        ("see_in_dark", 2.0),
        ("see_invisible", 0.0),
        ("sight", 0.0),
        ("see_infrared", 0.0),
    ];
    // Built-in vars that only `/atom/movable` declares; turfs and areas have none.
    let movable_num_defaults: &[(&str, f32)] = &[
        ("glide_size", 0.0),
        ("step_size", 32.0),
        ("step_x", 0.0),
        ("step_y", 0.0),
        ("bound_x", 0.0),
        ("bound_y", 0.0),
        ("bound_width", 32.0),
        ("bound_height", 32.0),
        ("animate_movement", 1.0),
    ];
    // The two of them an image has as well.
    let image_num_defaults: &[(&str, f32)] = &[("glide_size", 0.0), ("animate_movement", 1.0)];
    // An image type with a compiled colour matrix takes its alpha from the matrix.
    let mut image_matrix_alphas: HashMap<u32, u8> = HashMap::new();
    if let Some(l) = &layout {
        for i in 0..l.class_list.len() {
            let mut chain: Vec<usize> = Vec::new();
            let mut ci = i;
            for _ in 0..64 {
                chain.push(ci);
                let p = l.class_list[ci].parent;
                if p != 0xFFFF && (p as usize) < l.class_list.len() {
                    ci = p as usize;
                } else {
                    break;
                }
            }
            chain.reverse();
            let mut map: HashMap<u32, Val> = HashMap::new();
            let mut state_from_record = false;
            let mut list_fields: HashMap<u32, u32> = HashMap::new();
            for &ci in &chain {
                let c = &l.class_list[ci];
                if c.var_list != 0xFFFF {
                    if let Some(pairs) = lists.get(c.var_list as usize) {
                        let mut k = 0usize;
                        while k + 1 < pairs.len() {
                            let vi = pairs[k] as usize;
                            if vi < var_names.len() {
                                let fid = var_names[vi];
                                let val = globals.borrow().get(vi).copied().unwrap_or(Val::null());
                                if val.tag == 0x3E {
                                    list_fields.insert(fid, val.data);
                                } else {
                                    list_fields.remove(&fid);
                                }
                                map.insert(fid, val);
                            }
                            k += 2;
                        }
                    }
                }
                if c.overrides != 0xFFFF {
                    if let Some(ov) = lists.get(c.overrides as usize) {
                        let mut k = 0usize;
                        while k < ov.len() {
                            let vid = ov[k] as usize;
                            k += 1;
                            let val = remap_mob_type(decode_value_val(ov, &mut k), &l.mob_classes);
                            if vid < var_names.len() {
                                if val.tag == 0x3E {
                                    list_fields.insert(var_names[vid], val.data);
                                } else {
                                    list_fields.remove(&var_names[vid]);
                                }
                                map.insert(var_names[vid], val);
                            }
                        }
                    }
                }
                // Compiled values of built-in vars with no class entry field, keyed by
                // the var's name (string id).
                if c.builtin_overrides != 0xFFFF {
                    if let Some(ov) = lists.get(c.builtin_overrides as usize) {
                        let mut k = 0usize;
                        while k < ov.len() {
                            let sid = ov[k];
                            k += 1;
                            let val = remap_mob_type(decode_value_val(ov, &mut k), &l.mob_classes);
                            if (sid as usize) < strings.len() {
                                if val.tag == 0x3E {
                                    list_fields.insert(sid, val.data);
                                } else {
                                    list_fields.remove(&sid);
                                }
                                map.insert(sid, val);
                            }
                        }
                    }
                }
                // Every class record carries icon, icon_state and (GEN >= 267) layer.
                if c.icon != 0xFFFF {
                    map.insert(icon_field, Val { tag: 0x0C, data: c.icon });
                }
                if c.icon_state != 0xFFFF {
                    map.insert(icon_state_id, Val { tag: 0x06, data: c.icon_state });
                    state_from_record = true;
                } else if state_from_record {
                    // An ancestor's class record named a state and this record carries the sentinel:
                    // the class cleared it (`icon_state = null`). A `/datum` var that merely shares the
                    // name never sets a record state, so its value in the var tables is left alone.
                    map.remove(&icon_state_id);
                    state_from_record = false;
                }
                if c.layer.is_finite() {
                    map.insert(layer_id, Val::num(c.layer));
                }
            }
            // class_paths comes from the primary layout; when only the fallback layout
            // parsed (small map-less worlds), it is empty, so look it up checked.
            // An /image or /mutable_appearance type has the same class entry as an atom
            // type (dd.exe, tests/probes_diff/imagetypes).
            let is_image = class_paths.get(i).is_some_and(|p| runtime::is_image_path(p));
            if is_image || class_paths.get(i).is_some_and(|p| matches!(class_type_tag(p), 0x08..=0x0B))
            {
                // A text an image type does not set reads null, also in a file with so
                // many strings that the marker for "unset" is itself a string id.
                let is_set = |sid: u32| (sid as usize) < strings.len() && !(is_image && sid == 0xFFFF);
                let name = l.class_list[i].obj_name;
                if is_set(name) {
                    map.insert(name_id, Val { tag: 0x06, data: name });
                }
                let flags = l.class_list[i].atom_flags;
                for (id, mask) in [(density_id, 2), (opacity_id, 1)] {
                    if id != 0xFFFF {
                        map.insert(id, Val::num(f32::from(flags & mask != 0)));
                    }
                }
                // The other built-in vars the class entry carries itself (each class
                // entry holds its full inherited value). `docs/dmb-format.md`.
                let c = &l.class_list[i];
                for (id, sid) in entry_text_ids.into_iter().zip([c.text, c.desc, c.suffix, c.maptext]) {
                    if id != 0xFFFF && is_set(sid) {
                        map.insert(id, Val { tag: 0x06, data: sid });
                    }
                }
                let sizes = [
                    c.maptext_size.map(|(w, h)| [(maptext_ids[0], w), (maptext_ids[1], h)]),
                    c.maptext_offset.map(|(x, y)| [(maptext_ids[2], x), (maptext_ids[3], y)]),
                ];
                for (id, value) in sizes.into_iter().flatten().flatten() {
                    if id != 0xFFFF {
                        map.insert(id, Val::num(f32::from(value)));
                    }
                }
                // A compiled colour matrix reads as its 20-number list.
                if let (Some(m), true) = (c.color_matrix, color_id != 0xFFFF) {
                    let list_id = boot_storage.list(m.iter().map(|&v| Val::num(v)).collect());
                    map.insert(color_id, Val { tag: 0x28, data: list_id });
                    if is_image {
                        image_matrix_alphas.insert(i as u32, (m[15] * 255.0).clamp(0.0, 255.0) as u8);
                    }
                }
                let f = c.flags64();
                let is_movable_class = class_paths
                    .get(i)
                    .is_some_and(|p| matches!(class_type_tag(p), 0x08 | 0x09));
                // mouse_opacity and animate_movement are stored as (value - 1) & 3.
                let flag_vars = [
                    (flag_var_ids[0], ((f >> 12) + 1) & 3),
                    (flag_var_ids[1], (f >> 8) & 1),
                    (flag_var_ids[2], (f >> 21) & 0xFFF),
                    (if is_movable_class || is_image { flag_var_ids[3] } else { 0xFFFF }, ((f >> 14) + 1) & 3),
                ];
                for (id, value) in flag_vars {
                    if id != 0xFFFF {
                        map.insert(id, Val::num(value as f32));
                    }
                }
                let gender_id = flag_var_ids[4];
                let gender = genders[((f >> 6) & 3) as usize];
                if gender_id != 0xFFFF && gender.data != 0xFFFF {
                    map.insert(gender_id, gender);
                }
                // Mob vision vars live in the mob type table.
                if let Some(v) = l.mob_vision.get(i).copied().flatten() {
                    let values = [v.sight(), v.see_infrared(), u32::from(v.see_in_dark), u32::from(v.see_invisible)];
                    for (id, value) in vision_ids.into_iter().zip(values) {
                        if id != 0xFFFF {
                            map.insert(id, Val::num(value as f32));
                        }
                    }
                }
                // Built-in defaults the class entry doesn't carry (dd.exe: alpha 255,
                // plane 0, FLOAT_PLANE for an image). Overrides already in the map win.
                for (id, value) in [(alpha_id, 255.0), (plane_id, if is_image { -32767.0 } else { 0.0 })] {
                    if id != 0xFFFF {
                        map.entry(id).or_insert(Val::num(value));
                    }
                }
                // The remaining engine defaults for built-in atom vars. These live
                // in the class-default table, so instances still don't materialise
                // them and `initial()` sees the same values as a fresh object.
                let is_area = class_paths
                    .get(i)
                    .is_some_and(|p| p == "/area" || p.starts_with("/area/"));
                let is_movable = class_paths
                    .get(i)
                    .is_some_and(|p| matches!(class_type_tag(p), 0x08 | 0x09));
                let movable_defaults: &[(&str, f32)] = if is_movable { movable_num_defaults }
                    else if is_image { image_num_defaults } else { &[] };
                let is_mob = class_paths.get(i).is_some_and(|p| class_type_tag(p) == 0x08);
                let mob_defaults: &[(&str, f32)] = if is_mob { mob_num_defaults } else { &[] };
                // A compiled sight/see_in_dark/see_invisible lives in the DMB mob type
                // table, not the override list: seed it (from the nearest class that
                // has an entry) before the engine defaults, or `/mob/x see_in_dark = 0`
                // would read 2 (probe viewrules T33, viewrules2 T14/T15).
                if is_mob
                    && let Some(vision) = chain.iter().rev().find_map(|&ci| l.mob_vision.get(ci).copied().flatten())
                {
                    for (name, value) in [
                        ("sight", vision.sight() as f32),
                        ("see_in_dark", f32::from(vision.see_in_dark)),
                        ("see_invisible", f32::from(vision.see_invisible)),
                        ("see_infrared", vision.see_infrared() as f32),
                    ] {
                        let id = id_of(name);
                        if id != 0xFFFF {
                            map.entry(id).or_insert(Val::num(value));
                        }
                    }
                }
                // vis_flags exists on movables and turfs, not areas (builtinwrites T17).
                let vis_flags: &[(&str, f32)] = if is_area || is_image { &[] } else { &[("vis_flags", 0.0)] };
                let (text_w, text_h) = if is_image { (32.0, 32.0) } else { (f32::from(l.tile_w), f32::from(l.tile_h)) };
                let maptext_size = [("maptext_width", text_w), ("maptext_height", text_h)];
                // DD seeds step_size from world.icon_size: a mover in a 16-pixel world steps 16.
                let tile_step = [("step_size", f32::from(l.tile_w))];
                let tile_step = if is_movable { &tile_step[..] } else { &tile_step[..0] };
                for (name, value) in tile_step.iter().chain(engine_num_defaults).chain(movable_defaults).chain(mob_defaults)
                    .chain(vis_flags).chain(&maptext_size)
                {
                    let id = id_of(name);
                    if id != 0xFFFF {
                        map.entry(id).or_insert(Val::num(*value));
                    }
                }
                for (id, value) in [
                    (id_of("luminosity"), Val::num(if is_area { 1.0 } else { 0.0 })),
                    (id_of("gender"), neutral_gender),
                ] {
                    if id != 0xFFFF {
                        map.entry(id).or_insert(value);
                    }
                }
                let bounds_id = id_of("bounds");
                if is_movable && bounds_id != 0xFFFF {
                    map.entry(bounds_id).or_insert(default_bounds);
                }
                if dir_id != 0xFFFF {
                    // The class entry's own dir; SOUTH (2) is the default.
                    let dir = match l.class_list[i].dir { 0 => 2, d => d };
                    map.insert(dir_id, Val::num(f32::from(dir)));
                }
            }
            if class_paths.get(i).is_some_and(|path| path == "/client" || path.starts_with("/client/")) {
                if preload_rsc_id != 0xffff {
                    map.entry(preload_rsc_id).or_insert(Val::num(f32::from(preload_rsc)));
                }
                if control_freak_id != 0xffff {
                    map.insert(control_freak_id, Val::num(f32::from(control_freak)));
                }
                if show_verb_panel_id != 0xffff {
                    map.insert(show_verb_panel_id, Val::num(f32::from(show_verb_panel)));
                }
            }
            // BYOND stores each class's compiled verbs (including subtype verb
            // overrides whose path omits `/verb/`) on `ClassInfo.verbs` in
            // newest-first order, and inherits leaf-to-root.
            if verbs_id != 0xFFFF && !map.contains_key(&verbs_id) {
                let mut procs: Vec<Val> = Vec::new();
                for &ci in chain.iter().rev() {
                    let vlist = l.class_list[ci].verbs;
                    if vlist != 0xFFFF && vlist != u32::MAX
                        && let Some(items) = lists.get(vlist as usize)
                    {
                        for &id in items {
                            let verb = Val { tag: 0x26, data: id };
                            if !procs.contains(&verb) {
                                procs.push(verb);
                            }
                        }
                    }
                }
                if !procs.is_empty() {
                    let list_id = boot_storage.list(procs);
                    map.insert(verbs_id, Val { tag: 0x28, data: list_id });
                }
            }
            // Rows are sorted so the read path can binary-search a missing
            // instance field instead of scanning every inherited default.
            let mut row: Vec<(u32, Val)> = map.into_iter().collect();
            row.sort_unstable_by_key(|(id, _)| *id);
            let mut fields: Vec<(u32, u32)> = list_fields.into_iter().collect();
            fields.sort_unstable_by_key(|(field, _)| *field);
            list_defaults.push(fields);
            defaults.push(row);
        }
    }
    for row in defaults.iter_mut() {
        for (_, v) in row.iter_mut() {
            if matches!(v.tag, 0x3E | 0x08 | 0x09 | 0x0A | 0x0B) {
                if let Some(p) = class_paths.get(v.data as usize) {
                    v.tag = class_type_tag(p);
                }
            }
        }
    }

    if std::env::var("DM_DEBUG_INIT").is_ok() {
        if let Some(l) = &layout {
            for i in 0..l.class_list.len().min(10) {
                let c = &l.class_list[i];
                if c.entry_off == 0 {
                    continue;
                }
                let path = class_paths.get(i).cloned().unwrap_or_default();
                let mut hits = String::new();
                let mut off = 0x14usize;
                while off + 4 <= 0x58 {
                    let o = c.entry_off + off;
                    if o + 4 <= data.len() {
                        let v = u32::from_le_bytes([data[o], data[o + 1], data[o + 2], data[o + 3]]) as usize;
                        if v < proc_infos.len() {
                            let code = proc_infos[v].code;
                            if let Some(words) = lists.get(code) {
                                let has_nl = words.contains(&0x1a);
                                let has_setvar = words.contains(&0x34);
                                let bad = words.iter().any(|w| {
                                    matches!(
                                        *w,
                                        0x29u32 | 0x2au32 | 0x30u32 | 0x0fu32 | 0x11u32 | 0xf8u32 | 0xfd | 0xff
                                    )
                                });
                                if has_nl && has_setvar && !bad && words.len() < 256 && words.len() >= 4 {
                                    hits.push_str(&format!(
                                        " off={:#x} proc={} len={} w={:?}",
                                        off, v, words.len(),
                                        &words[..words.len().min(10)]
                                    ));
                                }
                            }
                        }
                    }
                    off += 2;
                }
                eprintln!("[initdetect] i={} path={} {}", i, path, hits);
            }
        }
    }
    // DMB-compiled appearance words, used only by the desktop wire layer. The
    // VM must not apply these as runtime defaults: TG's initializer chain can
    // overwrite them, and doing that here broke world boot.
    let class_flags_rc: Rc<Vec<u32>> = Rc::new(
        layout
            .as_ref()
            .map(|l| l.class_list.iter().map(|c| c.flags).collect())
            .unwrap_or_default(),
    );
    let mob_vision_rc: Rc<Vec<Option<MobVision>>> = Rc::new(
        layout.as_ref().map(|l| l.mob_vision.clone()).unwrap_or_default(),
    );
    let class_tags: Vec<u8> = class_paths.iter().map(|p| class_type_tag(p)).collect();
    let parent_type_id: u32 = strings
        .iter()
        .position(|s| s == "parent_type")
        .map(|i| i as u32)
        .unwrap_or(0xFFFF);
    let class_inits: Vec<u32> = layout
        .as_ref()
        .map(|l| l.class_list.iter().map(|c| c.initializer).collect())
        .unwrap_or_default();
    // Structural DMB class defaults, kept separate from the runtime defaults
    // above because changing those also changes map/object initialization. The
    // net layer consults these when a HUD atom leaves a var at its class value.
    let dmb_defaults_rc: Rc<Vec<Vec<(u32, Val)>>> = Rc::new(if let Some(l) = &layout {
        // `overrides` indexes the global var table; `builtin_overrides` stores
        // string ids directly (plane, glide_size, screen_loc, ...).
        let var_name_id = |vi: usize| -> Option<u32> {
            var_names.get(vi).copied()
                .filter(|&sid| (sid as usize) < strings.len())
                .or_else(|| strings.get(vi).map(|_| vi as u32))
        };
        let parse_table = |list_id: u32, direct_names: bool, map: &mut HashMap<u32, Val>| {
            if list_id == 0xFFFF || list_id == u32::MAX {
                return;
            }
            let Some(vals) = lists.get(list_id as usize) else { return };
            let mut k = 0usize;
            while k + 1 < vals.len() {
                let vi = vals[k] as usize;
                k += 1;
                let val = remap_mob_type(decode_value_val(vals, &mut k), &l.mob_classes);
                let name = if direct_names {
                    strings.get(vi).map(|_| vi as u32)
                } else {
                    var_name_id(vi)
                };
                if let Some(name) = name {
                    map.insert(name, val);
                }
            }
        };
        (0..l.class_list.len())
            .map(|i| {
                let mut chain: Vec<usize> = Vec::new();
                let mut ci = i;
                for _ in 0..64 {
                    chain.push(ci);
                    let p = l.class_list[ci].parent;
                    if p != 0xFFFF && (p as usize) < l.class_list.len() {
                        ci = p as usize;
                    } else {
                        break;
                    }
                }
                chain.reverse();
                let mut map: HashMap<u32, Val> = HashMap::new();
                let mut state_from_record = false;
                for ci in chain {
                    let c = &l.class_list[ci];
                    parse_table(c.builtin_overrides, true, &mut map);
                    parse_table(c.overrides, false, &mut map);
                    if c.icon != 0xFFFF {
                        map.insert(icon_field, Val { tag: 0x0C, data: c.icon });
                    }
                    if c.icon_state != 0xFFFF {
                        map.insert(icon_state_id, Val { tag: 0x06, data: c.icon_state });
                        state_from_record = true;
                    } else if state_from_record {
                        // An ancestor's class record named a state and this record carries the sentinel:
                        // the class cleared it (`icon_state = null`). A `/datum` var that merely shares the
                        // name never sets a record state, so its value in the var tables is left alone.
                        map.remove(&icon_state_id);
                        state_from_record = false;
                    }
                    if c.layer.is_finite() {
                        map.insert(layer_id, Val::num(c.layer));
                    }
                }
                let mut row: Vec<_> = map.into_iter().collect();
                row.sort_unstable_by_key(|&(field, _)| field);
                row
            })
            .collect()
    } else {
        Vec::new()
    });

    if let Some(p) = &progress { p.report("map_load", true, || serde_json::Value::Null); }
    let mut grid_turfs: Vec<u32> = Vec::new();
    let class_paths = Rc::new(class_paths);
    let ref_counts = Rc::new(RefCell::new(refcount::RefCounts::with_class_paths(class_paths.clone())));
    let next_object_creation = Rc::new(Cell::new(1));
    // The tile store is on unless RUSTYOND_TILES=off asks for arena turfs.
    let tiles = (std::env::var("RUSTYOND_TILES").as_deref() != Ok("off")).then(|| {
        let flags = (0..defaults.len() as u32).map(|class| {
            let flag = |field, mask| if class_default_value(&defaults, &class_tags, class, field)
                .is_some_and(|v| v.truthy()) { mask } else { 0 };
            flag(density_id, tiles::F_DENSE) | flag(opacity_id, tiles::F_OPAQUE)
        }).collect();
        let mut tiles = TileMap::new(type_field, density_id, opacity_id, flags, ref_counts.clone(), next_object_creation.clone());
        tiles.listener_fields = strings.iter().enumerate().filter_map(|(i,s)| (s == "_listen_lookup").then_some(i as u32)).collect();
        tiles.adj_fields = strings.iter().enumerate().filter_map(|(i,s)| (s == "atmos_adjacent_turfs").then_some(i as u32)).collect();
        Rc::new(tiles)
    });
    let mut mapped_areas = Vec::new();
    // Every map-loaded atom needs its generated class initializers run before DM
    // code sees it. That is how BYOND materialises mutable list-valued defaults
    // (for example an energy gun's `ammo_type`) into real per-instance lists.
    let mut mapped_instances = Vec::new();
    let mut turf_pos_map: std::collections::HashMap<u32, (i32, i32, i32)> =
        std::collections::HashMap::new();
    let mut world_dims: (i32, i32, i32) = (255, 255, 1);
    let x_id: u32 = strings
        .iter()
        .position(|s| s == "x")
        .map(|i| i as u32)
        .unwrap_or(0xFFFF);
    let y_id: u32 = strings
        .iter()
        .position(|s| s == "y")
        .map(|i| i as u32)
        .unwrap_or(0xFFFF);
    let z_id: u32 = strings
        .iter()
        .position(|s| s == "z")
        .map(|i| i as u32)
        .unwrap_or(0xFFFF);
    let size_id: u32 = strings
        .iter()
        .position(|s| s == "size")
        .map(|i| i as u32)
        .unwrap_or(0xFFFF);
    let loc_id_spatial: u32 = strings
        .iter()
        .position(|s| s == "loc")
        .map(|i| i as u32)
        .unwrap_or(0xFFFF);


    if let Some(l) = &layout {
        if let Some((mw, mh, mz, runs)) = parse_grid_runs(&data, &h) {
            if let Some(map) = &tiles {
                if mw > 1024 || mh > 1024 || mz > 2048 {
                    eprintln!("RUSTYOND_TILES=all: map {mw}x{mh}x{mz} exceeds the tile handle range");
                    exit_world(1, "map exceeds tile handle range");
                }
                map.resize_xy(mw, mh);
                map.grow_z(mz, tiles::EMPTY);
            }
            let cells: u32 = runs.iter().map(|r| r.3).sum();
            let mut turfs = 0usize;
            let mut areas = 0usize;
            let mut extras = 0usize;
            let mut first_turf_class: Option<u32> = None;
            let mut first_area_class: Option<u32> = None;
            let mut area_ids = HashMap::new();
            let init_for = |inst: u32| l.instance_initializers.get(inst as usize).copied().unwrap_or(0xFFFF);
            let mut cell_turf: Vec<u32> = Vec::with_capacity(cells as usize);
            let mut turf_hist: std::collections::HashMap<u32, usize> = std::collections::HashMap::new();
            {
                for (t, a, _, dup) in &runs {
                    for _ in 0..*dup {
                        let area = if let Some(&(0x0B, class_id)) = l.inst_list.get(*a as usize) {
                            *area_ids.entry(*a).or_insert_with(|| {
                                first_area_class.get_or_insert(class_id);
                                let id = boot_storage.atom(Val { tag: 0x0B, data: class_id }, None);
                                mapped_areas.push((id, class_id, init_for(*a)));
                                mapped_instances.push((id, class_id, init_for(*a)));
                                areas += 1;
                                id
                            })
                        } else {
                            u32::MAX
                        };
                        let mut turf_id = u32::MAX;
                        if let Some(&(tag, val)) = l.inst_list.get(*t as usize) {
                            if tag == 0x0A || tag == 0x09 || tag == 0x08 {
                                if first_turf_class.is_none() {
                                    first_turf_class = Some(val);
                                }
                                let loc = (area != u32::MAX).then_some(area);
                                let pos = cell_turf.len();
                                let (w, h) = (mw as usize, mh as usize);
                                let coords = ((pos % w) as i32 + 1, (pos / w % h) as i32 + 1, (pos / w / h) as i32 + 1);
                                if let Some(map) = &tiles {
                                    turf_id = tiles::tile_id(coords.0 as u16, coords.1 as u16, coords.2 as u16);
                                    map.install(turf_id, Proto { class: val, area });
                                } else {
                                    turf_id = boot_storage.atom(Val { tag: 0x0A, data: val }, loc);
                                    turf_pos_map.insert(turf_id, coords);
                                }
                                if let Some(area) = loc.or_else(|| (loc_id_spatial == type_field).then_some(val)) {
                                    turf_pos_map.entry(area).or_insert(coords);
                                }
                                mapped_instances.push((turf_id, val, init_for(*t)));
                                *turf_hist.entry(val).or_insert(0) += 1;
                                turfs += 1;
                            }
                        }
                        cell_turf.push(turf_id);
                    }
                }
                grid_turfs = cell_turf.clone();
                world_dims = (mw as i32, mh as i32, mz as i32);
                let mut pos = 0usize;
                let mut extra_cells: Vec<usize> = Vec::new();
                let mut first_extra_class: Option<u32> = None;
                for (off, inst) in &l.map_add {
                    pos += *off as usize;
                    if let Some(&(tag, val)) = l.inst_list.get(*inst as usize) {
                        if first_extra_class.is_none() {
                            first_extra_class = Some(val);
                        }
                        let loc = cell_turf.get(pos).copied().filter(|&turf| turf != u32::MAX);
                        let extra_id = boot_storage.atom(Val { tag, data: val }, loc);
                        mapped_instances.push((extra_id, val, init_for(*inst)));
                        extras += 1;
                        extra_cells.push(pos);
                    }
                }
                let mut hist: Vec<(String, usize)> = turf_hist
                    .iter()
                    .map(|(c, n)| {
                        (
                            class_paths.get(*c as usize).cloned().unwrap_or_default(),
                            *n,
                        )
                    })
                    .collect();
                hist.sort_by(|a, b| b.1.cmp(&a.1));
                println!("MAP turf types: {hist:?}");
                if !extra_cells.is_empty() {
                    let show: Vec<usize> = extra_cells.iter().take(9).copied().collect();
                    let ecn = first_extra_class
                        .and_then(|c| class_paths.get(c as usize).cloned())
                        .unwrap_or_default();
                    println!("MAP extras at cells {show:?} first={ecn}");
                }
            }
            let tn = first_turf_class
                .and_then(|c| class_paths.get(c as usize).cloned())
                .unwrap_or_default();
            let an = first_area_class
                .and_then(|c| class_paths.get(c as usize).cloned())
                .unwrap_or_default();
            println!(
                "MAP {mw}x{mh}x{mz} cells={cells} turfs={turfs}({tn}) areas={areas}({an}) extras={extras} objects={}",
                boot_storage.atoms.len()
            );
        }
    }
    // dd.exe supplies an identity matrix for every atom's engine-owned
    // `transform` var; the DMB does not store it. One shared matrix datum is
    // enough here: the matrix procs mutate in place and assigning
    // `atom.transform` creates a fresh matrix, so instances need only the
    // default on read. Create it after DMB instances so their object ids stay.
    let matrix_ids: Vec<u32> = ["a", "b", "c", "d", "e", "f"].iter().map(|n| id_of(n)).collect();
    let mut matrix_fields = Vec::new();
    for (id, value) in matrix_ids.iter().zip([1.0, 0.0, 0.0, 0.0, 1.0, 0.0]) {
        if *id != 0xFFFF {
            matrix_fields.push((*id, Val::num(value)));
        }
    }
    let identity_matrix = boot_storage.matrix(matrix_fields);
    let mut builtin_types_seed = HashMap::new();
    builtin_types_seed.insert(
        identity_matrix,
        BuiltinType { tag: 0x24, path: "/matrix".to_owned() },
    );
    let transform_id = id_of("transform");
    // A class's compiled transform is its own shared matrix, allocated right after
    // the identity one so internal matrix procs can avoid mutating it in place
    // (`Vm::is_shared_transform`). DM transform reads copy it instead.
    if transform_id != 0xFFFF && let Some(l) = &layout {
        for (i, c) in l.class_list.iter().enumerate() {
            let (Some(m), Some(row)) = (c.transform, defaults.get_mut(i)) else { continue };
            let mut fields = Vec::new();
            for (id, value) in matrix_ids.iter().zip(m) {
                if *id != 0xFFFF {
                    fields.push((*id, Val::num(value)));
                }
            }
            let id = boot_storage.matrix(fields);
            builtin_types_seed.insert(id, BuiltinType { tag: 0x24, path: "/matrix".to_owned() });
            match row.binary_search_by_key(&transform_id, |(k, _)| *k) {
                Ok(at) => row[at].1 = Val::object(id),
                Err(at) => row.insert(at, (transform_id, Val::object(id))),
            }
        }
    }
    let shared_transform_end = (boot_storage.atoms.len() + boot_storage.matrices.len()) as u32;
    if transform_id != 0xFFFF {
        for (i, row) in defaults.iter_mut().enumerate() {
            let appearance_default = class_paths.get(i).is_some_and(|p| {
                matches!(class_type_tag(p), 0x08..=0x0B) || runtime::is_image_path(p)
            });
            if !appearance_default {
                continue;
            }
            if let Err(at) = row.binary_search_by_key(&transform_id, |(id, _)| *id) {
                row.insert(at, (transform_id, Val::object(identity_matrix)));
            }
        }
    }
    let class_index: HashMap<String, u32> = class_paths
        .iter()
        .enumerate()
        .map(|(i, p)| (p.clone(), i as u32))
        .collect();
    let mut proc_class: Vec<u32> = Vec::with_capacity(proc_paths.len());
    let mut proc_suffix: Vec<String> = Vec::with_capacity(proc_paths.len());
    for p in &proc_paths {
        let mut cid = 0xFFFFu32;
        let mut suffix = String::new();
        let mut idx = p.len();
        while let Some(pos) = p[..idx].rfind('/') {
            if let Some(&c) = class_index.get(&p[..pos]) {
                cid = c;
                suffix = p[pos..].to_string();
                break;
            }
            if pos == 0 {
                break;
            }
            idx = pos;
        }
        proc_class.push(cid);
        proc_suffix.push(suffix);
    }
    if std::env::var_os("DM_DEBUG_TOPIC").is_some() {
        for (i, path) in proc_paths.iter().enumerate() {
            if path.contains("Topic") {
                let cid = proc_class[i];
                let parent = class_parents.get(cid as usize).copied();
                eprintln!(
                    "[topic-proc] {i} {path} class={cid} ({:?}) suffix={:?} parent={parent:?} ({:?})",
                    class_paths.get(cid as usize), proc_suffix[i],
                    parent.and_then(|p| class_paths.get(p as usize)),
                );
            }
        }
    }
    let view_size = layout.as_ref().map_or((15, 15), |l| l.view_size);
    if std::env::var("DM_DEBUG_LAYOUT").is_ok() {
        eprintln!("[layout] view_size={view_size:?}");
    }
    let vars_id: u32 = strings
        .iter()
        .position(|s| s == "vars")
        .map_or(0xFFFF, |i| i as u32);
    let string_ids = |name: &str| -> Vec<u32> {
        strings.iter().enumerate()
            .filter(|(_, text)| text.as_str() == name)
            .map(|(i, _)| i as u32)
            .collect()
    };
    let key_ids = string_ids("key");
    let ckey_ids = string_ids("ckey");
    let mob_ids = Rc::new(string_ids("mob"));
    let mut builtin_var_ids: HashMap<u8, Vec<u32>> = HashMap::new();
    {
        let resolve = |names: &[&str]| -> Vec<u32> {
            names
                .iter()
                .filter_map(|n| strings.iter().position(|s| s == n).map(|i| i as u32))
                .collect()
        };
        const DATUM: &[&str] = &["tag", "type", "parent_type", "vars"];
        // dd.exe's client.vars order, from tests/live/clientnew/case_v.dme.
        const CLIENT: &[&str] = &[
            "mob", "eye", "lazy_eye", "preload_rsc", "command_text", "command_prompt",
            "authenticate", "mouse_pointer_icon", "screen", "view", "images", "perspective",
            "virtual_eye", "edge_limit", "pixel_x", "pixel_y", "control_freak", "pixel_z",
            "address", "byond_version", "CGI", "ckey", "computer_id", "dir", "gender",
            "inactivity", "key", "pixel_step_size", "script", "show_map",
            "show_popup_menus", "show_verb_panel", "statobj", "statpanel", "verbs",
            "connection", "glide_size", "bounds", "bound_x", "bound_y", "bound_width",
            "bound_height", "color", "pixel_w", "tick_lag", "fps", "byond_build",
            "tag", "type", "parent_type", "vars",
        ];
        const OBJ: &[&str] = &[
            "animate_movement", "loc", "x", "y", "z", "screen_loc", "pixel_step_size",
            "bounds", "locs", "step_x", "step_y", "step_size", "bound_x", "bound_y",
            "bound_width", "bound_height", "glide_size", "vis_contents", "vis_locs",
            "vis_flags", "particles", "type", "parent_type", "tag", "name", "desc",
            "suffix", "text", "icon", "icon_state", "overlays", "underlays", "dir",
            "visibility", "luminosity", "opacity", "density", "layer", "gender",
            "mouse_over_pointer", "mouse_drag_pointer", "mouse_drop_pointer",
            "mouse_drop_zone", "verbs", "vars", "contents", "invisibility",
            "infra_luminosity", "pixel_x", "pixel_y", "mouse_opacity", "pixel_z",
            "override", "maptext", "maptext_width", "maptext_height", "transform",
            "alpha", "color", "blend_mode", "appearance", "maptext_x", "maptext_y",
            "plane", "appearance_flags", "pixel_w", "filters", "render_source",
            "render_target", "icon_w", "icon_z", "pixloc",
        ];
        const MOB: &[&str] = &[
            "type", "parent_type", "tag", "name", "desc", "suffix", "text", "icon",
            "icon_state", "overlays", "underlays", "dir", "visibility", "luminosity",
            "opacity", "density", "layer", "gender", "mouse_over_pointer",
            "mouse_drag_pointer", "mouse_drop_pointer", "mouse_drop_zone", "verbs",
            "vars", "contents", "invisibility", "infra_luminosity", "pixel_x",
            "pixel_y", "mouse_opacity", "pixel_z", "override", "maptext",
            "maptext_width", "maptext_height", "transform", "alpha", "color",
            "blend_mode", "appearance", "maptext_x", "maptext_y", "plane",
            "appearance_flags", "pixel_w", "filters", "render_source", "render_target",
            "icon_w", "icon_z", "pixloc", "loc", "x", "y", "z", "sight", "client",
            "group", "ckey", "key", "see_in_dark", "see_invisible", "see_infrared",
            "pixel_step_size", "animate_movement", "screen_loc", "bounds", "locs",
            "step_x", "step_y", "step_size", "bound_x", "bound_y", "bound_width",
            "bound_height", "glide_size", "vis_contents", "vis_locs", "vis_flags",
            "particles",
        ];
        const TURF: &[&str] = &[
            "loc", "x", "y", "z", "vis_contents", "vis_locs", "vis_flags", "type",
            "parent_type", "tag", "name", "desc", "suffix", "text", "icon",
            "icon_state", "overlays", "underlays", "dir", "visibility", "luminosity",
            "opacity", "density", "layer", "gender", "mouse_over_pointer",
            "mouse_drag_pointer", "mouse_drop_pointer", "mouse_drop_zone", "verbs",
            "vars", "contents", "invisibility", "infra_luminosity", "pixel_x",
            "pixel_y", "mouse_opacity", "pixel_z", "override", "maptext",
            "maptext_width", "maptext_height", "transform", "alpha", "color",
            "blend_mode", "appearance", "maptext_x", "maptext_y", "plane",
            "appearance_flags", "pixel_w", "filters", "render_source", "render_target",
            "icon_w", "icon_z", "pixloc",
        ];
        const AREA: &[&str] = &[
            "type", "parent_type", "tag", "name", "desc", "suffix", "text", "icon",
            "icon_state", "overlays", "underlays", "dir", "visibility", "luminosity",
            "opacity", "density", "layer", "gender", "mouse_over_pointer",
            "mouse_drag_pointer", "mouse_drop_pointer", "mouse_drop_zone", "verbs",
            "vars", "contents", "invisibility", "infra_luminosity", "pixel_x",
            "pixel_y", "mouse_opacity", "pixel_z", "override", "maptext",
            "maptext_width", "maptext_height", "transform", "alpha", "color",
            "blend_mode", "appearance", "maptext_x", "maptext_y", "plane",
            "appearance_flags", "pixel_w", "filters", "render_source", "render_target",
            "icon_w", "icon_z", "pixloc",
        ];
        // dd.exe's order, the same for both (tests/probes_diff/imagetypes T32, T33).
        const IMAGE: &[&str] = &[
            "animate_movement", "loc", "x", "y", "z", "screen_loc", "pixel_step_size",
            "glide_size", "vis_contents", "type", "parent_type", "tag", "name", "desc",
            "suffix", "text", "icon", "icon_state", "overlays", "underlays", "dir",
            "visibility", "luminosity", "opacity", "density", "layer", "gender",
            "mouse_over_pointer", "mouse_drag_pointer", "mouse_drop_pointer",
            "mouse_drop_zone", "verbs", "vars", "contents", "invisibility",
            "infra_luminosity", "pixel_x", "pixel_y", "mouse_opacity", "pixel_z",
            "override", "maptext", "maptext_width", "maptext_height", "transform",
            "alpha", "color", "blend_mode", "appearance", "maptext_x", "maptext_y",
            "plane", "appearance_flags", "pixel_w", "filters", "render_source",
            "render_target", "icon_w", "icon_z",
        ];
        for (tag, names) in [
            (0x20u8, DATUM),
            (0x3F, IMAGE),
            (CLIENT_BUILTIN_VARS_TAG, CLIENT),
            (0x09, OBJ),
            (0x08, MOB),
            (0x0A, TURF),
            (0x0B, AREA),
        ] {
            builtin_var_ids.insert(tag, resolve(names));
        }
    }
    const WORLD_VARS: &[&str] = &[
        "address", "area", "byond_version", "contents", "cpu", "hub", "hub_password",
        "internet_address", "log", "loop_checks", "maxx", "maxy", "maxz", "mob",
        "name", "params", "port", "realtime", "sleep_offline", "status", "system_type",
        "tick_lag", "time", "turf", "url", "version", "view", "visibility", "timeofday",
        "host", "game_state", "icon_size", "map_format", "fps", "reachable",
        "tick_usage", "byond_build",
    ];
    let world_var_ids: Vec<u32> = WORLD_VARS
        .iter()
        .filter_map(|n| strings.iter().position(|s| s == n).map(|i| i as u32))
        .collect();
    let mut class_var_order: Vec<Vec<u32>> = Vec::new();
    // Declared vars a savefile's default Write() stores: not tmp, global or const.
    let mut class_saved_vars: Vec<Vec<u32>> = Vec::new();
    if let Some(l) = &layout {
        for i in 0..l.class_list.len() {
            let mut chain: Vec<usize> = Vec::new();
            let mut ci = i;
            for _ in 0..64 {
                chain.push(ci);
                let p = l.class_list[ci].parent;
                if p != 0xFFFF && (p as usize) < l.class_list.len() {
                    ci = p as usize;
                } else {
                    break;
                }
            }
            chain.reverse();
            let mut order: Vec<u32> = Vec::new();
            let mut saved: Vec<u32> = Vec::new();
            let mut seen: std::collections::HashSet<u32> = std::collections::HashSet::new();
            for ci in chain {
                let c = &l.class_list[ci];
                if c.var_list != 0xFFFF {
                    if let Some(pairs) = lists.get(c.var_list as usize) {
                        let mut k = 0usize;
                        while k + 1 < pairs.len() {
                            let vi = pairs[k] as usize;
                            if vi < var_names.len() {
                                let fid = var_names[vi];
                                if seen.insert(fid) {
                                    order.push(fid);
                                    // The pair's flag: 1 global/static, 3 const, 4 tmp.
                                    if pairs[k + 1] == 0 {
                                        saved.push(fid);
                                    }
                                }
                            }
                            k += 2;
                        }
                    }
                }
                if c.overrides != 0xFFFF {
                    if let Some(ov) = lists.get(c.overrides as usize) {
                        let mut k = 0usize;
                        while k < ov.len() {
                            let vid = ov[k] as usize;
                            k += 1;
                            let _ = decode_value_val(ov, &mut k);
                            if vid < var_names.len() {
                                let fid = var_names[vid];
                                if seen.insert(fid) {
                                    order.push(fid);
                                }
                            }
                        }
                    }
                }
            }
            class_var_order.push(order);
            class_saved_vars.push(saved);
        }
    }
    let class_saved_vars = Rc::new(class_saved_vars);

    let world_name = layout.as_ref().map_or(0xFFFF, |l| l.world_name);
    let tick_lag = layout.as_ref().map_or(1.0, |l| l.tick_millis.max(1) as f32 / 100.0);
    let tile_w = layout.as_ref().map_or(32, |l| l.tile_w);
    let tile_h = layout.as_ref().map_or(32, |l| l.tile_h);
    let map_format = layout.as_ref().map_or(0, |l| l.map_format);
    // world.params is always a list in dd.exe (empty without launch parameters).
    let world_params = Val { tag: 0x28, data: boot_storage.list(Vec::new()) };
    // The DMB stores `world.mob` as an index into its mobtype table immediately
    // before the world header. TG's DMB leaves no populated world field for it,
    // so read the real value here instead of guessing from mobtypes[0].
    let world_mob_class = layout.as_ref()
        .and_then(|l| l.mob_classes.get(l.world_mob as usize).copied())
        .filter(|&class| (class as usize) < class_paths.len())
        .or_else(|| class_paths.iter().position(|p| p == "/mob/dead/new_player").map(|i| i as u32))
        .unwrap_or(0xffff);
    if std::env::var("DM_DEBUG_LAYOUT").is_ok() {
        let path = class_paths.get(world_mob_class as usize).map_or("?", String::as_str);
        eprintln!("[layout] world.mob index={} class={world_mob_class} path={path:?}",
            layout.as_ref().map_or(0xffff, |l| l.world_mob));
        // Every mob-type table entry must name a /mob class, or tag 0x08 values decode wrong.
        let mob_classes = layout.as_ref().map_or(&[][..], |l| l.mob_classes.as_slice());
        let bad: Vec<String> = mob_classes.iter().enumerate()
            .filter_map(|(i, &c)| {
                let p = class_paths.get(c as usize).map_or("?", String::as_str);
                (p != "/mob" && !p.starts_with("/mob/")).then(|| format!("{i}->{c}:{p}"))
            })
            .collect();
        eprintln!("[layout] mobtypes={} non-mob entries={} {:?}", mob_classes.len(), bad.len(),
            &bad[..bad.len().min(8)]);
    }
    // `world.view` is a compile-time constant: the DMB stores the view span in
    // its world header. dd.exe normalises a square "WxH" span to its tile radius
    // ("15x15" -> 7), which is what DM reads back from `world.view`.
    let view_id = id_of("view");
    let world_view = layout.as_ref().map(|l| {
        let (w, h) = l.view_size;
        if w == h {
            Val::num(((w - 1) / 2) as f32)
        } else {
            // DD reports a rectangular compile-time view as text; a square one
            // is normalized to its tile radius.
            // The VM sets the text once it exists (`initialize_world_fields`).
            Val::null()
        }
    });
    let icon_size_id = id_of("icon_size");
    let hub_setting = layout.as_ref().and_then(|l| l.world_hub_password)
        .and_then(|id| strings.get(id as usize)).map_or("", String::as_str);
    let mut world_text_fields = vec![(id_of("hub_password"), Vm::md5_text(hub_setting.as_bytes()))];
    if let Some(l) = layout.as_ref()
        && l.view_size.0 != l.view_size.1
    {
        world_text_fields.push((view_id, format!("{}x{}", l.view_size.0, l.view_size.1)));
    }
    if tile_w != tile_h {
        world_text_fields.push((icon_size_id, format!("{tile_w}x{tile_h}")));
    }
    let mut world_fields = HashMap::from([
        (id_of("name"), Val { tag: 0x06, data: world_name }),
        (id_of("hub"), layout.as_ref().and_then(|l| l.world_hub)
            .map_or_else(Val::null, |data| Val { tag: 6, data })),
        (id_of("maxx"), Val::num(world_dims.0 as f32)),
        (id_of("maxy"), Val::num(world_dims.1 as f32)),
        (id_of("turf"), Val { tag: 0x0a, data: layout.as_ref().map_or(0xffff, |l| l.world_turf) }),
        (id_of("area"), Val { tag: 0x0b, data: layout.as_ref().map_or(0xffff, |l| l.world_area) }),
        (id_of("mob"), Val { tag: 0x08, data: world_mob_class }),
        (id_of("port"), Val::num(0.0)),
        (id_of("host"), Val { tag: 0x06, data: id_of("") }),
        (id_of("status"), layout.as_ref().and_then(|l| l.world_status)
            .map_or_else(Val::null, |data| Val { tag: 6, data })),
        (id_of("system_type"), Val { tag: 0x06, data: id_of(system_type_text) }),
        (id_of("params"), world_params),
        (id_of("map_format"), Val::num(map_format as f32)),
        (icon_size_id, Val::num(tile_w as f32)),
        // Engine constants and defaults, as dd.exe 516.1667 reads them
        // (tests/probes_diff/builtinwrites T11, T16).
        (id_of("byond_version"), Val::num(516.0)),
        (id_of("byond_build"), Val::num(1667.0)),
        (id_of("cpu"), Val::num(0.0)),
        (id_of("map_cpu"), Val::num(0.0)),
        (id_of("movement_mode"), Val::num(0.0)),
        (id_of("visibility"), Val::num(1.0)),
        (id_of("version"), Val::num(0.0)),
        (id_of("sleep_offline"), Val::num(1.0)),
        // `world.loop_checks = 0` sets header flag bit 0x02 (two-DMB diff).
        (id_of("loop_checks"), Val::num(if h.flags & 0x02 != 0 { 0.0 } else { 1.0 })),
        (id_of("game_state"), Val::num(0.0)),
        (id_of("timezone"), Val::num(local_utc_offset_hours() as f32)),
    ]);
    world_fields.remove(&0xFFFF);
    if let Some(v) = world_view {
        world_fields.insert(view_id, v);
    }
    if let Some(map) = &tiles {
        if map.dims() != (world_dims.0 as u16, world_dims.1 as u16, world_dims.2 as u16) {
            map.resize_xy(world_dims.0 as u16, world_dims.1 as u16);
            map.grow_z(world_dims.2 as u16, tiles::EMPTY);
        }
        map.compact_chunks();
    }
    let world_epoch = next_filter_epoch();
    let mut world = WorldState {
        dm_profile: Default::default(),
        objects: Default::default(),
        dmlists: Default::default(),
        assoc: Default::default(),
        contents: Default::default(),
        globals,
        global_vars,
        class_defaults: defaults,
        class_initials: Vec::new(),
        mob_default_keys: Vec::new(),
        multitile_classes: Vec::new(),
        bound_x_id: id_of("bound_x"),
        bound_y_id: id_of("bound_y"),
        bound_width_id: id_of("bound_width"),
        bound_height_id: id_of("bound_height"),
        step_x_id: id_of("step_x"),
        step_y_id: id_of("step_y"),
        control_freak,
        show_verb_panel,
        preload_rsc,
        class_list_defaults: list_defaults,
        class_tags,
        class_var_order,
        class_var_lists: layout.as_ref().map(|l| l.class_list.iter().map(|c| c.var_list).collect()).unwrap_or_default(),
        builtin_var_ids,
        world_var_ids,
        strings: strings.clone(),
        dyn_strings: Default::default(),
        tick_number: Default::default(),
        client_input_ticks: Default::default(),
        clients_in_new_pre_parent: Default::default(),
        screen_owners: Default::default(),
        inactivity_id: id_of("inactivity"),
        key_ids,
        ckey_ids,
        len_id: strings.iter().position(|s| s == "len").map_or(57, |i| i as u32),
        parent_type_id,
        contents_id: id_of("contents"),
        x_id,
        y_id,
        z_id,
        size_id,
        vectors: Default::default(),
        pixlocs: Default::default(),
        pixloc_id: id_of("pixloc"),
        loaded_ext: Default::default(),
        loc_id_spatial,
        density_id,
        vars_id,
        vars_proxies: Default::default(),
        alist_ids: Default::default(),
        bindings: tiles.as_ref().map(|map| map.bindings.clone()).unwrap_or_default(),
        region_profile: runtime::region_profile::RegionProfile::open(&proc_paths, &class_paths, &strings),
        grid: engine::phase::PhaseCell::new(MapGrid { dimensions: world_dims, turfs: grid_turfs, positions: MapPositions { arena: turf_pos_map, tiles: tiles.clone() } }),
        tiles,
        mutations: RefCell::new(Vec::new()),
        mutation_index: RefCell::new(HashMap::new()),
        lighting: Default::default(),
        liquids: Default::default(),
        has_planned_light_holders: Cell::new(false),
        atom_fields: Default::default(),
        color_fields: Default::default(),
        alpha_fields: Default::default(),
        particle_holders: Default::default(),
        particles_epoch: Cell::new(0),
        particle_classes: Default::default(),
        client_draws: Default::default(),
        journal_enabled: Cell::new(false),
        time: Cell::new(0.0),
        tick_lag: Cell::new(tick_lag),
        tick_started: Cell::new(std::time::Instant::now()),
        animation_clock_gap: Cell::new(0.0),
        tick_deadline: Cell::new(std::time::Instant::now()
            + std::time::Duration::from_secs_f64((f64::from(tick_lag) / 10.0).max(0.001))),
        log: Cell::new(CONSOLE_LOG),
        dynamic_fields: Default::default(),
        initial_fields: world_fields,
        time_id: id_of("time"),
        timeofday_id: id_of("timeofday"),
        realtime_id: id_of("realtime"),
        tick_lag_id: id_of("tick_lag"),
        tick_usage_id: id_of("tick_usage"),
        fps_id: id_of("fps"),
        log_id: id_of("log"),
        maxx_id: id_of("maxx"),
        maxy_id: id_of("maxy"),
        maxz_id: id_of("maxz"),
        default_turf: layout.as_ref().map_or(0xffff, |l| l.world_turf),
        default_area: layout.as_ref().map_or(0xffff, |l| l.world_area),
        tile_w,
        tile_h,
        map_format,
        next_object_creation,
        filter_epoch: Cell::new(world_epoch),
        filters: Default::default(),
        range_members: Default::default(),
        animations: Default::default(),
        byondapi: runtime::byondapi::ByondApiState::new(h.vgen, world_epoch),
        next_vm_order: Cell::new(1),
        ticker: runtime::TickerWorld {
            loop_budget: if h.flags & 0x2 != 0 { u32::MAX } else { runtime::LOOP_BUDGET },
            cpu_id: strings.iter().position(|s| s == "cpu").map_or(u32::MAX, |i| i as u32),
            map_cpu_id: strings.iter().position(|s| s == "map_cpu").map_or(u32::MAX, |i| i as u32),
            ..Default::default()
        },
        alist_class: class_paths.iter().position(|p| p == "/alist").map(|i| i as u32),
        vector_class: class_paths.iter().position(|p| p == "/vector").map(|i| i as u32),
        callee_class: class_paths.iter().position(|p| p == "/callee").map(|i| i as u32),
        pixloc_class: class_paths.iter().position(|p| p == "/pixloc").map(|i| i as u32),
        client_class: class_paths.iter().position(|p| p == "/client").map(|i| i as u32),
        dir_set: DirSet::new(id_of("dir"), &class_paths, &class_parents),
        class_parents,
        dead_lists: engine::phase::PhaseCell::new(runtime::IdBits::for_heap()),
        assoc_only: Default::default(),
        native_adj: Default::default(),
        native_adj_tainted_z: Default::default(),
        native_adj_tainted_tiles: Default::default(),
        native_adj_all_tainted: Cell::new(false),
        pos_index: Default::default(),
        args_lists: Default::default(),
        verb_lists: Default::default(),
        lent_ids: Default::default(),
        tag_ids: Default::default(),
        tag_index: Default::default(),
        tagged_tiles: Default::default(),
        tag_defaults: Default::default(),
        ref_counts,
    };
    if let Some(l) = &layout {
        let mut mob_default_keys = vec![None; l.class_list.len()];
        for i in 0..l.class_list.len() {
            if !class_paths.get(i).is_some_and(|p| class_type_tag(p) == 0x08) {
                continue;
            }
            let mut key_sid = None;
            let mut ci = i;
            for _ in 0..64 {
                if let Some(k) = l.mob_keys.get(ci).copied().flatten() {
                    key_sid = Some(k);
                    break;
                }
                let p = l.class_list[ci].parent;
                if p != 0xFFFF && (p as usize) < l.class_list.len() {
                    ci = p as usize;
                } else {
                    break;
                }
            }
            let Some(key_sid) = key_sid else { continue };
            let Some(raw_key) = world.strings.get(key_sid as usize).filter(|s| !s.is_empty()) else { continue };
            let key_val = Val { tag: 0x06, data: key_sid };
            let ckey_str = runtime::ckey(raw_key);
            let ckey_val = if ckey_str.is_empty() {
                Val::null()
            } else {
                let id = world.dyn_strings.borrow_mut().intern(&world.strings, ckey_str, || usize::MAX, |_, _| true);
                Val { tag: 0x06, data: id }
            };
            mob_default_keys[i] = Some((key_val, ckey_val));
            if let Some(defs) = world.class_defaults.get_mut(i) {
                for &fid in &world.key_ids {
                    if let Some((_, v)) = defs.iter_mut().find(|(k, _)| *k == fid) {
                        *v = key_val;
                    } else {
                        defs.push((fid, key_val));
                    }
                }
                for &fid in &world.ckey_ids {
                    if let Some((_, v)) = defs.iter_mut().find(|(k, _)| *k == fid) {
                        *v = ckey_val;
                    } else {
                        defs.push((fid, ckey_val));
                    }
                }
                defs.sort_unstable_by_key(|(k, _)| *k);
            }
        }
        world.mob_default_keys = mob_default_keys;
        let tw = f32::from(world.tile_w);
        let th = f32::from(world.tile_h);
        world.multitile_classes = (0..world.class_defaults.len()).map(|ci| {
            if !matches!(world.class_tags.get(ci).copied(), Some(0x08 | 0x09)) {
                return false;
            }
            let get = |fid: u32, def: f32| {
                if fid == 0xFFFF { return def; }
                world.class_defaults[ci].iter().find(|&&(k, _)| k == fid)
                    .filter(|&&(_, v)| v.tag == 0x2A)
                    .map_or(def, |&(_, v)| v.as_f32())
            };
            get(world.bound_width_id, tw) != tw
                || get(world.bound_height_id, th) != th
                || get(world.bound_x_id, 0.0) != 0.0
                || get(world.bound_y_id, 0.0) != 0.0
                || get(world.step_x_id, 0.0) != 0.0
                || get(world.step_y_id, 0.0) != 0.0
        }).collect();
    }
    world.settle_class_defaults(&image_matrix_alphas);
    if exec_idx != usize::MAX || boot || !exec_seq.is_empty() {
        boot_storage.install(&mut world, type_field);
    }
    let world = WorldOwner::new(world);
    let mob_classes = layout.as_ref().map_or(&[][..], |l| l.mob_classes.as_slice());
    // TG declares many verbs as ordinary procs with `set category = "..."`, so
    // path matching alone misses them. DMB proc metadata carries the category
    // for every verb; use both sources to build the client's verb table.
    let mut verb_proc_ids: std::collections::HashSet<usize> = proc_infos
        .iter()
        .enumerate()
        .filter(|(i, info)| {
            proc_paths.get(*i).is_some_and(|p| p.contains("/verb/"))
                || strings.get(info.verb_cat as usize).is_some_and(|s| !s.is_empty())
                // Proc flag 0x20 is `set category = null` (hidden from the
                // panels, still in right-click menus; 0x40 is `popup_menu = 0`).
                // Such a proc can still be added to `verbs`, so the client needs
                // its definition. Defining a verb is not giving it to anyone:
                // dispatch still requires it in src's `verbs`.
                || info.flags & 0x20 != 0
        })
        .map(|(i, _)| i)
        .collect();
    // A proc named in a compiled class `verbs` list is a verb of that class
    // whatever its path (the engine builds an object's initial verbs from the
    // class verb arrays, MakeProtoObjAppearance). Those lists are DMB list ids
    // recorded in `list_defaults`; their procs need definitions too.
    if let Some(l) = &layout {
        for c in &l.class_list {
            if c.verbs != 0xFFFF && c.verbs != u32::MAX {
                for &item in lists.get(c.verbs as usize).into_iter().flatten() {
                    let id = item as usize;
                    if id < proc_infos.len() {
                        verb_proc_ids.insert(id);
                    }
                }
            }
        }
    }
    if verbs_id != 0xFFFF {
        for fields in &world.class_list_defaults {
            if let Some(&(_, list_id)) = fields.iter().find(|(field, _)| *field == verbs_id) {
                for &item in lists.get(list_id as usize).into_iter().flatten() {
                    let id = item as usize;
                    if id < proc_infos.len() {
                        verb_proc_ids.insert(id);
                    }
                }
            }
        }
    }
    let mut proc_index = HashMap::new();
    let mut previous_by_name = HashMap::new();
    let previous_proc: Vec<_> = proc_paths.iter().enumerate().map(|(i, path)| {
        proc_index.insert(path.clone(), i);
        let name = path.replace("/proc/", "/").replace("/verb/", "/");
        let previous = previous_by_name.insert(name, i);
        if path.starts_with('/') { previous } else { None }
    }).collect();
    let mut type_ranks = HashMap::new();
    for (index, path) in class_paths.iter().enumerate() {
        for ancestor in path.match_indices('/').skip(1).map(|(end, _)| &path[..end]) {
            type_ranks.entry(ancestor).or_insert(index);
        }
        type_ranks.entry(path.as_str()).or_insert(index);
    }
    let mut type_order: Vec<_> = (0..class_paths.len()).collect();
    type_order.sort_by_cached_key(|&index| {
        let path = &class_paths[index];
        path.match_indices('/').skip(1).map(|(end, _)| &path[..end]).chain(std::iter::once(path.as_str()))
            .map(|prefix| type_ranks[prefix]).collect::<Vec<_>>()
    });
    let global_initializer = layout.as_ref().map(|layout| layout.global_initializer)
        .filter(|&id| id != 0xffff && id != u32::MAX);
    let initialize_globals = |vm: &Vm<'_>| {
        if let Some(id) = global_initializer {
            if let Err(error) = vm.call(id as usize, Vec::new(), 0, WORLD) {
                eprintln!("BOOT global initializer error: {error}");
            }
        }
    };
    if exec_idx != usize::MAX || boot {
        if std::env::var("DM_DEBUG_VAS").is_ok() {
            for key in [
                "/datum/config_entry/proc/ValidateAndSet",
                "/datum/config_entry/string/ValidateAndSet",
                "/datum/config_entry/string/stationname/ValidateAndSet",
            ] {
                eprintln!("[pidx] {} -> {:?}", key, proc_index.get(key));
            }
        }
        crash_record::set_tick(0);
        let mut vm = Vm {
            engine: engine::Engine::new(workers), // vc: bridge
            regex_store: RegexStore::new(strings.as_slice()),
            database_store: Default::default(),
            icon_store: IconStore {
                archive: std::path::Path::new(path).with_extension("rsc"),
                dmb: &data, large: h.large, resources: Default::default(), dynamic: Default::default(), resource_meta: Default::default(), icons: Default::default(), decoded: Default::default(), appearance: Default::default(),
            },
            icon_field: id_of("icon"),
            type_descendants: Default::default(),
            name_id,
            boot_progress: progress.as_ref(),
            boot_audit: (headless_round.is_some() || !queue_trace.is_empty() || args.iter().any(|a| a == "--boot-audit")).then(Default::default),
            var_names: &var_names,
            world: world.clone(),
            large_ids: h.large,
            instance_prototypes: layout.as_ref().map(|l| l.inst_list.iter()
                .zip(&l.instance_initializers).map(|(&(tag, data), &init)| (Val { tag, data }, init)).collect()).unwrap_or_default(),
            mob_classes,
            mob_vision: mob_vision_rc.clone(),
            lists: &lists,
            procs: &proc_infos,
            argprocs: &argprocs,
            proc_refs: RefCell::new(Vec::new()),
            genesis_seen: Cell::new(false),
            plain_class_fields: Default::default(),
            density_id,
            opacity_id,
            view_size,
            class_flags_rc: class_flags_rc.clone(),
            strings: strings.as_slice(),
            string_raw: &string_raw,
            class_paths: &class_paths,
            class_obj_names: &class_obj_names,
            proc_class: &proc_class,
            proc_suffix: &proc_suffix,
            proc_index: &proc_index,
            method_index: std::cell::OnceCell::new(),
            movement_hooks: RefCell::default(),
            previous_proc: &previous_proc,
            type_order: &type_order,
            proc_paths: &proc_paths,
            native_sample_proc: profiler::native_sample_proc(&proc_paths),
            dmb_defaults: dmb_defaults_rc.clone(),
            pending: RefCell::new(runtime::TaskQueue::default()),
            wire_field_ids: RefCell::new(HashMap::new()),
            wire_resource_ordinals: None,
            predecode: Default::default(),
            wire_appearance_fields: Default::default(),
            wire_defaults: RefCell::default(),
            outbound: RefCell::new(Vec::new()),
            stat: Default::default(),
            verb_list_owners: RefCell::new(HashMap::new()),
            client_images: RefCell::new(Default::default()),
            winget_next: Cell::new(0),
            client_field: id_of("client"),
            mob_ids: mob_ids.clone(),
            vm_clients: RefCell::new(Vec::new()),
            now: world.tick_number.clone(),
            rng: RefCell::new(MtRand::new(5489)),
            static_string_ids: std::cell::OnceCell::new(),
            string_cache: Default::default(),
            class_index: Default::default(),
            base_dir: base_dir.clone(),
            exec: Rc::new(runtime::exec_ctx::ExecCtx::new()),
            debug: DebugFlags::from_env(),
            round_profile: runtime::round_profile::RoundProfile::from_env(&proc_paths),
            signal_dispatch: runtime::signal_dispatch::SignalDispatch::from_env(&proc_paths, &proc_infos, &lists, &strings),
            signal_registration: runtime::signal_dispatch::SignalRegistration::from_env(&proc_paths, &proc_infos, &lists, &strings),
            lenient: false,
            serve: false,
            gv_newop_seen: Cell::new(0),
            sleep_seen: Cell::new(0),
            crash_seen: Cell::new(0),
            error_sites: RefCell::new(Default::default()),
            error_sites_enabled: args.iter().any(|a| a == "--error-sites"),
            appearances: RefCell::new(Default::default()),
            appearance_var: Cell::new(u32::MAX),
            overlay_vars: Cell::new(None),
            copy_seen: Cell::new(0),
            tag3e_seen: Cell::new(0),
            master_completed: Cell::new(None),
            proc_calls: Cell::new(0),
            type_field,
            builtin_types: RefCell::new(builtin_types_seed.clone()),
            generators: RefCell::default(),
            value_scan: Default::default(),
            shared_transform: Cell::new(identity_matrix),
            shared_transform_end,
            transform_id,
            matrix_field_ids: std::cell::OnceCell::new(),
            savefiles: RefCell::new(SavefileStore::new(h.lhs)),
            class_saved_vars: class_saved_vars.clone(),
            config_sets: RefCell::new(HashMap::new()),
            lifecycle: Default::default(),
            class_inits: class_inits.clone(),
            class_init_overrides: layout.as_ref().map(|l| l.class_list.iter().map(|c| {
                let mut names = Vec::new();
                if let Some(words) = lists.get(c.overrides as usize) {
                    let mut pc = 0;
                    while pc < words.len() {
                        let var = words[pc] as usize; pc += 1;
                        decode_value_val(words, &mut pc);
                        if let Some(&name) = var_names.get(var) { names.push(name); }
                    }
                }
                names
            }).collect()).unwrap_or_default(),
            class_init_programs: Default::default(),
            parent_methods: Default::default(),
            constructors: Default::default(),
            created_cfg: Cell::new(Some(0)),
            typekey_sets: Cell::new(0),
            err_log: RefCell::new(Vec::new()),
        };
        let _execution = vm.exec.bind_world(&vm.world);
        vm.world.byondapi.set_vm(&vm);
        vm.rebuild_ref_counts();
        // vc: one boot report of native paths that check the game's shape (engine::report).
        {
            let rows = engine::report::audit(&vm);
            let mut report = vm.engine.report.borrow_mut();
            report.table |= boot;
            let failures = report.boot(rows);
            drop(report);
            if !failures.is_empty() {
                engine::report::fail(&failures);
            }
        }
        initialize_world_fields(
            &vm,
            &world_text_fields,
            id_of("params"),
            option_value(&args, "--params").or_else(|| option_value(&args, "-params")),
        );
        vm.lenient = lenient;
        vm.trace_queue_at(&queue_trace);
        vm.boot_progress("global_init", true, None);
        if boot && let Some(addr) = listen.as_deref().and_then(parse_listen_addr) {
            let port = match &restart.links {
                Some(links) => links.listener.clone(),
                None => match net::hosted_port::HostedPort::with_ranges(addr, option_value(&args, "-ports")) {
                    Ok(port) => port,
                    Err(error) => { eprintln!("[net] cannot bind {addr}: {error}"); return (1, "listen socket bind failed"); }
                },
            };
            vm.lifecycle.set_port(&vm, port);
        }
        initialize_globals(&vm);
        if !boot {
            // `--exec` runs a proc in a world that has loaded its map, as dd.exe's
            // `/world/New` would see it.
            construct_mapped_atoms(&vm, &mapped_instances, &mapped_areas);
        }
        if boot {
            vm.boot_progress("genesis", true, None);
            let genesis = proc_index
                .get("/world/Genesis")
                .or_else(|| proc_index.get("/world/proc/Genesis"))
                .copied();
            let wnew = proc_index.get("/world/New").copied();
            if vm.genesis_seen.get() {
                println!("BOOT /world/Genesis handled by global initializer");
            } else if let Some(g) = genesis {
                match vm.call(g, vec![], 0, WORLD) {
                    Ok(_) => println!("BOOT /world/Genesis ok"),
                    Err(e) => println!("BOOT /world/Genesis error: {e}"),
                }
            } else {
                println!("BOOT no /world/Genesis proc");
            }
            construct_mapped_atoms(&vm, &mapped_instances, &mapped_areas);
            vm.boot_progress("world_new", true, None);
            if let Some(w) = wnew {
                match vm.call(w, Vec::new(), 0, WORLD) {
                    Ok(v) => println!("BOOT /world/New ok result={} (tag 0x{:02x})", v.as_f32(), v.tag),
                    Err(e) => println!("BOOT /world/New error: {e}"),
                }
            } else {
                println!("BOOT no /world/New proc");
            }
            vm.open_port_after_load();
            println!(
                "DIAG config_entry objects created = {}, typepath keys stored = {}",
                vm.created_cfg.take().unwrap_or(0),
                vm.typekey_sets.get()
            );
            if vm.reboot_pending() && vm.shutdown_ready() {
                vm.database_store.close_all();
                restart.requested = true;
                restart.generation += 1;
                return (0, "DM world reboot requested");
            }
            if let Some(listen) = listen.as_deref() {
                // Login creates the first player mob. Use the wire-only fallback until then.
                vm.drain();
                let client_class = class_paths.iter().position(|path| path == "/client");
                let override_list = client_class
                    .and_then(|index| layout.as_ref()?.class_list.get(index))
                    .map(|class| class.overrides)
                    .filter(|&id| id != 0xFFFF);
                let default_verb_category = client_default_verb_category(
                    &strings,
                    &string_raw,
                    override_list.and_then(|id| lists.get(id as usize).map(Vec::as_slice)),
                );
                // DD derives the second login-record cipher from world.domain's
                // raw DMB bytes. 0xffff means no domain, so there is no second pass.
                let login_domain_key = layout.as_ref()
                    .filter(|l| l.world_domain != 0xffff && l.world_domain != u32::MAX)
                    .and_then(|l| string_raw.get(l.world_domain as usize))
                    .map(|domain| net::server::login_domain_key(domain))
                    .unwrap_or_default();
                let Some(mut config) = build_server_config(
                    path, &dmb_map, &args, listen, default_verb_category, login_domain_key, net_limits,
                ) else { return (1, "invalid server configuration") };
                let door_verified = door.is_some();
                let wait_for_constructor = door_verified || config.hold_loopback_constructor;
                if config.hold_loopback_constructor {
                    eprintln!("[net] holding loopback logins until client/New returns");
                }
                config.door = door;
                // DD fixes the proc id width once, when the DMB loads; the
                // handshake, 0x0011, 0x0026 and c2s verbs all follow it.
                net::appearance::set_wide_verb_ids(vm.large_ids, vm.procs.len());
                let wide_ids = net::appearance::wide_verb_ids();
                config.verb_frames = build_verb_frames(
                    &proc_infos,
                    strings.as_slice(),
                    &lists,
                    &verb_proc_ids,
                    wide_ids,
                );
                let all_proc_ids: std::collections::HashSet<usize> = (0..proc_infos.len()).collect();
                config.verb_definitions = build_verb_frames(
                    &proc_infos,
                    strings.as_slice(),
                    &lists,
                    &all_proc_ids,
                    wide_ids,
                ).into_iter().filter_map(|frame| {
                    let id = if wide_ids {
                        u32::from_le_bytes(frame.get(..4)?.try_into().ok()?)
                    } else {
                        u32::from(u16::from_le_bytes(frame.get(..2)?.try_into().ok()?))
                    };
                    Some((id, frame))
                }).collect();
                // The world-defaults tail holds the string id of the compiled
                // `/client/script`; the text itself lives in the DMB string
                // table. Stock DD sends it with a cstring + `\0\n\0` tail.
                let script_id = layout.as_ref().and_then(|l| l.client_script);
                let mut script = script_id
                    .and_then(|id| string_raw.get(id as usize))
                    .cloned()
                    .unwrap_or_default();
                if !script.is_empty() {
                    script.extend_from_slice(b"\0\n\0");
                }
                let cli_hub_override = option_value(&args, "--hub").is_some();
                if !cli_hub_override {
                    config.hub = net::wire::live_world_hub(&vm);
                }
                if option_value(&args, "--world-flags").is_none() && vm.world.dm_profile.running.get() {
                    config.world_flags |= net::messages::PROFILE_RUNNING;
                    net::messages::set_config_flag(
                        &mut config.config_body,
                        net::messages::PROFILE_RUNNING,
                        true,
                    );
                }
                config.control_freak = vm.world.control_freak;
                config.client_script = script;
                eprintln!(
                    "[net] generated login: skin={} bytes, script id={:?}, script={} bytes, verb frames={}",
                    config.skin.len(),
                    script_id,
                    config.client_script.len(),
                    config.verb_frames.len()
                );
                let addr = config.listen;
                // Run-time icons boot already put on the map join the login
                // resource list, so the snapshot can name them.
                for (id, data) in vm.icon_store.take_client_pending() {
                    let mut file = net::server::ResourceFile::new("", data);
                    file.kind = 3;
                    let ordinal = config.resources.iter().position(|r| r.id == file.id)
                        .unwrap_or_else(|| {
                            config.resources.push(file);
                            config.resources.len() - 1
                        });
                    vm.icon_store.set_client_ordinal(id, ordinal as u32);
                }
                let wire_resources: std::sync::Arc<[_]> = config.resources.clone().into();
                vm.wire_resource_ordinals = Some(net::wire::StaticResourceOrdinals::new(wire_resources.clone()));
                let snapshot = net::wire::from_vm(&vm, &wire_resources, None);
                eprintln!(
                    "[net] VM snapshot {}x{}x{} with {} appearances, {} movables, {} areas; player ({},{},{}) appid={}",
                    snapshot.width, snapshot.height, snapshot.depth,
                    snapshot.appearances.len(), snapshot.objects.len(), snapshot.area_appids.len(),
                    snapshot.player.x, snapshot.player.y, snapshot.player.z, snapshot.player.appid
                );
                let mut server = match net::server::Server::bind_round(config, restart.links.take(), vm.lifecycle.port.get().cloned()) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("[net] cannot bind {addr}: {e}");
                        return (1, "listen socket bind failed");
                    }
                };
                server.set_world(snapshot);
                // World creation and boot defaults are already represented by
                // the snapshot; only later VM work belongs to the journal.
                vm.world.enable_journal();
                // A client proc error is reported like a normal runtime error,
                // not used to tear down the server.
                vm.serve = true;
                // Logins wait for world/IsBanned; a shutdown closes the links.
                vm.hand_shutdown_to_serve_loop();
                server.set_login_gate(true);
                let serve_started = std::time::Instant::now();
                let isbanned_error_policy = explicit_isbanned_error
                    .unwrap_or_else(|| lifecycle::IsBannedErrorPolicy::default_for_listen(addr));
                let mut pending_logins = lifecycle::PendingLogins::new(isbanned_error_policy);
                eprintln!("[net] listening on {addr}");
                // Ticks run continuously while serving, as in dd.exe (`--ticks`
                // is still accepted and changes nothing). The first snapshot is
                // taken before MC initialization, when TG has only its static
                // 17x30 DMB grid; later `world.maxx/maxy/maxz` changes are
                // journaled and rebase that same wire scene in place.
                let mut commands = commands::CommandQueue::default();
                commands.enable_timing(serve_timing_enabled());
                let mut capture = profiler::Control::from_env(vm.proc_paths);
                let mut samples = serve_samples::Window::from_env();
                let mut slow_ticks = slow_tick::Recorder::from_env();
                let mut last_active = std::time::Duration::ZERO;
                let mut previous_poll = std::time::Instant::now();
                // VM and map-send time since the current tick began, for
                // `world.cpu` and `world.map_cpu`.
                let mut busy = std::time::Duration::ZERO;
                let mut map_busy = std::time::Duration::ZERO;
                let mut hover_state: HashMap<u64, HoverState> = HashMap::new();
                let mut world_arg_cache = WorldArgCache::default();
                let mut last_tick = std::time::Instant::now();
                let mut tick_gate = tick_gate::TickGate::from_env();
                let mut door_waiting = door_verified;
                let has_station_master = door_verified
                    && vm.proc_index.contains_key("/datum/controller/master/Initialize")
                    && engine::level::bridge::global(&vm, "Master").is_some();
                let test_reboots: u32 = env::var("RUSTYOND_TEST_REBOOTS").ok()
                    .and_then(|v| v.parse().ok()).unwrap_or(0);
                let test_reboot_delay = std::time::Duration::from_secs(
                    env::var("RUSTYOND_TEST_REBOOT_DELAY_SECS").ok()
                        .and_then(|v| v.parse().ok()).unwrap_or(25),
                );
                let mut master_ready_at: Option<std::time::Instant> = None;
                let mut test_reboot_triggered = false;
                let outcome = loop {
                    // A listening socket precedes station initialization by many
                    // seconds. Keep reconnecting clients on DD during that gap.
                    if door_waiting && (!has_station_master || vm.master_completed.get().is_some()) {
                        server.open_door();
                        door_waiting = false;
                    }
                    if test_reboots > restart.generation && !test_reboot_triggered && !vm.shutdown_pending()
                        && vm.master_completed.get().is_some()
                    {
                        let ready = *master_ready_at.get_or_insert_with(std::time::Instant::now);
                        if ready.elapsed() >= test_reboot_delay {
                            test_reboot_triggered = true;
                            let active = server.active_vm_clients().len();
                            eprintln!(
                                "[test-reboot] boot #{} calling /world/Reboot(0) after {:.1}s with {active} active clients",
                                restart.generation + 1, ready.elapsed().as_secs_f64()
                            );
                            if let Some(proc) = vm.world_proc("Reboot") {
                                let saved = vm.exec.suspended.replace(false);
                                if let Err(err) = vm.call_as(proc, vec![Val::num(0.0)], 0, WORLD, Val::null()) {
                                    eprintln!("[test-reboot] /world/Reboot error: {err}");
                                }
                                vm.exec.suspended.set(saved);
                            } else {
                                vm.request_reboot();
                            }
                        }
                    }
                    if let Some(capture) = &mut capture {
                        let was_active = profiler::active();
                        capture.poll(vm.now.get());
                        if !was_active && profiler::active() {
                            previous_poll = std::time::Instant::now();
                        }
                    }
                    // One VM tick per `world.tick_lag` (deciseconds), read each
                    // time because DM code may change `world.fps` at runtime.
                    let tick_interval = std::time::Duration::from_secs_f64(
                        (f64::from(vm.world.tick_lag.get()) / 10.0).max(0.001),
                    );
                    // The tick is a timer too: `sleep(-1)` must see timer
                    // lateness, not `world.tick_usage`, as its backlog gate.
                    vm.world.set_tick_deadline(last_tick + tick_interval);
                    let wait = tick_interval
                        .saturating_sub(last_tick.elapsed())
                        .min(std::time::Duration::from_millis(10));
                    if serve_timing_enabled() || profiler::active() {
                        let gap = previous_poll.elapsed();
                        if profiler::active() {
                            profiler::record("poll gap", gap);
                        }
                        if serve_timing_enabled() && gap.as_millis() >= 100 {
                            eprintln!("[serve-lag] tick={} poll_gap_us={} tick_lag={}", vm.now.get(), gap.as_micros(), vm.world.tick_lag.get());
                        }
                        previous_poll = std::time::Instant::now();
                    }
                    let network_poll = profiler::stage("network poll (includes wait)");
                    let poll_span = slow_tick::span("network_poll_and_jobs");
                    server.set_command_room(&commands);
                    let poll_result = server.poll_with_jobs(wait, Some(&vm.engine.jobs));
                    drop(poll_span);
                    drop(network_poll);
                    if let Err(e) = poll_result {
                        eprintln!("[net] fatal server error; stopping serve loop: {e}");
                        break (1, "fatal server poll error");
                    }
                    for id in server.drain_active_inputs() {
                        if let Some(since) = vm.world.client_input_ticks.borrow_mut().get_mut(&id) {
                            *since = vm.now.get();
                        }
                    }
                    for conn in server.take_failed_links().into_iter().chain(server.take_closed_connections()) {
                        hover_state.remove(&conn);
                        commands.remove_connection(conn);
                        pending_logins.forget(conn);
                    }
                    if vm.shutdown_ready() {
                        engine::report::end_of_run(&vm); // vc: engine::report
                        if vm.reboot_pending() {
                            let active = server.active_vm_clients();
                            eprintln!(
                                "[net] world reboot (boot #{} -> #{}, active_clients={})",
                                restart.generation + 1, restart.generation + 2, active.len()
                            );
                            for (_, client) in active {
                                vm.client_gone(client);
                            }
                            flush_outbound(&mut server, &vm);
                            restart.links = Some(server.recycle_links());
                            restart.requested = true;
                            restart.generation += 1;
                            vm.database_store.close_all();
                            break (0, "DM world reboot requested");
                        }
                        lifecycle::shutdown_serve(&vm, &mut server);
                        break (0, "DM world shutdown requested");
                    }
                    // DD's tick counter runs on wall time (duplicate-key
                    // resolution reads it).
                    server.set_tick((serve_started.elapsed().as_secs_f64() * 10.0
                        / f64::from(vm.world.tick_lag.get()).max(0.01)) as u64);
                    lifecycle::answer_world_topics(&vm, &mut server, &mut pending_logins);
                    let work_started = std::time::Instant::now();
                    if tick_gate.start(last_tick.elapsed() >= tick_interval) {
                        let interval = last_tick.elapsed();
                        if serve_timing_enabled() && interval > std::time::Duration::from_millis(100) {
                            eprintln!("[serve-interval] tick={} world_time={} interval_us={}", vm.now.get(), vm.world.time.get(), interval.as_micros());
                        }
                        let tick_started = std::time::Instant::now();
                        // dd.exe's tick: sleeping and spawned procs, then the
                        // queued client commands, then `world/Tick`, then map
                        // information goes out. Commands that arrive between
                        // ticks run as they come (below).
                        vm.record_tick_cpu(busy, map_busy, last_tick.elapsed());
                        last_tick = std::time::Instant::now();
                        if let Some(samples) = &mut samples {
                            samples.tick(interval, busy, &vm, &server, &commands);
                        }
                        if let Some(slow) = &mut slow_ticks {
                            slow.period(vm.now.get(), vm.world.time.get(), interval, last_active, vm.proc_paths);
                        }
                        busy = std::time::Duration::ZERO;
                        map_busy = std::time::Duration::ZERO;
                        let animation_clock_gap = f64::from(vm.world.tick_lag.get());
                        vm.advance_clock();
                        if profiler::active() {
                            profiler::set_tick(vm.now.get());
                        }
                        let _tick_work = profiler::stage("tick work");
                        commands.new_tick();
                        server.advance_tick_after_poll();
                        world_arg_cache.sync_tick(vm.now.get());
                        let vm_started = serve_timing_enabled().then(std::time::Instant::now);
                        measured_drain(&vm);
                        // DD clears its remembered animate target after due
                        // sleepers have resumed, then again after link commands.
                        clear_last_target(&vm.world);
                        // Commands read by the poll that started this tick run
                        // at DD's post-sleeper point, before world/Tick and map
                        // sync, not after the tick's VM work.
                        queue_server_commands(&vm, &mut server, &mut commands);
                        let ready = commands.take_ready();
                        run_commands(&vm, &mut server, &wire_resources, ready);
                        clear_last_target(&vm.world);
                        let world_work = profiler::stage("world tick and client Stat");
                        let vm_phase = serve_samples::Phase::Vm.enter();
                        {
                            let _timer = serve_samples::WireStage::WorldTick.time();
                            vm.world_tick();
                        }
                        // DD's per-tick client update runs the due `client/Stat`
                        // cycles, for links that are fully connected.
                        vm.set_stat_ready(server.stat_ready_clients());
                        {
                            let _timer = serve_samples::WireStage::ClientStat.time();
                            vm.run_stat_cycles();
                        }
                        drop(vm_phase);
                        drop(world_work);
                        let vm_time = vm_started.map(|started| started.elapsed());
                        {
                            let _span = slow_tick::span("census_and_memory_log");
                            if let Some(census) = &mut census { census.poll(&vm, Some(&server)); }
                            vm.log_memory("serve-tick");
                        }
                        let map_started = std::time::Instant::now();
                        let map_span = slow_tick::span("map_send");
                        // DD emits immediate DM-side client updates (winset,
                        // output, 0x0011/0x0026/0x0038 client binds) before
                        // HUD/map/view sync, and ends with an empty 0x0007 if
                        // 0x0038 ran without a map/move 0x0007.
                        server.begin_map_tick(&vm);
                        let mut map_window = true;
                        let pre_window_time = flush_immediate_outbound(&mut server, &vm, &mut map_window);
                        refresh_client_huds(&vm, &mut server, &wire_resources);
                        let housekeeping_elapsed = map_started.elapsed();
                        flush_map_mutations(&mut server, &vm, &wire_resources);
                        sync_client_views(&vm, &mut server, &wire_resources);
                        server.flush_empty_worldstates();
                        let map_elapsed = map_started.elapsed();
                        let cleanup_started = std::time::Instant::now();
                        let map_time = map_elapsed + pre_window_time + publish_outbound(&mut server, &vm, map_window);
                        drop(map_span);
                        map_busy += map_time;
                        vm.world.dm_profile.record_sendmaps([
                            map_started.elapsed().as_secs_f64(),
                            housekeeping_elapsed.as_secs_f64(),
                            map_elapsed.saturating_sub(housekeeping_elapsed).as_secs_f64(),
                            cleanup_started.elapsed().as_secs_f64(),
                        ]);
                        // TG assigns world.name during MC initialization, well
                        // after the boot snapshot above. DD broadcasts 0x72 on
                        // every assignment, so keep the scene and existing DS
                        // titles in step as well as logins that arrive later.
                        let live_name = net::wire::live_world_name(&vm);
                        if server.update_world_name(&live_name) {
                            eprintln!("[net] world.name changed: {}", net::sanitize_single_line(&live_name));
                        }
                        if !cli_hub_override {
                            server.update_world_hub(&net::wire::live_world_hub(&vm));
                        }
                        // Preserve the accumulated/saved gap from tick entry even
                        // when DM changed tick_lag during this pass.
                        vm.world.animation_clock_gap.set(animation_clock_gap);
                        if let Some(started) = vm_started && started.elapsed().as_millis() >= 100 {
                            eprintln!("[serve-stage] tick={} vm_us={}", vm.now.get(), vm_time.unwrap().as_micros());
                            eprintln!("[serve-stage] tick={} map_hud_us={}", vm.now.get(), map_time.as_micros());
                            eprintln!("[serve-stage] tick={} whole_tick_us={}", vm.now.get(), started.elapsed().as_micros());
                        }
                        drop(_tick_work);
                        let active = tick_started.elapsed();
                        last_active = active;
                        metrics::record(Stage::Tick, active);
                        if serve_timing_enabled() && active > std::time::Duration::from_millis(50) {
                            eprintln!("[serve-overrun] tick={} world_time={} active_us={} map_us={}",
                                vm.now.get(), vm.world.time.get(), active.as_micros(), map_time.as_micros());
                        }
                    }
                    // A dropped connection runs the DMB's `/client/Del` and the
                    // built-in detach, which calls `mob.Logout()` and leaves the
                    // mob's key in place for a later reconnect.
                    let gone = server.take_closed_clients();
                    if !gone.is_empty() {
                        for client in gone {
                            vm.client_gone(client);
                        }
                        measured_drain(&vm);
                        flush_map_mutations(&mut server, &vm, &wire_resources);
                        flush_outbound(&mut server, &vm);
                    }
                    // Each login gets its own `/client` and its own mob. Bind the
                    // object before running New so winset/winget output reaches
                    // the connection that asked for it.
                    // Logins whose sleeping IsBanned has returned go first.
                    let mut admitted = pending_logins.poll(&vm, &mut server);
                    for login in server.take_logins() {
                        let conn = login.connection;
                        match server.dispatch_shared(conn, "login gate", |server| {
                            lifecycle::gate_login(&vm, server, &login, &mut pending_logins)
                        }) {
                            lifecycle::Gate::Admit => admitted.push(login),
                            lifecycle::Gate::Wait => {}
                            lifecycle::Gate::Stop => {
                                measured_drain(&vm);
                                flush_outbound(&mut server, &vm);
                            }
                        }
                    }
                    // Stock DreamDaemon waits for `C2S_PRODUCED` (after resource
                    // preload) before sending the world header/skin and running
                    // `/client/New`. Park non-door logins with resources until
                    // `C2S_PRODUCED` releases them via `take_ready_logins()`.
                    let mut ready_logins = Vec::new();
                    for login in admitted {
                        if !wait_for_constructor && server.defer_login_until_preload(login.clone()) {
                            continue;
                        }
                        ready_logins.push(login);
                    }
                    ready_logins.extend(server.take_ready_logins());
                    for login in ready_logins {
                        let conn = login.connection;
                        let refused = server.dispatch_shared(conn, "login bind", |server| {
                            if !wait_for_constructor {
                                // Zero-resource worlds run `/client/New` without
                                // waiting for `C2S_PRODUCED`; send the header +
                                // skin here if `C2S_PRODUCED` has not already.
                                server.ensure_world_header(login.connection);
                            }
                            let started_client = start_client(server, &vm, &login, door_verified);
                            let new_slept = vm.exec.suspended.replace(false);
                            if let Some(client_id) = started_client {
                                if !new_slept {
                                    vm.world.clients_in_new_pre_parent.borrow_mut().remove(&client_id);
                                }
                                // DD checks the mob once New returns, however long it sleeps.
                                if new_slept {
                                    pending_logins.watch_new(&vm, &login, client_id);
                                } else if lifecycle::refuse_unbound_client(&vm, server, &login, client_id) {
                                    measured_drain(&vm);
                                    flush_outbound(server, &vm);
                                    return true;
                                }
                            }
                            if let Some(client_id) = started_client {
                                server.declare_vm_resources(&vm);
                                if !server.bind_vm_client(login.connection, client_id) {
                                    eprintln!("[net] connection={} gone before client bind", login.connection);
                                } else if !wait_for_constructor {
                                    // Deliver `/client/New` outbound (including
                                    // `0x0071`, `mob/Login`, `0x0009`/`0x0038`,
                                    // and pre-burst UI) BEFORE releasing the map burst.
                                    flush_login_outbound(server, &vm);
                                    server.refresh_client_hud(&vm, &wire_resources, login.connection, client_id);
                                    server.sync_vis_holders(&vm);
                                    sync_player_identities(&vm, server, &wire_resources);
                                    if let Some(target) = client_view_target(&vm, client_id) {
                                        server.bind_vm_mob(&vm, login.connection, target);
                                    }
                                } else {
                                    // Generate the HUD before releasing the world burst:
                                    // `set_vm_player` can send it immediately. Its ids
                                    // must continue the current world snapshot.
                                    server.refresh_client_hud(&vm, &wire_resources, login.connection, client_id);
                                    if let Some(target) = client_view_target(&vm, client_id) {
                                        server.bind_vm_mob(&vm, login.connection, target);
                                    }
                                    sync_player_identities(&vm, server, &wire_resources);
                                }
                            } else {
                                eprintln!("[net] no /client class for connection={}", login.connection);
                            }
                            false
                        });
                        if refused {
                            continue;
                        }
                        measured_drain(&vm);
                        let mut no_window = false;
                        flush_immediate_outbound(&mut server, &vm, &mut no_window);
                        flush_map_mutations(&mut server, &vm, &wire_resources);
                        flush_outbound(&mut server, &vm);
                    }
                    // A winget answer resumes the parked proc, which may queue
                    // more outbound messages before the flush below.
                    let replies = server.take_winget_replies();
                    if !replies.is_empty() {
                        server.trace_sync("replies_between_ticks", &vm);
                        for (req, value) in replies {
                            vm.resolve_winget(req, &value);
                        }
                        let mut no_window = false;
                        flush_immediate_outbound(&mut server, &vm, &mut no_window);
                        refresh_client_huds(&vm, &mut server, &wire_resources);
                        flush_map_mutations(&mut server, &vm, &wire_resources);
                        sync_client_views(&vm, &mut server, &wire_resources);
                        flush_outbound(&mut server, &vm);
                    }
                    // A verb's `in <list>` argument asks the server to expand or
                    // resolve its list while the client is still building the
                    // command. The list is DM code, so evaluate it here on the
                    // VM tick and send the answer to the connection that asked.
                    let expands = server.take_verb_expands();
                    let resolves = server.take_verb_resolves();
                    let world_args = server.take_world_args();
                    if !expands.is_empty() || !resolves.is_empty()
                        || !world_args.is_empty()
                    {
                        dispatch_verb_list_requests(&vm, expands, resolves, &mut server);
                        dispatch_world_arg_requests(&vm, world_args, &mut server, &mut world_arg_cache);
                        measured_drain(&vm);
                        let mut no_window = false;
                        flush_immediate_outbound(&mut server, &vm, &mut no_window);
                        refresh_client_huds(&vm, &mut server, &wire_resources);
                        flush_map_mutations(&mut server, &vm, &wire_resources);
                        flush_outbound(&mut server, &vm);
                    }
                    // Movement keys and verbs are commands: one regular command
                    // per client per tick, `set instant` verbs any time, each
                    // client's in the order it sent them. Commands that arrived
                    // during a tick's VM work are read by this poll and run at
                    // once; command effects go out with the next tick's map
                    // information, as in dd.exe.
                    queue_server_commands(&vm, &mut server, &mut commands);
                    let ready = commands.take_ready();
                    let ran_commands = !ready.is_empty();
                    run_commands(&vm, &mut server, &wire_resources, ready);
                    // An instant verb can replace `client.mob` between ticks.
                    // Refresh before the next network poll so its `0x0009` and
                    // appearance requests name the new appid, not the one the
                    // last tick cached.
                    if ran_commands {
                        sync_client_views(&vm, &mut server, &wire_resources);
                        // Native image animation sends immediately; atom animations
                        // stay queued for the next map pass.
                        server.flush_between_tick_image_animations(&vm);
                    }
                    let mouse = server.take_mouse();
                    if !mouse.is_empty() {
                        dispatch_mouse(&vm, mouse, &mut server, &mut hover_state);
                        measured_drain(&vm);
                        let mut no_window = false;
                        flush_immediate_outbound(&mut server, &vm, &mut no_window);
                        refresh_client_huds(&vm, &mut server, &wire_resources);
                        flush_map_mutations(&mut server, &vm, &wire_resources);
                        if server.needs_margin_sync(&vm) {
                            sync_client_views(&vm, &mut server, &wire_resources);
                        }
                        flush_outbound(&mut server, &vm);
                    }
                    let mouse_ext = server.take_mouse_ext();
                    if !mouse_ext.is_empty() {
                        dispatch_mouse_ext(&vm, mouse_ext, &mut server);
                        measured_drain(&vm);
                        let mut no_window = false;
                        flush_immediate_outbound(&mut server, &vm, &mut no_window);
                        refresh_client_huds(&vm, &mut server, &wire_resources);
                        flush_map_mutations(&mut server, &vm, &wire_resources);
                        if server.needs_margin_sync(&vm) {
                            sync_client_views(&vm, &mut server, &wire_resources);
                        }
                        flush_outbound(&mut server, &vm);
                    }
                    let topics = server.take_topics();
                    if !topics.is_empty() {
                        dispatch_topics(&vm, topics, &mut server);
                        measured_drain(&vm);
                        let mut no_window = false;
                        flush_immediate_outbound(&mut server, &vm, &mut no_window);
                        refresh_client_huds(&vm, &mut server, &wire_resources);
                        flush_map_mutations(&mut server, &vm, &wire_resources);
                        sync_client_views(&vm, &mut server, &wire_resources);
                        flush_outbound(&mut server, &vm);
                    }
                    // A tab select runs Stat for the new panel when it arrives.
                    if server.has_stat_tabs() {
                        dispatch_stat_tabs(&mut server, &vm);
                        flush_outbound(&mut server, &vm);
                    }
                    vm.value_scan_in_spare_time(tick_interval.saturating_sub(last_tick.elapsed()));
                    busy += work_started.elapsed();
                };
                if let Some(capture) = capture {
                    capture.shutdown();
                }
                input_trace::shutdown();
                vm.dump_proc_profile();
                return outcome;
            }
            if serve_ticks > 0 || mc_deadline.is_some() {
                vm.serve = true;
                if let Some(limit) = mc_deadline {
                    while vm.master_completed.get().is_none() && vm.now.get() < limit {
                        headless_tick(&vm, &mut tick_report);
                        if vm.reboot_pending() && vm.shutdown_ready() {
                            vm.database_store.close_all();
                            restart.requested = true;
                            restart.generation += 1;
                            return (0, "DM world reboot requested");
                        }
                        if let Some(census) = &mut census { census.poll(&vm, None); }
                        vm.log_memory("boot-tick");
                    }
                    if let Some(tick) = vm.master_completed.get() {
                        vm.boot_progress("master_ready", true, None);
                        println!("MC initialized at tick {tick}, wall_seconds={:.3}", started.elapsed().as_secs_f64());
                        vm.dump_proc_profile();
                    } else {
                        println!("MC initialization timeout at tick {}, wall_seconds={:.3}",
                            vm.now.get(), started.elapsed().as_secs_f64());
                    }
                }
                if mc_deadline.is_none() || vm.master_completed.get().is_some() {
                    for _ in 0..serve_ticks {
                        headless_tick(&vm, &mut tick_report);
                        if vm.reboot_pending() && vm.shutdown_ready() {
                            vm.database_store.close_all();
                            restart.requested = true;
                            restart.generation += 1;
                            return (0, "DM world reboot requested");
                        }
                        // A builder world's shutdown() ends its world, not the process.
                        if engine::handover::is_builder() && vm.shutdown_pending() && vm.shutdown_ready() {
                            break;
                        }
                        if let Some(census) = &mut census { census.poll(&vm, None); }
                    }
                }
                let round_result = headless_round.map(|timeout| {
                    if vm.master_completed.get().is_none() {
                        return Err(String::from("Master did not complete"));
                    }
                    vm.headless_round(timeout, round_sim.unwrap_or(0))
                });
                vm.print_error_sites();
                vm.dump_proc_profile();
                if std::env::var("DM_DEBUG_SUB").is_ok() {
                    let dep_id = vm.strings.iter().position(|s| s == "dependencies").map(|i| i as u32);
                    let dependents_id = vm.strings.iter().position(|s| s == "dependents").map(|i| i as u32);
                    let mut out = String::new();
                    let heap = vm.heap();
                    heap.for_each(&mut |object, class| {
                        let path = vm.class_paths.get(class as usize).cloned().unwrap_or_default();
                        if !path.starts_with("/datum/controller/subsystem/") {
                            return;
                        }
                        let linked = |field: Option<u32>| field.and_then(|id| heap.own(object, id))
                            .filter(|v| v.tag == 0x28)
                            .map(|v| vm.lists().with_positions(v.data, <[Val]>::to_vec))
                            .unwrap_or_default();
                        let deps: Vec<String> = linked(dep_id).iter()
                            .map(|v| vm.class_paths.get(v.data as usize).cloned().unwrap_or_default())
                            .collect();
                        let items2 = linked(dependents_id);
                        let mut depnts: Vec<String> = items2
                            .iter()
                            .map(|v| {
                                if v.tag == 0x29 {
                                    heap.class_of(v.data).and_then(|c| vm.class_paths.get(c as usize)).cloned().unwrap_or_default()
                                } else {
                                    format!("tag0x{:x}", v.tag)
                                }
                            })
                            .collect();
                        depnts.sort();
                        out.push_str(&format!("EDGE\t{}\tDEPS\t{}\tDEPENDENTS\t{}\n", path, deps.join(","), depnts.join(",")));
                    });
                    let _ = std::fs::write("edge_dump.txt", out);
                }
                let errs = vm.err_log.borrow();
                vm.print_boot_audit();
                engine::report::end_of_run(&vm); // vc: engine::report
                println!("SERVE: {} errors captured over {} ticks", errs.len(), vm.now.get());
                let mut seen = std::collections::HashSet::new();
                let mut shown = 0;
                for e in errs.iter() {
                    if seen.insert(e.clone()) {
                        println!("SERVE-ERR: {e}");
                        shown += 1;
                        if shown >= 80 {
                            println!("SERVE-ERR: ... (truncated)");
                            break;
                        }
                    }
                }
                if let Some(Err(error)) = round_result {
                    eprintln!("ROUND error: {error}");
                    drop(tick_report.take());
                    exit_world(1, "round driver failed");
                }
            }
        } else {
            let argv: Vec<Val> = arg_floats.iter().map(|&v| Val::num(v)).collect();
            match vm.call(exec_idx, argv, 0, Val::null()) {
                Ok(v) => {
                    if args.iter().any(|arg| arg == "--exec-list") && v.tag == 0x28 {
                        let lists = vm.lists();
                        for key in lists.items(v.data) {
                            let value = lists.get(v.data, key).unwrap_or(Val::null());
                            println!("EXEC-LIST {}", serde_json::json!({
                                "key":vm.render_val(&key), "key_tag":key.tag,
                                "value":vm.render_val(&value), "value_tag":value.tag,
                            }));
                        }
                    }
                    if v.tag == 0x06 {
                        println!("EXEC ok result=\"{}\" (string)", strip_text_markers(&vm.render_val(&v)));
                    } else {
                        println!("EXEC ok result={} (tag 0x{:02x})", v.as_f32(), v.tag);
                    }
                }
                Err(e) => println!("EXEC error: {e}"),
            }
        }
        vm.drain();
        if vm.shutdown_pending() && !vm.serving_clients() {
            while !vm.shutdown_ready() {
                let tick = std::time::Duration::from_secs_f64(
                    (f64::from(vm.world.tick_lag.get()) / 10.0).clamp(0.001, 1.0),
                );
                std::thread::sleep(tick);
                vm.advance_tick();
                vm.drain();
            }
            if vm.reboot_pending() {
                vm.database_store.close_all();
                restart.requested = true;
                restart.generation += 1;
                return (0, "DM world reboot requested");
            }
            vm.finish_headless_shutdown();
        }
    }

    if !exec_seq.is_empty() {
        crash_record::set_tick(0);
        let vm = Vm {
            engine: engine::Engine::new(workers), // vc: bridge
            regex_store: RegexStore::new(strings.as_slice()),
            database_store: Default::default(),
            icon_store: IconStore {
                archive: std::path::Path::new(path).with_extension("rsc"),
                dmb: &data, large: h.large, resources: Default::default(), dynamic: Default::default(), resource_meta: Default::default(), icons: Default::default(), decoded: Default::default(), appearance: Default::default(),
            },
            icon_field: id_of("icon"),
            type_descendants: Default::default(),
            name_id,
            boot_progress: None,
            boot_audit: None,
            var_names: &var_names,
            world: world.clone(),
            large_ids: h.large,
            instance_prototypes: layout.as_ref().map(|l| l.inst_list.iter()
                .zip(&l.instance_initializers).map(|(&(tag, data), &init)| (Val { tag, data }, init)).collect()).unwrap_or_default(),
            mob_classes,
            mob_vision: mob_vision_rc.clone(),
            lists: &lists,
            procs: &proc_infos,
            argprocs: &argprocs,
            proc_refs: RefCell::new(Vec::new()),
            genesis_seen: Cell::new(false),
            plain_class_fields: Default::default(),
            density_id,
            opacity_id,
            view_size,
            class_flags_rc: class_flags_rc.clone(),
            strings: strings.as_slice(),
            string_raw: &string_raw,
            class_paths: &class_paths,
            class_obj_names: &class_obj_names,
            proc_class: &proc_class,
            proc_suffix: &proc_suffix,
            proc_index: &proc_index,
            method_index: std::cell::OnceCell::new(),
            movement_hooks: RefCell::default(),
            previous_proc: &previous_proc,
            type_order: &type_order,
            proc_paths: &proc_paths,
            native_sample_proc: profiler::native_sample_proc(&proc_paths),
            dmb_defaults: dmb_defaults_rc.clone(),
            pending: RefCell::new(runtime::TaskQueue::default()),
            wire_field_ids: RefCell::new(HashMap::new()),
            wire_resource_ordinals: None,
            predecode: Default::default(),
            wire_appearance_fields: Default::default(),
            wire_defaults: RefCell::default(),
            outbound: RefCell::new(Vec::new()),
            stat: Default::default(),
            verb_list_owners: RefCell::new(HashMap::new()),
            client_images: RefCell::new(Default::default()),
            winget_next: Cell::new(0),
            client_field: id_of("client"),
            mob_ids: mob_ids.clone(),
            vm_clients: RefCell::new(Vec::new()),
            now: world.tick_number.clone(),
            rng: RefCell::new(MtRand::new(5489)),
            static_string_ids: std::cell::OnceCell::new(),
            string_cache: Default::default(),
            class_index: Default::default(),
            base_dir: base_dir.clone(),
            exec: Rc::new(runtime::exec_ctx::ExecCtx::new()),
            debug: DebugFlags::from_env(),
            round_profile: runtime::round_profile::RoundProfile::from_env(&proc_paths),
            signal_dispatch: runtime::signal_dispatch::SignalDispatch::from_env(&proc_paths, &proc_infos, &lists, &strings),
            signal_registration: runtime::signal_dispatch::SignalRegistration::from_env(&proc_paths, &proc_infos, &lists, &strings),
            lenient: false,
            serve: false,
            gv_newop_seen: Cell::new(0),
            sleep_seen: Cell::new(0),
            crash_seen: Cell::new(0),
            error_sites: RefCell::new(Default::default()),
            error_sites_enabled: args.iter().any(|a| a == "--error-sites"),
            appearances: RefCell::new(Default::default()),
            appearance_var: Cell::new(u32::MAX),
            overlay_vars: Cell::new(None),
            copy_seen: Cell::new(0),
            tag3e_seen: Cell::new(0),
            master_completed: Cell::new(None),
            proc_calls: Cell::new(0),
            type_field,
            builtin_types: RefCell::new(builtin_types_seed.clone()),
            generators: RefCell::default(),
            value_scan: Default::default(),
            shared_transform: Cell::new(identity_matrix),
            shared_transform_end,
            transform_id,
            matrix_field_ids: std::cell::OnceCell::new(),
            savefiles: RefCell::new(SavefileStore::new(h.lhs)),
            class_saved_vars: class_saved_vars.clone(),
            config_sets: RefCell::new(HashMap::new()),
            lifecycle: Default::default(),
            class_inits: class_inits.clone(),
            class_init_overrides: layout.as_ref().map(|l| l.class_list.iter().map(|c| {
                let mut names = Vec::new();
                if let Some(words) = lists.get(c.overrides as usize) {
                    let mut pc = 0;
                    while pc < words.len() {
                        let var = words[pc] as usize; pc += 1;
                        decode_value_val(words, &mut pc);
                        if let Some(&name) = var_names.get(var) { names.push(name); }
                    }
                }
                names
            }).collect()).unwrap_or_default(),
            class_init_programs: Default::default(),
            parent_methods: Default::default(),
            constructors: Default::default(),
            created_cfg: Cell::new(Some(0)),
            typekey_sets: Cell::new(0),
            err_log: RefCell::new(Vec::new()),
        };
        let _execution = vm.exec.bind_world(&vm.world);
        vm.world.byondapi.set_vm(&vm);
        vm.rebuild_ref_counts();
        initialize_world_fields(
            &vm,
            &world_text_fields,
            id_of("params"),
            option_value(&args, "--params").or_else(|| option_value(&args, "-params")),
        );
        if exec_idx == usize::MAX && !boot {
            initialize_globals(&vm);
            construct_mapped_atoms(&vm, &mapped_instances, &mapped_areas);
        }
        let until = option_value(&args, "--exec-seq-until");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut sequence = exec_seq.iter().copied();
        let mut next = sequence.next();
        let mut polls = 0;
        while let Some(idx) = next {
            let complete = match vm.call(idx, Vec::new(), 0, Val::null()) {
                Ok(v) => {
                    let text = if v.tag == 0x06 { vm.string_of(v.data) } else { v.as_f32().to_string() };
                    println!("SEQ proc[{idx}] -> {text} (tag 0x{:02x})", v.tag);
                    until.is_none_or(|prefix| text.starts_with(prefix))
                }
                Err(e) => {
                    println!("SEQ proc[{idx}] error: {e}");
                    break;
                }
            };
            vm.drain();
            // One tick of wall time for library threads (Byondapi awaits).
            runtime::byondapi::wait_for_await_progress(
                &vm.world,
                std::time::Duration::from_secs_f64(
                    (f64::from(vm.world.tick_lag.get()) / 10.0).max(0.001),
                ),
            );
            // vc: and for world.Export workers, so a parked export can finish.
            vm.wait_for_export_progress(std::time::Duration::from_secs_f64(
                (f64::from(vm.world.tick_lag.get()) / 10.0).max(0.001),
            ));
            vm.advance_tick();
            vm.drain();
            // Same cleanup point as the serve loop: due sleepers have resumed.
            clear_last_target(&vm.world);
            vm.world_tick();
            next = sequence.next();
            if next.is_none() && !complete {
                if polls >= 1000 || std::time::Instant::now() >= deadline {
                    eprintln!("EXEC sequence did not reach its completion prefix");
                    drop(tick_report.take());
                    exit_world(1, "execution sequence timed out");
                }
                polls += 1;
                next = Some(idx);
            }
        }
    }
    (0, "world execution completed")
}





















#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind3_coords_converts_avatar_z_and_rejects_nullspace() {
        // outermost_turf() returns zero-based wire z; the VM grid is one-based.
        // A null/non-turf avatar is `None`, which must leave kind-3 refs null.
        assert_eq!(kind3_coords(13, 24, Some(0)), Some((14, 25, 1)));
        assert_eq!(kind3_coords(13, 24, Some(1)), Some((14, 25, 2)));
        assert_eq!(kind3_coords(13, 24, Some(2)), Some((14, 25, 3)));
        assert_eq!(kind3_coords(13, 24, None), None);
    }

    #[test]
    fn kind_three_verb_src_unpacks_packed_turf_coordinates() {
        // MouseParams::TurfCid packs zero-based x in the low word and y in the
        // high word; the old resolver passed (0, 0) for every turf src.
        assert_eq!(unpack_turf_ref(0x000e_0011), (17, 14));
        assert_eq!(unpack_turf_ref(0), (0, 0));
        assert_eq!(unpack_turf_ref(0xffff_ffff), (0xffff, 0xffff));
    }

    #[test]
    fn verb_list_obj_ref_comes_from_client_table() {
        use net::ids::Table;
        let mut refs = net::wire::WireRefMap::new();
        refs.insert((Table::Obj, 0x7ead), 210168);
        refs.insert((Table::Mob, 0x4c), 1638753);
        assert_eq!(held_ref_for(Table::Obj, 210168, &refs), Some(0x7ead));
        assert_eq!(held_ref_for(Table::Mob, 1638753, &refs), Some(0x4c));
        assert_eq!(held_ref_for(Table::Obj, 1638753, &refs), None);
    }

    #[test]
    fn finding4_world_arg_requires_vm_client_in_world_verb_and_caches_per_tick() {
        runtime::with_world_arg_test_vm(|vm, world_mob_verb, local_mob_verb| {
            let obj_class = vm.class_paths.iter().position(|p| p == "/obj/probe").unwrap() as u32;
            let mob_class = vm.class_paths.iter().position(|p| p == "/mob").unwrap() as u32;
            let client_class = vm.class_paths.iter().position(|p| p == "/client").unwrap() as u32;
            let name_field = vm.strings.iter().position(|s| s == "name").unwrap() as u32;
            let verbs_field = vm.strings.iter().position(|s| s == "verbs").unwrap() as u32;

            // Populate 200 objs + 20 mobs = 220 world atoms.
            for i in 0..200 {
                let s = vm.alloc_string(format!("Box {i}"));
                vm.heap().alloc(obj_class, &[(name_field, Val { tag: 0x06, data: s })]);
            }
            for i in 0..20 {
                let s = vm.alloc_string(format!("Crew {i}"));
                vm.heap().alloc(mob_class, &[(name_field, Val { tag: 0x06, data: s })]);
            }

            let make_client_with_verb = |verb_proc: usize| -> u32 {
                let list_id = vm.lists().create(vec![Val { tag: 0x26, data: verb_proc as u32 }], false);
                vm.heap().alloc(client_class, &[(verbs_field, Val { tag: 0x28, data: list_id })])
            };
            let player_client = make_client_with_verb(local_mob_verb);
            let admin1_client = make_client_with_verb(world_mob_verb);
            let admin2_client = make_client_with_verb(world_mob_verb);

            let config = net::server::ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                ..Default::default()
            };
            let mut server = net::server::Server::bind(config).unwrap();
            let conn_unbound = server.test_add_active_link(None);
            let conn_player = server.test_add_active_link(Some(player_client));
            let conn_admin1 = server.test_add_active_link(Some(admin1_client));
            let conn_admin2 = server.test_add_active_link(Some(admin2_client));

            let mut cache = WorldArgCache::default();
            let req = |connection: u64, type_mask: u32, text: &str, resolving| net::server::WorldArgInvocation {
                resolving,
                connection,
                type_mask,
                text: text.to_owned(),
            };

            // 1. Unbound link (no VM client) is refused with zero world scans.
            dispatch_world_arg_requests(
                vm,
                (0..5).map(|_| req(conn_unbound, 0x01, "Crew", false)).collect(),
                &mut server,
                &mut cache,
            );
            assert_eq!(cache.index_builds, 0);
            assert_eq!(cache.name_renders, 0);
            assert_eq!(server.test_client_out_len(conn_unbound), Some(0));
            assert_eq!(server.test_client_drops(conn_unbound).unwrap().world_arg_dropped, 5);

            // 2. Client with only an `in view()` verb (no `in world` verb) is refused.
            dispatch_world_arg_requests(
                vm,
                (0..5).map(|_| req(conn_player, 0x01, "Crew", false)).collect(),
                &mut server,
                &mut cache,
            );
            assert_eq!(cache.index_builds, 0);
            assert_eq!(cache.name_renders, 0);
            assert_eq!(server.test_client_out_len(conn_player), Some(0));
            assert_eq!(server.test_client_drops(conn_player).unwrap().world_arg_dropped, 5);

            // 3. Admin with `mob in world` cannot widen mask to `obj` (0x02) or all (0).
            dispatch_world_arg_requests(
                vm,
                vec![req(conn_admin1, 0x02, "Box", false)],
                &mut server,
                &mut cache,
            );
            assert_eq!(cache.index_builds, 0);
            assert_eq!(server.test_client_out_len(conn_admin1), Some(0));
            assert_eq!(server.test_client_drops(conn_admin1).unwrap().world_arg_dropped, 1);

            // 4. Next tick: an authorized request is answered,
            //    index built once, only the 20 matching mob names rendered (not the 200 objs).
            vm.advance_clock();
            dispatch_world_arg_requests(
                vm,
                vec![req(conn_admin1, 0x01, "Crew", false)],
                &mut server,
                &mut cache,
            );
            assert_eq!(cache.index_builds, 1);
            assert_eq!(cache.name_renders, 20);
            assert!(server.test_client_out_len(conn_admin1).unwrap() > 0);
            assert_eq!(server.test_client_drops(conn_admin1).unwrap().world_arg_dropped, 1);

            // 5. Same tick: admin2 resolves a mob name using the shared per-tick index with
            //    zero extra index builds and zero extra name renders.
            dispatch_world_arg_requests(
                vm,
                vec![req(conn_admin2, 0x01, "Crew 5", true)],
                &mut server,
                &mut cache,
            );
            assert_eq!(cache.index_builds, 1);
            assert_eq!(cache.name_renders, 20);
            assert!(server.test_client_out_len(conn_admin2).unwrap() > 0);
            assert_eq!(server.test_client_drops(conn_admin2).unwrap().world_arg_dropped, 0);

            // 6. Advancing the tick resets per-client budget and rebuilds index once on demand.
            vm.advance_clock();
            dispatch_world_arg_requests(
                vm,
                vec![req(conn_admin1, 0x01, "Crew 0", false)],
                &mut server,
                &mut cache,
            );
            assert_eq!(cache.index_builds, 2);

            // Default obj verbs belong to a mob carrying the object. Its
            // position in inventory cannot change its world argument.
            let mob = Val::object(vm.heap().alloc(mob_class, &[]));
            vm.set_field_by_name(Val::object(player_client), "mob", mob);
            let frame = vm.standalone_frame(mob, 0);
            for _ in 0..256 {
                let item = vm.heap().alloc(obj_class, &[]);
                runtime::set_loc(&frame, item, mob);
            }
            let item_proc = vm.proc_paths.iter().position(|p| p == "/obj/probe/verb/locate_mob").unwrap();
            let list = vm.lists().create(vec![Val { tag: 0x26, data: item_proc as u32 }], false);
            let carried = vm.heap().alloc(obj_class, &[(verbs_field, Val { tag: 0x28, data: list })]);
            runtime::set_loc(&frame, carried, mob);
            assert!(client_has_world_arg_verb(vm, &server, conn_player, player_client, 1));
            runtime::set_loc(&frame, carried, Val::null());
            assert!(!client_has_world_arg_verb(vm, &server, conn_player, player_client, 1));
            cache.sync_tick(vm.now.get() + 1);
            assert!(cache.entries.is_none());
        });
    }
}
