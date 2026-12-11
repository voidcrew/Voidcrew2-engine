//! An opt-in timeline of what one desktop link was offered. Only fixed labels and
//! numeric measurements reach disk. In particular, a control or Topic type
//! supplied by DM or the client is never interpolated into the log verbatim.
use super::*;
use crate::net::bytes::Reader;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) fn directory() -> io::Result<Option<PathBuf>> {
    let Some(path) = std::env::var_os("RUSTYOND_LINK_TRACE").filter(|p| !p.is_empty()) else {
        return Ok(None);
    };
    std::fs::create_dir_all(&path)?;
    Ok(Some(PathBuf::from(path)))
}

fn unix_us() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_micros()
}

// Use the game's fixed skin vocabulary. Dynamic control IDs may contain
// account names, refs or arbitrary text, including in a qualified name.
fn control(name: &[u8]) -> &'static str {
    const PUBLIC: &str = "mainwindow mainwindow.split mainwindow.asset_cache_browser
        asset_cache_browser mapwindow mapwindow.map mapwindow.status_bar map lobby_browser
        mapwindow.lobby_browser browseroutput output_browser output_browser.browseroutput
        statbrowser statwindow statwindow.statbrowser tgui_say tgui_say.browser
        info_and_buttons infowindow infobuttons infobuttons.changelog output output_legacy
        input inputwindow inputwindow.input tooltip commandbar_spy browser preferences_window
        preferences_browser character_preview_map popupwindow default.Shift default.ShiftUp
        Shift ShiftUp help-menu";
    if name.is_empty() {
        return "default";
    }
    if name.starts_with(b"tgui-window-") {
        return "tgui-window";
    }
    PUBLIC.split_ascii_whitespace().find(|s| s.as_bytes() == name).unwrap_or("other")
}

pub(super) fn controls(names: &[u8]) -> String {
    names.split(|&b| b == b';').map(control).collect::<Vec<_>>().join(";")
}

fn topic_type(href: &str) -> &'static str {
    let fields = href.trim_start_matches('?').split([';', '&']);
    if fields.clone().any(|s| s.starts_with("asset_cache_confirm_arrival=")) {
        return "asset_cache_confirm_arrival";
    }
    if !fields.clone().any(|s| s == "tgui=1") {
        return "other";
    }
    let kind = fields.filter_map(|s| s.strip_prefix("type=")).next();
    [
        ("ready", "ready"), ("visible", "visible"), ("ping/reply", "ping_reply"),
        ("ping%2Freply", "ping_reply"), ("ping%2freply", "ping_reply"),
        ("suspend", "suspend"), ("close", "close"), ("log", "log"),
    ].into_iter().find_map(|(field, label)| (Some(field) == kind).then_some(label)).unwrap_or("other")
}

/// What the client of a traced link holds of the appearances it was sent, as far as the
/// engine can know: the body last sent under each id (as a hash), less what the client
/// reported dropped (`0x0073`). The link's own `sent_appids` is not consulted, so a
/// disagreement between the two shows.
#[derive(Default)]
struct ClientLooks {
    sent: HashMap<u32, u64>,
    dropped: HashSet<u32>,
}

/// Totals for one naming of map cells to the client.
#[derive(Default)]
pub(super) struct NamedLooks {
    cells: usize,
    members: usize,
    faults: usize,
    // With `RUSTYOND_LINK_TRACE_LOOKS`: each cell and the turf appearance named for it.
    named: String,
}

fn body_hash(body: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    body.hash(&mut hasher);
    hasher.finish()
}

/// FNV-1a of an icon state name. The trace prints numbers only; a reader who knows the
/// candidate names can hash them the same way.
fn state_hash(state: &str) -> u32 {
    state.bytes().fold(0x811c_9dc5u32, |hash, byte| (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193))
}

pub(super) struct LinkTrace {
    file: Option<File>,
    // Constructor-time skin commands can be released ahead of other UI.
    // The send order within each frame type is always FIFO.
    held: HashMap<u16, VecDeque<String>>,
    plane_masters: HashSet<u32>,
    last_queued_end: u64,
    client: ClientLooks,
    // `RUSTYOND_LINK_TRACE_LOOKS`: also print every appearance sent and every cell named.
    looks_detail: bool,
}

impl LinkTrace {
    pub(super) fn open(dir: &Path, connection: u64) -> io::Result<Self> {
        let name = format!("link-{}-{}-{connection}.log", unix_us(), std::process::id());
        let file = OpenOptions::new().write(true).create_new(true).open(dir.join(name))?;
        let mut trace = Self { file: Some(file), held: HashMap::new(), plane_masters: HashSet::new(), last_queued_end: 0,
            client: ClientLooks::default(),
            looks_detail: std::env::var_os("RUSTYOND_LINK_TRACE_LOOKS").is_some_and(|v| !v.is_empty()) };
        trace.line("open", "");
        Ok(trace)
    }

    pub(super) fn line(&mut self, stage: &'static str, detail: &str) {
        if let Some(file) = &mut self.file
            && let Err(error) = writeln!(file, "{} {stage} {detail}", unix_us()) {
            eprintln!("[link-trace] write failed: {error}");
            self.file = None;
        }
    }

    pub(super) fn reset_world(&mut self) {
        self.line("world_reboot", "");
        self.held.clear();
        self.plane_masters.clear();
        self.client = ClientLooks::default();
    }

    /// A `0x0073`: the client dropped `ids`. `lacking` counts those not sent again yet.
    pub(super) fn appearances_dropped(&mut self, ids: &[u8]) {
        if self.file.is_none() { return; }
        for id in ids.chunks_exact(4).filter_map(le32) {
            self.client.sent.remove(&id);
            self.client.dropped.insert(id);
        }
        self.line("appearance_dropped", &format!("ids={} lacking={}", ids.len() / 4, self.client.dropped.len()));
        if self.looks_detail { self.id_list("appearance_dropped_ids", ids); }
    }

    fn id_list(&mut self, stage: &'static str, ids: &[u8]) {
        let list = ids.chunks_exact(4).filter_map(le32).map(|id| id.to_string()).collect::<Vec<_>>().join(",");
        self.line(stage, &format!("ids={list}"));
    }

    /// A `0x000c`/`0x0023`: the client asked for these appearance bodies.
    pub(super) fn appearances_requested(&mut self, ids: &[u8]) {
        if self.file.is_none() { return; }
        self.line("appearance_request", &format!("ids={}", ids.len() / 4));
        if self.looks_detail { self.id_list("appearance_request_ids", ids); }
    }

    /// Why the client cannot draw appearance `id` as the engine now has it, if it cannot.
    fn fault(&self, looks: &Looks, id: u32) -> Option<&'static str> {
        if self.client.dropped.contains(&id) { return Some("dropped"); }
        // Without a body there is nothing the engine could have sent.
        let body = looks.get(&id)?;
        match self.client.sent.get(&id) {
            None => Some("unsent"),
            Some(sent) if *sent != body_hash(body) => Some("outdated"),
            Some(_) => None,
        }
    }

    /// A map cell was just named to the client. Count its turf appearance and each overlay
    /// or underlay of it, and report those the client cannot draw as the engine has them:
    /// dropped by the client and not sent again, never sent, or sent with another body.
    pub(super) fn named_cell(&mut self, looks: &Looks, cell: &str, turf: u32, sum: &mut NamedLooks) {
        if self.file.is_none() { return; }
        sum.cells += 1;
        if self.looks_detail {
            if !sum.named.is_empty() { sum.named.push(' '); }
            sum.named.push_str(&format!("{cell}:{turf}"));
        }
        if turf == 0xffff { return; }
        if let Some(why) = self.fault(looks, turf) {
            sum.faults += 1;
            self.line("look_fault", &format!("cell={cell} turf_appearance={turf} why={why}"));
        }
        let Some(body) = looks.get(&turf) else { return };
        for member in crate::net::appearance::referenced_appids(body) {
            sum.members += 1;
            if let Some(why) = self.fault(looks, member) {
                sum.faults += 1;
                self.line("look_fault", &format!("cell={cell} turf_appearance={turf} member={member} why={why}"));
            }
        }
    }

    /// The totals of one naming; `always` is false for a single changed cell, which is
    /// only worth a line when something is wrong with it.
    pub(super) fn named(&mut self, sum: &NamedLooks, always: bool) {
        if always || sum.faults != 0 || self.looks_detail {
            self.line("looks_named", &format!("cells={} members={} faults={}{}{}", sum.cells, sum.members, sum.faults,
                if sum.named.is_empty() { "" } else { " named=" }, sum.named));
        }
    }

    /// With `RUSTYOND_LINK_TRACE_LOOKS`: the drawing fields and members of a sent appearance.
    fn look_sent(&mut self, id: u32, body: &[u8]) {
        use crate::net::appearance::{referenced_appids, wide_verb_ids, AppearanceRecord};
        let wide = wide_verb_ids();
        let Some(head) = AppearanceRecord::decode_head(body, wide) else {
            self.line("look", &format!("id={id} bytes={} unread=1", body.len()));
            return;
        };
        let vars = AppearanceRecord::decode(body, wide).map(|record| (record.vars.pixel, record.vars.plane));
        let vars_read = u8::from(vars.is_some());
        let (pixel, plane) = vars.unwrap_or(([0; 4], 0));
        let members = referenced_appids(body).iter().map(u32::to_string).collect::<Vec<_>>().join(",");
        self.line("look", &format!(
            "id={id} bytes={} icon={} state={} dir={} layer={} vars={vars_read} plane={plane} pixel={},{} members={members}",
            body.len(), head.icon, state_hash(&head.icon_state), head.dir, head.layer, pixel[0], pixel[1]));
    }

    pub(super) fn topic(&mut self, href: &str, early: bool) {
        self.line(if early { "topic_before_admission" } else { "topic" }, topic_type(href));
    }

    fn describe(&mut self, typ: u16, body: &[u8], resource_size: Option<usize>) -> Option<String> {
        let mut r = Reader::new(body);
        let bytes = body.len();
        Some(match typ {
            S2C_SKIN_TEXT => format!("skin_text bytes={}", r.cstr()?.len()),
            S2C_SKIN_RES => format!("skin_resource bytes={bytes}"),
            S2C_BROWSE => {
                let size = r.cstr()?.len();
                let name = r.cstr()?.split(|b| matches!(b, b'&' | b';'))
                    .find_map(|opt| opt.strip_prefix(b"window=")).unwrap_or_default();
                let event = if r.u8()? == 0 { "browser_document" } else { "browser_close" };
                format!("{event} control={} bytes={size}", control(name))
            }
            S2C_OUTPUT => {
                let size = r.cstr()?.len();
                let name = r.cstr()?.split(|&b| b == b':').next()?;
                format!("output control={} bytes={size}", control(name))
            }
            // A named cache notice has no browser control on the wire. Its
            // advertised asset size comes from the resource manifest.
            S2C_BROWSE_RSC => format!("resource_notice control=cache bytes={}", resource_size?),
            S2C_RESOURCE => {
                if body.get(8..12) != Some(&[0; 4]) || body.get(16) != Some(&1) { return None; }
                format!("resource_offer control=cache bytes={}", le32(body.get(17..)?)?)
            }
            S2C_WINSET => format!("winset control={}", controls(r.cstr()?)),
            S2C_WINGET => {
                let names = controls(r.cstr()?);
                r.cstr()?;
                format!("winget control={names} request={}", r.u32le()?)
            }
            S2C_MAPGRID | S2C_MAPGRID_DELTA => {
                let event = if typ == S2C_MAPGRID { "turf_grid" } else { "turf_delta" };
                format!("{event} origin={},{},{} bytes={bytes}", r.u16le()?, r.u16le()?, r.u16le()?)
            }
            // Map bounds and view: world, window (or cache), view, inner view, margins.
            0x003e => {
                let mut w = [0u16; 12];
                for word in &mut w { *word = r.u16le()?; }
                format!("bounds world={}x{} window={}x{} view={}x{} inner={}x{} margin={},{},{},{}",
                    w[0], w[1], w[2], w[3], w[4], w[5], w[6], w[7], w[8], w[9], w[10], w[11])
            }
            S2C_TURFGRID => format!("area_grid bytes={bytes}"),
            S2C_CELL_REFRESH => format!("cell_refresh bytes={bytes}"),
            S2C_INVIEW => format!("inview bytes={bytes}"),
            S2C_SELFREF => format!("self_ref bytes={bytes}"),
            S2C_CLIENTBIND => format!("client_bind bytes={bytes}"),
            S2C_WORLDSTATE => {
                let flags = r.u8()?;
                let mut event = format!("worldstate flags={flags} bytes={bytes}");
                for (mask, axis) in [(2, "x"), (4, "y")] {
                    if flags & mask != 0 {
                        event.push_str(&format!(" eye_{axis}={}", r.u16le()?));
                        r.take(2)?;
                    }
                }
                event
            }
            S2C_APPEARANCE => {
                let (id, flags) = crate::net::appearance::appearance_flags(body)?;
                if flags & (1 << 7) == 0 {
                    self.plane_masters.remove(&id);
                    return None;
                }
                self.plane_masters.insert(id);
                format!("plane_master_appearance bytes={bytes}")
            }
            S2C_HUD => {
                let mut placements = 0;
                while !r.is_empty() {
                    let op = r.u8()?;
                    let end = usize::from(r.u16le()?);
                    if matches!(op, 2 | 3) {
                        r.take(7)?;
                        placements += usize::from(self.plane_masters.contains(&r.u32le()?));
                    }
                    if end < r.p || end > bytes { return None; }
                    r.p = end;
                }
                format!("hud plane_master_placements={placements} bytes={bytes}")
            }
            _ => return None,
        })
    }

    pub(super) fn frame(&mut self, typ: u16, body: &[u8], size: Option<usize>, queue_end: Option<u64>) {
        if self.file.is_none() { return; }
        if typ == S2C_APPEARANCE && let Some(id) = body.get(..4).and_then(le32) {
            // A body that names a member the client does not hold arrives incomplete.
            for member in crate::net::appearance::referenced_appids(body) {
                if member == id || member == 0xffff || member == u32::MAX { continue; }
                let why = if self.client.dropped.contains(&member) {
                    "dropped"
                } else if !self.client.sent.contains_key(&member) {
                    "unsent"
                } else {
                    continue;
                };
                self.line("look_sent_fault", &format!("id={id} member={member} why={why}"));
            }
            self.client.dropped.remove(&id);
            self.client.sent.insert(id, body_hash(body));
            if self.looks_detail { self.look_sent(id, body); }
        }
        if let Some(detail) = self.describe(typ, body, size) {
            if let Some(end) = queue_end {
                self.last_queued_end = end;
                self.line("queued", &format!("{detail} end={end}"));
            } else {
                self.line("held", &detail);
                self.held.entry(typ).or_default().push_back(detail);
            }
        }
    }

    pub(super) fn release(&mut self, typ: u16, end: u64) {
        if let Some(detail) = self.held.get_mut(&typ).and_then(VecDeque::pop_front) {
            self.last_queued_end = end;
            self.line("released", &format!("{detail} end={end}"));
        }
    }

    pub(super) fn written(&mut self, before: u64, after: u64) {
        if before < self.last_queued_end {
            self.line("socket_written", &format!("through={after}"));
        }
    }
}

/// A map cell and the turf appearance named for it, as `looks_named` prints them: `x,y,z:id`.
fn cell_words(world: &WireWorld, cell: u32, turf: u32) -> String {
    let (width, height) = (u32::from(world.width).max(1), u32::from(world.height).max(1));
    format!("{},{},{}:{turf}", cell % width, cell / width % height, cell / width / height)
}

/// A view as the trace prints it: size, margins, centre, mob and eye ids. Numbers only.
pub(super) fn view_words(view: Option<&ClientView>) -> String {
    view.map_or_else(|| "none".to_owned(), |v| format!(
        "{}x{}+{},{},{},{}@{},{},{}/mob{}/eye{}",
        v.view_w, v.view_h, v.margin[0], v.margin[1], v.margin[2], v.margin[3], v.x, v.y, v.z, v.mob, v.eye
    ))
}

/// The view words of a link's last `0x003e` (`MapLink::bounds_sent`) in the same form:
/// view size (inner view plus two) and margins.
pub(super) fn bounds_words(told: Option<&[u8; 20]>) -> String {
    told.map_or_else(|| "none".to_owned(), |b| {
        let w = |i: usize| u16::from_le_bytes([b[i * 2], b[i * 2 + 1]]);
        format!("{}x{}+{},{},{},{}", w(4).saturating_add(2), w(5).saturating_add(2), w(6), w(7), w(8), w(9))
    })
}

impl MapLink {
    /// Trace only: map cells were just named to the client. Check each turf appearance and
    /// its overlays against what the client holds (`LinkTrace::named_cell`).
    pub(super) fn trace_named_cells(&mut self, world: &WireWorld, cells: impl IntoIterator<Item = (u16, u16)>, z: u16) {
        let Some(trace) = &mut self.trace else { return };
        let mut sum = NamedLooks::default();
        for (x, y) in cells {
            trace.named_cell(&world.appearances, &format!("{x},{y},{z}"), world.turf_appid(x, y, z), &mut sum);
        }
        trace.named(&sum, true);
    }

    /// Trace only: one cell (by its grid index) was given a new turf appearance.
    pub(super) fn trace_named_cell(&mut self, looks: &Looks, cell: u32, appid: u32) {
        let Some(trace) = &mut self.trace else { return };
        let mut sum = NamedLooks::default();
        trace.named_cell(looks, &format!("#{cell}"), appid, &mut sum);
        trace.named(&sum, false);
    }

    /// Trace only: `looks_again turfs=N` when a map frame named N turf appearances the
    /// client held and `ensure_turf_look` sent them again, with what they list, because the
    /// client had dropped something they list.
    pub(super) fn trace_turfs_again(&mut self) {
        let again = std::mem::take(&mut self.turfs_again);
        if again > 0 && let Some(trace) = &mut self.trace {
            trace.line("looks_again", &format!("turfs={again}"));
        }
    }

    /// Trace only: after a report from the client, `cells` of its map cache name a turf
    /// appearance it is counted as not holding whole. `stage` says what `repair_screen`
    /// did: sent `looks` bodies and named the cells again (`looks_repaired`), left them
    /// because the repair is switched off (`looks_unrepaired`,
    /// `RUSTYOND_DEBUG_MISSED_LOOKS=stock`), or is holding the answer
    /// (`looks_repair_held`, `RUSTYOND_DEBUG_MISSED_LOOKS_DELAY_MS`).
    pub(super) fn trace_repaired(&mut self, world: &WireWorld, stage: &'static str, looks: usize,
        cells: &[(u32, u32, u32)], bytes: usize) {
        let Some(trace) = &mut self.trace else { return };
        let mut named = String::new();
        if trace.looks_detail && !cells.is_empty() {
            named.push_str(" named=");
            named.push_str(&cells.iter().map(|&(cell, turf, _)| cell_words(world, cell, turf)).collect::<Vec<_>>().join(" "));
        }
        trace.line(stage, &format!("looks={looks} cells={} bytes={bytes}{named}", cells.len()));
    }

    pub(super) fn trace_world(&mut self, stage: &'static str) {
        self.trace_note(stage, String::new);
    }

    /// Whether this link (or the link its tick projection stands for) is traced.
    pub(super) fn traced(&self) -> bool {
        self.trace.is_some() || self.plan.as_ref().is_some_and(|p| p.original.trace.is_some())
    }

    /// A line at its place among the frames, from the preparing thread: during a map tick it
    /// is published like a frame, so it lands where the worker reaches it.
    pub(super) fn trace_note(&mut self, stage: &'static str, detail: impl FnOnce() -> String) {
        if self.traced() {
            let detail = detail();
            self.publish(move |link| {
                if let Some(trace) = &mut link.trace { trace.line(stage, &detail); }
            });
        }
    }

    /// A line written where it is called, for code that already runs on the real link
    /// (inside a published action or outside a map tick). It may read the link's own state.
    pub(super) fn trace_here(&mut self, stage: &'static str, detail: impl FnOnce(&Self) -> String) {
        if self.trace.is_some() {
            let detail = detail(self);
            if let Some(trace) = &mut self.trace { trace.line(stage, &detail); }
        }
    }
}

impl Server {
    /// Mark a sync point on every traced link: the tick and whether a map tick is open.
    pub(crate) fn trace_sync(&mut self, stage: &'static str, vm: &Vm<'_>) {
        if self.link_trace_dir.is_none() {
            return;
        }
        let (tick, time) = (vm.now.get(), vm.world.time.get());
        for c in &mut self.clients {
            let planned = c.plan.is_some();
            c.trace_note(stage, || format!("tick={tick} time={time} map_tick={}", u8::from(planned)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::server::tests::MockClient;
    use crate::net::wire::WireHudPlacement;

    #[test]
    fn log_separates_links_and_distinguishes_held_queued_and_written() {
        let dir = std::env::temp_dir().join(format!("rustyond-link-trace-{}-{}", std::process::id(), unix_us()));
        std::fs::create_dir(&dir).unwrap();
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            resources: vec![ResourceFile::new("private-name.js", vec![4; 137])],
            ..ServerConfig::default()
        }).unwrap();
        server.link_trace_dir = Some(dir.clone());
        let addr = server.local_addr().unwrap();
        let mut peer = MockClient::login(&mut server, addr);
        peer.read_until(S2C_CLIENT_READY);
        let conn = server.clients[0].conn_id;
        assert!(server.bind_vm_client(conn, 19));
        server.send_browse_rsc(&[19], 0, "private-name.js");
        server.send_to_clients(&[19], S2C_BROWSE, &browse("private document", "window=browseroutput;title=secret", false));
        server.send_winget_query(19, "mapwindow;private-account", "private-prop", 7, 0);
        server.on_command(0, C2S_PRODUCED, &[]).unwrap();
        server.on_command(0, S2C_WINGET, &winget_reply("private result", 7)).unwrap();
        server.on_command(0, C2S_TOPIC, b"?tgui=1;type=ready;window_id=secret\0").unwrap();
        server.on_command(0, C2S_TOPIC, b"?tgui=1;type=private-account\0").unwrap();
        server.clients[0].flush().unwrap();

        let mut look = AppearanceRecord::template(world::APP_OBSTACLE).unwrap();
        look.id = 42;
        look.word |= 1 << 28;
        server.clients[0].send(S2C_APPEARANCE, &look.encode([32; 2]));
        let placement = WireHudPlacement { object_id: 1, ref_id: 7, key: 1, ver: 1, appid: 42, kind: 2, icon: 0xffff };
        server.clients[0].send(S2C_HUD, &placement.body(2));
        look.word &= !(1 << 28);
        server.clients[0].send(S2C_APPEARANCE, &look.encode([32; 2]));
        server.clients[0].send(S2C_HUD, &placement.body(3));
        let _second = TcpStream::connect(addr).unwrap();
        server.poll(Duration::ZERO).unwrap();
        drop(server);

        let mut records = Vec::new();
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            records.push(std::fs::read_to_string(&path).unwrap());
            std::fs::remove_file(path).unwrap();
        }
        std::fs::remove_dir(dir).unwrap();
        records.sort_by_key(String::len);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].lines().count(), 1);
        let text = &records[1];
        for line in text.lines() {
            assert!(line.split_once(' ').unwrap().0.parse::<u128>().is_ok());
            assert!(!line.contains("private") && !line.contains("secret") && !line.contains("127.0.0.1"));
        }
        let mut rest = text.as_str();
        for event in [
            "held resource_notice control=cache bytes=137", "held browser_document control=browseroutput bytes=16",
            "held winget control=mapwindow;other request=7", "world_burst_begin", "queued skin_text", "queued self_ref", "queued client_bind",
            "released resource_notice control=cache bytes=137", "released browser_document control=browseroutput bytes=16",
            "released winget control=mapwindow;other request=7", "queued turf_grid origin=",
            "queued area_grid", "queued worldstate", "world_burst_end",
            "winget_reply control=mapwindow;other request=7 bytes=14", "topic ready", "topic other", "socket_written through=",
            "queued plane_master_appearance", "queued hud plane_master_placements=1", "queued hud plane_master_placements=0",
        ] {
            rest = rest.split_once(event).unwrap_or_else(|| panic!("missing {event} in {text}")).1;
        }
    }

    #[test]
    fn named_cells_are_checked_against_what_the_client_holds() {
        let dir = std::env::temp_dir().join(format!("rustyond-link-looks-{}-{}", std::process::id(), unix_us()));
        std::fs::create_dir(&dir).unwrap();
        let body = |id: u32, state: &str, overlays: Vec<u32>| {
            let mut record = AppearanceRecord::template(world::APP_OBSTACLE).unwrap();
            record.id = id;
            record.icon_state = state.to_string();
            record.overlays = overlays;
            record.encode([32; 2])
        };
        let (turf, changed, dropped, unsent, held) = (70u32, 71u32, 72u32, 73u32, 74u32);
        let mut rows = std::collections::BTreeMap::new();
        for (id, state) in [(changed, "first"), (dropped, "dropped"), (unsent, "unsent"), (held, "held")] {
            rows.insert(id, body(id, state, vec![]));
        }
        rows.insert(turf, body(turf, "turf", vec![changed, dropped, unsent, held]));
        let mut trace = LinkTrace::open(&dir, 1).unwrap();
        for id in [changed, dropped, held, turf] {
            trace.frame(S2C_APPEARANCE, &rows[&id], None, Some(0));
        }
        trace.appearances_dropped(&dropped.to_le_bytes());
        // The engine gave one member another body without sending it again.
        rows.insert(changed, body(changed, "second", vec![]));
        let looks = Looks::from(rows);
        let mut sum = NamedLooks::default();
        trace.named_cell(&looks, "4,5,6", turf, &mut sum);
        trace.named(&sum, true);
        // Sent again, the dropped member is no longer a fault.
        trace.frame(S2C_APPEARANCE, looks.get(&dropped).unwrap(), None, Some(0));
        let mut again = NamedLooks::default();
        trace.named_cell(&looks, "4,5,6", turf, &mut again);
        trace.named(&again, true);
        drop(trace);

        let path = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
        let mut rest = text.as_str();
        for event in [
            "look_sent_fault id=70 member=73 why=unsent",
            "appearance_dropped ids=1 lacking=1",
            "look_fault cell=4,5,6 turf_appearance=70 member=71 why=outdated",
            "look_fault cell=4,5,6 turf_appearance=70 member=72 why=dropped",
            "look_fault cell=4,5,6 turf_appearance=70 member=73 why=unsent",
            "looks_named cells=1 members=4 faults=3",
            "look_fault cell=4,5,6 turf_appearance=70 member=71 why=outdated",
            "look_fault cell=4,5,6 turf_appearance=70 member=73 why=unsent",
            "looks_named cells=1 members=4 faults=2",
        ] {
            rest = rest.split_once(event).unwrap_or_else(|| panic!("missing {event} in {text}")).1;
        }
    }
}
