//! Observer for the map delivered to one benchmark link. All coordinates are
//! zero-based internally; exported coordinates use DM's one-based convention.
use crate::net::{appearance::{AppearanceRecord, Pointer}, bytes::Reader, messages::*};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs::File,
    io::{BufWriter, Write},
    path::PathBuf,
};

const BOUNDS: u16 = 0x003e;
const NONE: u32 = 0xffff;
type Coord = [u16; 3];
type Atom = (u8, u32); // wire kind and record ID
type Definitions = BTreeMap<u32, Vec<u8>>;

pub(super) struct PictureCapture {
    state: Picture,
    output: BufWriter<File>,
    pub(super) last_marker: Option<String>,
    fixture_capture: bool,
    fixture_packets: Vec<Value>,
    // Keep taking markers after an unrecognised frame, but mark every subsequent
    // snapshot incomplete so it cannot be used as a passing comparison.
    errors: BTreeMap<String, usize>,
}

impl PictureCapture {
    pub(super) fn create(path: PathBuf) -> Result<Self, String> {
        let file = File::create(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(Self {
            state: Picture::default(),
            output: BufWriter::new(file),
            last_marker: None,
            fixture_capture: std::env::var_os("RUSTYOND_CLIENT_PARITY_FIXTURE").is_some(),
            fixture_packets: Vec::new(),
            errors: BTreeMap::new(),
        })
    }

    pub(super) fn reboot(&mut self) {
        self.state = Picture::default();
        self.errors.clear();
        self.fixture_packets.clear();
        self.last_marker = None;
    }

    pub(super) fn apply(&mut self, typ: u16, body: &[u8]) {
        if self.state.apply(typ, body).is_none() {
            let key = format!("0x{typ:04x}");
            if !self.errors.contains_key(&key) {
                eprintln!("picture could not decode {key} ({} bytes)", body.len());
            }
            *self.errors.entry(key).or_default() += 1;
        }
    }

    pub(super) fn observes_fixture(&self, typ: u16) -> bool {
        self.fixture_capture && self.last_marker.is_some() && matches!(typ, 0x07 | 0x08 | 0x26 | 0x38 | 0x70 | 0x84 | 0x9f | 0xa7 | 0xa8 | 0xb1 | 0xb2 | 0xb4)
    }

    pub(super) fn observe_fixture(&mut self, typ: u16, body: &[u8]) {
        if typ == S2C_OUTPUT && body.starts_with(b"RD_PICTURE ") { return; }
        if self.observes_fixture(typ) && body.len() <= 2048 && self.fixture_packets.len() < 64 {
            let hex: String = body.iter().map(|b| format!("{b:02x}")).collect();
            self.fixture_packets.push(json!({"stage":self.last_marker,"type":typ,"hex":hex}));
        }
    }

    /// Resolve a HUD click through the currently received screen list and looks.
    /// Names are only usable as a test selector when they identify one object.
    pub(super) fn screen_object(&self, name: &str, defs: &Definitions) -> Option<u32> {
        let mut objects = self.state.screen.iter().filter_map(|&((kind, reference), _, look)| {
            if kind != 2 { return None; }
            let record = AppearanceRecord::decode_head(defs.get(&look)?, self.state.wide_verbs)?;
            let received = String::from_utf8_lossy(&record.name);
            (crate::runtime::strip_text_markers(&received) == name).then_some(reference)
        });
        let found = objects.next()?;
        objects.next().is_none().then_some(found)
    }

    /// See [`Picture::map_object`].
    pub(super) fn map_object(&self, name: &str, defs: &Definitions, near: [u16; 2]) -> Option<(u8, u32, [u16; 2])> {
        self.state.map_object(name, defs, near)
    }

    pub(super) fn save(&mut self, marker: &str, defs: &Definitions) -> Result<(), String> {
        self.last_marker = Some(marker.to_owned());
        let mut row = self.state.snapshot(marker, defs);
        row["decode_errors"] = json!(self.errors);
        if self.fixture_capture { row["application_packets"] = json!(std::mem::take(&mut self.fixture_packets)); }
        row["mouse_settings"] = json!(std::mem::take(&mut self.state.mouse_settings));
        row["client_events"] = json!(std::mem::take(&mut self.state.client_events));
        if self.state.reconnect_commands != 0 {
            row["reconnect_commands"] = json!(std::mem::take(&mut self.state.reconnect_commands));
        }
        writeln!(self.output, "{row}")
            .and_then(|_| self.output.flush())
            .map_err(|e| e.to_string())
    }

    pub(super) fn offered_file(&self, name: &str) -> Option<u32> {
        self.state.last_offer.as_ref().filter(|(n, _)| n == name).map(|(_, id)| *id)
    }
}

#[derive(Default)]
struct Record {
    key: Option<u16>,
    pos: Option<Coord>,
    look: Option<u32>,
    children: Vec<Atom>,
}

#[derive(Default)]
pub(super) struct Picture {
    wide_verbs: bool,
    // Only retain map mouse policy and its macro switches, in receive order.
    mouse_settings: Vec<Value>,
    reconnect_commands: u32,
    client_events: Vec<Value>,
    client_look: Option<u32>,
    last_offer: Option<(String, u32)>,
    world: [u16; 2],
    window: [u16; 2],
    view: [u16; 2],
    eye: [Option<u16>; 2],
    self_ref: Option<u32>,
    explicit_eye: Option<bool>,
    z: Option<u16>,
    footprint: HashSet<Coord>,
    remote: HashSet<Coord>,
    // Includes remote turfs supplied for a vis_contents link.
    cells: HashMap<Coord, u32>,
    turf_vis: HashMap<Coord, Vec<Atom>>,
    atoms: BTreeMap<Atom, Record>,
    screen: Vec<(Atom, u16, u32)>,
}

fn coord(r: &mut Reader<'_>) -> Option<Coord> {
    Some([r.u16le()?, r.u16le()?, r.u16le()?])
}

fn dm(pos: Coord) -> [u32; 3] {
    pos.map(|n| u32::from(n) + 1)
}

fn items(r: &mut Reader<'_>) -> Option<Vec<Atom>> {
    (0..r.u16le()?)
        .map(|_| Some((r.u8()?, r.u32le()?)))
        .collect()
}

// The first literal of an initial 0xffff run is implicit. Later repeats add
// the encoded count plus one to the literal that has already been consumed.
fn rle(r: &mut Reader<'_>, count: usize) -> Option<Vec<u32>> {
    let mut values = Vec::with_capacity(count);
    let mut current = NONE;
    while values.len() < count {
        let word = r.u32le()?;
        if word == u32::MAX {
            let repeat = usize::from(r.u8()?) + if values.is_empty() { 2 } else { 1 };
            if repeat > count - values.len() {
                return None;
            }
            values.resize(values.len() + repeat, current);
        } else {
            current = word;
            values.push(current);
        }
    }
    Some(values)
}

impl Picture {
    pub(super) fn handles(typ: u16) -> bool {
        matches!(
            typ,
            S2C_HANDSHAKE
                | S2C_CONFIG
                | S2C_WINSET
                | S2C_SELFREF
                | BOUNDS
                | S2C_MAPGRID
                | S2C_MAPGRID_RESIZE
                | S2C_MAPGRID_DELTA
                | S2C_CELL_REFRESH
                | S2C_REMOTE_TURFS | S2C_REMOTE_AREAS | S2C_REMOTE_REMOVE
                | S2C_INVIEW
                | S2C_WORLDSTATE
                | S2C_VIS_REFRESH
                | S2C_REFBIND
                | S2C_OBJBIND
                | S2C_OBJ_GONE
                | S2C_MOB_GONE
                | S2C_HUD
                | S2C_CLIENTBIND | S2C_FLICK_TARGET | S2C_FLICK_STATE
                | S2C_CONTROL_FREAK | S2C_RESOURCE
        )
    }

    fn apply(&mut self, typ: u16, body: &[u8]) -> Option<()> {
        let mut r = Reader::new(body);
        let event = match typ {
            S2C_CLIENTBIND => {
                self.client_look = Some(r.u32le()?);
                None
            }
            S2C_CONTROL_FREAK => Some(json!({"control_freak":r.u16le()?})),
            S2C_FLICK_TARGET => Some(json!({"target_kind":r.u8()?, "target":r.u32le()?,
                                           "key":r.u16le()?, "appearance":r.u32le()?})),
            S2C_FLICK_STATE => {
                let mode = r.u8()?;
                let (state, replacement) = match mode {
                    0 => (Some(r.cstr_lossy()?), None),
                    1 => (None, Some(r.u32le()?)),
                    2 => (Some(r.cstr_lossy()?), Some(r.u32le()?)),
                    _ => return None,
                };
                let kind = r.u8()?;
                let target = r.u32le()?;
                let icon = match replacement { Some(icon) => icon, None => r.u32le()? };
                let key = if r.is_empty() { 0 } else { r.u16le()? };
                if !r.is_empty() { return None; }
                Some(json!({"flick":mode, "state":state, "icon":icon, "kind":kind, "target":target, "key":key}))
            }
            S2C_RESOURCE => {
                let id = r.u32le()?;
                if r.u32le()? != u32::MAX { return Some(()); }
                let packet = r.u32le()?;
                let total = r.u32le()?;
                if packet == 0 {
                    if r.u8()? != 1 { return Some(()); }
                    let size = r.u32le()?;
                    let file_type = r.u8()?;
                    let name = r.cstr_lossy()?;
                    let action = r.cstr_lossy()?;
                    if !matches!(action.as_str(), "##action=ftp" | "##action=run" | "##action=output_file") {
                        return Some(());
                    }
                    self.last_offer = Some((name.clone(), id));
                    Some(json!({"offer":name,"action":action,"size":size,"type":file_type,"id":id,"total":total}))
                } else if self.last_offer.as_ref().is_some_and(|(_, rid)| *rid == id) {
                    let offset = r.u32le()?;
                    let data = r.take(r.remaining())?;
                    Some(json!({"file_packet":packet,"id":id,"offset":offset,"bytes":data.len(),
                                "crc32":crc32fast::hash(data)}))
                } else { None }
            }
            _ => None,
        };
        if let Some(event) = event {
            if self.client_events.len() < 256 { self.client_events.push(event); }
            return Some(());
        }
        let mut r = Reader::new(body);
        match typ {
            S2C_HANDSHAKE => self.wide_verbs = *body.get(10)? & 2 != 0,
            S2C_CONFIG => {
                let switches = r.take(8)?;
                r.u32le()?;
                let format_flags = r.u32le()?;
                if self.mouse_settings.len() < 128 {
                    self.mouse_settings.push(json!({"switches":switches, "format_flags":format_flags}));
                }
            }
            S2C_WINSET => {
                let control = r.cstr()?;
                let setting = r.cstr()?;
                if control.is_empty() && setting == b"command=.reconnect" {
                    self.reconnect_commands = self.reconnect_commands.saturating_add(1);
                }
                let tracked = match control {
                    b"mapwindow.map" => matches!(setting, b"right-click=true" | b"right-click=false"),
                    b"Shift" | b"ShiftUp" | b"default.Shift" | b"default.ShiftUp" =>
                        matches!(setting, b"is-disabled=true" | b"is-disabled=false"),
                    _ => false,
                };
                if tracked && self.mouse_settings.len() < 128 {
                    self.mouse_settings.push(json!({"control":std::str::from_utf8(control).ok()?,
                        "setting":std::str::from_utf8(setting).ok()?}));
                }
            }
            S2C_SELFREF => self.self_ref = Some(r.u32le()?),
            BOUNDS => {
                self.world = [r.u16le()?, r.u16le()?];
                self.window = [r.u16le()?, r.u16le()?];
                r.take(4)?;
                self.view = [r.u16le()?, r.u16le()?];
                // The protocol transports 16-bit dimensions. A malformed
                // footprint must not allocate an entire 65535-square grid.
                for dims in [self.view, self.window] {
                    if u32::from(dims[0]) * u32::from(dims[1]) > 1_000_000 {
                        return None;
                    }
                }
            }
            S2C_MAPGRID | S2C_MAPGRID_RESIZE | S2C_MAPGRID_DELTA => self.grid(&mut r, typ == S2C_MAPGRID_DELTA)?,
            S2C_REMOTE_TURFS | S2C_REMOTE_AREAS => {
                while !r.is_empty() {
                    if r.u8()? != 0 { return None; }
                    let pos = coord(&mut r)?;
                    let value = r.u32le()?;
                    if typ == S2C_REMOTE_TURFS {
                        self.cells.insert(pos, value);
                        self.remote.insert(pos);
                    }
                }
            }
            S2C_REMOTE_REMOVE => {
                if r.u8()? != 0 { return None; }
                for _ in 0..r.u16le()? {
                    if r.u8()? != 0 { return None; }
                    let pos = coord(&mut r)?;
                    self.remote.remove(&pos);
                    if !self.footprint.contains(&pos) {
                        self.cells.remove(&pos);
                        self.turf_vis.remove(&pos);
                    }
                }
                if !r.is_empty() { return None; }
            }
            S2C_CELL_REFRESH => {
                let count = usize::from(r.u16le()?);
                let coords: Vec<_> = (0..count)
                    .map(|_| self.unflatten(r.u32le()?))
                    .collect::<Option<_>>()?;
                let looks = rle(&mut r, count)?;
                // The area-index column and optional area bindings follow the looks.
                rle(&mut r, count)?;
                if !r.is_empty() {
                    let n = usize::from(r.u16le()?);
                    r.take(n * 8)?;
                }
                if !r.is_empty() {
                    return None;
                }
                self.cells.extend(coords.into_iter().zip(looks));
            }
            S2C_WORLDSTATE | S2C_INVIEW => self.objects(&mut r, typ == S2C_WORLDSTATE)?,
            S2C_VIS_REFRESH => {
                for _ in 0..r.u16le()? {
                    match r.u8()? {
                        1 => {
                            let pos = coord(&mut r)?;
                            let look = r.u32le()?;
                            if look != NONE {
                                self.cells.insert(pos, look);
                            }
                            self.turf_vis.insert(pos, items(&mut r)?);
                        }
                        k @ (2 | 3) => {
                            let id = (k, r.u32le()?);
                            let children = items(&mut r)?;
                            self.atoms.entry(id).or_default().children = children;
                        }
                        _ => return None,
                    }
                }
                if !r.is_empty() {
                    return None;
                }
            }
            S2C_REFBIND | S2C_OBJBIND => {
                let id = (if typ == S2C_REFBIND { 3 } else { 2 }, r.u32le()?);
                self.atoms.entry(id).or_default().look = Some(r.u32le()?);
            }
            S2C_MOB_GONE | S2C_OBJ_GONE => {
                let kind = if typ == S2C_MOB_GONE { 3 } else { 2 };
                while !r.is_empty() {
                    self.atoms.remove(&(kind, r.u32le()?));
                }
            }
            S2C_HUD => self.hud(&mut r)?,
            _ => {}
        }
        Some(())
    }

    fn unflatten(&self, index: u32) -> Option<Coord> {
        let [w, h] = self.world.map(u32::from);
        if w == 0 || h == 0 {
            return None;
        }
        Some([
            (index % w) as u16,
            ((index / w) % h) as u16,
            (index / w / h).try_into().ok()?,
        ])
    }

    fn grid(&mut self, r: &mut Reader<'_>, delta: bool) -> Option<()> {
        let [ox, oy, z] = coord(r)?;
        let mut footprint = HashSet::new();
        let mut incoming = Vec::new();
        for y in oy..self.world[1].min(oy.saturating_add(self.window[1])) {
            for x in ox..self.world[0].min(ox.saturating_add(self.window[0])) {
                let pos = [x, y, z];
                footprint.insert(pos);
                if !delta || !self.footprint.contains(&pos) {
                    incoming.push(pos);
                }
            }
        }
        let looks = rle(r, incoming.len())?;
        if !r.is_empty() {
            return None;
        }
        // Drop the old cache rectangle. A later trip back needs fresh assignments.
        for pos in self.footprint.difference(&footprint) {
            if self.remote.contains(pos) { continue; }
            self.cells.remove(pos);
            self.turf_vis.remove(pos);
        }
        self.cells.extend(incoming.into_iter().zip(looks));
        self.footprint = footprint;
        self.z = Some(z);
        Some(())
    }

    fn objects(&mut self, r: &mut Reader<'_>, mobs: bool) -> Option<()> {
        let flags = r.u8()?;
        if mobs {
            for (axis, mask) in self.eye.iter_mut().zip([2, 4]) {
                if flags & mask != 0 {
                    *axis = Some(r.u16le()?);
                    r.take(2)?;
                }
            }
            if flags & 6 != 0 {
                let explicit = r.u8()? == 0;
                self.explicit_eye = Some(explicit);
                if explicit {
                    r.take(5)?;
                }
                r.take(21)?;
            }
            for (bit, size) in [(8, 2), (16, 2), (32, 1)] {
                if flags & bit != 0 {
                    r.take(size)?;
                }
            }
            if flags & 0x40 != 0 {
                if r.u8()? != 4 {
                    return None;
                }
                r.take(8)?;
            }
            if flags & 0x80 != 0 {
                let sub = r.u8()?;
                for (bit, size) in [(1, 1), (2, 1), (4, 4), (8, 8), (16, 4), (32, 8), (64, 8)] {
                    if sub & bit != 0 {
                        r.take(size)?;
                    }
                }
            }
        } else {
            if flags & 2 != 0 {
                r.take(2)?;
            }
            if flags & 4 != 0 {
                r.take(2)?;
            }
        }
        let kind = if mobs { 3 } else { 2 };
        for array in 0..10 {
            if r.is_empty() {
                break;
            }
            let count = r.u8()?;
            for _ in 0..count {
                let id = (kind, r.u32le()?);
                let key = r.u16le()?;
                let record = self.atoms.entry(id).or_default();
                if record.key.is_some_and(|old| old != key) {
                    *record = Record::default();
                }
                record.key = Some(key);
                match array {
                    0 => record.pos = None,
                    1 => {
                        let pos = coord(r)?;
                        record.pos = (pos[0] != u16::MAX && pos[1] != u16::MAX).then_some(pos);
                    }
                    2 => {
                        r.take(4)?;
                    }
                    3 => {
                        r.take(1)?;
                    }
                    4 => record.look = Some(r.u32le()?),
                    5..=7 => {
                        r.take(8)?;
                    }
                    8 => record.children = items(r)?,
                    9 => {
                        if r.u32le()? != NONE {
                            return None;
                        }
                    }
                    _ => unreachable!(),
                }
            }
        }
        // The known object-array tail consists of zero padding.
        r.b[r.p..].iter().all(|&b| b == 0).then_some(())
    }

    fn hud(&mut self, r: &mut Reader<'_>) -> Option<()> {
        while !r.is_empty() {
            let op = r.u8()?;
            let end = usize::from(r.u16le()?);
            match op {
                1 => {
                    let pos = r.u32le()? as usize;
                    let count = usize::from(r.u16le()?);
                    if pos.checked_add(count)? > self.screen.len() {
                        return None;
                    }
                    self.screen.drain(pos..pos + count);
                }
                2 | 3 => {
                    let atom = (r.u8()?, r.u32le()?);
                    let version = r.u16le()?;
                    let look = r.u32le()?;
                    if op == 2 {
                        self.screen.push((atom, version, look));
                    } else {
                        *self.screen.iter_mut().find(|e| e.0 == atom)? = (atom, version, look);
                    }
                }
                _ => return None,
            }
            if end != r.p {
                return None;
            }
        }
        Some(())
    }
}

impl Picture {
    /// The nearest object or mob of that name within two tiles of `near` (zero-based x, y) on
    /// the eye's level: its click kind (1 object, 2 mob), reference and turf. The player's
    /// own mob is never the answer.
    fn map_object(&self, name: &str, defs: &Definitions, near: [u16; 2]) -> Option<(u8, u32, [u16; 2])> {
        let z = self.z?;
        let mut best: Option<(u32, (u8, u32, [u16; 2]))> = None;
        for (&(kind, reference), record) in &self.atoms {
            let (Some(pos), Some(look)) = (record.pos, record.look) else { continue };
            if pos[2] != z || (kind == 3 && Some(reference) == self.self_ref) {
                continue;
            }
            let distance = u32::from(pos[0].abs_diff(near[0])).max(u32::from(pos[1].abs_diff(near[1])));
            if distance > 2 || best.as_ref().is_some_and(|(d, _)| *d <= distance) {
                continue;
            }
            let Some(head) = defs.get(&look).and_then(|body| AppearanceRecord::decode_head(body, self.wide_verbs)) else { continue };
            let received = String::from_utf8_lossy(&head.name);
            if crate::runtime::strip_text_markers(&received) == name {
                best = Some((distance, (kind - 1, reference, [pos[0], pos[1]])));
            }
        }
        best.map(|(_, found)| found)
    }

    fn children(&self, atom: Atom) -> &[Atom] {
        let links = if atom.0 == 1 {
            self.unflatten(atom.1)
                .and_then(|pos| self.turf_vis.get(&pos))
        } else {
            self.atoms.get(&atom).map(|record| &record.children)
        };
        links.map(Vec::as_slice).unwrap_or_default()
    }

    fn look(&self, atom: Atom) -> Option<u32> {
        let look = if atom.0 == 1 {
            self.cells.get(&self.unflatten(atom.1)?).copied()
        } else {
            self.atoms.get(&atom)?.look
        };
        look.filter(|&id| id != NONE)
    }

    fn links(&self, items: &[Atom], needed: &mut BTreeSet<u32>) -> Vec<Value> {
        items
            .iter()
            .map(|&id| {
                let look = self.look(id);
                needed.extend(look);
                let pos = (id.0 == 1).then(|| self.unflatten(id.1)).flatten();
                json!({"kind":id.0, "ref":id.1, "coord":pos.map(dm), "appearance":look})
            })
            .collect()
    }

    // Follow movable holders, e.g. a z_holder standing on the open turf.
    // Only a link to the same x/y on the lower level is evidence of a mimic.
    fn shows_below(&self, pos: Coord, roots: impl Iterator<Item = Atom>) -> bool {
        let Some(z) = pos[2].checked_sub(1) else {
            return false;
        };
        let below = [pos[0], pos[1], z];
        let mut pending: Vec<_> = roots.collect();
        let mut seen = HashSet::new();
        while let Some(id) = pending.pop() {
            if id.0 == 1 {
                if self.unflatten(id.1) == Some(below) {
                    return true;
                }
            } else if seen.insert(id) {
                pending.extend(self.children(id));
            }
        }
        false
    }

    fn snapshot(&self, marker: &str, defs: &Definitions) -> Value {
        let mut positions: HashMap<Coord, Vec<Atom>> = HashMap::new();
        for (&id, record) in &self.atoms {
            if let Some(pos) = record.pos {
                positions.entry(pos).or_default().push(id);
            }
        }
        let mut needed = BTreeSet::new();
        needed.extend(self.client_look);
        let mut cells = Vec::new();
        let mut missing_cells = 0;
        let mut visible_atoms = BTreeSet::new();
        if let ([Some(ex), Some(ey)], Some(z)) = (self.eye, self.z) {
            let origin_x = i32::from(ex) - i32::from(self.view[0] / 2);
            let origin_y = i32::from(ey) - i32::from(self.view[1] / 2);
            for dy in 0..i32::from(self.view[1]) {
                for dx in 0..i32::from(self.view[0]) {
                    let x = origin_x + dx;
                    let y = origin_y + dy;
                    let in_bounds = (0..i32::from(self.world[0])).contains(&x)
                        && (0..i32::from(self.world[1])).contains(&y);
                    let pos = [x as u16, y as u16, z];
                    let mut look = None;
                    let mut below_look = None;
                    let mut mimic = false;
                    let mut movables = Vec::new();
                    let mut children = Vec::new();
                    if in_bounds {
                        look = self.cells.get(&pos).copied().filter(|&a| a != NONE);
                        needed.extend(look);
                        let local = positions.get(&pos).map(Vec::as_slice).unwrap_or_default();
                        let turf_links = self
                            .turf_vis
                            .get(&pos)
                            .map(Vec::as_slice)
                            .unwrap_or_default();
                        mimic = self.shows_below(pos, turf_links.iter().chain(local).copied());
                        if mimic {
                            below_look = self
                                .cells
                                .get(&[pos[0], pos[1], z - 1])
                                .copied()
                                .filter(|&a| a != NONE);
                            needed.extend(below_look);
                        }
                        children = self.links(turf_links, &mut needed);
                        visible_atoms.extend(turf_links.iter().copied());
                        for &id in local {
                            let record = &self.atoms[&id];
                            let app = self.look(id);
                            needed.extend(app);
                            visible_atoms.extend(record.children.iter().copied());
                            movables.push(json!({"kind":id.0, "ref":id.1, "key":record.key,
                                "appearance":app, "vis_contents":self.links(&record.children, &mut needed)}));
                        }
                        if !look.is_some_and(|a| defs.contains_key(&a)) {
                            missing_cells += 1;
                        }
                    }
                    cells.push(json!({"x":x+1, "y":y+1, "z":u32::from(z)+1,
                        "in_bounds":in_bounds, "appearance":look.filter(|a| defs.contains_key(a)), "appearance_id":look,
                        "movables":movables, "vis_contents":children, "below_mimic":mimic,
                        "below_appearance":below_look.filter(|a| defs.contains_key(a))}));
                }
            }
        }
        let mut screen: Vec<_> = self.screen.iter().map(|&(id,version,look)| {
            needed.insert(look);
            let children = self.children(id);
            visible_atoms.extend(children.iter().copied());
            json!({"kind":id.0,"ref":id.1,"version":version, "appearance":look, "vis_contents":self.links(children, &mut needed)})
        }).collect();
        let mut visited = HashSet::new();
        let mut vis_records = Vec::new();
        while let Some(id) = visible_atoms.pop_first() {
            if visited.insert(id) {
                let children = self.children(id);
                let look = self.look(id);
                needed.extend(look);
                visible_atoms.extend(children.iter().copied());
                vis_records.push(json!({"kind":id.0, "ref":id.1, "appearance":look,
                    "vis_contents":self.links(children, &mut needed)}));
            }
        }
        let mut appearances = BTreeMap::new();
        while let Some(id) = needed.pop_first() {
            if appearances.contains_key(&id) {
                continue;
            }
            let record = defs.get(&id).and_then(|body| {
                let full = AppearanceRecord::decode(body, self.wide_verbs);
                let complete = full.is_some();
                let record = full.or_else(|| AppearanceRecord::decode_head(body, self.wide_verbs))?;
                needed.extend(record.overlays.iter().chain(&record.underlays).copied());
                let pointers = record.pointers.map(|p| match p {
                    Pointer::Number(n) => json!({"number":n}),
                    Pointer::Appearance(id) => {
                        needed.insert(id);
                        json!({"appearance":id})
                    }
                });
                Some(json!({"id":id, "name":String::from_utf8_lossy(&record.name),
                    "icon":record.icon, "icon_state":record.icon_state, "dir":record.dir, "pointers":pointers,
                    "layer":record.layer, "plane":complete.then_some(record.vars.plane),
                    "rgba":complete.then_some(record.vars.color), "render_source":complete.then_some(&record.vars.render_source),
                    "render_target":complete.then_some(&record.vars.render_target),
                    "invisibility":complete.then_some(record.vars.invisibility), "screen_loc":record.screen_loc,
                    "overlay_count":record.overlays.len(), "overlays":record.overlays,
                    "underlay_count":record.underlays.len(), "underlays":record.underlays,
                    "body_crc32":crc32fast::hash(body)}))
            });
            appearances.insert(id, record);
        }
        for (entry, &(_, _, id)) in screen.iter_mut().zip(&self.screen) {
            entry["overlay_count"] = appearances[&id]
                .as_ref()
                .and_then(|look| look.get("overlay_count"))
                .cloned()
                .unwrap_or(Value::Null);
        }
        let eye = [self.eye[0], self.eye[1], self.z].map(|axis| axis.map(|n| u32::from(n) + 1));
        json!({"marker":marker, "eye":eye, "self_ref":self.self_ref, "explicit_eye":self.explicit_eye,
            "view":self.view, "world":self.world,
            "missing_cells":missing_cells, "cells":cells, "screen":screen, "vis_records":vis_records,
            "appearances":appearances, "client_appearance":self.client_look})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::{
        bytes::Writer,
        vis,
        wire::{WireHud, WireHudPlacement, WireWorld},
        world,
    };

    fn stock_definitions() -> Definitions {
        [
            (2, world::APP_FLOOR),
            (3, world::APP_OBSTACLE),
            (7, world::APP_MOB),
        ]
        .into_iter()
        .map(|(id, body)| (id, body.to_vec()))
        .collect()
    }

    #[test]
    fn reconstructs_the_captured_stock_minimal_map() {
        let mut picture = Picture::default();
        for (kind, body) in [
            (BOUNDS, world::INIT_BOUNDS_2),
            (S2C_SELFREF, world::INIT_SELF_REF),
            (S2C_MAPGRID, world::MAP_GRID),
            (S2C_INVIEW, world::INVIEW_OBSTACLE),
            (S2C_WORLDSTATE, world::WORLDSTATE_INIT),
        ] {
            picture.apply(kind, body).unwrap();
        }
        let result = picture.snapshot("stock", &stock_definitions());
        assert_eq!(result["eye"], json!([5, 6, 1]));
        assert_eq!(result["self_ref"], 0);
        assert_eq!(result["explicit_eye"], false);
        assert_eq!(result["missing_cells"], 0);
        let cells = result["cells"].as_array().unwrap();
        assert_eq!(cells.len(), 13 * 13);
        assert_eq!(
            cells.iter().filter(|c| c["appearance"] == 2).count(),
            11 * 12
        );
        assert_eq!(result["appearances"]["2"]["icon_state"], "floor");
        let obstacle = cells.iter().find(|c| c["x"] == 9 && c["y"] == 6).unwrap();
        assert_eq!(obstacle["movables"][0]["appearance"], 3);
        let player = cells.iter().find(|c| c["x"] == 5 && c["y"] == 6).unwrap();
        assert_eq!(player["movables"][0]["appearance"], 7);
    }

    #[test]
    fn a_named_object_within_two_tiles_is_found_for_a_click() {
        let mut picture = Picture::default();
        for (kind, body) in [
            (BOUNDS, world::INIT_BOUNDS_2),
            (S2C_SELFREF, world::INIT_SELF_REF),
            (S2C_MAPGRID, world::MAP_GRID),
            (S2C_INVIEW, world::INVIEW_OBSTACLE),
            (S2C_WORLDSTATE, world::WORLDSTATE_INIT),
        ] {
            picture.apply(kind, body).unwrap();
        }
        let defs = stock_definitions();
        let head = AppearanceRecord::decode_head(world::APP_OBSTACLE, false).unwrap();
        let name = String::from_utf8_lossy(&head.name).into_owned();
        // The obstacle stands at DM (9, 6): zero-based (8, 5), an object, so click kind 1.
        let (kind, _, at) = picture.map_object(&name, &defs, [7, 5]).unwrap();
        assert_eq!((kind, at), (1, [8, 5]));
        assert!(picture.map_object(&name, &defs, [4, 5]).is_none(), "four tiles away");
        assert!(picture.map_object("no such thing", &defs, [7, 5]).is_none());
    }

    fn grid_body(ox: u16, z: u16, ids: &[u32]) -> Vec<u8> {
        let mut w = Writer::new();
        w.u16le(ox).u16le(0).u16le(z);
        for &id in ids {
            w.u32le(id);
        }
        w.into_vec()
    }

    #[test]
    fn incremental_grids_retain_only_the_overlap_and_z_refresh_replaces_it() {
        let mut p = Picture {
            world: [4, 1],
            window: [2, 1],
            view: [1, 1],
            eye: [Some(1), Some(0)],
            ..Default::default()
        };
        p.apply(S2C_MAPGRID, &grid_body(0, 0, &[3, 2])).unwrap();
        p.apply(S2C_MAPGRID_DELTA, &grid_body(1, 0, &[3])).unwrap();
        assert_eq!(p.cells, HashMap::from([([1, 0, 0], 2), ([2, 0, 0], 3)]));
        p.apply(S2C_MAPGRID, &grid_body(1, 1, &[99, 2])).unwrap();
        assert!(!p.cells.contains_key(&[1, 0, 0]));
        let row = p.snapshot("undefined-on-next-deck", &stock_definitions());
        assert_eq!(row["missing_cells"], 1);
        assert_eq!(row["cells"][0]["appearance_id"], 99);
        assert!(row["cells"][0]["appearance"].is_null());
        assert!(p.apply(S2C_MAPGRID, &grid_body(1, 2, &[2])).is_none());
    }

    #[test]
    fn links_to_the_lower_deck_require_both_the_link_and_a_published_target() {
        let mut p = Picture {
            world: [3, 1],
            window: [1, 1],
            view: [1, 1],
            eye: [Some(1), Some(0)],
            ..Default::default()
        };
        p.apply(S2C_MAPGRID, &grid_body(1, 1, &[2])).unwrap();
        let links = [
            vis::turf_record(1, 0, 1, 2, vec![vis::VisItem { kind: 2, value: 9 }]),
            vis::VisRecord::Atom {
                kind: 2,
                reference: 9,
                items: vec![vis::VisItem { kind: 1, value: 1 }],
            },
        ];
        for body in vis::cell_refresh_bodies(&links) {
            p.apply(S2C_VIS_REFRESH, &body).unwrap();
        }
        let defs = stock_definitions();
        let row = p.snapshot("linked-only", &defs);
        assert_eq!(row["cells"][0]["below_mimic"], true);
        assert!(row["cells"][0]["below_appearance"].is_null());
        for body in WireWorld::cell_refresh_bodies(&[(1, 3, 0)], &[]) {
            p.apply(S2C_CELL_REFRESH, &body).unwrap();
        }
        let row = p.snapshot("published", &defs);
        assert_eq!(row["cells"][0]["below_appearance"], 3);
        let clear = vis::turf_record(1, 0, 1, 2, vec![]);
        p.apply(S2C_VIS_REFRESH, &vis::cell_refresh_bodies(&[clear])[0])
            .unwrap();
        assert_eq!(
            p.snapshot("cleared", &defs)["cells"][0]["below_mimic"],
            false
        );
    }

    #[test]
    fn screen_delta_keeps_order_rebinds_and_generation_changes() {
        let placement = |id, appid| WireHudPlacement {
            object_id: id,
            ref_id: id,
            key: id as u16,
            ver: 0,
            appid,
            kind: 2,
            icon: 0,
        };
        let mut hud = WireHud {
            placements: vec![placement(2, 2), placement(3, 7)],
            ..Default::default()
        };
        let mut p = Picture::default();
        p.apply(S2C_HUD, &hud.placement_body(2)).unwrap();
        hud.placements[1].appid = 3;
        p.apply(S2C_HUD, &hud.placements[1].body(3)).unwrap();
        p.apply(S2C_HUD, &WireHud::removal_body(&[0])).unwrap();
        let row = p.snapshot("hud", &stock_definitions());
        assert_eq!(row["screen"].as_array().unwrap().len(), 1);
        assert_eq!(row["screen"][0]["ref"], 3);
        assert_eq!(row["screen"][0]["overlay_count"], 0);
        assert_eq!(row["screen"][0]["appearance"], 3);
        p.apply(S2C_INVIEW, world::INVIEW_OBSTACLE).unwrap();
        let mut changed = Writer::new();
        changed.u8(1).u8(1).u32le(0).u16le(2);
        p.apply(S2C_INVIEW, &changed.into_vec()).unwrap();
        assert!(p.atoms[&(2, 0)].pos.is_none());
        assert!(p.atoms[&(2, 0)].look.is_none());
    }
}
