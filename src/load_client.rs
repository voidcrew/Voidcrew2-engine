//! Headless, warm-cache players for a loopback RustDream benchmark.
mod picture;
mod sequence;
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
use sequence::SequenceLog;
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    fs,
    io::{self, Read, Write},
    net::{SocketAddr, TcpStream, ToSocketAddrs},
    path::PathBuf,
    rc::Rc,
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
  --sequence PATH      save every frame the first player receives and sends as JSON Lines,
                       numbered per visit (tests/tools/compare_visits.py compares two visits)
  --bodies             with --sequence: keep each received body in hex, and script and server
                       marks, for decoding offline (tools/vc/client_diff.py)
  --page-scripts       answer for two page scripts a real browser would run: the ready message
                       of each tgui window when its document arrives, and the arrival
                       confirmation of an asset batch
  --timeline           add per-second received counts and bytes by type (first 1800 s of
                       each link) and every timing frame (0x0037) to each player row
  --walk-log PATH      record each timed-walk request and client-observed delay to the next
                       map update / position update as JSON Lines (enables 2 ms polling)
  --walk-stagger-ms MS spread clients evenly across MS milliseconds once after wait-file
                       (default 0, preserves lockstep)
N is 1..200. Each player holds one guest identity. Output is JSON Lines on stdout.
Scripts repeat. One command per line. # begins a comment on its own line:
  walk north|south|east|west     turn north|south|east|west
  timed-walk DIR                normal walk with a per-input timestamp in the NDJSON output
  click DX DY [left|right|middle] [shift] [ctrl] [alt]
                            (each offset -1..1, relative to the server-reported position)
  click-screen [ICON-X] ICON-Y NAME  (left click a named HUD object, default X 24; requires --clients 1 --picture)
  click-object BUTTON[+shift][+ctrl][+alt] NAME
                            (click the nearest map object or mob of that name within 2 tiles;
                             requires --clients 1 --picture)
  wait-picture MARKER       (wait for a server picture marker, --clients 1 --picture required)
  pull-first-packet NAME    (read the first packet of the last matching file offer into the picture receipt)
  quit                      (send the native voluntary quit and observe the server's close reason)
  reconnect [SECONDS]       (the native voluntary quit, then a new connection with the same identity
                             SECONDS later, default 0.1; the script goes on once it is ready)
  replace                   (a new connection with the same identity while this one stays open;
                             the script goes on with the new one once it is ready)
  picture MARKER            (save the wire picture now; --clients 1 --picture required)
  raw TYPE [BODY]           (one message, type and body in hex; a probe aid)
  keydown|keyup KEY [MX MY SX SY]  (invoke /client/verb/keyDown or keyUp; 0ms delay)
  topic HREF                (send a raw client/Topic href; 0ms delay. With --page-scripts,
                             {window} in HREF is the tgui window whose document came last)
  mark LABEL                (record a timestamped mark in --timeline and --sequence; 0ms delay)
  wait-mark LABEL [SECONDS] (wait for output(\"RD_MARK LABEL ...\", \"rdmark\") from the game; after
                             SECONDS, default 120, record the timeout and go on)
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
    /// From the first game config, excluding the opening exchange and any link destination.
    game_started: bool,
    sequence: Vec<(u64, u16, usize, String)>,
    sequence_omitted: usize,
    seconds: Vec<BTreeMap<u16, (u32, u64)>>,
    moves_per_second: Vec<u32>,
    marks: Vec<(f64, String)>,
    timing: Vec<(f64, u32, u32)>,
    ready_ms: Option<f64>,
    /// Skin and window messages in arrival order: ms, type, short text.
    interface: Vec<(f64, u16, String)>,
}

impl Timeline {
    fn record_game_frame(&mut self, frame: &Frame, key: u32, elapsed: Duration) -> Result<(), String> {
        if !self.enabled { return Ok(()); }
        self.game_started |= frame.typ == S2C_CONFIG;
        if !self.game_started { return Ok(()); }
        if frame.typ == WORLD_REBOOT {
            self.game_started = false;
        }
        if self.sequence.len() >= 8192 {
            self.sequence_omitted += 1;
            return Ok(());
        }
        use sha1::{Digest, Sha1};
        let body = decrypt_body(&frame.payload, key)
            .map_err(|_| format!("timeline checksum for 0x{:04x}", frame.typ))?;
        let digest = if frame.typ == S2C_LINK { String::new() } else { format!("{:x}", Sha1::digest(&body)) };
        self.sequence.push((elapsed.as_millis() as u64, frame.typ, body.len(), digest));
        Ok(())
    }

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
            S2C_LINK => String::from("redirect"),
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
            "marks": self.marks, "interface": self.interface,
            "sequence": self.sequence, "sequence_omitted": self.sequence_omitted})
    }
}

/// Length of the native move command body that stock dd.exe accepts without an underflow.
const WALK_BODY_LEN: usize = 10;

enum Action {
    Send(&'static str, u16, Vec<u8>),
    /// Offsets, button, and the modifier parameters (`shift=1;` and so on).
    Click(i16, i16, &'static str, String),
    ClickScreen(u8, u8, String),
    ClickObject(String, &'static str, String),
    WaitMark(String, Duration),
    Key { down: bool, key: String, mx: f32, my: f32, sx: f32, sy: f32 },
    Topic(String),
    Mark(String),
    WaitFile(PathBuf),
    Stop,
    WaitPicture(String),
    PullFirstPacket(String),
    Idle(Duration),
    Reconnect(Duration),
    Replace,
    SavePicture(String),
}

/// What DreamSeeker's own Reconnect leaves between its quit and its new connection
/// (70 to 200 ms in the owner's sessions).
const RECONNECT_DELAY: Duration = Duration::from_millis(100);

/// How a link asked to be followed by the next visit.
#[derive(Clone, Copy)]
enum Successor {
    /// After a voluntary quit: this link is dropped when the new one opens.
    AfterQuit(Instant),
    /// Beside this link, which stays open until the server ends it.
    Beside,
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
    /// A movable on the map: its wire kind (1 object, 2 mob), reference and turf.
    Movable(u8, u32, u16, u16),
}

/// `modifiers` is empty or parameters ending in `;`, as `shift=1;`.
fn click(target: ClickTarget, button: &str, modifiers: &str, icon_x: u8, icon_y: u8) -> Vec<u8> {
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
        ClickTarget::Movable(kind, reference, x, y) => {
            w.u8(kind).u32le(reference).u8(3).u8(0).u8(3).u16le(x).u16le(y);
        }
    }
    w.u8(2)
        .cstr("mapwindow.map")
        .u8(2)
        .cstr(&format!("{modifiers}{button}=1;button={button};icon-x={icon_x};icon-y={icon_y}"));
    w.into_vec()
}

fn click_button(word: &str) -> Option<&'static str> {
    Some(match word {
        "left" => "left",
        "right" => "right",
        "middle" => "middle",
        _ => return None,
    })
}

fn click_modifier(word: &str) -> Option<&'static str> {
    Some(match word {
        "shift" => "shift=1;",
        "ctrl" => "ctrl=1;",
        "alt" => "alt=1;",
        _ => return None,
    })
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
            "reconnect" => Action::Reconnect(if arg.is_empty() { RECONNECT_DELAY } else { seconds(arg, 600.0)? }),
            "replace" if arg.is_empty() => Action::Replace,
            "picture" if !arg.is_empty() => Action::SavePicture(arg.to_owned()),
            "walk" | "timed-walk" | "turn" => {
                let dir = match arg {
                    "north" => DIR_NORTH,
                    "south" => DIR_SOUTH,
                    "east" => DIR_EAST,
                    "west" => DIR_WEST,
                    _ => return Err(invalid()),
                };
                if verb != "turn" {
                    // dd.exe 516.1689 reads a 10-byte move body: shorter bodies log
                    // "Network message underflow (2,N)", and a 3-byte body never moves.
                    // The direction is byte 2; the trailing bytes are left zero.
                    let mut body = vec![0; WALK_BODY_LEN];
                    body[2] = dir;
                    Action::Send(if verb == "walk" { "walk" } else { "timed-walk" }, C2S_INPUT, body)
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
                let mut words = words.peekable();
                let button = match words.peek().and_then(|word| click_button(word)) {
                    Some(button) => {
                        words.next();
                        button
                    }
                    None => "left",
                };
                let mut modifiers = String::new();
                for word in words {
                    let modifier = click_modifier(word).ok_or_else(invalid)?;
                    if modifiers.contains(modifier) {
                        return Err(invalid());
                    }
                    modifiers.push_str(modifier);
                }
                Action::Click(x, y, button, modifiers)
            }
            "click-object" => {
                let (how, name) = arg.split_once(char::is_whitespace).ok_or_else(invalid)?;
                let mut parts = how.split('+');
                let button = parts.next().and_then(click_button).ok_or_else(invalid)?;
                let mut modifiers = String::new();
                for word in parts {
                    let modifier = click_modifier(word).ok_or_else(invalid)?;
                    if modifiers.contains(modifier) {
                        return Err(invalid());
                    }
                    modifiers.push_str(modifier);
                }
                let name = name.trim();
                if name.is_empty() { return Err(invalid()); }
                Action::ClickObject(name.to_owned(), button, modifiers)
            }
            "wait-mark" => {
                let mut words = arg.split_whitespace();
                let label = words.next().ok_or_else(invalid)?;
                let limit = match words.next() {
                    Some(text) => seconds(text, 3600.0)?,
                    None => Duration::from_secs(120),
                };
                if words.next().is_some() {
                    return Err(invalid());
                }
                Action::WaitMark(label.to_owned(), limit)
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

/// What two page scripts of the game would send when this document arrives: a tgui window's
/// ready message (its document is named after the window), and the confirmation that an
/// asset batch arrived. Nothing else a page does is modelled.
fn page_script_topics(page: &[u8], options: &[u8]) -> Vec<String> {
    let mut topics = Vec::new();
    let options = String::from_utf8_lossy(options);
    let option = |name: &str| {
        options.split([';', '&']).find_map(|part| part.strip_prefix(name)?.strip_prefix('='))
    };
    if let (Some(window), Some(file)) = (option("window"), option("file"))
        && !window.is_empty()
        && file.strip_suffix(".html") == Some(window)
    {
        topics.push(format!("?tgui=1&window_id={}&type=ready", href_value(window)));
    }
    const CONFIRM: &[u8] = b"asset_cache_confirm_arrival=";
    if let Some(at) = page.windows(CONFIRM.len()).position(|w| w == CONFIRM) {
        let job: String = page[at + CONFIRM.len()..].iter().take_while(|b| b.is_ascii_digit())
            .map(|&b| char::from(b)).collect();
        if !job.is_empty() {
            topics.push(format!("?asset_cache_confirm_arrival={job}"));
        }
    }
    topics
}

/// What a pooled tgui window's page script sends when the server reuses a suspended window
/// (`output(TGUI_CREATE_MESSAGE("ping", null), "[id].browser:update")`): a `ping/reply`
/// topic so the window is marked initialised and does not get closed as a zombie after 10 s.
fn tgui_ping_window(value: &[u8], control: &[u8]) -> Option<String> {
    let window = control
        .strip_suffix(b".browser:update")
        .or_else(|| control.strip_suffix(b":update"))?;
    if !window.starts_with(b"tgui-window-") {
        return None;
    }
    let text = String::from_utf8_lossy(value).to_ascii_lowercase();
    if text.contains("%22type%22%3a%22ping%22") || text.contains("\"type\":\"ping\"") {
        Some(String::from_utf8_lossy(window).into_owned())
    } else {
        None
    }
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

struct WalkLog {
    writer: io::BufWriter<fs::File>,
}

impl WalkLog {
    fn create(path: PathBuf) -> Result<Self, String> {
        let file = fs::File::create(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(Self {
            writer: io::BufWriter::with_capacity(64 * 1024, file),
        })
    }

    fn write_row(&mut self, row: &Value) -> Result<(), String> {
        writeln!(self.writer, "{row}").map_err(|e| e.to_string())
    }

    fn flush(&mut self) -> Result<(), String> {
        self.writer.flush().map_err(|e| e.to_string())
    }
}

struct PendingWalk {
    seq: u64,
    dir: u8,
    sent_at: Instant,
    sent_ms: u64,
    first_rx_at: Option<Instant>,
    any_map_ms: Option<f64>,
    any_map_kind: Option<u16>,
}

fn is_map_update_frame(typ: u16) -> bool {
    matches!(
        typ,
        S2C_WORLDSTATE
            | S2C_INVIEW
            | S2C_CELL_REFRESH
            | S2C_MAPGRID
            | S2C_MAPGRID_DELTA
            | S2C_MAPGRID_RESIZE
    )
}

fn step_delta(prev: [Option<u16>; 2], curr: [Option<u16>; 2]) -> Option<(i32, i32)> {
    let (Some(px), Some(py), Some(cx), Some(cy)) = (prev[0], prev[1], curr[0], curr[1]) else {
        return None;
    };
    Some((i32::from(cx) - i32::from(px), i32::from(cy) - i32::from(py)))
}

fn single_step_dir(dx: i32, dy: i32) -> Option<u8> {
    match (dx, dy) {
        (1, 0) => Some(DIR_EAST),
        (-1, 0) => Some(DIR_WEST),
        (0, 1) => Some(DIR_NORTH),
        (0, -1) => Some(DIR_SOUTH),
        _ => None,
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
    walks_sent: u64,
    walks_map_updated: u64,
    walks_pos_updated: u64,
    walks_missed_map: u64,
    walks_missed_pos: u64,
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
        self.walks_sent += s.walks_sent;
        self.walks_map_updated += s.walks_map_updated;
        self.walks_pos_updated += s.walks_pos_updated;
        self.walks_missed_map += s.walks_missed_map;
        self.walks_missed_pos += s.walks_missed_pos;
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
        if self.walks_sent > 0 {
            value["walks_sent"] = self.walks_sent.into();
            value["walks_map_updated"] = self.walks_map_updated.into();
            value["walks_pos_updated"] = self.walks_pos_updated.into();
            value["walks_missed_map"] = self.walks_missed_map.into();
            value["walks_missed_pos"] = self.walks_missed_pos.into();
        }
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
    walk_dir: Option<u8>,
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
    // One connection is one visit. `reconnect` and `replace` ask for the next one.
    visit: u32,
    frames: u64,
    frame_log: Option<Rc<RefCell<SequenceLog>>>,
    successor: Option<Successor>,
    // Why this link stopped, while it waits for the moment its successor opens.
    ended: Option<String>,
    wide_verbs: bool,
    track_verbs: bool,
    verbs_by_name: HashMap<String, u32>,
    known_verb_ids: HashSet<u32>,
    requested_verb_ids: HashSet<u32>,
    finished_script: bool,
    // Marks the game sent (`output("RD_MARK label ...", "rdmark")`) that no `wait-mark` has used yet.
    server_marks: HashMap<String, u32>,
    // When the `wait-mark` the script stands on began.
    waiting_since: Option<Instant>,
    page_scripts: bool,
    /// The pooled tgui window whose document arrived last, for `{window}` in a topic line.
    last_window: Option<String>,
    /// True once this visit has answered the login `0x00cd` with `0x003c` + `0x00b7`.
    /// Stock DreamDaemon also sends `0x00cd` mid-session (e.g. when `world.maxz` grows);
    /// answering a second one with `0x00b7` makes stock re-run `/client/New()`.
    produced: bool,
    walk_log: Option<Rc<RefCell<WalkLog>>>,
    pending_walks: VecDeque<PendingWalk>,
    walk_seq: u64,
    /// One-shot phase offset applied when a client clears its first `wait-file`
    /// (or before its first walk action if no `wait-file` is present), so a
    /// cohort spreads across ticks instead of firing all walks in lockstep.
    walk_stagger: Option<Duration>,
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
                walk_dir: None,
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
            visit: 1,
            frames: 0,
            frame_log: None,
            successor: None,
            ended: None,
            wide_verbs: false,
            track_verbs: false,
            verbs_by_name: HashMap::new(),
            known_verb_ids: HashSet::new(),
            requested_verb_ids: HashSet::new(),
            finished_script: false,
            server_marks: HashMap::new(),
            waiting_since: None,
            page_scripts: false,
            last_window: None,
            produced: false,
            walk_log: None,
            pending_walks: VecDeque::new(),
            walk_seq: 0,
            walk_stagger: None,
        })
    }

    /// The next visit of the same player: a new connection with the same identity that
    /// takes over the script, the picture file and the sequence file.
    fn follow(&mut self, addr: SocketAddr, now: Instant) -> Result<Self, String> {
        let mut next = Self::connect(addr, self.id, now)?;
        next.visit = self.visit + 1;
        next.action = self.action;
        next.track_verbs = self.track_verbs;
        next.page_scripts = self.page_scripts;
        next.server_marks = std::mem::take(&mut self.server_marks);
        if next.track_verbs {
            next.appearance_bodies.get_or_insert_with(BTreeMap::new);
        }
        next.picture = self.picture.take();
        if let Some(picture) = &mut next.picture {
            picture.reboot();
        }
        if let Some(log) = self.frame_log.clone() {
            next.log_frames(log)?;
        }
        next.walk_log = self.walk_log.clone();
        next.walk_seq = self.walk_seq;
        Ok(next)
    }

    fn finish_pending_walk(
        &self,
        pw: PendingWalk,
        pos_ms: Option<f64>,
        expired: bool,
        teleport: bool,
        shutdown: bool,
        stats: &mut Stats,
    ) -> Result<(), String> {
        let has_map = pw.any_map_ms.is_some() || pos_ms.is_some();
        if has_map {
            stats.walks_map_updated += 1;
        } else if !shutdown {
            stats.walks_missed_map += 1;
        }
        if pos_ms.is_some() {
            stats.walks_pos_updated += 1;
        } else if !shutdown && !teleport {
            stats.walks_missed_pos += 1;
        }
        if let Some(log) = &self.walk_log {
            let row = json!({
                "slot": self.id,
                "seq": pw.seq,
                "dir": pw.dir,
                "sent_ms": pw.sent_ms,
                "any_map_ms": pw.any_map_ms.map(|v| (v * 1000.0).round() / 1000.0),
                "any_map_kind": pw.any_map_kind.map(|k| format!("0x{k:04x}")),
                "pos_ms": pos_ms.map(|v| (v * 1000.0).round() / 1000.0),
                "missed_map": !has_map && !shutdown,
                "expired": expired,
                "teleport": teleport,
                "shutdown": shutdown,
            });
            log.borrow_mut().write_row(&row)?;
        }
        Ok(())
    }

    fn expire_pending_walks(&mut self, now: Instant, stats: &mut Stats) -> Result<(), String> {
        while self
            .pending_walks
            .front()
            .is_some_and(|pw| now.duration_since(pw.sent_at) >= Duration::from_secs(10))
        {
            if let Some(pw) = self.pending_walks.pop_front() {
                self.finish_pending_walk(pw, None, true, false, false, stats)?;
            }
        }
        Ok(())
    }

    fn flush_pending_walks(&mut self, now: Instant, stats: &mut Stats, clean_shutdown: bool) -> Result<(), String> {
        while let Some(pw) = self.pending_walks.pop_front() {
            let in_flight = clean_shutdown && now.duration_since(pw.sent_at) < Duration::from_secs(2);
            self.finish_pending_walk(pw, None, !in_flight, false, in_flight, stats)?;
        }
        Ok(())
    }

    /// Record this link's frames in `log`, beginning with the mark of its connect.
    fn log_frames(&mut self, log: Rc<RefCell<SequenceLog>>) -> Result<(), String> {
        log.borrow_mut().mark(self.visit, "connect", "")?;
        self.frame_log = Some(log);
        Ok(())
    }

    fn record(&mut self, now: Instant, received: bool, typ: u16, wire_len: usize, body: Option<&[u8]>) -> Result<(), String> {
        if let Some(log) = &self.frame_log {
            self.frames += 1;
            let ms = now.duration_since(self.started).as_secs_f64() * 1000.0;
            log.borrow_mut().frame(self.visit, self.frames, ms, received, typ, wire_len, body)?;
        }
        Ok(())
    }

    /// A row that is not a frame, at its place among the frames of this visit.
    fn note(&self, now: Instant, event: &str, detail: &str) -> Result<(), String> {
        if let Some(log) = &self.frame_log {
            let ms = now.duration_since(self.started).as_secs_f64() * 1000.0;
            log.borrow_mut().note(self.visit, ms, event, detail)?;
        }
        Ok(())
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
            walk_dir: (action == Some("timed-walk")).then(|| body[2]),
        });
        Ok(())
    }

    fn receive(&mut self, frame: Frame, now: Instant, stats: &mut Stats) -> Result<(), String> {
        stats.timeline.record_game_frame(&frame, self.key, now.duration_since(self.started))?;
        let typ = frame.typ;
        if typ != S2C_QUIT && !self.pending_walks.is_empty() {
            for pw in &mut self.pending_walks {
                pw.first_rx_at.get_or_insert(now);
            }
        }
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
        if !self.pending_walks.is_empty() && is_map_update_frame(typ) {
            for pw in &mut self.pending_walks {
                if pw.any_map_ms.is_none() {
                    pw.any_map_ms = Some(now.duration_since(pw.sent_at).as_secs_f64() * 1000.0);
                    pw.any_map_kind = Some(typ);
                }
            }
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
                self.produced = false;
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
            S2C_CLIENT_READY if !self.produced => {
                self.produced = true;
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
                    if !self.pending_walks.is_empty()
                        && let Some((dx, dy)) = step_delta(prev, self.position)
                    {
                        if let Some(moved_dir) = single_step_dir(dx, dy) {
                            // Prefer the earliest same-dir pending walk unless an earlier walk already
                            // saw server traffic before a newer same-dir walk was sent (which means
                            // the older walk was blocked while the server was live, not a >4s freeze).
                            let mut matched_idx = None;
                            for (i, pw) in self.pending_walks.iter().enumerate() {
                                if pw.dir != moved_dir {
                                    continue;
                                }
                                match matched_idx {
                                    None => matched_idx = Some(i),
                                    Some(prev_i) => {
                                        if self.pending_walks[prev_i]
                                            .first_rx_at
                                            .is_some_and(|t| t < pw.sent_at)
                                        {
                                            matched_idx = Some(i);
                                        }
                                    }
                                }
                            }
                            if let Some(idx) = matched_idx {
                                for _ in 0..idx {
                                    if let Some(skipped) = self.pending_walks.pop_front() {
                                        self.finish_pending_walk(skipped, None, false, false, false, stats)?;
                                    }
                                }
                                if let Some(matched) = self.pending_walks.pop_front() {
                                    let pos_ms = now.duration_since(matched.sent_at).as_secs_f64() * 1000.0;
                                    self.finish_pending_walk(matched, Some(pos_ms), false, false, false, stats)?;
                                }
                            }
                        } else if dx.abs() + dy.abs() <= 4 {
                            while let Some(pw) = self.pending_walks.pop_front() {
                                let pos_ms = now.duration_since(pw.sent_at).as_secs_f64() * 1000.0;
                                self.finish_pending_walk(pw, Some(pos_ms), false, false, false, stats)?;
                            }
                        } else {
                            while let Some(pw) = self.pending_walks.pop_front() {
                                self.finish_pending_walk(pw, None, false, true, false, stats)?;
                            }
                        }
                    }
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
            S2C_BROWSE if self.page_scripts => {
                let page = r.cstr().unwrap_or_default();
                let options = r.cstr().unwrap_or_default();
                for href in page_script_topics(page, options) {
                    if let Some(window) = href.strip_prefix("?tgui=1&window_id=tgui-window-").and_then(|rest| rest.strip_suffix("&type=ready")) {
                        self.last_window = Some(format!("tgui-window-{window}"));
                    }
                    self.send(C2S_TOPIC, &topic(&href))?;
                }
            }
            S2C_OUTPUT => {
                let value = r.cstr().unwrap_or_default();
                let control = r.cstr().unwrap_or_default();
                if self.page_scripts
                    && let Some(window) = tgui_ping_window(value, control)
                {
                    self.last_window = Some(window.clone());
                    let href = format!("?tgui=1&window_id={}&type=ping/reply", href_value(&window));
                    self.send(C2S_TOPIC, &topic(&href))?;
                }
                if control == b"rdmark" {
                    let text = String::from_utf8_lossy(value);
                    let text = text.trim_end();
                    self.note(now, "server-mark", text)?;
                    if let Some(label) = text.strip_prefix("RD_MARK ").and_then(|rest| rest.split_whitespace().next()) {
                        *self.server_marks.entry(label.to_owned()).or_default() += 1;
                    }
                }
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
                        if self.frame_log.is_some() {
                            // A refusal before the login is the one frame sent in the clear.
                            let body = decrypt_body(&frame.payload, self.key).ok();
                            let body = body.as_deref().unwrap_or(&frame.payload[..]);
                            self.record(now, true, frame.typ, len, Some(body))?;
                        }
                        stats.timeline.frame(frame.typ, len, now.duration_since(self.started));
                        before = after;
                        let rx_now = Instant::now();
                        self.receive(frame, rx_now, stats)?;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.to_string()),
            }
        }
        self.expire_pending_walks(now, stats)?;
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
            if !stats.ready || self.finished_script || self.successor.is_some() || now < self.next_action {
                break;
            }
            let mut delay = Duration::from_millis(200);
            let mut advance = true;
            match &script[self.action] {
                Action::Send(name, typ, body) => {
                    if matches!(*name, "walk" | "timed-walk")
                        && let Some(stagger) = self.walk_stagger.take()
                        && !stagger.is_zero()
                    {
                        advance = false;
                        delay = stagger;
                    } else {
                        *stats.attempted.entry(name).or_default() += 1;
                        self.queue(*typ, body, Some(name))?;
                    }
                }
                Action::Click(dx, dy, button, modifiers) => {
                    *stats.attempted.entry("click").or_default() += 1;
                    let x = self.position[0].and_then(|x| x.checked_add_signed(*dx));
                    let y = self.position[1].and_then(|y| y.checked_add_signed(*dy));
                    if let (Some(x), Some(y)) = (x, y) {
                        self.queue(C2S_INPUT, &click(ClickTarget::Turf(x, y), button, modifiers, 16, 16), Some("click"))?;
                    } else {
                        *stats.unavailable.entry("click").or_default() += 1;
                    }
                }
                Action::ClickObject(name, button, modifiers) => {
                    *stats.attempted.entry("click-object").or_default() += 1;
                    let found = match (self.position, self.picture.as_ref(), self.appearance_bodies.as_ref()) {
                        ([Some(x), Some(y)], Some(picture), Some(defs)) => picture.map_object(name, defs, [x, y]),
                        _ => None,
                    };
                    if let Some((kind, reference, [x, y])) = found {
                        let body = click(ClickTarget::Movable(kind, reference, x, y), button, modifiers, 16, 16);
                        self.queue(C2S_INPUT, &body, Some("click-object"))?;
                    } else {
                        *stats.unavailable.entry("click-object").or_default() += 1;
                        self.note(now, "no-target", name)?;
                    }
                }
                Action::WaitMark(label, limit) => {
                    let since = *self.waiting_since.get_or_insert(now);
                    advance = false;
                    delay = Duration::from_millis(5);
                    if let Some(count) = self.server_marks.get_mut(label).filter(|count| **count > 0) {
                        *count -= 1;
                        advance = true;
                    } else if now.duration_since(since) >= *limit {
                        *stats.unavailable.entry("wait-mark").or_default() += 1;
                        self.note(now, "mark-timeout", label)?;
                        advance = true;
                    }
                    if advance {
                        self.waiting_since = None;
                        delay = Duration::ZERO;
                    }
                }
                Action::ClickScreen(icon_x, icon_y, name) => {
                    *stats.attempted.entry("click-screen").or_default() += 1;
                    let reference = self.picture.as_ref().zip(self.appearance_bodies.as_ref())
                        .and_then(|(picture, defs)| picture.screen_object(name, defs));
                    if let Some(reference) = reference {
                        let body = click(ClickTarget::Screen(reference), "left", "", *icon_x, *icon_y);
                        self.queue(C2S_INPUT, &body, Some("click-screen"))?;
                    } else {
                        *stats.unavailable.entry("click-screen").or_default() += 1;
                        self.note(now, "no-target", name)?;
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
                    delay = Duration::ZERO;
                    match (href.contains("{window}"), &self.last_window) {
                        (false, _) => self.queue(C2S_TOPIC, &topic(href), Some("topic"))?,
                        (true, Some(window)) => {
                            let href = href.replace("{window}", window);
                            self.queue(C2S_TOPIC, &topic(&href), Some("topic"))?;
                        }
                        (true, None) => {
                            *stats.unavailable.entry("topic").or_default() += 1;
                            self.note(now, "no-target", "{window}")?;
                        }
                    }
                }
                Action::Mark(label) => {
                    let ms = now.duration_since(self.started).as_secs_f64() * 1000.0;
                    stats.timeline.mark(ms, label);
                    self.note(now, "mark", label)?;
                    delay = Duration::ZERO;
                }
                Action::WaitFile(path) => {
                    advance = path.is_file();
                    delay = if advance {
                        self.walk_stagger.take().unwrap_or(Duration::ZERO)
                    } else {
                        Duration::from_millis(50)
                    };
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
                Action::Reconnect(wait) => {
                    *stats.attempted.entry("reconnect").or_default() += 1;
                    self.queue(C2S_QUIT, &[], Some("reconnect"))?;
                    self.successor = Some(Successor::AfterQuit(now + *wait));
                }
                Action::Replace => {
                    *stats.attempted.entry("replace").or_default() += 1;
                    *stats.sent.entry("replace").or_default() += 1;
                    stats.actions += 1;
                    self.successor = Some(Successor::Beside);
                }
                Action::SavePicture(marker) => {
                    *stats.attempted.entry("picture").or_default() += 1;
                    if let (Some(picture), Some(defs)) = (&mut self.picture, &self.appearance_bodies) {
                        picture.save(marker, defs)?;
                    } else {
                        *stats.unavailable.entry("picture").or_default() += 1;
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
            let write_start = pending.walk_dir.map(|_| std::time::SystemTime::now());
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
                        let (typ, len) = (pending.typ, pending.offset);
                        if let (Some(dir), Some(time)) = (pending.walk_dir, write_start) {
                            let sent_ms = time.duration_since(std::time::UNIX_EPOCH)
                                .map_err(|e| e.to_string())?.as_millis() as u64;
                            if self.walk_log.is_some() {
                                if self.position[0].is_some() {
                                    self.walk_seq += 1;
                                    stats.walks_sent += 1;
                                    self.pending_walks.push_back(PendingWalk {
                                        seq: self.walk_seq,
                                        dir,
                                        sent_at: Instant::now(),
                                        sent_ms,
                                        first_rx_at: None,
                                        any_map_ms: None,
                                        any_map_kind: None,
                                    });
                                    while self.pending_walks.len() > 64 {
                                        if let Some(old) = self.pending_walks.pop_front() {
                                            self.finish_pending_walk(old, None, true, false, false, stats)?;
                                        }
                                    }
                                }
                            } else {
                                emit(json!({"event": "walk_input", "slot": self.id, "dir": dir, "sent_ms": sent_ms}))?;
                            }
                        }
                        self.output.pop_front();
                        self.record(now, false, typ, len, None)?;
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
    // Links a `replace` left open, each with its own counters until the server ends it.
    replaced: Vec<(Link, Stats)>,
    stats: Stats,
    reason: Option<String>,
}

fn visit_end(label: &str, link: &Link, reason: &str, start: Instant) -> Result<(), String> {
    if let Some(log) = &link.frame_log {
        log.borrow_mut().mark(link.visit, "end", reason)?;
    }
    emit(json!({"event":"visit_end","player":label,"visit":link.visit,
        "elapsed_s":start.elapsed().as_secs_f64(),"reason":reason}))
}

impl Player {
    fn disconnect(&mut self, reason: String, start: Instant) -> Result<(), String> {
        if let Some(link) = &mut self.link {
            let _ = link.flush_pending_walks(Instant::now(), &mut self.stats, false);
        }
        emit(json!({"event":"disconnect","player":self.label,"elapsed_s":start.elapsed().as_secs_f64(),"reason":reason}))?;
        self.reason = Some(reason);
        self.link = None;
        Ok(())
    }

    /// One pass over this player's links: traffic, script, and the next visit when the
    /// script asked for one.
    fn step(&mut self, addr: SocketAddr, script: &[Action], scratch: &mut [u8], start: Instant) -> Result<(), String> {
        let mut i = 0;
        while i < self.replaced.len() {
            let (link, stats) = &mut self.replaced[i];
            match link.poll(Instant::now(), stats, script, scratch) {
                Ok(()) => i += 1,
                Err(e) => {
                    let (link, stats) = self.replaced.swap_remove(i);
                    self.stats.add(&stats);
                    visit_end(&self.label, &link, &e, start)?;
                }
            }
        }
        let Some(link) = &mut self.link else { return Ok(()) };
        let now = Instant::now();
        let was_ready = self.stats.ready;
        if link.ended.is_none() {
            match link.poll(now, &mut self.stats, script, scratch) {
                Err(e) if link.successor.is_none() => return self.disconnect(e, start),
                Err(e) => {
                    // The server's answer to the quit, or its close, ends this visit.
                    visit_end(&self.label, link, &e, start)?;
                    link.ended = Some(e);
                }
                Ok(()) if !was_ready && self.stats.ready => emit(json!({"event":"ready","player":self.label,
                    "guest":self.guest,"visit":link.visit,"elapsed_s":start.elapsed().as_secs_f64()}))?,
                Ok(()) => {}
            }
        }
        let due = match link.successor {
            Some(Successor::Beside) => true,
            Some(Successor::AfterQuit(at)) => now >= at,
            None => false,
        };
        if !due {
            return Ok(());
        }
        let mut old = self.link.take().unwrap();
        self.stats.ready = false;
        self.stats.timeline.game_started = false;
        match old.follow(addr, now) {
            Ok(next) => self.link = Some(next),
            Err(e) => self.disconnect(format!("visit {} connect: {e}", old.visit + 1), start)?,
        }
        if old.ended.is_none() {
            if matches!(old.successor, Some(Successor::Beside)) {
                self.replaced.push((old, Stats { ready: true, ..Stats::default() }));
            } else {
                // DreamSeeker closes its socket for the new connection without waiting.
                visit_end(&self.label, &old, "closed by the client for its next connection", start)?;
            }
        }
        Ok(())
    }
}

fn walk_stagger_delay(id: usize, count: usize, stagger_ms: u64) -> Option<Duration> {
    if stagger_ms == 0 || count <= 1 {
        return None;
    }
    let ms = (id.saturating_sub(1) as u64).saturating_mul(stagger_ms) / (count as u64);
    Some(Duration::from_millis(ms))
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
    let mut sequence_path = None;
    let mut walk_log_path = None;
    let mut walk_stagger_ms: u64 = 0;
    let mut timeline = false;
    let mut bodies = false;
    let mut page_scripts = false;
    while let Some(arg) = args.next() {
        if arg == "--help" || arg == "-h" {
            println!("{HELP}");
            return Ok(());
        }
        if arg == "--timeline" {
            timeline = true;
            continue;
        }
        if arg == "--bodies" {
            bodies = true;
            continue;
        }
        if arg == "--page-scripts" {
            page_scripts = true;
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
            "--sequence" => sequence_path = Some(PathBuf::from(value)),
            "--walk-log" => walk_log_path = Some(PathBuf::from(value)),
            "--walk-stagger-ms" => {
                walk_stagger_ms = value
                    .parse::<u64>()
                    .map_err(|_| "invalid --walk-stagger-ms")?;
                if walk_stagger_ms > 60_000 {
                    return Err("--walk-stagger-ms must be 0..=60000".into());
                }
            }
            _ => return Err(format!("unknown option {arg}")),
        }
    }
    let count = clients
        .filter(|n| (1..=200).contains(n))
        .ok_or("--clients must be 1..200")?;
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
    if script.iter().any(|a| matches!(a, Action::ClickScreen(..) | Action::ClickObject(..) | Action::WaitPicture(_) | Action::SavePicture(_)))
        && (count != 1 || picture_path.is_none())
    {
        return Err("screen and object clicks, picture waits and picture saves require --clients 1 and --picture".into());
    }
    if bodies && sequence_path.is_none() {
        return Err("--bodies requires --sequence".into());
    }
    let track_verbs = script.iter().any(|a| matches!(a, Action::Key { .. }));
    let fast_poll = track_verbs
        || walk_log_path.is_some()
        || script.iter().any(|a| matches!(a, Action::Idle(d) if *d < Duration::from_millis(100)));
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
    let sequence = sequence_path
        .map(|path| SequenceLog::create(path).map(|mut log| {
            if bodies { log.keep_bodies(); }
            Rc::new(RefCell::new(log))
        }))
        .transpose()?;
    let walk_log = walk_log_path
        .map(|path| WalkLog::create(path).map(|log| Rc::new(RefCell::new(log))))
        .transpose()?;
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
                        if let Some(log) = &sequence {
                            link.log_frames(log.clone())?;
                        }
                    }
                    if track_verbs {
                        link.track_verbs = true;
                        link.appearance_bodies.get_or_insert_with(BTreeMap::new);
                    }
                    link.page_scripts = page_scripts;
                    link.walk_log = walk_log.clone();
                    link.walk_stagger = walk_stagger_delay(id, count, walk_stagger_ms);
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
                replaced: Vec::new(),
                stats: Stats { timeline: Timeline { enabled: timeline, ..Timeline::default() }, ..Stats::default() },
                reason,
            });
            next_login = Instant::now() + gap;
            if id == count {
                stop_at = Some(Instant::now() + duration);
            }
        }
        for player in &mut players {
            player.step(addr, &script, &mut scratch, start)?;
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
    let shutdown_now = Instant::now();
    for p in &mut players {
        if let Some(link) = &mut p.link {
            link.flush_pending_walks(shutdown_now, &mut p.stats, true)?;
        }
        // A replaced link the server never ended still counts its traffic.
        for (mut old_link, mut stats) in std::mem::take(&mut p.replaced) {
            let _ = old_link.flush_pending_walks(shutdown_now, &mut stats, true);
            p.stats.add(&stats);
        }
        let visits = p.link.as_ref().map(|link| link.visit);
        let mut row = json!({"event":"player","player":p.label,"guest":p.guest,"ready":p.stats.ready,
            "visits":visits,"disconnect_reason":p.reason});
        p.stats.insert(&mut row, true);
        emit(row)?;
    }
    if let Some(log) = &walk_log {
        log.borrow_mut().flush()?;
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
    fn page_scripts_answer_a_tgui_document_and_an_asset_batch_and_nothing_else() {
        assert_eq!(
            page_script_topics(b"<html>", b"window=tgui-window-3;file=tgui-window-3.html;can_minimize=0;"),
            ["?tgui=1&window_id=tgui-window-3&type=ready"]
        );
        assert_eq!(
            page_script_topics(
                b"<script>window.location.href='byond://?asset_cache_confirm_arrival=7'</script>",
                b"window=asset_cache_browser&file=asset_cache_send_verify.htm",
            ),
            ["?asset_cache_confirm_arrival=7"]
        );
        // A page in a window of another name, a plain page, and a closed window.
        assert!(page_script_topics(b"<html>", b"window=lobby;file=other.html").is_empty());
        assert!(page_script_topics(b"<html>", b"window=help;size=400x300").is_empty());
        assert!(page_script_topics(b"", b"window=tgui-window-3").is_empty());
        assert_eq!(
            tgui_ping_window(b"%7b%22type%22%3a%22ping%22%2c%22payload%22%3anull%7d\n", b"tgui-window-1.browser:update"),
            Some("tgui-window-1".into())
        );
        assert!(tgui_ping_window(b"%7b%22type%22%3a%22ping/soft%22%7d\n", b"browseroutput:update").is_none());
        assert!(tgui_ping_window(b"%7b%22type%22%3a%22suspend%22%7d\n", b"tgui-window-1.browser:update").is_none());
    }

    #[test]
    fn a_server_mark_releases_the_wait_and_is_recorded_with_script_marks_and_bodies() {
        use crate::net::cipher::encrypt_body;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let path = sequence_file("marks");
        let start = Instant::now();
        let mut link = Link::connect(listener.local_addr().unwrap(), 1, start).unwrap();
        let mut log = SequenceLog::create(path.clone()).unwrap();
        log.keep_bodies();
        link.log_frames(Rc::new(RefCell::new(log))).unwrap();
        link.page_scripts = true;
        let (_peer, _) = listener.accept().unwrap();
        let mut stats = Stats { ready: true, ..Stats::default() };
        let script = parse_script("mark begin\nwait-mark landed 60\nwait-mark never 0\nmark end\nstop").unwrap();
        let mut scratch = [0; 4096];
        link.poll(start, &mut stats, &script, &mut scratch).unwrap();
        assert_eq!(link.action, 1, "the script waits for the mark");
        for (typ, body) in [
            (S2C_OUTPUT, output("RD_MARK landed 1339.5", "rdmark")),
            (S2C_BROWSE, browse("<html>", "window=tgui-window-1;file=tgui-window-1.html;", false)),
        ] {
            link.record(start, true, typ, body.len() + 5, Some(&body)).unwrap();
            link.receive(Frame::new(typ, encrypt_body(&body, link.key)), start, &mut stats).unwrap();
        }
        assert!(link.output.iter().any(|p| p.typ == C2S_TOPIC), "the tgui document is answered");
        assert_eq!(link.last_window.as_deref(), Some("tgui-window-1"));
        // Only the first S2C_CLIENT_READY triggers C2S_RESDECLARE + C2S_PRODUCED.
        link.receive(Frame::new(S2C_CLIENT_READY, encrypt_body(&[], link.key)), start, &mut stats).unwrap();
        link.receive(Frame::new(S2C_CLIENT_READY, encrypt_body(&[], link.key)), start, &mut stats).unwrap();
        assert_eq!(link.output.iter().filter(|p| p.typ == C2S_PRODUCED).count(), 1);
        let ping = output("%7b%22type%22%3a%22ping%22%2c%22payload%22%3anull%7d", "tgui-window-2.browser:update");
        link.receive(Frame::new(S2C_OUTPUT, encrypt_body(&ping, link.key)), start, &mut stats).unwrap();
        assert_eq!(link.last_window.as_deref(), Some("tgui-window-2"));
        link.next_action = start;
        link.poll(start, &mut stats, &script, &mut scratch).unwrap();
        assert!(link.finished_script, "both waits ended: one by its mark, one by its limit");
        assert_eq!(stats.unavailable.get("wait-mark"), Some(&1));
        drop(link);
        let text = fs::read_to_string(&path).unwrap();
        fs::remove_file(&path).unwrap();
        let rows: Vec<Value> = text.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        let events: Vec<_> = rows.iter().filter_map(|row| Some((row["event"].as_str()?, row["detail"].as_str()?))).collect();
        assert_eq!(events, [("connect", ""), ("mark", "begin"), ("server-mark", "RD_MARK landed 1339.5"),
            ("mark-timeout", "never"), ("mark", "end")]);
        let page = rows.iter().find(|row| row["type"] == "0x0084").unwrap();
        let body = browse("<html>", "window=tgui-window-1;file=tgui-window-1.html;", false);
        assert_eq!(page["hex"].as_str().unwrap(), body.iter().map(|b| format!("{b:02x}")).collect::<String>());
        assert_eq!(page["key"], "window=tgui-window-1;file=tgui-window-1.html; | page 6 bytes");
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
        assert!(matches!(&parse_script("timed-walk east").unwrap()[0],
            Action::Send("timed-walk", C2S_INPUT, traced) if traced == bytes));
        assert!(matches!(&script[1], Action::Click(1, -1, "left", modifiers) if modifiers.is_empty()));
        assert!(matches!(&parse_script("click 0 1 right").unwrap()[0], Action::Click(0, 1, "right", modifiers) if modifiers.is_empty()));
        assert!(matches!(&parse_script("click 1 0 shift").unwrap()[0],
            Action::Click(1, 0, "left", modifiers) if modifiers == "shift=1;"));
        assert!(matches!(&parse_script("click 1 0 middle ctrl alt").unwrap()[0],
            Action::Click(1, 0, "middle", modifiers) if modifiers == "ctrl=1;alt=1;"));
        assert!(matches!(&parse_script("click-object left+shift the wrench").unwrap()[0],
            Action::ClickObject(name, "left", modifiers) if name == "the wrench" && modifiers == "shift=1;"));
        assert!(matches!(&parse_script("wait-mark seated").unwrap()[0],
            Action::WaitMark(label, limit) if label == "seated" && *limit == Duration::from_secs(120)));
        assert!(matches!(&parse_script("wait-mark landed 300").unwrap()[0],
            Action::WaitMark(label, limit) if label == "landed" && *limit == Duration::from_secs(300)));
        let examine = click(ClickTarget::Turf(3, 4), "left", "shift=1;", 16, 16);
        let Some(InputCommand::Mouse(mouse)) = parse_input(&examine, true) else { panic!("expected turf click") };
        assert_eq!(mouse.params, "shift=1;left=1;button=left;icon-x=16;icon-y=16");
        let item = click(ClickTarget::Movable(1, 77, 3, 4), "left", "", 16, 16);
        let Some(InputCommand::Mouse(mouse)) = parse_input(&item, true) else { panic!("expected object click") };
        assert!(matches!(mouse.over, MouseValue::Atom { kind: 1, ref_id: 77, .. }));
        assert!(matches!(mouse.location, MouseValue::Atom { kind: 3, x: 3, y: 4, .. }));
        assert!(matches!(&parse_script("click-screen 24 change floor").unwrap()[0],
            Action::ClickScreen(24, 24, name) if name == "change floor"));
        assert!(matches!(&parse_script("click-screen 21 8 change floor").unwrap()[0],
            Action::ClickScreen(21, 8, name) if name == "change floor"));
        let screen = click(ClickTarget::Screen(10709), "left", "", 24, 24);
        let Some(InputCommand::Mouse(mouse)) = parse_input(&screen, true) else { panic!("expected HUD click") };
        assert!(matches!(mouse.over, MouseValue::Atom { kind: 1, ref_id: 10709, .. }));
        assert!(matches!(mouse.location, MouseValue::Atom { kind: 0, .. }));
        assert_eq!(mouse.params, "left=1;button=left;icon-x=24;icon-y=24");
        let turf = click(ClickTarget::Turf(3, 4), "right", "", 16, 16);
        let Some(InputCommand::Mouse(mouse)) = parse_input(&turf, true) else { panic!("expected turf click") };
        assert!(matches!(mouse.over, MouseValue::Atom { kind: 3, x: 3, y: 4, .. }));
        assert_eq!(mouse.params, "right=1;button=right;icon-x=16;icon-y=16");
        let Action::Send("speak", C2S_TOPIC, bytes) = &script[3] else {
            panic!("expected speech")
        };
        assert_eq!(bytes, b"?rdload_action=speak&text=hello%20%26%20goodbye\0");
        let visits = parse_script("reconnect\nreconnect 2.5\nreplace\npicture after return").unwrap();
        assert!(matches!(visits[0], Action::Reconnect(wait) if wait == RECONNECT_DELAY));
        assert!(matches!(visits[1], Action::Reconnect(wait) if wait == Duration::from_millis(2500)));
        assert!(matches!(visits[2], Action::Replace));
        assert!(matches!(&visits[3], Action::SavePicture(marker) if marker == "after return"));
        for bad in [
            "walk foo",
            "click 0 2",
            "click 0 0 sideways",
            "click 0 0 shift shift",
            "click 0 0 shift left",
            "click-object left",
            "click-object up the wrench",
            "click-object left+meta the wrench",
            "wait-mark",
            "wait-mark a b c",
            "wait-mark a 4000",
            "click 0 0 right extra",
            "click-screen 0 change floor",
            "click-screen 12",
            "wait-picture",
            "picture",
            "replace now",
            "reconnect soon",
            "reconnect 601",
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

    fn sequence_file(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("rustyond-sequence-{}-{name}.jsonl", std::process::id()))
    }

    fn one_player(server: &Server, sequence: &std::path::Path) -> Player {
        let (guest, _) = guest_login("rdload001");
        let mut link = Link::connect(server.local_addr().unwrap(), 1, Instant::now()).unwrap();
        let log = SequenceLog::create(sequence.to_owned()).unwrap();
        link.log_frames(Rc::new(RefCell::new(log))).unwrap();
        Player { label: "rdload001".into(), guest, link: Some(link), replaced: Vec::new(), stats: Stats::default(), reason: None }
    }

    /// Rows of the sequence file: (visit, direction or event, type or detail).
    fn sequence_rows(path: &std::path::Path) -> Vec<(u64, String, String)> {
        let text = fs::read_to_string(path).unwrap();
        fs::remove_file(path).unwrap();
        text.lines()
            .map(|line| {
                let row: Value = serde_json::from_str(line).unwrap();
                let visit = row["visit"].as_u64().unwrap();
                match row["event"].as_str() {
                    Some(event) => (visit, event.to_owned(), row["detail"].as_str().unwrap().to_owned()),
                    None => (visit, row["dir"].as_str().unwrap().to_owned(), row["type"].as_str().unwrap().to_owned()),
                }
            })
            .collect()
    }

    /// The frames a visit received up to its player binding, in order.
    fn join_frames(rows: &[(u64, String, String)], visit: u64) -> Vec<String> {
        let received: Vec<_> = rows.iter().filter(|r| r.0 == visit && r.1 == "s2c").map(|r| r.2.clone()).collect();
        let bound = received.iter().position(|typ| typ == "0x0071").expect("visit was bound to a player");
        received[..=bound].to_vec()
    }

    #[test]
    fn reconnect_quits_and_returns_as_the_same_player_on_a_new_visit() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let addr = server.local_addr().unwrap();
        let path = sequence_file("reconnect");
        let mut player = one_player(&server, &path);
        let script = parse_script("reconnect 0.02\nidle 60").unwrap();
        let start = Instant::now();
        let mut scratch = [0; 4096];
        let mut logins = Vec::new();
        while !(player.stats.ready && player.link.as_ref().is_some_and(|link| link.visit == 2)) {
            assert!(start.elapsed() < Duration::from_secs(5), "no second visit: {:?}", player.reason);
            player.step(addr, &script, &mut scratch, start).unwrap();
            server.poll(Duration::from_millis(1)).unwrap();
            logins.extend(server.take_logins());
        }
        assert_eq!(logins.len(), 2);
        assert_eq!(logins[0].key, logins[1].key);
        assert_eq!(logins[0].computer_id, logins[1].computer_id);
        assert_eq!(logins[1].topic, "rdload=rdload001");
        assert_ne!(logins[0].connection, logins[1].connection);
        assert!(player.reason.is_none() && player.replaced.is_empty());
        assert_eq!(player.stats.sent.get("reconnect"), Some(&1));
        // The script went on with the line after the reconnect instead of starting over.
        assert_eq!(player.stats.attempted.get("reconnect"), Some(&1));
        assert_eq!(player.stats.attempted.get("idle"), Some(&1));
        drop(player);
        let rows = sequence_rows(&path);
        assert!(rows.iter().any(|r| r.0 == 1 && r.1 == "c2s" && r.2 == "0x0000"), "the quit is recorded");
        assert!(rows.iter().any(|r| r.0 == 1 && r.1 == "end"), "the first visit's end is recorded");
        assert_eq!(rows.iter().filter(|r| r.1 == "connect").map(|r| r.0).collect::<Vec<_>>(), [1, 2]);
        let first = join_frames(&rows, 1);
        assert!(first.len() > 8, "{first:?}");
        assert_eq!(first, join_frames(&rows, 2), "a return is sent what a first join is sent, in order");
    }

    #[test]
    fn replace_opens_the_next_visit_beside_the_link_the_server_then_ends() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let addr = server.local_addr().unwrap();
        let path = sequence_file("replace");
        let mut player = one_player(&server, &path);
        // The idle keeps the first link's opening keepalive in an earlier tick than the return.
        let script = parse_script("idle 0.05\nreplace\nidle 60").unwrap();
        let start = Instant::now();
        let mut scratch = [0; 4096];
        let mut logins = Vec::new();
        let mut resolved = false;
        let mut tick = 0;
        while !(resolved && player.stats.ready && player.replaced.is_empty()) {
            assert!(start.elapsed() < Duration::from_secs(5), "replacement did not finish: {:?}", player.reason);
            tick += 1;
            server.set_tick(tick);
            player.step(addr, &script, &mut scratch, start).unwrap();
            server.poll(Duration::from_millis(1)).unwrap();
            logins.extend(server.take_logins());
            if logins.len() == 2 && !resolved {
                assert_eq!(player.replaced.len(), 1, "the first link is still open beside the new one");
                assert!(server.resolve_duplicate_key(logins[1].connection).keep_new);
                resolved = true;
            }
        }
        assert_eq!(logins[0].key, logins[1].key);
        assert!(player.reason.is_none());
        assert_eq!(player.link.as_ref().unwrap().visit, 2);
        assert_eq!(player.stats.sent.get("replace"), Some(&1));
        drop(player);
        let rows = sequence_rows(&path);
        let end = rows.iter().find(|r| r.0 == 1 && r.1 == "end").expect("the replaced link's end is recorded");
        assert!(end.2.contains("reason Some(3)"), "{end:?}");
        assert_eq!(join_frames(&rows, 1), join_frames(&rows, 2));
    }

    #[test]
    fn walk_log_tracks_single_coalesced_teleport_and_missed_updates() {
        use crate::net::cipher::encrypt_body;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let t0 = Instant::now();
        let mut link = Link::connect(listener.local_addr().unwrap(), 7, t0).unwrap();
        let path = std::env::temp_dir().join(format!("rustyond-walklog-{}.ndjson", std::process::id()));
        let log = Rc::new(RefCell::new(WalkLog::create(path.clone()).unwrap()));
        link.walk_log = Some(log.clone());
        link.position = [Some(10), Some(10)];
        let mut stats = Stats::default();

        let make_ws = |x: Option<u16>, y: Option<u16>, key: u32| {
            let mut flags = 0u8;
            let mut w = Writer::new();
            if x.is_some() { flags |= 0x02; }
            if y.is_some() { flags |= 0x04; }
            w.u8(flags);
            if let Some(xv) = x { w.u16le(xv).u16le(0); }
            if let Some(yv) = y { w.u16le(yv).u16le(0); }
            Frame::new(S2C_WORLDSTATE, encrypt_body(&w.finish(), key))
        };

        // 1. Single step east: S2C_INVIEW at +25ms, S2C_WORLDSTATE (+1 X) at +60ms.
        link.pending_walks.push_back(PendingWalk {
            seq: 1, dir: DIR_EAST, sent_at: t0, sent_ms: 1000, first_rx_at: None, any_map_ms: None, any_map_kind: None,
        });
        stats.walks_sent += 1;
        link.receive(Frame::new(S2C_INVIEW, vec![0; 4]), t0 + Duration::from_millis(25), &mut stats).unwrap();
        link.receive(make_ws(Some(11), None, link.key), t0 + Duration::from_millis(60), &mut stats).unwrap();
        assert!(link.pending_walks.is_empty());

        // 2. Coalesced two-step move (north + west) answered together at +180ms.
        link.pending_walks.push_back(PendingWalk {
            seq: 2, dir: DIR_NORTH, sent_at: t0 + Duration::from_millis(100), sent_ms: 1100, first_rx_at: None, any_map_ms: None, any_map_kind: None,
        });
        link.pending_walks.push_back(PendingWalk {
            seq: 3, dir: DIR_WEST, sent_at: t0 + Duration::from_millis(200), sent_ms: 1200, first_rx_at: None, any_map_ms: None, any_map_kind: None,
        });
        stats.walks_sent += 2;
        link.receive(make_ws(Some(10), Some(11), link.key), t0 + Duration::from_millis(280), &mut stats).unwrap();
        assert!(link.pending_walks.is_empty());

        // 3. Large teleport (+50 X) does not forge a walk latency.
        link.pending_walks.push_back(PendingWalk {
            seq: 4, dir: DIR_SOUTH, sent_at: t0 + Duration::from_millis(300), sent_ms: 1300, first_rx_at: None, any_map_ms: None, any_map_kind: None,
        });
        stats.walks_sent += 1;
        link.receive(make_ws(Some(60), None, link.key), t0 + Duration::from_millis(310), &mut stats).unwrap();
        assert!(link.pending_walks.is_empty());

        // 4. Unanswered walk expires after 10s as missed_map.
        link.pending_walks.push_back(PendingWalk {
            seq: 5, dir: DIR_EAST, sent_at: t0 + Duration::from_millis(400), sent_ms: 1400, first_rx_at: None, any_map_ms: None, any_map_kind: None,
        });
        stats.walks_sent += 1;
        link.expire_pending_walks(t0 + Duration::from_secs(11), &mut stats).unwrap();
        assert!(link.pending_walks.is_empty());

        // 5. Blocked 4-step cycle on a live server followed by a live east step in 25ms
        // must report 25ms (not 4025ms) and flush the stale walks without permanent drift.
        let t_blk = t0 + Duration::from_secs(20);
        for (i, d) in [DIR_EAST, DIR_NORTH, DIR_WEST, DIR_SOUTH].into_iter().enumerate() {
            link.pending_walks.push_back(PendingWalk {
                seq: 6 + i as u64, dir: d, sent_at: t_blk + Duration::from_secs(i as u64), sent_ms: 20_000 + i as u64 * 1000,
                first_rx_at: None, any_map_ms: None, any_map_kind: None,
            });
            stats.walks_sent += 1;
            // Server is alive and sends a frame between blocked steps.
            link.receive(Frame::new(S2C_INVIEW, vec![0; 4]), t_blk + Duration::from_secs(i as u64) + Duration::from_millis(50), &mut stats).unwrap();
        }
        link.pending_walks.push_back(PendingWalk {
            seq: 10, dir: DIR_EAST, sent_at: t_blk + Duration::from_secs(4), sent_ms: 24_000,
            first_rx_at: None, any_map_ms: None, any_map_kind: None,
        });
        stats.walks_sent += 1;
        link.receive(make_ws(Some(61), None, link.key), t_blk + Duration::from_millis(4025), &mut stats).unwrap();
        assert!(link.pending_walks.is_empty());

        // 6. Genuine 5-second total server freeze (no server frames at all during the freeze):
        // must match the oldest east walk and report 5000ms, not 1000ms.
        let t_frz = t0 + Duration::from_secs(40);
        for (i, d) in [DIR_EAST, DIR_NORTH, DIR_WEST, DIR_SOUTH, DIR_EAST].into_iter().enumerate() {
            link.pending_walks.push_back(PendingWalk {
                seq: 11 + i as u64, dir: d, sent_at: t_frz + Duration::from_secs(i as u64), sent_ms: 40_000 + i as u64 * 1000,
                first_rx_at: None, any_map_ms: None, any_map_kind: None,
            });
            stats.walks_sent += 1;
        }
        link.receive(make_ws(Some(62), None, link.key), t_frz + Duration::from_secs(5), &mut stats).unwrap();
        link.flush_pending_walks(t_frz + Duration::from_secs(5), &mut stats, true).unwrap();

        log.borrow_mut().flush().unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let _ = fs::remove_file(&path);
        let rows: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(rows.len(), 15);
        assert_eq!(rows[0]["any_map_ms"].as_f64(), Some(25.0));
        assert_eq!(rows[0]["pos_ms"].as_f64(), Some(60.0));
        assert_eq!(rows[0]["missed_map"].as_bool(), Some(false));
        assert_eq!(rows[1]["pos_ms"].as_f64(), Some(180.0));
        assert_eq!(rows[2]["pos_ms"].as_f64(), Some(80.0));
        assert_eq!(rows[3]["teleport"].as_bool(), Some(true));
        assert!(rows[3]["pos_ms"].is_null());
        assert_eq!(rows[4]["missed_map"].as_bool(), Some(true));
        assert_eq!(rows[4]["expired"].as_bool(), Some(true));
        // Blocked 4-step cycle rows[5..9] flushed without pos_ms; live east rows[9] reports 25ms.
        for r in &rows[5..9] {
            assert!(r["pos_ms"].is_null(), "stale blocked walk should not fabricate latency: {r}");
        }
        assert_eq!(rows[9]["seq"].as_u64(), Some(10));
        assert_eq!(rows[9]["pos_ms"].as_f64(), Some(25.0));
        // Genuine 5s freeze matches oldest east walk (seq 11) with pos_ms=5000ms.
        assert_eq!(rows[10]["seq"].as_u64(), Some(11));
        assert_eq!(rows[10]["pos_ms"].as_f64(), Some(5000.0));
        assert_eq!(stats.walks_sent, 15);
        assert_eq!(stats.walks_map_updated, 14);
        assert_eq!(stats.walks_pos_updated, 5);
        assert_eq!(stats.walks_missed_map, 1);
        assert_eq!(stats.walks_missed_pos, 8);
    }

    #[test]
    fn walk_stagger_spreads_clients_evenly_and_preserves_lockstep_at_zero() {
        assert_eq!(walk_stagger_delay(1, 60, 0), None);
        assert_eq!(walk_stagger_delay(60, 60, 0), None);
        assert_eq!(walk_stagger_delay(1, 1, 1000), None);
        let delays: Vec<u64> = (1..=60)
            .map(|id| walk_stagger_delay(id, 60, 1000).unwrap().as_millis() as u64)
            .collect();
        assert_eq!(delays[0], 0);
        assert_eq!(delays[30], 500);
        assert_eq!(delays[59], 983);
        // Every 50ms tick bucket receives exactly 3 of the 60 clients.
        let mut buckets = [0usize; 20];
        for ms in delays {
            buckets[(ms / 50) as usize] += 1;
        }
        assert!(buckets.iter().all(|&n| n == 3), "expected uniform 3 clients/tick, got {buckets:?}");
    }
}
