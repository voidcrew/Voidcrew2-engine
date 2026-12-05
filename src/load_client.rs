//! Headless, warm-cache players for a loopback RustDream benchmark.
mod picture;
use crate::net::{
    appearance::AppearanceRecord,
    bytes::{Reader, Writer, le32},
    cipher::decrypt_body,
    frame::{Frame, FrameReader, encode_c2s, encode_frame},
    handshake::{Handshake, login_key, session_key},
    messages::*,
    resource::res_id,
    world::{DIR_EAST, DIR_NORTH, DIR_SOUTH, DIR_WEST},
};
use picture::{Picture, PictureCapture};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    fs,
    io::{self, Read, Write},
    net::{SocketAddr, TcpStream, ToSocketAddrs},
    path::PathBuf,
    time::{Duration, Instant},
};

/// Server-to-client verb definition frame (`[id u16/u32][name\0]...`).
const S2C_VERB: u16 = 0x0011;

const HELP: &str = "byond-dmb load-client --connect 127.0.0.1:PORT --clients N --script FILE
  --ramp SECONDS       first-to-last login interval (default 2/s, maximum 3/s)
  --duration SECONDS   hold after last login attempt (default 60, maximum 43200)
  --stop-file PATH     finish early when this local file appears
  --picture PATH       save the first player's wire picture as JSON Lines at each
                       output(\"RD_PICTURE <marker>\", \"rdpicture\") from the game
  --timeline           add per-second received message counts by type (first 1800 s of
                       each link) and every timing frame (0x0037) to each player row
N is 1..80. Each player makes one guest connection. Output is JSON Lines on stdout.
Scripts repeat. One command per line. # begins a comment on its own line:
  walk north|south|east|west     turn north|south|east|west
  click DX DY [left|right]  (each offset -1..1, relative to the server-reported position)
  click-screen [ICON-X] ICON-Y NAME  (left click a named HUD object, default X 24; requires --clients 1 --picture)
  wait-picture MARKER       (wait for a server picture marker, --clients 1 --picture required)
  pull-first-packet NAME    (read the first packet of the last matching file offer into the picture receipt)
  quit                      (send the native voluntary quit and observe the server's close reason)
  raw TYPE [BODY]           (one message, type and body in hex; a probe aid)
  keydown|keyup KEY [MX MY SX SY]  (invoke /client/verb/keyDown or keyUp; 0ms delay)
  topic HREF                (send a raw client/Topic href; 0ms delay)
  mark LABEL                (record a timestamped mark in --timeline; 0ms delay)
  wait-file PATH            (pause script until local file PATH appears)
  stop                      (finish the script without repeating)
  speak TEXT   open   close    (Voidcrew connected-player benchmark actions)
  idle SECONDS (fractional seconds allowed)
The client assumes a warm resource cache and models a fixed-size skin. Ready means the
server sent the player's self reference. Checking page scripts or rendered chat requires a real browser.";

/// Per-second message counts stop after this many seconds of a link.
const TIMELINE_SECONDS: usize = 1800;

/// What one link received over time, for comparing frame cadence between engines.
#[derive(Default)]
struct Timeline {
    enabled: bool,
    seconds: Vec<BTreeMap<u16, (u32, u64)>>,
    moves_per_second: Vec<u32>,
    marks: Vec<(f64, String)>,
    timing: Vec<(f64, u32, u32)>,
    ready_ms: Option<f64>,
    /// Skin and window messages in arrival order: ms, type, short text.
    interface: Vec<(f64, u16, String)>,
}

impl Timeline {
    fn frame(&mut self, typ: u16, bytes: usize, since: Duration) {
        if !self.enabled { return; }
        let second = since.as_secs() as usize;
        if second >= TIMELINE_SECONDS { return; }
        if self.seconds.len() <= second { self.seconds.resize_with(second + 1, BTreeMap::new); }
        let entry = self.seconds[second].entry(typ).or_default();
        entry.0 += 1;
        entry.1 += bytes as u64;
    }
    fn moved(&mut self, since: Duration) {
        if !self.enabled { return; }
        let second = since.as_secs() as usize;
        if second >= TIMELINE_SECONDS { return; }
        if self.moves_per_second.len() <= second { self.moves_per_second.resize(second + 1, 0); }
        self.moves_per_second[second] += 1;
    }
    fn mark(&mut self, ms: f64, label: &str) {
        if !self.enabled { return; }
        self.marks.push((ms, label.to_owned()));
    }
    fn interface(&mut self, ms: f64, typ: u16, body: &[u8]) {
        if !self.enabled || self.interface.len() >= 4096 { return; }
        let text = match typ {
            S2C_SKIN_TEXT => format!("{} bytes", body.len()),
            _ => {
                // Control and property cstrings; the rest of the body is not shown.
                let mut r = Reader::new(body);
                let a = r.cstr().map(|b| String::from_utf8_lossy(b).into_owned()).unwrap_or_default();
                let b = r.cstr().map(|b| String::from_utf8_lossy(b).into_owned()).unwrap_or_default();
                let mut t = format!("{a} | {b}");
                if t.len() > 160 {
                    let mut end = 160;
                    while !t.is_char_boundary(end) { end -= 1; }
                    t.truncate(end);
                }
                t
            }
        };
        self.interface.push((ms, typ, text));
    }
    fn json(&self) -> Value {
        let mut counts_by_kind: BTreeMap<u16, Vec<u32>> = BTreeMap::new();
        let mut bytes_by_kind: BTreeMap<u16, Vec<u64>> = BTreeMap::new();
        for (second, entries) in self.seconds.iter().enumerate() {
            for (&typ, &(n, b)) in entries {
                let crow = counts_by_kind.entry(typ).or_insert_with(|| vec![0; self.seconds.len()]);
                crow[second] = n;
                let brow = bytes_by_kind.entry(typ).or_insert_with(|| vec![0; self.seconds.len()]);
                brow[second] = b;
            }
        }
        let per_second: serde_json::Map<String, Value> =
            counts_by_kind.into_iter().map(|(typ, row)| (format!("0x{typ:04x}"), json!(row))).collect();
        let per_second_bytes: serde_json::Map<String, Value> =
            bytes_by_kind.into_iter().map(|(typ, row)| (format!("0x{typ:04x}"), json!(row))).collect();
        json!({"ready_ms": self.ready_ms, "timing": self.timing, "per_second": per_second,
            "per_second_bytes": per_second_bytes, "moves_per_second": self.moves_per_second,
            "marks": self.marks, "interface": self.interface})
    }
}

/// Length of the native move command body that stock dd.exe accepts without an underflow.
const WALK_BODY_LEN: usize = 10;

enum Action {
    Send(&'static str, u16, Vec<u8>),
    Click(i16, i16, &'static str),
    ClickScreen(u8, u8, String),
    Key { down: bool, key: String, mx: f32, my: f32, sx: f32, sy: f32 },
    Topic(String),
    Mark(String),
    WaitFile(PathBuf),
    Stop,
    WaitPicture(String),
    PullFirstPacket(String),
    Idle(Duration),
}

fn seconds(text: &str, max: f64) -> Result<Duration, String> {
    let n: f64 = text
        .parse()
        .map_err(|_| format!("invalid seconds {text:?}"))?;
    if !n.is_finite() || !(0.0..=max).contains(&n) {
        return Err(format!("seconds outside 0..{max}: {text:?}"));
    }
    Ok(Duration::from_secs_f64(n))
}

fn href_value(s: &str) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(char::from(b));
        } else {
            write!(&mut out, "%{b:02X}").unwrap();
        }
    }
    out
}

fn topic(href: &str) -> Vec<u8> {
    Writer::new().cstr(href).finish()
}

enum ClickTarget {
    Turf(u16, u16),
    Screen(u32),
}

fn click(target: ClickTarget, button: &str, icon_x: u8, icon_y: u8) -> Vec<u8> {
    let mut w = Writer::new();
    w.raw(&[3, 0, 0xff, 0xff, 0, 0]);
    match target {
        ClickTarget::Turf(x, y) => {
            w.u8(3).u16le(x).u16le(y).u8(3).u8(0).u8(3).u16le(x).u16le(y);
        }
        ClickTarget::Screen(reference) => {
            // An object-table click has kind 1. HUD atoms have a null map location.
            w.u8(1).u32le(reference).u8(3).u8(0).u8(0).u32le(0xffff);
        }
    }
    w.u8(2)
        .cstr("mapwindow.map")
        .u8(2)
        .cstr(&format!("{button}=1;button={button};icon-x={icon_x};icon-y={icon_y}"));
    w.into_vec()
}

fn key_verb_body(id: u32, wide: bool, key: &str, mx: f32, my: f32, sx: f32, sy: f32) -> Vec<u8> {
    let mut w = Writer::new();
    w.u8(0x02).u8(0x00);
    if wide {
        w.u32le(id);
    } else {
        w.u16le(id as u16);
    }
    w.u8(0x08).u32le(0).u8(5);
    w.u8(2).cstr(key);
    for n in [mx, my, sx, sy] {
        w.u8(1).u32le(n.to_bits());
    }
    w.into_vec()
}

fn parse_script(script: &str) -> Result<Vec<Action>, String> {
    let mut actions = Vec::new();
    for (i, line) in script.trim_start_matches('\u{feff}').lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (verb, arg) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let arg = arg.trim();
        let invalid = || format!("invalid script line {}: {line:?}", i + 1);
        let action = match verb {
            "idle" => Action::Idle(seconds(arg, 43200.0)?),
            "quit" if arg.is_empty() => Action::Send("quit", C2S_QUIT, Vec::new()),
            "walk" | "turn" => {
                let dir = match arg {
                    "north" => DIR_NORTH,
                    "south" => DIR_SOUTH,
                    "east" => DIR_EAST,
                    "west" => DIR_WEST,
                    _ => return Err(invalid()),
                };
                if verb == "walk" {
                    // dd.exe 516.1689 reads a 10-byte move body: shorter bodies log
                    // "Network message underflow (2,N)", and a 3-byte body never moves.
                    // The direction is byte 2; the trailing bytes are left zero.
                    let mut body = vec![0; WALK_BODY_LEN];
                    body[2] = dir;
                    Action::Send("walk", C2S_INPUT, body)
                } else {
                    Action::Send(
                        "turn",
                        C2S_TOPIC,
                        topic(&format!("?rdload_action=turn&direction={arg}")),
                    )
                }
            }
            "speak" if !arg.is_empty() && arg.len() <= 256 => Action::Send(
                "speak",
                C2S_TOPIC,
                topic(&format!("?rdload_action=speak&text={}", href_value(arg))),
            ),
            "open" | "close" if arg.is_empty() => Action::Send(
                if verb == "open" { "open" } else { "close" },
                C2S_TOPIC,
                topic(&format!("?rdload_action={verb}")),
            ),
            "click" => {
                let mut words = arg.split_whitespace();
                let mut coordinate = || {
                    words
                        .next()
                        .and_then(|v| v.parse::<i16>().ok())
                        .filter(|n| (-1..=1).contains(n))
                        .ok_or_else(invalid)
                };
                let (x, y) = (coordinate()?, coordinate()?);
                let button = match words.next() {
                    None | Some("left") => "left",
                    Some("right") => "right",
                    _ => return Err(invalid()),
                };
                if words.next().is_some() {
                    return Err(invalid());
                }
                Action::Click(x, y, button)
            }
            "click-screen" => {
                let coordinate = |s: &str| s.parse::<u8>().ok().filter(|&n| n > 0).ok_or_else(invalid);
                let (first, rest) = arg.split_once(char::is_whitespace).ok_or_else(invalid)?;
                let first = coordinate(first)?;
                let rest = rest.trim();
                let (x, y, name) = match rest.split_once(char::is_whitespace) {
                    Some((second, name)) if second.bytes().all(|b| b.is_ascii_digit()) => {
                        (first, coordinate(second)?, name.trim())
                    }
                    _ => (24, first, rest),
                };
                if name.is_empty() { return Err(invalid()); }
                Action::ClickScreen(x, y, name.to_owned())
            }
            "raw" => {
                // Probe aid: one message of hex type and hex body, e.g. `raw 0002 000003`.
                let (typ, body) = arg.split_once(char::is_whitespace).unwrap_or((arg, ""));
                let typ = u16::from_str_radix(typ, 16).map_err(|_| invalid())?;
                let body = body.trim();
                if body.len() % 2 != 0 || body.len() > 512 {
                    return Err(invalid());
                }
                let body = (0..body.len())
                    .step_by(2)
                    .map(|i| u8::from_str_radix(&body[i..i + 2], 16))
                    .collect::<Result<Vec<u8>, _>>()
                    .map_err(|_| invalid())?;
                Action::Send("raw", typ, body)
            }
            "keydown" | "keyup" => {
                let mut words = arg.split_whitespace();
                let key = words.next().ok_or_else(invalid)?.to_owned();
                let nums: Vec<f32> = words
                    .map(|w| w.parse::<f32>().ok().filter(|n| n.is_finite()).ok_or_else(invalid))
                    .collect::<Result<_, _>>()?;
                let (mx, my, sx, sy) = match nums.as_slice() {
                    [] => (320.0, 240.0, 640.0, 480.0),
                    [a, b, c, d] => (*a, *b, *c, *d),
                    _ => return Err(invalid()),
                };
                Action::Key { down: verb == "keydown", key, mx, my, sx, sy }
            }
            "topic" if !arg.is_empty() => Action::Topic(arg.to_owned()),
            "mark" if !arg.is_empty() => Action::Mark(arg.to_owned()),
            "wait-file" if !arg.is_empty() => Action::WaitFile(PathBuf::from(arg)),
            "stop" if arg.is_empty() => Action::Stop,
            "wait-picture" if !arg.is_empty() => Action::WaitPicture(arg.to_owned()),
            "pull-first-packet" if !arg.is_empty() => Action::PullFirstPacket(arg.to_owned()),
            _ => return Err(invalid()),
        };
        actions.push(action);
    }
    if actions.is_empty() {
        return Err("empty script".into());
    }
    Ok(actions)
}

/// The normal guest credential used in the engine's guest fixture. The game
/// gets the player's fixture label in /client/New(TopicData) and a Guest key.
fn guest_login(label: &str) -> (String, Vec<u8>) {
    let mut digest = *b"RustDreamBench00";
    digest[13..].copy_from_slice(&label.as_bytes()[label.len() - 3..]);
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    let name = format!("Guest-{}", res_id(hex.as_bytes()));
    let mut w = Writer::new();
    w.cstr(&format!("?rdload={label}"))
        .u8(0xff)
        .raw(&[0; 13])
        .u8(0)
        .u32le(0)
        .u8(0x7f)
        .raw(&digest)
        .u32le(res_id(format!("Guest{hex}").as_bytes()))
        .u8(0x1a)
        .raw(&[0; 5]);
    (name, w.into_vec())
}

#[derive(Default)]
struct Traffic {
    bytes: u64,
    // Completed wire frames, including headers, cipher checksum, and sequence.
    kinds: BTreeMap<u16, (u64, u64)>,
}

impl Traffic {
    fn frame(&mut self, typ: u16, len: usize) {
        let (messages, bytes) = self.kinds.entry(typ).or_default();
        *messages += 1;
        *bytes += len as u64;
    }
    fn add(&mut self, other: &Self) {
        self.bytes += other.bytes;
        for (typ, (count, size)) in &other.kinds {
            let (messages, bytes) = self.kinds.entry(*typ).or_default();
            *messages += count;
            *bytes += size;
        }
    }
    fn by_kind(&self) -> Value {
        self.kinds
            .iter()
            .map(|(typ, (messages, bytes))| {
                (
                    format!("0x{typ:04x}"),
                    json!({"messages":messages, "bytes":bytes}),
                )
            })
            .collect()
    }
}

#[derive(Default)]
struct Stats {
    rx: Traffic,
    tx: Traffic,
    compared_appearances: u64,
    repeated_appearances: u64,
    ready: bool,
    rtts: u64,
    rtt_sum_ms: f64,
    rtt_max_ms: f64,
    actions: u64,
    attempted: BTreeMap<&'static str, u64>,
    sent: BTreeMap<&'static str, u64>,
    unavailable: BTreeMap<&'static str, u64>,
    timeline: Timeline,
}

impl Stats {
    fn add(&mut self, s: &Self) {
        self.rx.add(&s.rx);
        self.tx.add(&s.tx);
        self.compared_appearances += s.compared_appearances;
        self.repeated_appearances += s.repeated_appearances;
        self.rtts += s.rtts;
        self.rtt_sum_ms += s.rtt_sum_ms;
        self.rtt_max_ms = self.rtt_max_ms.max(s.rtt_max_ms);
        self.actions += s.actions;
        for (dst, src) in [
            (&mut self.attempted, &s.attempted),
            (&mut self.sent, &s.sent),
            (&mut self.unavailable, &s.unavailable),
        ] {
            for (&name, count) in src {
                *dst.entry(name).or_default() += count;
            }
        }
    }
    fn insert(&self, value: &mut Value, details: bool) {
        value["rx_bytes"] = self.rx.bytes.into();
        value["tx_bytes"] = self.tx.bytes.into();
        value["sampled_appearances"] = self.compared_appearances.into();
        value["identical_appearance_repeats"] = self.repeated_appearances.into();
        value["actions"] = self.actions.into();
        value["rtt_count"] = self.rtts.into();
        value["rtt_mean_ms"] = (self.rtts > 0)
            .then(|| self.rtt_sum_ms / self.rtts as f64)
            .into();
        value["rtt_max_ms"] = (self.rtts > 0).then_some(self.rtt_max_ms).into();
        value["rx_by_kind"] = self.rx.by_kind();
        value["tx_by_kind"] = self.tx.by_kind();
        if details {
            value["action_attempts"] = json!(self.attempted);
            value["action_frames_sent"] = json!(self.sent);
            value["actions_without_target"] = json!(self.unavailable);
            if self.timeline.enabled {
                value["timeline"] = self.timeline.json();
            }
        }
    }
}

struct Pending {
    typ: u16,
    bytes: Vec<u8>,
    offset: usize,
    action: Option<&'static str>,
}

/// The BYOND client advances the outgoing frame number modulo 65521.
fn next_sequence(current: u16) -> u16 {
    ((u32::from(current) * 0x43d4 % 65_521) as u16).max(1)
}

struct Link {
    stream: TcpStream,
    reader: FrameReader,
    output: VecDeque<Pending>,
    key: u32,
    sequence: u16,
    logged_in: bool,
    id: usize,
    started: Instant,
    next_health: Instant,
    marker: Option<(u32, Instant)>,
    next_marker_id: u32,
    next_action: Instant,
    action: usize,
    // The initial world-state gives both zero-based axes. A step or teleport
    // updates the axes that changed; each axis precedes its window-tile offset.
    position: [Option<u16>; 2],
    // The desktop is fixed at 800x600. Voidcrew moves a four-pixel split
    // handle to fit the map and then asks for the map pane's new width.
    map_width: u16,
    // One representative client compares consecutive definitions of the same
    // id, without copying the world's entire appearance cache for each link.
    appearance_bodies: Option<BTreeMap<u32, Vec<u8>>>,
    picture: Option<PictureCapture>,
    wide_verbs: bool,
    track_verbs: bool,
    verbs_by_name: HashMap<String, u32>,
    known_verb_ids: HashSet<u32>,
    requested_verb_ids: HashSet<u32>,
    finished_script: bool,
}

impl Link {
    fn opening(id: usize) -> Handshake {
        Handshake {
            proto: SERVER_PROTOCOL_VERSION.into(),
            field2: 276,
            field3: 0x1122_3344 + id as u32,
            extra1: (BYOND_BUILD << 16) | 7,
        }
    }

    fn connect(addr: SocketAddr, id: usize, now: Instant) -> Result<Self, String> {
        let stream = TcpStream::connect_timeout(&addr, Duration::from_millis(500))
            .map_err(|e| e.to_string())?;
        stream.set_nonblocking(true).map_err(|e| e.to_string())?;
        stream.set_nodelay(true).map_err(|e| e.to_string())?;
        let hs = Self::opening(id);
        let bytes = encode_frame(C2S_HANDSHAKE, &hs.encode()).unwrap();
        Ok(Self {
            stream,
            reader: FrameReader::new(),
            output: [Pending {
                typ: C2S_HANDSHAKE,
                bytes,
                offset: 0,
                action: None,
            }]
            .into(),
            key: session_key(&hs),
            sequence: hs.first_seq(),
            logged_in: false,
            id,
            started: now,
            next_health: now,
            marker: None,
            next_marker_id: 1,
            next_action: now,
            action: 0,
            position: [None, None],
            map_width: 500,
            appearance_bodies: (id == 1).then(BTreeMap::new),
            picture: None,
            wide_verbs: false,
            track_verbs: false,
            verbs_by_name: HashMap::new(),
            known_verb_ids: HashSet::new(),
            requested_verb_ids: HashSet::new(),
            finished_script: false,
        })
    }

    fn send(&mut self, typ: u16, body: &[u8]) -> Result<(), String> {
        self.queue(typ, body, None)
    }

    fn queue(&mut self, typ: u16, body: &[u8], action: Option<&'static str>) -> Result<(), String> {
        if self.output.len() >= 256 {
            return Err("outgoing queue full".into());
        }
        let bytes = encode_c2s(self.sequence, typ, body, self.key).ok_or("frame too large")?;
        self.sequence = next_sequence(self.sequence);
        self.output.push_back(Pending {
            typ,
            bytes,
            offset: 0,
            action,
        });
        Ok(())
    }

    fn receive(&mut self, frame: Frame, now: Instant, stats: &mut Stats) -> Result<(), String> {
        let typ = frame.typ;
        if typ == S2C_APPEARANCE {
            if let Some(seen) = &mut self.appearance_bodies {
                let body = decrypt_body(&frame.payload, self.key)
                    .map_err(|_| "appearance checksum".to_owned())?;
                if let Some(picture) = &mut self.picture { picture.observe_fixture(typ, &body); }
                if let Some(id) = body.get(..4) {
                    let id = u32::from_le_bytes(id.try_into().unwrap());
                    stats.compared_appearances += 1;
                    if seen.get(&id) == Some(&body) {
                        stats.repeated_appearances += 1;
                    } else {
                        seen.insert(id, body);
                    }
                }
            }
            return Ok(());
        }
        if typ == S2C_QUIT {
            let body = if self.logged_in {
                decrypt_body(&frame.payload, self.key).unwrap_or_default()
            } else {
                frame.payload
            };
            let reason = body.get(..2).map(|b| u16::from_le_bytes([b[0], b[1]]));
            return Err(format!("server quit (reason {reason:?})"));
        }
        // Payload is opaque for counted map, sound and interface messages.
        // Decrypt only the handful that drive link and window state.
        let picture_frame = self.picture.is_some() && Picture::handles(typ);
        let fixture_frame = self.picture.as_ref().is_some_and(|p| p.observes_fixture(typ));
        if !picture_frame && !fixture_frame
            && !matches!(
                typ,
                S2C_HANDSHAKE
                    | S2C_CLIENT_READY
                    | WORLD_REBOOT
                    | S2C_SELFREF
                    | S2C_WORLDSTATE
                    | S2C_SYNC_MARKER
                    | C2S_SYNC_MARKER
                    | S2C_WINGET
                    | S2C_WINSET
                    | S2C_MEASURE_TEXT
                    | S2C_SOUND_QUERY
                    | S2C_BROWSE
                    | S2C_OUTPUT
                    | S2C_TIMING
            )
            && !(self.track_verbs && matches!(typ, S2C_VERB | S2C_CLIENTBIND))
            && !(stats.timeline.enabled && matches!(typ, S2C_SKIN_TEXT | S2C_WINCLONE | S2C_WINSHOW | S2C_LINK))
        {
            return Ok(());
        }
        let body = decrypt_body(&frame.payload, self.key)
            .map_err(|_| format!("checksum for 0x{typ:04x}"))?;
        if picture_frame && let Some(picture) = &mut self.picture {
            picture.apply(typ, &body);
        }
        if fixture_frame && let Some(picture) = &mut self.picture {
            picture.observe_fixture(typ, &body);
            if typ == S2C_RESOURCE {
                // The miniature has three single-packet files. Exercise its pull and completion separately.
                let mut file = Reader::new(&body);
                if let (Some(rid), Some(request), Some(packet), Some(2)) =
                    (file.u32le(), file.u32le(), file.u32le(), file.u32le()) {
                    if packet == 0 {
                        self.send(C2S_RESOURCE, &Writer::new().u32le(rid).u32le(request).u8(0).u32le(1).finish())?;
                    } else if packet == 1 {
                        self.send(C2S_RESOURCE, &Writer::new().u32le(rid).u32le(request).u8(1).finish())?;
                        if request != u32::MAX {
                            self.send(C2S_FILE_RESULT, &Writer::new().u32le(request).u8(1).u8(0).finish())?;
                        }
                    }
                }
            }
        }
        if matches!(typ, S2C_SKIN_TEXT | S2C_WINCLONE | S2C_WINSHOW | S2C_LINK | S2C_WINSET | S2C_WINGET) {
            let ms = now.duration_since(self.started).as_secs_f64() * 1000.0;
            stats.timeline.interface(ms, typ, &body);
        }
        let mut r = Reader::new(&body);
        match typ {
            WORLD_REBOOT => {
                stats.ready = false;
                self.started = now;
                self.position = [None, None];
                self.marker = None;
                if let Some(bodies) = &mut self.appearance_bodies { bodies.clear(); }
                self.verbs_by_name.clear();
                self.known_verb_ids.clear();
                self.requested_verb_ids.clear();
                if let Some(picture) = &mut self.picture { picture.reboot(); }
                let opening = Self::opening(self.id);
                self.send(C2S_HANDSHAKE, &opening.encode())?;
                self.key = session_key(&opening);
                self.logged_in = false;
            }
            S2C_HANDSHAKE if !self.logged_in => {
                self.wide_verbs = body.get(10).is_some_and(|&f| f & 2 != 0);
                self.key = login_key(self.key, body.get(11..).ok_or("short handshake response")?);
                self.logged_in = true;
                let (_, login) = guest_login(&format!("rdload{:03}", self.id));
                self.send(C2S_LOGIN, &login)?;
            }
            S2C_VERB if self.track_verbs => {
                let id = if self.wide_verbs { r.u32le() } else { r.u16le().map(u32::from) };
                if let (Some(id), Some(name)) = (id, r.cstr()) {
                    let name = String::from_utf8_lossy(name).to_ascii_lowercase();
                    self.verbs_by_name.insert(name, id);
                    self.known_verb_ids.insert(id);
                }
            }
            S2C_CLIENTBIND if self.track_verbs => {
                if let Some(appid) = r.u32le()
                    && let Some(bytes) = self.appearance_bodies.as_ref().and_then(|m| m.get(&appid))
                    && let Some(rec) = AppearanceRecord::decode(bytes, self.wide_verbs)
                {
                    let mut req = Writer::new();
                    let mut missing = 0usize;
                    for vid in rec.verbs {
                        if !self.known_verb_ids.contains(&vid) && self.requested_verb_ids.insert(vid) {
                            req.u32le(vid);
                            missing += 1;
                        }
                    }
                    if missing > 0 {
                        self.send(C2S_VERB_REQUEST, &req.finish())?;
                    }
                }
            }
            S2C_CLIENT_READY => {
                self.send(C2S_RESDECLARE, &[])?;
                self.send(C2S_PRODUCED, &[])?;
            }
            S2C_SELFREF => {
                stats.ready = true;
                let ms = now.duration_since(self.started).as_secs_f64() * 1000.0;
                stats.timeline.ready_ms.get_or_insert(ms);
            }
            S2C_TIMING if stats.timeline.enabled => {
                if let (Some(tick), Some(client)) = (r.u32le(), r.u32le()) {
                    let ms = now.duration_since(self.started).as_secs_f64() * 1000.0;
                    stats.timeline.timing.push((ms, tick, client));
                }
            }
            S2C_WORLDSTATE => {
                let flags = r.u8().ok_or("short worldstate")?;
                let prev = self.position;
                for (axis, mask) in self.position.iter_mut().zip([0x02, 0x04]) {
                    if flags & mask != 0 {
                        *axis = Some(r.u16le().ok_or("short worldstate axis")?);
                        r.u16le().ok_or("short worldstate offset")?;
                    }
                }
                if prev[0].is_some() && self.position != prev {
                    stats.timeline.moved(now.duration_since(self.started));
                }
            }
            C2S_SYNC_MARKER => self.send(C2S_IDLE_REPLY, &body)?,
            S2C_SYNC_MARKER => {
                if let Some((id, sent)) = self.marker
                    && le32(&body) == Some(id)
                {
                    let ms = now.duration_since(sent).as_secs_f64() * 1000.0;
                    stats.rtts += 1;
                    stats.rtt_sum_ms += ms;
                    stats.rtt_max_ms = stats.rtt_max_ms.max(ms);
                    self.marker = None;
                }
            }
            S2C_WINSET => {
                let control = r.cstr().ok_or("short winset control")?;
                let props = r.cstr().ok_or("short winset properties")?;
                if control == b"mainwindow.split" {
                    for prop in String::from_utf8_lossy(props).split(';') {
                        if let Some(pct) = prop
                            .strip_prefix("splitter=")
                            .and_then(|s| s.parse::<f64>().ok())
                            .filter(|n| n.is_finite())
                        {
                            self.map_width =
                                ((800.0 * pct / 100.0).round() - 4.0).clamp(0.0, 796.0) as u16;
                        }
                    }
                }
            }
            S2C_WINGET => {
                let control = r.cstr().ok_or("short winget control")?;
                let prop = r.cstr().ok_or("short winget property")?;
                let id = r.u32le().ok_or("short winget id")?;
                // Stock sends ordinary property requests ending right after the id.
                let flag = r.u8().unwrap_or(0);
                let value = self.winget_value(control, prop, flag);
                self.send(S2C_WINGET, &winget_reply(&value, id))?;
            }
            S2C_SOUND_QUERY => {
                let id = r.u32le().ok_or("short SoundQuery request")?;
                // This receiver has no audio device or playing channels.
                self.send(C2S_SOUND_QUERY, &Writer::new().u32le(id).u16le(0).finish())?;
            }
            S2C_MEASURE_TEXT => {
                let id = body.last_chunk::<4>().ok_or("short MeasureText")?;
                let mut w = Writer::new();
                self.send(
                    C2S_MEASURE_TEXT,
                    &w.u16le(u16::MAX).u16le(u16::MAX).raw(id).finish(),
                )?;
            }
            S2C_OUTPUT => {
                let value = r.cstr().unwrap_or_default();
                let control = r.cstr().unwrap_or_default();
                if control == b"rdpicture"
                    && let Some(picture) = &mut self.picture
                    && let Some(marker) = value.strip_prefix(b"RD_PICTURE ")
                {
                    picture.save(
                        String::from_utf8_lossy(marker).trim_end(),
                        self.appearance_bodies.as_ref().unwrap(),
                    )?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn winget_value(&self, controls: &[u8], prop: &[u8], flag: u8) -> String {
        let value = |control: &[u8]| -> String {
            if flag == 1 || prop == b"type" {
                match control {
                    b"asset_cache_browser" | b"browseroutput" | b"statbrowser" => "BROWSER",
                    b"tgui_say" => "MAIN",
                    name if name.starts_with(b"tgui-window-") => "MAIN",
                    _ => "",
                }
                .into()
            } else {
                match prop {
                    b"dpi" => "96".into(),
                    b"size" if control == b"mapwindow" => format!("{}x600", self.map_width),
                    b"size" => "800x600".into(),
                    b"is-visible" => "true".into(),
                    _ => String::new(),
                }
            }
        };
        if !controls.contains(&b';') {
            return value(controls);
        }
        let prop = String::from_utf8_lossy(prop);
        controls
            .split(|&b| b == b';')
            .filter(|ctl| !ctl.is_empty())
            .map(|ctl| format!("{}.{}={}", String::from_utf8_lossy(ctl), prop, value(ctl)))
            .collect::<Vec<_>>()
            .join(";")
    }

    fn poll(
        &mut self,
        now: Instant,
        stats: &mut Stats,
        script: &[Action],
        scratch: &mut [u8],
    ) -> Result<(), String> {
        // A map burst on one socket must leave the other players time to send.
        for _ in 0..8 {
            match self.stream.read(scratch) {
                Ok(0) => return Err("server closed socket (EOF)".into()),
                Ok(n) => {
                    stats.rx.bytes += n as u64;
                    self.reader.feed(&scratch[..n]);
                    let mut before = self.reader.buffered();
                    while let Some(frame) = self.reader.next()? {
                        let after = self.reader.buffered();
                        let len = before - after;
                        stats.rx.frame(frame.typ, len);
                        stats.timeline.frame(frame.typ, len, now.duration_since(self.started));
                        before = after;
                        self.receive(frame, now, stats)?;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.to_string()),
            }
        }
        if !stats.ready && now.duration_since(self.started) >= Duration::from_secs(180) {
            return Err("did not receive player binding within 180s".into());
        }
        // The VM admission gate accepts gameplay frames after player binding.
        // A marker sent with the login can be discarded before its first echo.
        if stats.ready && now >= self.next_health {
            self.send(C2S_KEEPALIVE, &[])?;
            if let Some((_, sent)) = self.marker {
                if now.duration_since(sent) > Duration::from_secs(120) {
                    return Err("no marker reply within 120s".into());
                }
            } else {
                let id = self.next_marker_id;
                self.send(C2S_SYNC_MARKER, &id.to_le_bytes())?;
                self.marker = Some((id, now));
                self.next_marker_id = id.wrapping_add(1);
            }
            self.next_health = now + Duration::from_secs(5);
        }
        for _ in 0..16 {
            if !stats.ready || self.finished_script || now < self.next_action {
                break;
            }
            let mut delay = Duration::from_millis(200);
            let mut advance = true;
            match &script[self.action] {
                Action::Send(name, typ, body) => {
                    *stats.attempted.entry(name).or_default() += 1;
                    self.queue(*typ, body, Some(name))?;
                }
                Action::Click(dx, dy, button) => {
                    *stats.attempted.entry("click").or_default() += 1;
                    let x = self.position[0].and_then(|x| x.checked_add_signed(*dx));
                    let y = self.position[1].and_then(|y| y.checked_add_signed(*dy));
                    if let (Some(x), Some(y)) = (x, y) {
                        self.queue(C2S_INPUT, &click(ClickTarget::Turf(x, y), button, 16, 16), Some("click"))?;
                    } else {
                        *stats.unavailable.entry("click").or_default() += 1;
                    }
                }
                Action::ClickScreen(icon_x, icon_y, name) => {
                    *stats.attempted.entry("click-screen").or_default() += 1;
                    let reference = self.picture.as_ref().zip(self.appearance_bodies.as_ref())
                        .and_then(|(picture, defs)| picture.screen_object(name, defs));
                    if let Some(reference) = reference {
                        let body = click(ClickTarget::Screen(reference), "left", *icon_x, *icon_y);
                        self.queue(C2S_INPUT, &body, Some("click-screen"))?;
                    } else {
                        *stats.unavailable.entry("click-screen").or_default() += 1;
                    }
                }
                Action::Key { down, key, mx, my, sx, sy } => {
                    let (action_name, verb_name) = if *down { ("keydown", "keydown") } else { ("keyup", "keyup") };
                    if let Some(&vid) = self.verbs_by_name.get(verb_name) {
                        *stats.attempted.entry(action_name).or_default() += 1;
                        let body = key_verb_body(vid, self.wide_verbs, key, *mx, *my, *sx, *sy);
                        self.queue(C2S_INPUT, &body, Some(action_name))?;
                        delay = Duration::ZERO;
                    } else {
                        advance = false;
                        delay = Duration::from_millis(50);
                    }
                }
                Action::Topic(href) => {
                    *stats.attempted.entry("topic").or_default() += 1;
                    self.queue(C2S_TOPIC, &topic(href), Some("topic"))?;
                    delay = Duration::ZERO;
                }
                Action::Mark(label) => {
                    let ms = now.duration_since(self.started).as_secs_f64() * 1000.0;
                    stats.timeline.mark(ms, label);
                    delay = Duration::ZERO;
                }
                Action::WaitFile(path) => {
                    advance = path.is_file();
                    delay = if advance { Duration::ZERO } else { Duration::from_millis(50) };
                }
                Action::Stop => {
                    self.finished_script = true;
                    advance = false;
                    delay = Duration::from_secs(1);
                }
                Action::Idle(time) => {
                    *stats.attempted.entry("idle").or_default() += 1;
                    delay = (*time).max(Duration::from_millis(5));
                }
                Action::WaitPicture(marker) => {
                    advance = self.picture.as_ref().is_some_and(|p| p.last_marker.as_deref() == Some(marker));
                    delay = Duration::from_millis(10);
                }
                Action::PullFirstPacket(name) => {
                    if let Some(id) = self.picture.as_ref().and_then(|p| p.offered_file(name)) {
                        let body = Writer::new().u32le(id).u32le(u32::MAX).u8(0).u32le(1).finish();
                        self.queue(C2S_RESOURCE, &body, Some("pull-first-packet"))?;
                    } else {
                        *stats.unavailable.entry("pull-first-packet").or_default() += 1;
                    }
                }
            }
            self.next_action = now + delay;
            if advance { self.action = (self.action + 1) % script.len(); }
            if !delay.is_zero() {
                break;
            }
        }
        while let Some(pending) = self.output.front_mut() {
            match self.stream.write(&pending.bytes[pending.offset..]) {
                Ok(0) => return Err("socket stopped accepting output".into()),
                Ok(n) => {
                    stats.tx.bytes += n as u64;
                    pending.offset += n;
                    if pending.offset == pending.bytes.len() {
                        stats.tx.frame(pending.typ, pending.offset);
                        if let Some(name) = pending.action {
                            *stats.sent.entry(name).or_default() += 1;
                            stats.actions += 1;
                        }
                        self.output.pop_front();
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.to_string()),
            }
        }
        Ok(())
    }
}

struct Player {
    label: String,
    guest: String,
    link: Option<Link>,
    stats: Stats,
    reason: Option<String>,
}

fn emit(mut value: Value) -> Result<(), String> {
    let unix_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_millis() as u64;
    value["unix_ms"] = unix_ms.into();
    value["ready_scope"] = "player_selfref".into();
    value["browser_check"] = "requires_real_browser".into();
    let mut out = io::stdout().lock();
    writeln!(out, "{value}")
        .and_then(|_| out.flush())
        .map_err(|e| e.to_string())
}

fn report(event: &str, players: &[Player], start: Instant, requested: usize) -> Result<(), String> {
    let mut total = Stats::default();
    for p in players {
        total.add(&p.stats);
    }
    let mut row = json!({"event":event,"elapsed_s":start.elapsed().as_secs_f64(),"requested":requested,
        "attempted":players.len(),"active":players.iter().filter(|p|p.link.is_some()).count(),
        "ready":players.iter().filter(|p|p.link.is_some() && p.stats.ready).count(),
        "disconnects":players.iter().filter(|p|p.reason.is_some()).count()});
    total.insert(&mut row, event == "summary");
    emit(row)
}

pub fn run(mut args: impl Iterator<Item = String>) -> Result<(), String> {
    let mut connect = None;
    let mut clients = None;
    let mut ramp = None;
    let mut duration = Duration::from_secs(60);
    let mut script = None;
    let mut stop_file = None;
    let mut picture_path = None;
    let mut timeline = false;
    while let Some(arg) = args.next() {
        if arg == "--help" || arg == "-h" {
            println!("{HELP}");
            return Ok(());
        }
        if arg == "--timeline" {
            timeline = true;
            continue;
        }
        let value = args
            .next()
            .ok_or_else(|| format!("missing value for {arg}"))?;
        match arg.as_str() {
            "--connect" => connect = Some(value),
            "--clients" => {
                clients = Some(value.parse::<usize>().map_err(|_| "invalid player count")?)
            }
            "--ramp" => ramp = Some(seconds(&value, 43200.0)?),
            "--duration" => duration = seconds(&value, 43200.0)?,
            "--script" => script = Some(PathBuf::from(value)),
            "--stop-file" => stop_file = Some(PathBuf::from(value)),
            "--picture" => picture_path = Some(PathBuf::from(value)),
            _ => return Err(format!("unknown option {arg}")),
        }
    }
    let count = clients
        .filter(|n| (1..=80).contains(n))
        .ok_or("--clients must be 1..80")?;
    let connect = connect.ok_or("missing --connect")?;
    let addrs: Vec<_> = connect
        .to_socket_addrs()
        .map_err(|e| e.to_string())?
        .collect();
    if addrs.is_empty() || !addrs.iter().all(|a| a.ip().is_loopback() && a.port() != 0) {
        return Err("--connect must resolve exclusively to loopback".into());
    }
    // Match the harness's IPv4 listener when localhost also resolves to ::1.
    let addr = *addrs.iter().find(|a| a.is_ipv4()).unwrap_or(&addrs[0]);
    let path = script.ok_or("missing --script")?;
    let script =
        parse_script(&fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?)?;
    if script.iter().any(|a| matches!(a, Action::ClickScreen(..) | Action::WaitPicture(_))) && (count != 1 || picture_path.is_none()) {
        return Err("screen clicks and picture waits require --clients 1 and --picture".into());
    }
    let track_verbs = script.iter().any(|a| matches!(a, Action::Key { .. }));
    let fast_poll = track_verbs || script.iter().any(|a| matches!(a, Action::Idle(d) if *d < Duration::from_millis(100)));
    let gap = ramp
        .map_or(Duration::from_millis(500), |r| {
            r / count.saturating_sub(1).max(1) as u32
        })
        .max(Duration::from_millis(334));
    if duration.is_zero() {
        return Err("duration must be positive".into());
    }
    let start = Instant::now();
    let mut picture = picture_path.map(PictureCapture::create).transpose()?;
    emit(
        json!({"event":"start","connect":addr.to_string(),"requested":count,"login_gap_s":gap.as_secs_f64(),
        "duration_s":duration.as_secs_f64(),"cache":"warm","script":path.display().to_string()}),
    )?;
    let mut next_login = start;
    let mut next_sample = start + Duration::from_secs(30);
    let mut stop_at = None;
    let mut players = Vec::with_capacity(count);
    let mut scratch = vec![0; 32768];
    loop {
        let now = Instant::now();
        if stop_file.as_ref().is_some_and(|p| p.is_file()) || stop_at.is_some_and(|end| now >= end)
        {
            break;
        }
        if players.len() < count && now >= next_login {
            let id = players.len() + 1;
            let label = format!("rdload{id:03}");
            let (guest, _) = guest_login(&label);
            let (link, reason) = match Link::connect(addr, id, now) {
                Ok(mut link) => {
                    if id == 1 {
                        link.picture = picture.take();
                    }
                    if track_verbs {
                        link.track_verbs = true;
                        link.appearance_bodies.get_or_insert_with(BTreeMap::new);
                    }
                    (Some(link), None)
                }
                Err(e) => (None, Some(format!("connect: {e}"))),
            };
            if let Some(e) = &reason {
                emit(
                    json!({"event":"disconnect","player":label,"elapsed_s":start.elapsed().as_secs_f64(),"reason":e}),
                )?;
            }
            players.push(Player {
                label,
                guest,
                link,
                stats: Stats { timeline: Timeline { enabled: timeline, ..Timeline::default() }, ..Stats::default() },
                reason,
            });
            next_login = Instant::now() + gap;
            if id == count {
                stop_at = Some(Instant::now() + duration);
            }
        }
        for player in &mut players {
            if let Some(link) = &mut player.link {
                let was_ready = player.stats.ready;
                if let Err(e) = link.poll(Instant::now(), &mut player.stats, &script, &mut scratch)
                {
                    emit(
                        json!({"event":"disconnect","player":player.label,"elapsed_s":start.elapsed().as_secs_f64(),"reason":e}),
                    )?;
                    player.reason = Some(e);
                    player.link = None;
                } else if !was_ready && player.stats.ready {
                    emit(
                        json!({"event":"ready","player":player.label,"guest":player.guest,"elapsed_s":start.elapsed().as_secs_f64()}),
                    )?;
                }
            }
        }
        if now >= next_sample {
            report("sample", &players, start, count)?;
            next_sample += Duration::from_secs(30);
        }
        if players.len() == count
            && players.iter().all(|p| p.link.as_ref().is_none_or(|l| l.finished_script && l.output.is_empty()))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(if fast_poll { 2 } else { 10 }));
    }
    for p in &players {
        let mut row = json!({"event":"player","player":p.label,"guest":p.guest,"ready":p.stats.ready,"disconnect_reason":p.reason});
        p.stats.insert(&mut row, true);
        emit(row)?;
    }
    report("summary", &players, start, count)?;
    if players.len() != count || players.iter().any(|p| p.reason.is_some() || !p.stats.ready) {
        return Err("cohort incomplete; see JSONL for player results".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::server::{Server, ServerConfig};
    use std::collections::HashSet;

    #[test]
    fn browser_frames_do_not_generate_script_callbacks() {
        use crate::net::cipher::encrypt_body;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let now = Instant::now();
        let mut link = Link::connect(listener.local_addr().unwrap(), 1, now).unwrap();
        let mut stats = Stats::default();
        let frames = [
            (S2C_BROWSE, browse("<meta id='tgui:windowId'>", "window=browseroutput", false)),
            (S2C_BROWSE, browse(
                "<script>window.location.href='byond://?asset_cache_confirm_arrival=7'</script>",
                "window=asset_cache_browser&file=asset_cache_send_verify.htm", false,
            )),
            (S2C_OUTPUT, output("%7B%22type%22%3A%22ping%22%7D", "browseroutput:update")),
        ];
        for (typ, body) in frames {
            let frame = Frame::new(typ, encrypt_body(&body, link.key));
            link.receive(frame, now, &mut stats).unwrap();
        }
        assert!(!stats.ready);
        assert!(!link.output.iter().any(|p| p.typ == C2S_TOPIC));
    }

    #[test]
    fn outgoing_frames_follow_the_stock_sequence() {
        assert_eq!(next_sequence(7), 0xdadb);
        assert_eq!(next_sequence(0xdadb), 0xf44d);
        assert_eq!(next_sequence(65_521), 1);
        assert_eq!(next_sequence(u16::MAX), 46_533);
    }

    #[test]
    fn fit_viewport_reads_both_control_sizes_and_resizes_the_map() {
        let config = ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            ..ServerConfig::default()
        };
        let mut server = Server::bind(config).unwrap();
        let started = Instant::now();
        let mut link = Link::connect(server.local_addr().unwrap(), 1, started).unwrap();
        let mut stats = Stats::default();
        let mut scratch = [0; 4096];
        let script = [Action::Idle(Duration::from_secs(60))];
        let mut pump = |server: &mut Server, stats: &mut Stats| {
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "winget deadline exceeded"
            );
            link.poll(Instant::now(), stats, &script, &mut scratch)
                .unwrap();
            server.poll(Duration::from_millis(1)).unwrap();
        };
        while !stats.ready {
            pump(&mut server, &mut stats);
        }
        let login = server.take_logins().pop().unwrap();
        server.bind_vm_client(login.connection, 1);
        server.send_winget_query(1, "mainwindow.split;mapwindow", "size", 101, 0);
        server.send_to_clients(
            &[1],
            S2C_WINSET,
            &winset("mainwindow.split", "splitter=60.5"),
        );
        server.send_winget_query(1, "mapwindow", "size", 102, 0);
        let mut replies = vec![];
        while replies.len() < 2 {
            pump(&mut server, &mut stats);
            replies.extend(server.take_winget_replies());
        }
        assert_eq!(
            replies,
            [
                (
                    101,
                    "mainwindow.split.size=800x600;mapwindow.size=500x600".into()
                ),
                (102, "480x600".into())
            ]
        );
    }

    #[test]
    fn timeline_counts_messages_per_second_and_keeps_interface_text() {
        let mut t = Timeline { enabled: true, ..Timeline::default() };
        t.frame(S2C_TIMING, 16, Duration::from_millis(200));
        t.frame(S2C_WINSET, 40, Duration::from_millis(2100));
        t.frame(S2C_WINSET, 52, Duration::from_millis(2900));
        t.moved(Duration::from_millis(2500));
        t.mark(2050.0, "case1");
        t.timing.push((200.0, 50, 10));
        t.interface(2100.0, S2C_WINSET, b"mainwindow.split\0splitter=60\0");
        let v = t.json();
        assert_eq!(v["per_second"]["0x0037"], json!([1, 0, 0]));
        assert_eq!(v["per_second"]["0x00a8"], json!([0, 0, 2]));
        assert_eq!(v["per_second_bytes"]["0x0037"], json!([16, 0, 0]));
        assert_eq!(v["per_second_bytes"]["0x00a8"], json!([0, 0, 92]));
        assert_eq!(v["moves_per_second"], json!([0, 0, 1]));
        assert_eq!(v["marks"], json!([[2050.0, "case1"]]));
        assert_eq!(v["timing"], json!([[200.0, 50, 10]]));
        assert_eq!(v["interface"][0][2], json!("mainwindow.split | splitter=60"));
        let mut off = Timeline::default();
        off.frame(S2C_TIMING, 16, Duration::ZERO);
        assert!(off.seconds.is_empty());
    }

    #[test]
    fn key_verb_body_parses_as_five_arg_client_verb() {
        let body = key_verb_body(42, true, "Shift", 320.0, 240.0, 640.0, 480.0);
        match parse_input(&body, true).unwrap() {
            InputCommand::Verb { id, src_kind, src_ref, args } => {
                assert_eq!((id, src_kind, src_ref), (42, 0x08, 0));
                assert_eq!(args.len(), 5);
                assert!(matches!(&args[0], VerbArg::Text(s) if s == "Shift"));
                assert!(matches!(&args[1], VerbArg::Number(n) if *n == 320.0));
                assert!(matches!(&args[4], VerbArg::Number(n) if *n == 480.0));
            }
            other => panic!("expected verb, got {other:?}"),
        }
        let script = parse_script("mark start\nkeydown Shift\nkeyup Shift 10 20 800 600\ntopic ?case=a\nstop").unwrap();
        assert_eq!(script.len(), 5);
    }

    #[test]
    fn raw_script_line_sends_hex_type_and_body() {
        let script = parse_script("raw 0081 3f6100\nraw 0016").unwrap();
        assert!(matches!(&script[0], Action::Send("raw", 0x0081, body) if body == b"?a\0"));
        assert!(matches!(&script[1], Action::Send("raw", 0x0016, body) if body.is_empty()));
        assert!(parse_script("raw 0081 3f6").is_err());
        assert!(parse_script("raw zz 00").is_err());
    }

    #[test]
    fn script_uses_the_servers_input_shapes() {
        let script = parse_script("# comment\nwalk east\nclick 1 -1\nidle 0.1\nspeak hello & goodbye\nturn west\nopen\nclose").unwrap();
        let Action::Send("walk", C2S_INPUT, bytes) = &script[0] else {
            panic!("expected walk")
        };
        assert_eq!(bytes.len(), WALK_BODY_LEN);
        assert!(matches!(
            parse_input(bytes, true),
            Some(InputCommand::Move { dir: DIR_EAST })
        ));
        assert!(matches!(&script[1], Action::Click(1, -1, "left")));
        assert!(matches!(parse_script("click 0 1 right").unwrap()[0], Action::Click(0, 1, "right")));
        assert!(matches!(&parse_script("click-screen 24 change floor").unwrap()[0],
            Action::ClickScreen(24, 24, name) if name == "change floor"));
        assert!(matches!(&parse_script("click-screen 21 8 change floor").unwrap()[0],
            Action::ClickScreen(21, 8, name) if name == "change floor"));
        let screen = click(ClickTarget::Screen(10709), "left", 24, 24);
        let Some(InputCommand::Mouse(mouse)) = parse_input(&screen, true) else { panic!("expected HUD click") };
        assert!(matches!(mouse.over, MouseValue::Atom { kind: 1, ref_id: 10709, .. }));
        assert!(matches!(mouse.location, MouseValue::Atom { kind: 0, .. }));
        assert_eq!(mouse.params, "left=1;button=left;icon-x=24;icon-y=24");
        let turf = click(ClickTarget::Turf(3, 4), "right", 16, 16);
        let Some(InputCommand::Mouse(mouse)) = parse_input(&turf, true) else { panic!("expected turf click") };
        assert!(matches!(mouse.over, MouseValue::Atom { kind: 3, x: 3, y: 4, .. }));
        assert_eq!(mouse.params, "right=1;button=right;icon-x=16;icon-y=16");
        let Action::Send("speak", C2S_TOPIC, bytes) = &script[3] else {
            panic!("expected speech")
        };
        assert_eq!(bytes, b"?rdload_action=speak&text=hello%20%26%20goodbye\0");
        for bad in [
            "walk foo",
            "click 0 2",
            "click 0 0 sideways",
            "click 0 0 right extra",
            "click-screen 0 change floor",
            "click-screen 12",
            "wait-picture",
            "idle -4",
            "idle NaN",
            "close foo",
            "",
        ] {
            assert!(parse_script(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn warm_cache_guest_links_get_unique_logins_and_marker_echoes() {
        let config = ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            ..ServerConfig::default()
        };
        let mut server = Server::bind(config).unwrap();
        let now = Instant::now();
        let mut links = Vec::new();
        let mut expected = HashSet::new();
        for id in 1..=2 {
            let (name, _) = guest_login(&format!("rdload{id:03}"));
            expected.insert(name);
            links.push((
                Link::connect(server.local_addr().unwrap(), id, now).unwrap(),
                Stats::default(),
            ));
        }
        let mut scratch = [0; 4096];
        let script =
            parse_script("idle 0\nwalk east\nclick 0 -1\nturn west\nspeak Testing\nopen\nclose")
                .unwrap();
        while links.iter().any(|(_, s)| s.actions < 6 || s.rtts == 0) {
            assert!(
                now.elapsed() < Duration::from_secs(3),
                "guest login timed out"
            );
            for (link, s) in &mut links {
                if s.actions < 6 {
                    link.next_action = now;
                }
                link.poll(Instant::now(), s, &script, &mut scratch).unwrap();
            }
            server.poll(Duration::from_millis(1)).unwrap();
        }
        let logins = server.take_logins();
        let mut received = vec![];
        let mut clicks = vec![];
        let mut commands = vec![];
        while received.len() < 8 || clicks.len() < 2 || commands.len() < 2 {
            assert!(
                now.elapsed() < Duration::from_secs(3),
                "unfinished server dispatch"
            );
            server.poll(Duration::from_millis(1)).unwrap();
            received.extend(server.take_topics());
            clicks.extend(server.take_mouse());
            commands.extend(server.take_commands());
        }
        for login in &logins {
            let topics: Vec<_> = received
                .iter()
                .filter(|t| t.connection == login.connection)
                .map(|t| t.href.as_str())
                .collect();
            assert_eq!(
                topics,
                [
                    "rdload_action=turn&direction=west",
                    "rdload_action=speak&text=Testing",
                    "rdload_action=open",
                    "rdload_action=close"
                ]
            );
            let mouse = clicks
                .iter()
                .find(|m| m.connection == login.connection)
                .unwrap();
            assert!(matches!(
                mouse.command.over,
                MouseValue::Atom {
                    kind: 3,
                    x: 4,
                    y: 4,
                    ..
                }
            ));
            assert!(commands.iter().any(|cmd| matches!(cmd,crate::net::server::ClientCommand::Move(m) if m.connection == login.connection && m.dir == DIR_EAST)));
        }
        assert_eq!(expected.len(), 2);
        assert_eq!(
            logins.iter().map(|l| l.key.clone()).collect::<HashSet<_>>(),
            expected
        );
        assert_eq!(
            logins
                .iter()
                .map(|l| l.topic.as_str())
                .collect::<HashSet<_>>(),
            ["rdload=rdload001", "rdload=rdload002"]
                .into_iter()
                .collect()
        );
    }
}
