//! Single-threaded TCP game server. One thread owns the listener and every
//! client socket (all non-blocking), so no locks are needed and the VM on the
//! main thread can drive it between polls.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
#[cfg(test)]
use std::net::TcpListener;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::appearance::{
    referenced_appids, referenced_appids_and_verbs, referenced_verb_ids, wide_verb_ids,
    AppearanceRecord,
};
use super::bytes::{le32, Writer};
use super::cipher::{decrypt_body, encrypt_body};
use super::client_limits::{ClientDropCounters, ClientLimits, LimitLog, TokenBucket};
use super::frame::{encode_frame, C2sFrameReader, C2sMode, Frame};
use super::handshake::{make_reply_plain, Handshake, nonce_for_key, session_key};
use super::images::WireImage;
use super::messages::*;
use super::resource::{
    make_bundle_offer, make_data, make_empty_bundle_offer, BundleStream, SharedBundleFile,
    EMPTY_LOAD_RSC_GZIP,
};
use super::snapshot::Looks;
use super::ids::Table;
use super::view::{ClientView, ViewTarget};
use super::wire::{
    animation_appearance_body, eye_state_for_vm, image_appearance_body, live_object_kind,
    map_appearance_body, screen_appearance_body, EyeRef, EyeState, LiveOverlays, SelfRec,
    SelfRecordMode, Viewport, VisionDelta, VisionSent, WireHud, WireHudDiff, WireObject, WireRefMap, WireWorld,
};
use super::animate::WireAnimStep;
use super::world;
use crate::runtime::{MapMutation, Val, Vm};

/// Stock DD streams resource bundles in ~512 KiB packets. Small chunks work on
/// the wire but need tens of thousands of client pulls for TG's RSC.
const RES_CHUNK: usize = 512 * 1024;
/// Recent `/client` appearances kept pinned per connection so toggling
/// `mouse_pointer_icon` (e.g. Shift-examine), `color`, or `verbs` across ticks
/// rebinds the cached appid with `0x0038` instead of freeing, recycling, and
/// resending the full `/client` `0x0026`.
const CLIENT_DESKTOP_CACHE_LIMIT: usize = 8;
/// DD's empty obj/mob table refresh after an image or animation changes a
/// client's view: flags 1 and all ten record counts zero (byond-re 101e6040,
/// 101e4d00, 101d5b40). The client re-evaluates the cached appearances without
/// a movement or a full viewport resend.
const EMPTY_TABLE_BODY: [u8; 12] = [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
/// One `0x00f0` to send: the steps recorded by one animate() call, or the whole
/// list when a client starts holding an animated object. `continued` is DD's
/// `is_chain`, so a continued call writes chain byte 0.
struct AnimFrame {
    call_id: u64,
    continued: bool,
    steps: Vec<WireAnimStep>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TerrainAnimation {
    Turf(u16, u16, u16),
    Area(u32),
}

impl TerrainAnimation {
    fn target(self, link: &MapLink, width: u16, height: u16) -> Option<(u8, u32, u16)> {
        match self {
            Self::Turf(x, y, z) if x < width && y < height
                && (link.caches_cell(x, y, z) || link.vis_remote.contains_key(&(x, y, z))) => {
                let cell = (u64::from(z) * u64::from(height) + u64::from(y)) * u64::from(width) + u64::from(x);
                Some((1, cell.try_into().ok()?, 0))
            }
            Self::Area(index) if link.areas_bound.contains(&index) => Some((4, index, 0)),
            _ => None,
        }
    }
}
/// A `client.images` frame held until the net pass reaches its VM order. Adds,
/// modifies and deletes travel through a different queue than `0x00f0`, so
/// buffering them is what keeps an old message's fade ahead of a new message's
/// image create.
struct PendingImageFrame {
    order: u64,
    /// Effective send clock of an explicit image add, which can precede the
    /// viewer's first drawable map pass.
    added_at: Option<f64>,
    conn: u64,
    frame: super::images::Out,
    /// Atom records named by this frame's `vis_contents`, sent after it. Stock
    /// DD emits `0x0033`/`0x0035` before the child appearance and table frames.
    children: Vec<WireObject>,
    /// Image-only children this frame's deletes take out of view. Computed from
    /// the live image list after replay, so a child still named by another
    /// image is kept; sent with the `0x0034`, as DD's later rescan does.
    retracted: Option<Arc<std::sync::OnceLock<Vec<ImageRetraction>>>>,
}

/// One image child record taken out of a connection's view.
#[derive(Clone, Copy, Debug)]
struct ImageRetraction {
    object: u32,
    table: Table,
    reference: u32,
    key: u16,
}
/// Pre-map timing frame: `[tick ms][client frame ms]`. dd.exe's world settings
/// send `[100][100]` for a 10 fps world; a live `client.fps` / `client.tick_lag`
/// write sends the follow-up frame with the client's own rate. The `[tick][10]`
/// seen in stock TG is exactly its `/client/New` `fps = 100` write, so it must
/// come from the VM hook rather than be hardcoded here.
fn init_timing(tick_ms: u32) -> Vec<u8> {
    let mut out = tick_ms.to_le_bytes().to_vec();
    out.extend_from_slice(&tick_ms.to_le_bytes());
    out
}
/// Stock DreamSeeker holds a skin-dependent winget for up to three seconds and
/// then refuses it with an empty answer. Mirror that deadline so a proc parked
/// on a query the desktop client never answers cannot stall the UI forever.
/// How long a `winget`/`winexists` query may wait for its answer. The client
/// answers everything eventually, but a client that is busy pulling resource
/// bundles answers late â€” stock TG's login asks seven `winexists` while the
/// resource stream is still running, and those replies land well over three
/// seconds later. Timing them out resumed the parked proc with an empty string,
/// and `winexists` maps that to "control does not exist", which is what made TG
/// fall back to custom-skin mode with dead tgui panes. The proc must wait for
/// the real answer, so this is a safety net for a dead client, not a poll.
const WINGET_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a client that has asked for the world (`0x00b7`) waits for the VM
/// to place its mob before the burst goes out anyway. A mob that never reaches
/// a turf must not leave the connection without a map, skin or UI forever.
const BURST_WAIT: Duration = Duration::from_secs(10);

fn wire_log_enabled() -> bool {
    crate::net::trace("net")
}

/// `RUSTYOND_DEBUG_DROP_DELAY_MS`: forget the appearances of a client's `0x0073` only this
/// long after it arrives. The engine then names appearances the client has already freed,
/// which is what happens for a moment when such a report and a map burst cross on the wire:
/// the switch makes that moment last, so the client's reaction can be watched. Debug only.
fn debug_drop_delay() -> Option<Duration> {
    static DELAY: std::sync::OnceLock<Option<Duration>> = std::sync::OnceLock::new();
    *DELAY.get_or_init(|| {
        std::env::var("RUSTYOND_DEBUG_DROP_DELAY_MS").ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|ms| *ms > 0)
            .map(Duration::from_millis)
    })
}

/// What to do for a client that has dropped an appearance which the turf of a map cell
/// needs, its own or one it lists: after each of the client's reports
/// (`MapLink::repair_screen`), and when a map frame names the cell
/// (`MapLink::ensure_turf_look`).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum MissedLooks {
    /// Nothing in either case, as DD does.
    Stock,
    /// Send the turf's appearance again after what it lists; after a report, without
    /// naming the cells again.
    Resend,
    /// After a report also name again the map cells that show it (the default).
    Repair,
}

/// `RUSTYOND_DEBUG_MISSED_LOOKS=stock|resend`: see `MissedLooks`. Debug only: for watching
/// what a client draws under each rule with one build.
fn missed_looks() -> MissedLooks {
    static MODE: std::sync::OnceLock<MissedLooks> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("RUSTYOND_DEBUG_MISSED_LOOKS").as_deref() {
        Ok("stock") => MissedLooks::Stock,
        Ok("resend") => MissedLooks::Resend,
        _ => MissedLooks::Repair,
    })
}

/// `RUSTYOND_DEBUG_MISSED_LOOKS_DELAY_MS`: let `MapLink::repair_screen` answer a report only
/// this long after it arrives. A real client can then be pictured drawing a turf without
/// its overlay and, on the same visit, drawing it whole once the answer arrives. Debug only.
fn missed_looks_delay_ms() -> u32 {
    static DELAY: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *DELAY.get_or_init(|| {
        std::env::var("RUSTYOND_DEBUG_MISSED_LOOKS_DELAY_MS").ok()
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or(0)
    })
}

mod capture;
mod ui_trace;
mod link_trace;
pub use ui_trace::topic_result;
mod intake;
mod map_link;
mod map_tick;
mod remote_turfs;
use map_tick::{MapJournal, MapPlan};

#[path = "server_lifecycle.rs"]
mod lifecycle;
pub use lifecycle::{quit, TopicReply};
#[cfg(test)]
pub(super) use lifecycle::parse_world_topic;

fn hex_dump(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 3);
    for x in b {
        s.push_str(&format!("{x:02x} "));
    }
    s
}

/// Read the icon resource ordinal from a generated `0x0026` record:
/// `[id u32][name\0][suffix\0][icon u32]`. Used as the fallback when a
/// flick target is a map atom with no `client.screen` placement.
fn appearance_icon(body: &[u8]) -> u32 {
    let Some(rest) = body.get(4..) else { return 0xffff };
    let Some(name_end) = rest.iter().position(|&b| b == 0) else { return 0xffff };
    let after_name = 4 + name_end + 1;
    let Some(suffix_len) = body.get(after_name..).and_then(|r| r.iter().position(|&b| b == 0)) else {
        return 0xffff;
    };
    let icon_at = after_name + suffix_len + 1;
    body.get(icon_at..icon_at + 4).and_then(le32).unwrap_or(0xffff)
}

/// DD drops one leading `#` or `?` from a topic href (c2s `0x0081`) and from
/// the connect URL's query in the login body before `client/Topic` sees it.
fn strip_topic_lead(s: &str) -> &str {
    s.strip_prefix(|c| c == '#' || c == '?').unwrap_or(s)
}

/// The `0x0081` body is a NUL-terminated href. Reject bodies whose href
/// exceeds `max_len` bytes before allocating; the VM's `params2list` performs
/// BYOND's percent/plus decoding when it builds href_list.
fn parse_topic_href(body: &[u8], max_len: usize) -> Option<String> {
    let probe = body.len().min(max_len.saturating_add(1));
    let end = match body[..probe].iter().position(|&b| b == 0) {
        Some(pos) => pos,
        None if body.len() <= max_len => body.len(),
        None => return None,
    };
    if end > max_len {
        return None;
    }
    Some(strip_topic_lead(&String::from_utf8_lossy(&body[..end])).to_owned())
}

#[cfg(test)]
pub(super) fn topic_href(body: &[u8]) -> String {
    parse_topic_href(body, super::client_limits::DEFAULT_MAX_TOPIC_BYTES).unwrap_or_default()
}

/// What a `0x001a` login body says about the connecting client.
#[derive(Debug, PartialEq)]
pub(super) struct LoginCredential {
    /// The connect URL's query (`byond://host:port?TopicData`), with one
    /// leading `#`/`?` dropped. DD hands it to `client/New(TopicData)` and on
    /// to `client/Topic`; it is never the key.
    pub(super) topic: String,
    /// `client.computer_id`: the resource CRC (CRC-32/XFER) of the lowercase
    /// hex of the credential's machine digest.
    pub(super) computer_id: u32,
    /// The credential's guest check word equals `CRC("Guest" + hex)`. DD
    /// refuses a guest key record without it (`0x0000` reason 6).
    pub(super) guest_check: bool,
    /// Recognized guest record with a distinct mode byte before its tail.
    guest_record: bool,
    /// Account name decoded from a mode-0 member record. This is the key DD
    /// uses before hub certification; it is not authenticated.
    pub(super) account_key: Option<String>,
    /// Normalized BYOND gender from the `|gender` suffix of a mode-0 member
    /// record (`"neuter"`, `"male"`, `"female"`, `"plural"`).
    pub(super) account_gender: String,
}

/// The fixed Tfm key applied to mode-0 account records before the world-domain
/// key (byondcore.dll VA 0x103b8790).
const LOGIN_TFM_KEY: &[u8] = &[0x3c, 0x7c, 0x33, 0x5e, 0x0a, 0x71, 0x0d, 0x5b];

/// DD's `Buf_AddIndexBytes` (102bade0): `domain[i] += i`. The transformed
/// bytes are the second Tfm key for login records; DD keeps at most 255.
pub(crate) fn login_domain_key(domain: &[u8]) -> Vec<u8> {
    domain.iter().take(u8::MAX as usize).enumerate()
        .map(|(i, &b)| b.wrapping_add(i as u8))
        .collect()
}

/// Inverse of `maybe_Tfm_DecodeWithKey` (102bae60). The key index starts on
/// the last byte, and both the running sum and byte arithmetic wrap at 8 bits.
fn tfm_decode(data: &mut [u8], key: &[u8]) {
    if key.is_empty() {
        return;
    }
    let mut sum = 0u8;
    let mut key_idx = 0usize;
    for i in (0..data.len()).rev() {
        data[i] = data[i].wrapping_sub(sum);
        let plain = data[i].wrapping_sub(key[key_idx]);
        sum = sum.wrapping_add(plain);
        data[i] = plain;
        key_idx = if key_idx + 1 < key.len() { key_idx + 1 } else { 0 };
    }
}

fn normalize_login_gender(raw: Option<&str>) -> String {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("male") => "male".to_owned(),
        Some("female") => "female".to_owned(),
        Some("plural") => "plural".to_owned(),
        _ => "neuter".to_owned(),
    }
}

/// Decode `(key, gender)` from a mode-0 login record without hub help. The
/// clock-skew words are deliberately not enforced: they belong to DD's hub
/// challenge path, and a display-only key must survive an offline server.
fn decode_account_identity(record: &[u8], domain_key: &[u8]) -> Option<(String, String)> {
    let mut plain = record.to_vec();
    tfm_decode(&mut plain, LOGIN_TFM_KEY);
    tfm_decode(&mut plain, domain_key);
    // DD checks `len - record[0] == 7`, where record[0] is the account string's
    // length including its terminator. The trailer is [day u16][priority u16]
    // [xor byte][add byte].
    if plain.len() < 7 {
        return None;
    }
    let name_len = usize::from(plain[0]);
    if plain.len().checked_sub(name_len) != Some(7) {
        return None;
    }
    let xor = plain[..plain.len() - 2].iter().fold(0u8, |a, &b| a ^ b);
    if xor != plain[plain.len() - 2] {
        return None;
    }
    let add = plain[..plain.len() - 1].iter().fold(0u8, |a, &b| a.wrapping_add(b));
    if add != plain[plain.len() - 1] {
        return None;
    }
    let name = plain.get(1..1 + name_len)?;
    let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
    let raw = std::str::from_utf8(&name[..end]).ok()?;
    // DD splits at `|` (the gender suffix) before storing ClientLink.key.
    let mut parts = raw.split('|');
    let key = parts.next().unwrap_or("");
    if key.is_empty() || key.len() >= 0x1f
        || super::log_limit::has_disallowed_key_chars(key)
        || !key.bytes().any(|b| b.is_ascii_alphanumeric())
    {
        return None;
    }
    let gender = normalize_login_gender(parts.next());
    Some((key.to_owned(), gender))
}

#[cfg(test)]
pub(super) fn decode_account_key(record: &[u8], domain_key: &[u8]) -> Option<String> {
    decode_account_identity(record, domain_key).map(|(key, _)| key)
}

/// Parse a login body the way DD's key handler does: a cstring (the connect
/// query), the key record, and a tail whose length is coded by the byte six
/// from the end (0 -> 6 bytes, 1..5 -> 12, n -> n + 6). The tail is
/// `[u8][u32 window][u8 resource flags]`, then, when it is long enough, a
/// 16-byte machine digest and the guest check word.
pub(super) fn parse_login(body: &[u8], domain_key: &[u8]) -> LoginCredential {
    use super::resource::res_id;
    let len = body.len();
    let end = body.iter().position(|&b| b == 0).unwrap_or(len);
    let topic = strip_topic_lead(&String::from_utf8_lossy(&body[..end])).to_owned();
    let cursor = if end < len { end + 1 } else { len };
    let tail_len = match len.checked_sub(6).map(|at| body[at]) {
        None => 0,
        Some(0) => 6,
        Some(1..=5) => 12,
        Some(n) => usize::from(n) + 6,
    };
    let tail = (tail_len > 0 && tail_len <= len).then(|| &body[len - tail_len..]);
    let mut hex = String::new();
    if let Some(digest) = tail.filter(|t| t.len() >= 22).map(|t| &t[6..22]) {
        // Hex up to and including the digest's last nonzero byte.
        let used = digest.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
        for b in &digest[..used] {
            hex.push_str(&format!("{b:02x}"));
        }
    }
    let computer_id = res_id(hex.as_bytes());
    let guest_check = tail
        .filter(|t| t.len() >= 32)
        .and_then(|t| le32(&t[22..26]))
        .is_some_and(|word| word == res_id(format!("Guest{hex}").as_bytes()));
    // Mode 0 carries a BYOND account record; 0xff is a Steam/guest record and
    // has no account name to display.
    let record = len.checked_sub(tail_len).and_then(|end| body.get(cursor..end));
    let (guest_record, account_key, account_gender) = match record.and_then(|r| r.split_first()) {
        Some((0xff, _)) => (true, None, "neuter".to_owned()),
        Some((0, data)) => match decode_account_identity(data, domain_key) {
            Some((name, _)) if name.eq_ignore_ascii_case("Guest") => (true, None, "neuter".to_owned()),
            Some((name, gender)) => (false, Some(name), gender),
            None => (false, None, "neuter".to_owned()),
        },
        _ => (false, None, "neuter".to_owned()),
    };
    LoginCredential { topic, computer_id, guest_check, guest_record, account_key, account_gender }
}

#[derive(Clone, Debug)]
pub struct ResourceFile {
    pub id: u32,
    pub name: String,
    pub kind: u8,
    /// Shared: a run-time icon's bytes are the icon store's own.
    pub data: Arc<[u8]>,
    pub data_crc: u32,
}

impl ResourceFile {
    pub fn new(name: &str, data: impl Into<Arc<[u8]>>) -> Self {
        let data = data.into();
        Self { id: super::resource::res_id(&data), name: name.into(), kind: 0, data_crc: crc32fast::hash(&data), data }
    }
}

/// A decoded status-panel/command-bar verb click waiting for the VM tick.
#[derive(Clone, Debug)]
pub struct VerbInvocation {
    pub client: usize,
    /// Stable connection id, so a VM client can be found even if the connection
    /// vector has shifted since the click was decoded.
    pub connection: u64,
    /// When the frame carrying this command was read from the socket.
    pub received_at: Option<Instant>,
    pub(crate) trace: Option<crate::input_trace::CommandTrace>,
    pub id: u32,
    pub src_kind: u8,
    pub src_ref: u32,
    pub self_ref: u32,
    pub args: Vec<VerbArg>,
    /// Wire refs this client was sent, mapped back to VM object ids.
    pub refs: WireRefMap,
}

/// A decoded c2s 0x003f expansion or 0x0039 list-resolve waiting for the VM.
#[derive(Clone, Debug)]
pub struct VerbListInvocation {
    pub connection: u64,
    pub request: VerbListRequest,
    /// Wire refs this client was sent, mapped back to VM object ids.
    pub refs: WireRefMap,
}

/// A c2s 0x007c expansion, or a c2s 0x002d resolve whose text names an atom
/// rather than carrying a `.0x` ref. DD builds both from every atom in world.
#[derive(Clone, Debug)]
pub struct WorldArgInvocation {
    pub resolving: bool,
    pub connection: u64,
    pub type_mask: u32,
    pub text: String,
}

/// A decoded c2s mouse command waiting for the VM's `/client` mouse proc.
#[derive(Clone, Debug)]
pub struct MouseInvocation {
    /// Stable connection id, for the same reason as `VerbInvocation`.
    pub connection: u64,
    pub self_ref: u32,
    pub command: MouseCommand,
    /// Wire refs this client was sent, mapped back to VM object ids.
    pub refs: WireRefMap,
}

/// A decoded c2s `0x0002` subtype 7 call waiting for its `/client` proc.
#[derive(Clone, Debug)]
pub struct MouseExtInvocation {
    pub connection: u64,
    pub self_ref: u32,
    pub command: MouseExtCommand,
    /// Wire refs this client was sent, mapped back to VM object ids.
    pub refs: WireRefMap,
}

/// A decoded c2s `0x0081` topic href waiting for `/client/Topic` dispatch.
#[derive(Clone, Debug)]
pub struct TopicInvocation {
    /// Stable connection id, for the same reason as `VerbInvocation`.
    pub connection: u64,
    pub href: String,
}

/// A verb or arrow-key step a client sent, for the tick loop's command queue.
#[derive(Debug)]
pub enum ClientCommand {
    Move(MoveIntent),
    Verb(VerbInvocation),
}

/// A decoded arrow-key step. The VM performs the move through the atom's real
/// `Move()` chain; the server only serializes the resulting position.
#[derive(Clone, Debug)]
pub struct MoveIntent {
    pub connection: u64,
    pub dir: u8,
    /// When the frame carrying this step was read from the socket.
    pub received_at: Option<Instant>,
    pub(crate) trace: Option<crate::input_trace::CommandTrace>,
}

/// A prompt the VM parked on, as seen by the wire layer. Choices are kept in
/// wire order with the `(kind, value)` pair later echoed by a `0x0039`.
struct PromptRegistration {
    client: u32,
    choices: Vec<(String, u8, u32)>,
}

/// A completed 0x001a login, ready for the VM to create and start a real
/// `/client` object. The connection id stays valid if the client vector shifts.
#[derive(Clone, Debug)]
pub struct ClientLogin {
    pub connection: u64,
    /// `client.key`: the account key, or `Guest-<computer id>` for a guest.
    pub key: String,
    /// `client.gender`: normalized from the login credential (`"neuter"` by default).
    pub gender: String,
    pub addr: SocketAddr,
    pub version: u32,
    pub build: u32,
    /// `client.computer_id`, decimal, from the login credential.
    pub computer_id: String,
    /// TopicData: the connect URL's query, one leading `#`/`?` dropped.
    pub topic: String,
}

#[derive(Clone)]
pub struct ServerConfig {
    pub listen: SocketAddr,
    /// Hold member identities outside the VM until a trusted verdict exists.
    pub require_hub_cert: bool,
    /// Exercise the post-verification constructor on a private loopback world.
    /// This option only delays an otherwise ordinary login.
    pub hold_loopback_constructor: bool,
    pub(crate) door: Option<super::door::Settings>,
    /// Server protocol major version reported in the handshake reply.
    pub version: u32,
    /// FormatFlags word in the 0x003b config frame.
    pub world_flags: u32,
    pub control_freak: u16,
    pub skin: String,
    pub hub: String,
    /// The world's resource availability list. Ordinals are indices in this vec.
    pub resources: Vec<ResourceFile>,
    /// Full `0x003b` body for this world.
    pub config_body: Vec<u8>,
    /// Resource id of the world's `.dmf` skin, or `0xffff_ffff` when it has none.
    pub skin_id: u32,
    /// `client.script` body (`0x008d`) read from the `/client` class defaults.
    pub client_script: Vec<u8>,
    /// Synthesized `0x0011` frames built from this DMB's verb proc metadata.
    pub verb_frames: Vec<Vec<u8>>,
    /// Every buildable `0x0011` frame, indexed by proc id. DreamSeeker asks for
    /// missing ids with c2s `0x0010`; TG adds proc paths to `verbs` that are not
    /// marked `/verb/` in the DMB, so the login burst cannot predict all of them.
    pub verb_definitions: HashMap<u32, Vec<u8>>,
    /// Lines sent as 0x00a7 output to the default control after login.
    pub motd: Vec<String>,
    /// Transformed `world.domain` bytes used as the second login-record cipher.
    pub login_domain_key: Vec<u8>,
    /// Unauthenticated/pre-admission network limits and `--topic-trust`.
    pub limits: super::limits::NetLimits,
    /// Per-client memory, queue and rate limits (WP-111).
    pub client_limits: ClientLimits,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:4000".parse().unwrap(),
            door: None,
            require_hub_cert: false,
            hold_loopback_constructor: false,
            version: 516,
            world_flags: 0x2100,
            control_freak: 0,
            skin: String::new(),
            hub: String::new(),
            resources: Vec::new(),
            config_body: world_config(
                0x2100,
                0,
                super::messages::BYOND_BUILD,
                Some("Commands"),
            ),
            skin_id: 0xffff_ffff,
            client_script: Vec::new(),
            verb_frames: Vec::new(),
            verb_definitions: HashMap::new(),
            motd: Vec::new(),
            login_domain_key: Vec::new(),
            limits: super::limits::NetLimits::default(),
            client_limits: ClientLimits::default(),
        }
    }
}

impl ServerConfig {
    pub(crate) fn waits_for_client_new(&self) -> bool {
        self.door.is_some() || (self.listen.ip().is_loopback() && self.hold_loopback_constructor)
    }
    fn strict_login(&self) -> bool { self.require_hub_cert || self.door.is_some() }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    AwaitingRebootHandshake,
    Handshake,
    AwaitingLogin,
    /// No VM login or world traffic while the member lacks a verdict.
    AwaitingCertificate { deadline: Instant },
    /// The guest check passed. The existing VM ban gate still owns admission.
    AwaitingAdmission,
    /// Door login passed IsBanned and is running the game's client/New.
    StartingClient,
    DoorHold { ready: Instant },
    Redirecting { deadline: Instant },
    /// No further input or publication. Flush the quit reply before FIN.
    Quitting { deadline: Instant },
    Active,
}

/// Non-shifting outgoing byte buffer backed by a `VecDeque<u8>`.
#[derive(Default)]
pub(super) struct OutQueue {
    buf: VecDeque<u8>,
    written: u64,
}

impl OutQueue {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn len(&self) -> usize {
        self.buf.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub(super) fn extend_from_slice(&mut self, bytes: &[u8]) {
        self.buf.extend(bytes);
    }

    pub(super) fn front_slice(&self) -> &[u8] {
        let (front, back) = self.buf.as_slices();
        if !front.is_empty() { front } else { back }
    }

    pub(super) fn consume(&mut self, n: usize) {
        self.buf.drain(..n);
        self.written += n as u64;
        if self.buf.is_empty() && self.buf.capacity() > 64 * 1024 {
            self.buf.shrink_to(0);
        }
    }

    #[cfg(test)]
    pub(super) fn clear(&mut self) {
        self.written += self.buf.len() as u64;
        self.buf.clear();
    }

    #[cfg(test)]
    pub(super) fn to_vec(&self) -> Vec<u8> {
        let (a, b) = self.buf.as_slices();
        let mut out = Vec::with_capacity(a.len() + b.len());
        out.extend_from_slice(a);
        out.extend_from_slice(b);
        out
    }
}

enum TransferPayload {
    File { packets: Vec<Option<Arc<[u8]>>>, len: usize },
    Bundle(BundleStream),
}

impl TransferPayload {
    fn len(&self) -> usize {
        match self {
            Self::File { len, .. } => *len,
            Self::Bundle(bundle) => bundle.compressed_len(),
        }
    }

    fn take_packet(&mut self, index: usize, start: usize, end: usize) -> Vec<u8> {
        match self {
            Self::File { packets, .. } => packets[index].take().expect("first pull of packet").to_vec(),
            Self::Bundle(bundle) => bundle.read_range(start, end),
        }
    }
}

struct Transfer {
    request: u32,
    total: u32,
    payload: TransferPayload,
    /// Bytes per data packet: `RES_CHUNK` for load_rsc bundles,
    /// `FILE_PACKET` for whole-file pushes.
    chunk: usize,
    /// True for pushed files (`send_file`), whose byte size counts against the
    /// link's outgoing queue cap until pulled or expired.
    held_file_bytes: usize,
    /// Absolute output position of the end of the offered/requested packet.
    write_end: u64,
    last_packet_len: usize,
    ordinals: Vec<u32>,
    /// Bit `(pkt - 1)` is set once data packet `pkt` (`1..total`) was sent.
    sent_packets: Vec<u64>,
    sent_count: u32,
    /// True for `##action=load_rsc` bundle offers. Stock `FileSender` holds
    /// pushed files (`output_file`/`browse_file`) behind an active `load_rsc`
    /// bundle until it finishes pulling.
    is_load_rsc: bool,
    /// Created time or last valid pull time, for the idle expiry sweep.
    last_activity: Instant,
}

impl Transfer {
    fn new(
        total: u32,
        payload: TransferPayload,
        chunk: usize,
        counts_against_queue: bool,
        now: Instant,
    ) -> Self {
        let data_packets = total.saturating_sub(1) as usize;
        let words = data_packets.div_ceil(64);
        Self {
            total,
            request: u32::MAX,
            held_file_bytes: if counts_against_queue { payload.len() } else { 0 },
            payload,
            chunk,
            write_end: 0,
            last_packet_len: 0,
            ordinals: Vec::new(),
            sent_packets: vec![0u64; words],
            sent_count: 0,
            is_load_rsc: false,
            last_activity: now,
        }
    }

    fn data_packets(&self) -> u32 {
        self.total.saturating_sub(1)
    }

    /// Record `pkt` (`1..total`) as sent. Returns `false` if already sent.
    fn mark_sent(&mut self, pkt: u32, now: Instant) -> bool {
        let bit_idx = (pkt - 1) as usize;
        let word = bit_idx / 64;
        let mask = 1u64 << (bit_idx % 64);
        let Some(slot) = self.sent_packets.get_mut(word) else {
            return false;
        };
        if *slot & mask != 0 {
            return false;
        }
        *slot |= mask;
        self.sent_count = self.sent_count.saturating_add(1);
        self.last_activity = now;
        true
    }

    fn is_complete(&self) -> bool {
        self.sent_count >= self.data_packets()
    }
}

#[derive(Clone, Copy)]
enum TopicIo {
    Reading,
    HalfClosed(Instant),
    Writing(Instant),
}

struct Client {
    stream: TcpStream,
    door_pass: Option<super::door::Pass>,
    door_check_deadline: Option<Instant>,
    reader: C2sFrameReader,
    topic_io: TopicIo,
    intake: intake::Intake,
    transfers: HashMap<u32, Transfer>,
    waiting_offers: VecDeque<(u32, Transfer, Vec<u8>)>,
    // External HUD bodies are held outside WireWorld::appearances. A HUD
    // update carries only changed bodies, so retain the edges for its other
    // surviving placements. The game thread owns these across map windows.
    hud_members: HashMap<u32, Vec<u32>>,
    desktop_appid: Option<u32>,
    constructor_perspective: Option<bool>,
    constructor_verbs: Vec<u32>,
    desktop_appid_cache: VecDeque<u32>,
    /// Set whenever `refresh_client_appearance` queues a `0x0038` on this
    /// connection so `flush_empty_worldstates` can skip untouched links in O(1).
    pending_empty_worldstate: bool,
    sent_client_dir: Option<u8>,
    identity_members: Vec<u32>,
    /// Last `0x000a` inventory state sent to this connection:
    /// `(Table, ref_id) -> (object_id, appid, retained overlay members)`.
    sent_contents: std::collections::BTreeMap<(Table, u32), (u32, u32, Vec<u32>)>,
    show_popup_menus: bool,
    show_verb_panel: bool,
    control_freak: u16,
    /// Non-door admitted login parked until the client finishes resource
    /// preload (`C2S_PRODUCED`), so `/client/New` runs after the world header
    /// and skin are already installed (matching stock DreamDaemon).
    admitted_login: Option<ClientLogin>,
    /// Last `Server::vis_pending_epoch` at which this client's vis roots were
    /// scanned by `resolve_pending_vis_zs`, paired with lightweight root state
    /// snapshots so direct test mutations invalidate it automatically.
    pending_vis_checked_epoch: u64,
    pending_vis_cache_seen: Option<(u16, u16, u16, u16, u16)>,
    pending_vis_self_seen: Option<u32>,
    pending_vis_held_len: usize,
    pending_vis_hud_len: usize,
    pending_vis_refresh_seen: bool,
    pending_st_checked_epoch: u64,
    pending_st_cache_seen: Option<(u16, u16, u16, u16, u16)>,
    /// Per-screen-object digests matching the stored `hud` snapshot (cleared
    /// when `hud` is replaced directly or after a build with missed ordinals).
    hud_object_digests: HashMap<u32, u64>,
    /// Cached `(appid, dir, moved_flag)` of `identity_body` to avoid decoding
    /// `AppearanceRecord` on every tick and every movement step.
    identity_meta: Option<(u32, u8, bool)>,
    /// Cached `(mob, dir, moved, atom_digest)` of the last published live
    /// own-mob identity.
    identity_digest: Option<(u32, u8, bool, u64)>,
    map: MapLink,
}

impl std::ops::Deref for Client {
    type Target = MapLink;
    fn deref(&self) -> &MapLink { &self.map }
}

impl std::ops::DerefMut for Client {
    fn deref_mut(&mut self) -> &mut MapLink { &mut self.map }
}

enum PendingUi {
    Frame(Vec<u8>),
    BrowserFile(Box<FileOffer>),
}

impl std::fmt::Debug for PendingUi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Frame(bytes) => bytes.fmt(f),
            Self::BrowserFile(file) => f.debug_struct("BrowserFile")
                .field("rid", &file.rid).field("offer", &file.body)
                .field("bytes", &file.pending_bytes()).finish(),
        }
    }
}

struct FileOffer {
    rid: u32,
    body: Vec<u8>,
    transfer: Option<Transfer>,
    slots: usize,
}

impl FileOffer {
    fn pending_bytes(&self) -> usize {
        size_of::<Self>() + self.body.len() + self.transfer.as_ref().map_or(0, |t| t.held_file_bytes)
    }

    fn send(self, client: &mut Client) {
        if let Some(transfer) = self.transfer {
            client.offer_transfer(self.rid, transfer, self.body, self.slots);
        } else {
            client.send(S2C_RESOURCE, &self.body);
        }
    }
}

struct MapLink {
    require_hub_cert: bool,
    capture: Option<capture::Capture>,
    trace: Option<Box<link_trace::LinkTrace>>,
    plan: Option<MapPlan>,
    conn_id: u64,
    addr: SocketAddr,
    out: OutQueue,
    /// Per-link outgoing queue cap (`out` + `pending_ui` + pushed files).
    out_queue_cap: usize,
    /// Total bytes of unpulled pushed files (`send_file`) held for this link.
    pushed_transfer_bytes: usize,
    /// True once this link exceeded `out_queue_cap`; `poll()` ends the link.
    out_overflow: bool,
    /// Whether `ServerConfig::limits` have been copied onto this link.
    limits_applied: bool,
    /// UI frames the VM emits during client login. DreamSeeker has no skin yet
    /// at that point, so winsets would produce "Element ... not found" and the
    /// browse bodies would be dropped. They are replayed once 0x00af is sent.
    pending_ui: Vec<PendingUi>,
    pending_ui_bytes: usize,
    pending_ui_dropped: usize,
    skin_sent: bool,
    phase: Phase,
    key: Option<u32>,
    seq: u16,
    /// How many entries of the resource list (static, then dynamic, in
    /// ordinal order) this connection has been sent. A `0x000e` appends to the
    /// client's own list, so a client that missed an entry would number every
    /// later resource one short.
    res_sent: usize,
    /// The login burst's resource list has gone out, so later entries reach
    /// this connection as incremental `0x000e` frames.
    res_listed: bool,
    /// Number of server `S2C_RESLIST` waves not yet answered by a `0x003c`
    /// declaration (1 for login, +1 per incremental dynamic list wave).
    res_decl_credits: u32,
    /// Resource ordinals already declared by this link (never re-served).
    declared_ordinals: HashSet<u32>,
    /// True once a `##action=load_rsc` bundle offer (non-empty or empty) has
    /// been sent for the current login handshake.
    load_rsc_sent: bool,
    /// True once initial resource preload (`C2S_PRODUCED`) has completed (or
    /// immediately when the resource manifest is empty).
    preload_done: bool,
    /// True once the pre-`/client/New` world header (`0x0037`, `0x00c8`,
    /// `0x003e`, `0x008d`, `0x00af`, `0x0072`) has been sent on this link.
    header_sent: bool,
    /// True once `0x0071` (`S2C_SELFREF`) has been sent for this login.
    selfref_sent: bool,
    /// True once initial `0x0009` (`S2C_REFBIND`) and `0x0038` (`S2C_CLIENTBIND`)
    /// have been sent for this login.
    identity_bound_sent: bool,
    /// Shared map of DMB proc id -> `0x0011` verb definition body, for lazy
    /// emission ahead of each `0x0026` appearance that references the verb.
    verb_definitions: Arc<HashMap<u32, Vec<u8>>>,
    /// Verb proc ids already sent to this connection via `0x0011`.
    sent_verb_defs: super::snapshot::Shared<HashSet<u32>>,
    /// Rate limiter for `C2S_APPEARANCE_REQUEST` / `C2S_APPEARANCE_REQUEST_ONE`.
    appearance_resend_bucket: TokenBucket,
    /// Rate limiter for per-link limit log lines (at most 1 per minute).
    limit_log: LimitLog,
    /// Counts of dropped/refused requests on this link.
    drops: ClientDropCounters,
    sent_refresh: bool,
    /// The world's initial `0x0037` has gone out. This can precede the world
    /// burst: a sleeping `/client/New` may set `client.fps` before its mob is
    /// bound, and that write's frame must not overtake the world's timing.
    timing_sent: bool,
    vm_bound: bool,
    /// The generated `client.screen` HUD for this connection, if any.
    hud: Option<Arc<WireHud>>,
    /// O(1) lookup index over `hud.placements` by `(Table, ref_id)`, keeping
    /// the first matching entry to match linear-scan semantics.
    hud_by_ref: Arc<HashMap<(Table, u32), super::wire::WireHudPlacement>>,
    hud_by_object: Arc<HashMap<u32, super::wire::WireHudPlacement>>,
    /// Whether the first HUD batch (op 2) has been sent; later ones use op 3.
    hud_sent: bool,
    /// `hud_fingerprint` of the screen the stored `hud` was built from; `None`
    /// forces the next refresh to build (also after a build that missed a
    /// run-time icon ordinal).
    hud_fingerprint: Option<u64>,
    keepalive: u16,
    last_keepalive: Instant,
    /// Wall time of the most recent socket read for this connection.
    last_input_at: Instant,
    connected: Instant,
    player_x: u16,
    player_y: u16,
    player_z: u16,
    player_dir: u8,
    /// The view the server last serialized to this connection, so a desired
    /// view that has not actually been sent is still delivered.
    view_sent: Option<ClientView>,
    /// The view words of the last `0x003e` queued on this link: its body after the world's
    /// width and height (window or cache, view, inner view, margins). `send` records it, so
    /// every sender is covered, and nothing clears it: a mob bind, a self reference change, a
    /// replacement snapshot and a world resize forget `view_sent` to force a refresh, but the
    /// client still has the bounds it was last told. A view sync announces a view size
    /// exactly when it differs from this. Only the real link holds it; a map tick's
    /// projection never decides on bounds.
    bounds_sent: Option<[u8; 20]>,
    view: Option<ClientView>,
    /// Map records this connection holds, by table and ref, with what it was
    /// last told about each. Deltas compare against this; it is also the set of
    /// atoms the client may name in input.
    held: super::snapshot::Shared<HashMap<(Table, u32), Held>>,
    held_by_object: super::snapshot::Shared<HashMap<u32, (Table, u32)>>,
    /// Atom records published because an image named them. DD's image rescan
    /// retracts these when no image names them any more, including after an
    /// image's `vis_contents` is modified rather than the image removed.
    image_children: super::snapshot::Shared<HashMap<u32, (Table, u32)>>,
    vis_required: super::snapshot::Shared<HashSet<u32>>,
    // Off-cache cells currently referenced by visible vis_contents, and the
    // turf appearance / area binding last published for each one.
    vis_remote: std::collections::BTreeMap<(u16, u16, u16), (u32, u32)>,
    // Off-cache leaf turfs (in `vis_remote` with no non-empty turf holder in
    // `vis_sent`) whose appearance was last published via `0x00d8`. Stock
    // DreamSeeker creates an off-cache projected turf from its `0x00d8` turf
    // record (real `appid`, `items = []`), not from `0x00f1` alone.
    vis_remote_sent: std::collections::BTreeMap<(u16, u16, u16), u32>,
    /// Off-grid anchor turfs retained by this viewer's extended map objects.
    remote_anchors: std::collections::BTreeMap<(u16, u16, u16), remote_turfs::RemoteCell>,
    /// Footprint the last `0x0061` armed: `(origin x, origin y, z, w, h)`.
    /// Turf refreshes outside it are left to the next full map refresh.
    cache: Option<(u16, u16, u16, u16, u16)>,
    /// The eye tile the cache was last centred on. DD recentres the cache when
    /// the eye drifts more than `CACHE_SLACK` tiles from it on either axis, or
    /// changes z (byond-re 101e3f60).
    cache_centre: Option<(u16, u16, u16)>,
    /// The vision fields of `0x0007` as last sent (`VisionSent`).
    vision_sent: VisionSent,
    /// The view origin last sent in `0x0007` flags 0x08/0x10 and the
    /// `0x0008` header.
    view_origin_sent: (u16, u16),
    /// Compact area ref last sent for the eye's turf in `0x0007` (`flags & 0x40`).
    area_sent: Option<u32>,
    /// Whether this link's live `0x003b` currently carries the
    /// `EYE_PERSPECTIVE` FormatFlags bit.
    perspective_sent: bool,
    /// Whether this link has actually been sent a positioned self record in
    /// `0x0007`. A fresh link starts without one, so a mob that is already
    /// contained must not get a bare `new` retracting a record it never had.
    self_record_sent: bool,
    /// The next `0x0007` must replace the mob's positioned self record with a
    /// bare `new`: `client.mob` just moved into a container, so its map
    /// appearance disappeared. A mapped eye atom can still get a full record in
    /// the frames that follow.
    self_bare_pending: bool,
    /// Area indices this client has an appearance binding for (`0x0020`).
    areas_bound: HashSet<u32>,
    /// Appearance bodies already published to this connection. A VM snapshot
    /// can be replaced after login, and a viewport can move outside the cache
    /// footprint the snapshot was built around; both need fresh `0x0026`s.
    sent_appids: HashSet<u32>,
    /// The link's age in milliseconds at the start of the current map tick.
    tick_age_ms: u32,
    /// The client has reported an appearance dropped (`0x0073`) at least once. A real
    /// client does within seconds; a scripted one never does, and then `ensure_turf_look`
    /// has nothing to check.
    drops_reported: bool,
    /// A `0x0073` has arrived since `repair_screen` last went over the map cache.
    screen_stale: bool,
    /// Appearances `repair_screen` has sent again since a map frame last named cells for
    /// another reason. Until the next such frame a report of one of them is not a reason
    /// to answer again: the report was written before the answer arrived, and a client that
    /// kept reporting what it was just sent could otherwise be answered in a loop.
    screen_repaired: HashSet<u32>,
    /// Trace only: turf appearances `ensure_turf_look` sent again since the last trace line.
    turfs_again: u32,
    /// `RUSTYOND_DEBUG_MISSED_LOOKS_DELAY_MS` only: the link age at which `repair_screen`
    /// may answer the reports it is holding.
    screen_due: Option<u32>,
    /// `RUSTYOND_DEBUG_DROP_DELAY_MS` only: `0x0073` id lists waiting to be applied.
    held_drops: VecDeque<(Instant, Vec<u8>)>,
    /// Live `/client/mob` identity last published with `0x0009`. The boot
    /// snapshot's player body is only a placeholder until the VM creates the
    /// real mob, so name/verb refreshes must follow `client.mob` changes.
    identity_mob: Option<u32>,
    identity_appid: Option<u32>,
    identity_body: Option<Arc<[u8]>>,
    /// Objects this connection started showing (a new map record, its own mob, a
    /// new screen atom) whose animate() list it has not been sent yet.
    anim_pending: Vec<u32>,
    /// Delivery in this animation pass suppresses only its later cached replay.
    anim_delivered: HashSet<u32>,
    /// `flick()` calls received before `sent_refresh` (e.g. lobby HUD buttons in
    /// `mob/Login`), flushed once the world burst publishes HUD and map records.
    pending_flicks: Vec<(u32, u8, FlickIcon)>,
    /// Visible active turf/area chains, so a map-cache gain replays each chain once.
    terrain_animations_seen: HashSet<u32>,
    /// The VM has supplied this connection's login mob position. Production
    /// servers must not send the world burst before this happens; otherwise the
    /// desktop centres the map on the snapshot's pre-login fallback position.
    player_ready: bool,
    pending_world: bool,
    /// When the client asked for the world while its mob was not placed yet.
    world_requested: Option<Instant>,
    /// This connection's own mob (`client.mob`) and its mob-table record.
    self_mob: Option<u32>,
    self_rec: SelfRec,
    /// The login body's TopicData (connect URL query), for `client/New`.
    login_topic: String,
    /// c2s `0x0017` client rate, clamped to 1..255 as DD stores it.
    client_rate: u8,
    /// The key DS uses as the mob's display name in `0x0026`.
    display_key: String,
    /// Normalized BYOND account gender from the login record.
    gender: String,
    computer_id: String,
    client_version: u32,
    build: u32,
    vm_client: Option<u32>,
    /// The vis_contents record this connection was last sent, per holder.
    vis_sent: HashMap<u32, super::vis::VisRecord>,
    /// Atoms whose record this connection gained, lost or re-keyed since the last
    /// `sync_vis`: holders naming them (and they as holders) are looked at again.
    vis_touched: HashSet<u32>,
    /// Look at every holder on the next `sync_vis` (new connection, records reset).
    vis_full: bool,
    /// The map cache the last `sync_vis` saw; a different one rechecks every holder.
    vis_cache_seen: Option<(u16, u16, u16, u16, u16)>,
    /// Clear (`appid = 0xffff`) `0x00d8` records for turf holders whose flat cell
    /// ID shifted on an XY resize, emitted ahead of their refreshed records.
    vis_resize_clears: Vec<super::vis::VisRecord>,
    /// Set on single-axis world XY growth so `0x00cd` goes out after `0x00d8`
    /// at tick end (matching stock DreamDaemon).
    pending_resize_ready: bool,
    /// Set when `0x0038` (`S2C_CLIENTBIND`) is sent and cleared whenever any
    /// `0x0007` (`S2C_WORLDSTATE`) is sent. At tick end, if still set, stock
    /// sends one empty 17-byte `0x0007` so DreamSeeker commits the bind.
    needs_empty_worldstate: bool,
    /// The particles this connection was last sent, per movable (`publish_particles`).
    /// Ordered, so serial and staged publication write the same bytes.
    particles_sent: std::collections::BTreeMap<u32, SentParticles>,
    /// Server `particles_version` last published to this link, and whether the
    /// link's held/HUD/self records changed since that publish.
    particles_version_seen: u64,
    particles_records_dirty: bool,
}

/// Movable object id to the `/particles` definition it shows.
type ParticleDefs = std::collections::BTreeMap<u32, Arc<super::wire::particles::Definition>>;

/// The table record (`table`, ref, key) a link was sent particles for, and what it was sent.
type SentParticles = ((Table, u32, u16), Arc<super::wire::particles::Definition>);

/// What a connection was last told about one map record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Held {
    object: u32,
    key: u16,
    x: u16,
    y: u16,
    z: u16,
    dir: u8,
    appid: u32,
    pixel: [i16; 4],
}

impl Held {
    fn of(o: &WireObject) -> Self {
        Self {
            object: o.object_id, key: o.key, x: o.x, y: o.y, z: o.z, dir: o.dir,
            appid: o.appid, pixel: o.pixel,
        }
    }
}

/// What a `0x003e` body tells the client about its view: everything after the world's
/// width and height.
fn bounds_view_words(body: &[u8]) -> Option<[u8; 20]> {
    body.get(4..24)?.try_into().ok()
}

/// Frames that address named skin controls. Before 0x00af the client has no
/// interface, so these either error ("Element ... not found") or are dropped.
fn skin_dependent(typ: u16) -> bool {
    skin_control(typ) || matches!(typ, S2C_OUTPUT | S2C_WINDOW_CLEAR | S2C_BROWSE | S2C_BROWSE_RSC)
}

/// Skin frames that change or ask about the interface and cannot make the
/// client call back into the game. They go out in their own order as soon as
/// the interface is installed, while the game is still constructing the
/// client: `winset` on a window made by `winclone` in `client/New()` needs the
/// clone to be there first.
fn skin_control(typ: u16) -> bool {
    matches!(typ, S2C_WINSET | S2C_WINGET | S2C_WINCLONE | S2C_WINSHOW)
}

/// Targeted constructor output that can wait for the game to accept the player.
/// The sound manifest, world timing and game skin are negotiated independently.
fn constructor_output(typ: u16) -> bool {
    matches!(typ, S2C_TEXT_OUTPUT | S2C_SOUND | S2C_CLIENT_DIR | S2C_LINK | S2C_CONTROL_FREAK)
}

/// Typed wire ref DD writes in an explicit eye descriptor. The eye is an
/// ordinary map atom, so its ref comes from the table its visual kind uses and
/// its tag is that atom's DM value tag (2 obj, 3 mob); without a published
/// record the caller falls back to a `0x29` VM value.
fn wire_eye_ref(world: &WireWorld, eye: u32, mob: u32) -> Option<EyeRef> {
    if eye == 0 || eye == mob {
        return None;
    }
    let table = world.objects.get(eye).map(|o| Table::for_kind(o.kind))?;
    let tag = match table {
        Table::Obj => 2,
        Table::Mob => 3,
    };
    world.refs.get(table, eye)
        .map(|(reference, _)| EyeRef { tag, reference })
}

// Metadata only, independent of wire logging so this also works behind the stock door.
fn ui_events() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("RUSTYOND_UI_EVENTS").as_deref() == Ok("1"))
}

fn ui_frame(typ: u16) -> bool {
    skin_dependent(typ) || matches!(typ, S2C_RESOURCE | S2C_RESLIST | S2C_SKIN_TEXT | S2C_SKIN_RES)
}

impl Client {
    fn new(stream: TcpStream, addr: SocketAddr, conn_id: u64, config: &ServerConfig) -> Self {
        let show_popup_menus = config.world_flags & NO_POPUP_MENUS == 0;
        let show_verb_panel = config.world_flags & NO_VERB_PANEL == 0;
        let control_freak = config.control_freak;
        Self { stream, door_pass: None, door_check_deadline: None, reader: C2sFrameReader::new(), topic_io: TopicIo::Reading, intake: Default::default(), transfers: HashMap::new(), waiting_offers: VecDeque::new(), hud_members: Default::default(), desktop_appid: None, constructor_perspective: None, constructor_verbs: Vec::new(), desktop_appid_cache: VecDeque::new(), pending_empty_worldstate: false, sent_client_dir: None, identity_members: Vec::new(), sent_contents: Default::default(), show_popup_menus, show_verb_panel, control_freak, admitted_login: None, pending_vis_checked_epoch: 0, pending_vis_cache_seen: None, pending_vis_self_seen: None, pending_vis_held_len: 0, pending_vis_hud_len: 0, pending_vis_refresh_seen: false, pending_st_checked_epoch: 0, pending_st_cache_seen: None, hud_object_digests: HashMap::new(), identity_meta: None, identity_digest: None, map: MapLink::new(addr, conn_id) }
    }

    fn send_skin(&mut self, config: &ServerConfig, hub: &str) {
        if self.skin_sent { return; }
        let body = skin_text(&config.skin, hub, self.control_freak);
        self.map.send(S2C_SKIN_TEXT, &body);
    }

    fn retain_hud_members(&mut self, world: &mut WireWorld, hud: &WireHud, replace: bool) {
        let mut old = std::mem::take(&mut self.hud_members);
        if !replace {
            for p in &hud.placements {
                if let Some(children) = old.remove(&p.appid) {
                    self.hud_members.insert(p.appid, children);
                }
            }
        }
        for (id, body) in &hud.appearances {
            let children = world.acquire_members(*id, body);
            if let Some(previous) = self.hud_members.remove(id) {
                for child in previous { world.release_after_publication(child); }
            }
            if !children.is_empty() { self.hud_members.insert(*id, children); }
        }
        for child in old.into_values().flatten() { world.release_after_publication(child); }
    }

    fn retain_identity_members(&mut self, world: &mut WireWorld, id: u32, body: &[u8]) {
        if self.identity_appid == Some(id) && self.identity_body.as_deref() == Some(body) { return; }
        // The link also owns a private copy. A low-level identity publisher
        // may retire its matching scene body after queuing it on this link.
        let children = world.acquire_members(id, body);
        for old in std::mem::replace(&mut self.identity_members, children) {
            world.release_after_publication(old);
        }
    }
}

impl MapLink {
    fn new(addr: SocketAddr, conn_id: u64) -> Self {
        let defaults = ClientLimits::default();
        Self {
            require_hub_cert: false,
            capture: None,
            trace: None,
            plan: None,
            conn_id,
            addr,
            out: OutQueue::new(),
            out_queue_cap: defaults.max_out_queue_bytes,
            pushed_transfer_bytes: 0,
            out_overflow: false,
            limits_applied: false,
            pending_ui: Vec::new(),
            pending_ui_bytes: 0,
            pending_ui_dropped: 0,
            skin_sent: false,
            phase: Phase::Handshake,
            key: None,
            seq: 1,
            res_sent: 0,
            res_listed: false,
            res_decl_credits: 0,
            declared_ordinals: HashSet::new(),
            load_rsc_sent: false,
            preload_done: false,
            header_sent: false,
            selfref_sent: false,
            identity_bound_sent: false,
            verb_definitions: Arc::new(HashMap::new()),
            sent_verb_defs: Default::default(),
            appearance_resend_bucket: TokenBucket::new(
                defaults.appearance_resends_per_sec,
                defaults.appearance_resend_burst,
            ),
            limit_log: LimitLog::default(),
            drops: ClientDropCounters::default(),
            sent_refresh: false,
            timing_sent: false,
            vm_bound: false,
            hud: None,
            hud_by_ref: Arc::new(HashMap::new()),
            hud_by_object: Arc::new(HashMap::new()),
            hud_sent: false,
            hud_fingerprint: None,
            keepalive: 0,
            last_keepalive: Instant::now(),
            last_input_at: Instant::now(),
            connected: Instant::now(),
            player_x: world::START_X,
            player_y: world::START_Y,
            player_z: 0,
            player_dir: world::DIR_SOUTH,
            view_sent: None,
            bounds_sent: None,
            view: None,
            held: Default::default(),
            held_by_object: Default::default(),
            image_children: Default::default(),
            vis_required: Default::default(),
            vis_remote: Default::default(),
            vis_remote_sent: Default::default(),
            remote_anchors: Default::default(),
            cache: None,
            cache_centre: None,
            vision_sent: VisionSent::fresh(),
            view_origin_sent: (0, 0),
            area_sent: Some(0),
            perspective_sent: false,
            self_record_sent: false,
            self_bare_pending: false,
            areas_bound: HashSet::new(),
            sent_appids: HashSet::new(),
            tick_age_ms: 0,
            drops_reported: false,
            turfs_again: 0,
            screen_stale: false,
            screen_repaired: HashSet::new(),
            screen_due: None,
            held_drops: VecDeque::new(),
            identity_mob: None,
            identity_appid: None,
            identity_body: None,
            anim_pending: Vec::new(),
            anim_delivered: HashSet::new(),
            pending_flicks: Vec::new(),
            terrain_animations_seen: HashSet::new(),
            player_ready: false,
            pending_world: false,
            world_requested: None,
            self_mob: None,
            self_rec: SelfRec { reference: 0, key: 1 },
            login_topic: String::new(),
            client_rate: 0,
            display_key: String::new(),
            gender: "neuter".to_owned(),
            computer_id: String::new(),
            client_version: 0,
            build: 0,
            vm_client: None,
            vis_sent: HashMap::new(),
            vis_touched: HashSet::new(),
            vis_full: true,
            vis_cache_seen: None,
            vis_resize_clears: Vec::new(),
            pending_resize_ready: false,
            needs_empty_worldstate: false,
            particles_sent: Default::default(),
            particles_version_seen: 0,
            particles_records_dirty: true,
        }
    }

    /// A client event, printed with `RUSTYOND_WIRE_LOG`.
    fn log(&self, s: impl Into<String>) {
        if !self.require_hub_cert && wire_log_enabled() {
            eprintln!("[net] {}: {}", self.addr, super::sanitize_single_line(&s.into()));
        }
    }

    pub(super) fn apply_limits(&mut self, limits: &ClientLimits) {
        self.out_queue_cap = limits.max_out_queue_bytes;
        self.appearance_resend_bucket = TokenBucket::new(
            limits.appearance_resends_per_sec,
            limits.appearance_resend_burst,
        );
        self.limits_applied = true;
    }

    /// Everything currently waiting in memory for this link: socket send
    /// queue, pre-skin UI buffer, and unpulled pushed files.
    pub(super) fn total_queued_bytes(&self) -> usize {
        if let Some(plan) = &self.plan { return plan.original.total_queued_bytes().saturating_add(plan.reserved_frames); }
        self.out.len().saturating_add(self.pending_ui_bytes)
            .saturating_add(self.pushed_transfer_bytes)
    }

    fn queued_write_end(&self) -> u64 {
        if let Some(plan) = &self.plan {
            let out = &plan.original.out;
            out.written + out.len() as u64 + plan.reserved_frames as u64
        } else {
            self.out.written + self.out.len() as u64
        }
    }

    fn ui_event(&self, event: &str, typ: u16, bytes: usize) {
        if !ui_events() { return; }
        let link = self.plan.as_ref().map_or(self, |p| &*p.original);
        eprintln!("[ui] link={} event={event} kind={typ} bytes={bytes} queued={} written={} cap={} credits={} decl_refused={} pull_repeat={} expired={}",
            self.conn_id, self.total_queued_bytes(), link.out.written, self.out_queue_cap,
            self.res_decl_credits, link.drops.res_declare_refused, link.drops.res_pull_repeat, link.drops.transfer_expired);
    }

    /// Log a limit hit at most once per minute on this link.
    pub(super) fn log_limit(&mut self, kind: &'static str, detail: impl FnOnce() -> String) {
        if matches!(self.phase, Phase::StartingClient | Phase::Active) {
            self.ui_event(kind, 0, 0);
        }
        if let Some(suppressed) = self.limit_log.hit(Instant::now()) {
            let msg = detail();
            if suppressed > 0 {
                eprintln!("[net] {} limit({kind}): {msg} (+{suppressed} suppressed)", self.addr);
            } else {
                eprintln!("[net] {} limit({kind}): {msg}", self.addr);
            }
        }
    }

    pub(super) fn note_out_overflow(&mut self, source: &'static str, needed: usize) {
        self.out_overflow = true;
        if let Some(plan) = &mut self.plan { plan.original.out_overflow = true; }
        let cap = self.out_queue_cap;
        self.log_limit("out_queue_cap", || {
            format!("outgoing queue cap {cap} exceeded ({needed} bytes via {source}); ending link")
        });
    }

    pub(super) fn set_pushed_transfer_bytes(&mut self, bytes: usize) {
        self.pushed_transfer_bytes = bytes;
        if let Some(plan) = &mut self.plan {
            plan.original.pushed_transfer_bytes = bytes;
        }
    }

    pub(super) fn set_hud(&mut self, hud: Arc<WireHud>) {
        let records_changed = self.hud.as_deref().is_none_or(|prev| {
            prev.placements.len() != hud.placements.len()
                || prev.placements.iter().zip(&hud.placements).any(|(a, b)| {
                    a.object_id != b.object_id || a.kind != b.kind || a.ref_id != b.ref_id || a.key != b.key
                })
        });
        let mut by_ref = HashMap::with_capacity(hud.placements.len());
        let mut by_object = HashMap::with_capacity(hud.placements.len());
        for &p in &hud.placements {
            by_ref.entry((Table::for_wire_kind(p.kind), p.ref_id)).or_insert(p);
            by_object.entry(p.object_id).or_insert(p);
        }
        self.hud = Some(hud);
        self.hud_by_ref = Arc::new(by_ref);
        self.hud_by_object = Arc::new(by_object);
        if records_changed {
            self.particles_records_dirty = true;
        }
    }

    /// Queue DD's `0x0000` quit message: `[reason u16]`, plus the version word
    /// for reasons 4 and 5. The caller then ends the link (DD deallocates it
    /// right after sending), so the frame is flushed and the socket closed.
    fn send_quit(&mut self, reason: QuitReason, version: u32) -> String {
        let mut body = (reason as u16).to_le_bytes().to_vec();
        if matches!(reason, QuitReason::VersionTooNew | QuitReason::VersionTooOld) {
            body.extend_from_slice(&version.to_le_bytes());
        }
        if self.key.is_some() {
            self.send(S2C_QUIT, &body);
        } else {
            // Before the 0x0001 reply there is no link key yet.
            self.send_raw_frame(S2C_QUIT, body);
        }
        format!("quit reason {}", reason as u16)
    }

    fn encrypted_frame_len(plain: usize) -> usize {
        let encrypted = plain.saturating_add(1);
        encrypted.saturating_add(if encrypted > 65535 { 10 } else { 4 })
    }

    // Browser documents can send Topic callbacks immediately. Keep them in wire
    // order until the game accepts the client; its constructor can still set
    // controls and ask the installed skin for a synchronous property.
    fn hold_ui(&self, typ: u16) -> bool {
        (self.phase == Phase::StartingClient && (constructor_output(typ) || (typ == S2C_TIMING && !self.timing_sent))) ||
            skin_dependent(typ) && (!self.skin_sent ||
            (self.phase == Phase::StartingClient && !skin_control(typ)))
    }

    /// Queue an encrypted s2c frame. Skin-dependent UI traffic is held until
    /// the interface itself has been installed, matching DD's login ordering.
    fn send(&mut self, typ: u16, plain: &[u8]) {
        self.send_with_resource_size(typ, plain, None);
    }

    fn send_with_resource_size(&mut self, typ: u16, plain: &[u8], resource_size: Option<usize>) {
        if matches!(self.phase, Phase::Quitting { .. }) { return; }
        if matches!(self.phase, Phase::AwaitingCertificate { .. } | Phase::AwaitingAdmission | Phase::DoorHold { .. } | Phase::Redirecting { .. })
            && !matches!(typ, S2C_QUIT | lifecycle::S2C_HOST_TEXT | S2C_CONNECTION_TEST)
        {
            return;
        }
        if self.key.is_none() || self.out_overflow {
            self.browser_event("dropped", typ, plain);
            if self.out_overflow && ui_frame(typ) { self.ui_event("drop_queue", typ, plain.len()); }
            return;
        }
        let len = Self::encrypted_frame_len(plain.len());
        let needed = self.total_queued_bytes().saturating_add(len);
        if needed > self.out_queue_cap {
            self.browser_event("dropped", typ, plain);
            if self.hold_ui(typ) { self.pending_ui_dropped += 1; }
            if ui_frame(typ) { self.ui_event("drop_queue", typ, plain.len()); }
            self.note_out_overflow("frame", needed);
            return;
        }
        if let Some(plan) = &mut self.plan {
            plan.reserved_frames += len;
            let body = plain.to_vec();
            return self.publish(move |link| link.send_with_resource_size(typ, &body, resource_size));
        }
        let Some(key) = self.key else { return };
        let body = encrypt_body(plain, key);
        if let Some(frame) = encode_frame(typ, &body) {
            if wire_log_enabled() && !self.require_hub_cert {
                eprintln!(
                    "{}",
                    super::format_wire_frame_tx(self.addr, typ, &frame, super::wire_log_secrets())
                );
            }
            if self.hold_ui(typ) {
                self.pending_ui_bytes += frame.len();
                self.pending_ui.push(PendingUi::Frame(frame));
                self.ui_event("held_ui", typ, plain.len());
                self.browser_event("held", typ, plain);
                if let Some(trace) = &mut self.trace { trace.frame(typ, plain, resource_size, None); }
            } else {
                self.queue_frame(&frame);
                if typ == S2C_WORLDSTATE {
                    self.needs_empty_worldstate = false;
                }
                if typ == S2C_BOUNDS && !self.out_overflow {
                    self.bounds_sent = bounds_view_words(plain);
                }
                if !self.out_overflow && let Some(trace) = &mut self.trace {
                    trace.frame(typ, plain, resource_size, Some(self.out.written + self.out.len() as u64));
                }
                if ui_frame(typ) { self.ui_event("queued", typ, plain.len()); }
                self.browser_event("queued", typ, plain);
            }
        }
    }

    fn mark_skin_installed(&mut self) {
        self.skin_sent = true;
        self.ui_event("release_skin", S2C_SKIN_TEXT, self.pending_ui_bytes);
    }

    fn release_frames_until_file(&mut self, pending: &mut std::vec::IntoIter<PendingUi>) -> Option<FileOffer> {
        for item in pending {
            let frame = match item {
                PendingUi::Frame(frame) => frame,
                PendingUi::BrowserFile(file) => {
                    if self.phase != Phase::Active || !self.skin_sent {
                        self.pending_ui.push(PendingUi::BrowserFile(file));
                    } else {
                        self.pending_ui_bytes -= file.pending_bytes();
                        return Some(*file);
                    }
                    continue;
                }
            };
            let (typ, _, _) = super::frame::peek_frame_header(&frame).expect("encoded frame").expect("complete header");
            if self.hold_ui(typ) || (typ == S2C_TIMING && !self.timing_sent) {
                self.pending_ui.push(PendingUi::Frame(frame));
            } else {
                self.pending_ui_bytes -= frame.len();
                self.queue_frame(&frame);
                let end = self.queued_write_end();
                if !self.out_overflow && let Some(trace) = &mut self.trace
                    && let Ok(Some((typ, _, _))) = super::frame::peek_frame_header(&frame) {
                    trace.release(typ, end);
                }
                if ui_events() && let Ok(Some((kind, _, _))) = super::frame::peek_frame_header(&frame)
                    && matches!(kind, S2C_BROWSE | S2C_BROWSE_RSC | S2C_OUTPUT) {
                    eprintln!("[ui-release] link={} kind={kind} end={}", self.conn_id, self.queued_write_end());
                }
            }
        }
        None
    }

    fn send_frames(&mut self, frames: Vec<(u16, Vec<u8>)>) {
        for (typ, body) in frames {
            self.send(typ, &body);
        }
    }

    pub(super) fn ensure_verb_def(&mut self, id: u32) -> bool {
        if self.sent_verb_defs.contains(&id) {
            return false;
        }
        if let Some(frame) = self.verb_definitions.get(&id).cloned() {
            self.send(0x0011, &frame);
            self.sent_verb_defs.insert(id);
            return true;
        }
        false
    }

    pub(super) fn ensure_verbs(&mut self, ids: &[u32]) {
        if self.verb_definitions.is_empty() || ids.is_empty() {
            return;
        }
        for &id in ids {
            self.ensure_verb_def(id);
        }
    }

    pub(super) fn ensure_verbs_for_body(&mut self, body: &[u8]) {
        if self.verb_definitions.is_empty() {
            return;
        }
        let verbs = referenced_verb_ids(body);
        self.ensure_verbs(&verbs);
    }

    /// Send an appearance body this connection must take (again), after each
    /// overlay, underlay and verb definition it does not have yet, as DD sends
    /// them before the appearance that names them (`ServerSendAppearanceMsg`).
    fn send_appearance(&mut self, world: &WireWorld, body: &[u8]) {
        let own = body.get(..4).map_or(0xffff, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
        let (children, verbs) = referenced_appids_and_verbs(body);
        for child in children {
            if child != own {
                self.ensure_appid(world, child);
            }
        }
        self.ensure_verbs(&verbs);
        self.send(S2C_APPEARANCE, body);
    }

    /// Publish `appid`'s body to this connection unless it already has it.
    fn ensure_appid(&mut self, world: &WireWorld, appid: u32) {
        self.ensure_look(&world.appearances, appid);
    }

    /// `RUSTYOND_DEBUG_DROP_DELAY_MS` only: forget the appearances of each held `0x0073`
    /// whose delay has passed.
    fn apply_held_drops(&mut self, now: Instant) {
        while self.held_drops.front().is_some_and(|(due, _)| *due <= now) {
            let Some((_, ids)) = self.held_drops.pop_front() else { break };
            self.client_dropped(&ids);
            self.trace_here("appearance_dropped_applied", |_| format!("ids={}", ids.len() / 4));
        }
    }

    /// The client says it dropped these appearances (`0x0073`, a list of u32 ids). Each is
    /// sent again the next time it is named, on its own or as an overlay or underlay; what
    /// the map on its screen needs of them is sent again at the next map tick
    /// (`repair_screen`).
    fn client_dropped(&mut self, ids: &[u8]) {
        if ids.len() >= 4 {
            self.drops_reported = true;
            self.screen_stale = true;
        }
        for appid in ids.chunks_exact(4).filter_map(le32) {
            self.sent_appids.remove(&appid);
        }
    }

    /// After a report from the client (`0x0073`): make whole again what the map on its
    /// screen shows.
    ///
    /// A real client drops appearances it has not used for a few map loads, and reports
    /// them only after the next frames it reads. A turf appearance in those frames is built
    /// without each overlay or underlay it lists that the client had dropped by then, and
    /// the client draws the turf so, a quarter of its ground missing, for as long as it
    /// keeps that appearance: DD sends an appearance only when the client lacks that
    /// appearance itself, so nothing ever corrects it. Once the report is in, the link's
    /// books show it: a cell of the map cache names a turf appearance that the client is
    /// counted as not holding, or that lists one it is counted as not holding. Each such
    /// turf appearance goes out again after what it lists that is not held, and its cells
    /// are named again (`0x00f1`): the frames of a first sight. Every tile seen drawn
    /// without a quarter was such a cell when it was pictured.
    ///
    /// Most such cells still draw whole, since the client reports an appearance dropped
    /// while cells built with it keep it; the answer is the same for all of them, because
    /// the reports do not tell the two apart.
    ///
    /// The client writes some reports before an answer reaches it, so they list what the
    /// answer has just sent. An appearance sent by an answer therefore counts as held here
    /// until the next map frame sent for another reason (`screen_repaired`); a cell is
    /// answered again only when it lacks something no answer has sent since that frame.
    fn repair_screen(&mut self, world: &WireWorld) {
        if !self.screen_stale {
            return;
        }
        if !self.sent_refresh {
            self.screen_stale = false;
            return;
        }
        let delay = missed_looks_delay_ms();
        let now = self.tick_age_ms;
        if delay > 0 && missed_looks() != MissedLooks::Stock {
            match self.screen_due {
                None => {
                    self.screen_due = Some(now.wrapping_add(delay));
                    let cells = self.cells_lacking(world);
                    self.trace_repaired(world, "looks_repair_held", 0, &cells, 0);
                    return;
                }
                Some(due) if now.wrapping_sub(due) >= u32::MAX / 2 => return,
                Some(_) => self.screen_due = None,
            }
        }
        self.screen_stale = false;
        let cells = self.cells_lacking(world);
        if cells.is_empty() {
            return;
        }
        if missed_looks() == MissedLooks::Stock {
            self.trace_repaired(world, "looks_unrepaired", 0, &cells, 0);
            return;
        }
        let before = self.out.len();
        let mut whole = HashMap::new();
        let mut named = Vec::with_capacity(cells.len());
        for &(cell, appid, area) in &cells {
            if self.ensure_whole(&world.appearances, appid, &mut whole, 0) {
                named.push((cell, appid, area));
            }
        }
        let looks = whole.values().filter(|sent| **sent).count();
        self.screen_repaired.extend(whole.iter().filter(|(_, sent)| **sent).map(|(appid, _)| *appid));
        if missed_looks() == MissedLooks::Repair {
            for body in WireWorld::cell_refresh_bodies(&named, &[]) {
                self.send(S2C_CELL_REFRESH, &body);
            }
        }
        let bytes = self.out.len().saturating_sub(before);
        self.trace_repaired(world, "looks_repaired", looks, &named, bytes);
    }

    /// The cells of the map cache whose turf appearance the client is counted as not
    /// holding whole (`look_lacking`), as `0x00f1` records: (flat cell, turf appearance,
    /// area).
    fn cells_lacking(&self, world: &WireWorld) -> Vec<(u32, u32, u32)> {
        let mut cells = Vec::new();
        let mut lacking = HashMap::new();
        if let Some((ox, oy, z, w, h)) = self.cache {
            for y in oy..oy.saturating_add(h).min(world.height) {
                for x in ox..ox.saturating_add(w).min(world.width) {
                    let appid = world.turf_appid(x, y, z);
                    if self.look_lacking(&world.appearances, appid, &mut lacking, 0) {
                        let cell = (u32::from(z) * u32::from(world.height) + u32::from(y)) * u32::from(world.width)
                            + u32::from(x);
                        let area = world.turf_area_index_at_cell(cell as usize).unwrap_or(0xffff);
                        cells.push((cell, appid, area));
                    }
                }
            }
        }
        cells
    }

    /// Whether the client is counted as not holding `appid` or an appearance it lists, to
    /// any depth; what `repair_screen` has sent since the last map frame counts as held.
    /// `lacking` remembers the answers of one pass.
    fn look_lacking(&self, looks: &Looks, appid: u32, lacking: &mut HashMap<u32, bool>, depth: u8) -> bool {
        if appid == 0xffff {
            return false;
        }
        if let Some(known) = lacking.get(&appid) {
            return *known;
        }
        let Some(body) = looks.get(&appid) else { return false };
        let mut lacks = !self.sent_appids.contains(&appid) && !self.screen_repaired.contains(&appid);
        // Appearances nest a level or two; the limit only guards against a loop.
        if !lacks && depth < 8 {
            lacks = referenced_appids(body).iter()
                .any(|child| *child != appid && self.look_lacking(looks, *child, lacking, depth + 1));
        }
        lacking.insert(appid, lacks);
        lacks
    }

    /// Publish the appearance of a turf that a map frame is about to name.
    ///
    /// DD sends an appearance when the client lacks that appearance, and so does
    /// `ensure_look`. A turf on the map is kept to the rule of `repair_screen` as well: no
    /// cell names a turf appearance while the client is counted as not holding one that it
    /// lists. So when the link counts the turf's appearance as held and one it lists, at
    /// any depth, as not held, what is not held goes out and then each body that lists it,
    /// as on a first sight. DD sends nothing then.
    ///
    /// `whole` is the memory of one pass over the cells of a frame: which appearances were
    /// looked at, and whether their body went out.
    fn ensure_turf_look(&mut self, looks: &Looks, appid: u32, whole: &mut HashMap<u32, bool>) {
        if !self.drops_reported || missed_looks() == MissedLooks::Stock {
            self.ensure_look(looks, appid);
            return;
        }
        let held = self.sent_appids.contains(&appid) && !whole.contains_key(&appid);
        if self.ensure_whole(looks, appid, whole, 0) && held {
            self.turfs_again += 1;
        }
    }

    /// `ensure_turf_look` for a frame that names one cell.
    fn ensure_cell_look(&mut self, looks: &Looks, appid: u32) {
        self.ensure_turf_look(looks, appid, &mut HashMap::new());
        self.trace_turfs_again();
    }

    /// A map frame is naming cells for a reason of its own: what `repair_screen` sent
    /// before it may be sent again after it.
    fn note_map_frame(&mut self) {
        self.screen_repaired.clear();
    }

    /// Send `appid` unless the client holds it whole: its own body and every appearance it
    /// lists, to any depth. Returns whether its body went out (now or earlier in this pass).
    fn ensure_whole(&mut self, looks: &Looks, appid: u32, whole: &mut HashMap<u32, bool>, depth: u8) -> bool {
        if appid == 0xffff {
            return false;
        }
        if let Some(sent) = whole.get(&appid) {
            return *sent;
        }
        let Some(body) = looks.get(&appid) else { return false };
        let (children, verbs) = referenced_appids_and_verbs(body);
        let mut listed_sent = false;
        // Appearances nest a level or two; the limit only guards against a loop.
        if depth < 8 {
            for child in children {
                if child != appid {
                    listed_sent |= self.ensure_whole(looks, child, whole, depth + 1);
                }
            }
        }
        let send = listed_sent || !self.sent_appids.contains(&appid);
        if send {
            self.ensure_verbs(&verbs);
            self.send(S2C_APPEARANCE, body);
            self.sent_appids.insert(appid);
        }
        whole.insert(appid, send);
        send
    }

    fn ensure_look(&mut self, looks: &Looks, appid: u32) {
        if appid == 0xffff || self.sent_appids.contains(&appid) {
            return;
        }
        if let Some(body) = looks.get(&appid) {
            let (children, verbs) = referenced_appids_and_verbs(body);
            // DD sends an appearance's overlays, underlays and verbs before it.
            for child in children {
                if child != appid {
                    self.ensure_look(looks, child);
                }
            }
            self.ensure_verbs(&verbs);
            self.send(S2C_APPEARANCE, body);
            self.sent_appids.insert(appid);
        }
    }

    /// The appearance id DD writes into `0x0007` for this client.
    ///
    /// With `client.eye == client.mob` it is the live own-mob identity published
    /// by `0x0026`/`0x0009`. With a different eye atom, the world-state builder
    /// takes its appearance from that atom (byond-re 101e4d00), so name the eye's
    /// published map appearance here while the object arrays keep the mob ref.
    fn self_appearance_appid(
        &mut self,
        world: Option<&WireWorld>,
        mob: u32,
        dir: u8,
    ) -> u32 {
        let fallback = self.identity_appid
            .unwrap_or_else(|| world.map_or(0xffff, |world| world.player_appid(dir)));
        let eye = self.view.as_ref().map_or(mob, |view| view.eye);
        if eye == mob {
            return fallback;
        }
        let Some(world) = world else { return fallback };
        let appid = if let Some((x, y, z)) = self.view.as_ref().and_then(|view| view.eye_state.turf_eye) {
            world.turf_appid(x, y, z)
        } else if let Some(object) = world.objects.get(eye) {
            object.appid
        } else {
            return fallback;
        };
        // A map appearance normally goes out with the viewport's object frames,
        // but an eye atom outside the cache still needs its body before `0x0007`.
        self.ensure_appid(world, appid);
        appid
    }

    /// Note a `client.mob`/`client.eye` change before the view is updated.
    ///
    /// A mob entering a container's `.contents` loses its own map appearance:
    /// DD retracts its positioned `0x0007` record with one bare `new`, then
    /// leaves it out. This is independent of `client.eye`: with an AI eye the
    /// same frame can carry the bare record for the old mob while the eye atom
    /// keeps (or regains) a full map record.
    fn note_self_change(&mut self, mob: u32, _eye: u32, mob_mapped: bool) {
        let previous = self.view.as_ref();
        let mob_changed = previous.is_some_and(|view| view.mob != mob && view.mob != 0);
        if !mob_mapped && (self.self_record_sent || mob_changed) {
            self.self_bare_pending = true;
        }
        if mob_mapped {
            self.self_bare_pending = false;
        }
    }

    /// The record and shape for the next `0x0007` with an eye block.
    ///
    /// The mob's own record stays full while it is directly on a turf, even
    /// when the eye is elsewhere. When the mob is contained, the eye atom's own
    /// mob-table record is drawn instead of the mob's; an eye in the obj table
    /// keeps its ordinary `0x0008` record and gets no `0x0007` self record.
    fn take_self_record(
        &mut self,
        world: Option<&WireWorld>,
        mob: u32,
        eye: u32,
    ) -> (SelfRec, SelfRecordMode) {
        let mob_mapped = self.view.as_ref().map_or(true, |view| view.mob_mapped);
        let eye_mob_record = world
            .filter(|_| eye != 0 && eye != mob)
            .and_then(|w| w.objects.get(eye))
            .filter(|object| Table::for_kind(object.kind) == Table::Mob)
            .map(|object| {
                let (reference, key) = world.unwrap().refs.get(Table::Mob, eye)
                    .unwrap_or((object.reference, object.key));
                SelfRec { reference, key }
            });
        let (record, mode) = if self.self_bare_pending {
            self.self_bare_pending = false;
            (self.self_rec, SelfRecordMode::BareNew)
        } else if let Some(record) = eye_mob_record {
            (record, SelfRecordMode::Full)
        } else if mob_mapped {
            (self.self_rec, SelfRecordMode::Full)
        } else {
            (self.self_rec, SelfRecordMode::Empty)
        };
        // Only a full record leaves a positioned self on the client. The bare
        // `new` replaces it; an empty tail sends nothing and leaves the state as
        // it was (normally already retracted by that bare record).
        match mode {
            SelfRecordMode::Full => self.self_record_sent = true,
            SelfRecordMode::BareNew => self.self_record_sent = false,
            SelfRecordMode::Empty => {}
        }
        (record, mode)
    }

    /// The vision fields the next `0x0007` must carry, marked as sent.
    /// `position` is the tile pair the previous world state named: DD sets its
    /// x/y axis bits from that pair, not from the mob's `dir` (101e4d00).
    fn take_vision(&mut self, eye: &EyeState, position: Option<(u16, u16)>) -> VisionDelta {
        let delta = self.vision_sent.delta(eye);
        self.vision_sent.commit(&delta);
        VisionDelta {
            view_origin_sent: Some(self.view_origin_sent),
            position_sent: position,
            ..delta
        }
    }

    /// Before a movement `0x0007`: the `0x0008` origin header dd.exe sends
    /// when the view origin moves. The `0x0007` built with `take_vision`'s
    /// delta carries the same change in 0x08/0x10.
    fn send_view_origin(&mut self, world: &WireWorld, x: u16, y: u16, view: Viewport) {
        let Some(now) = world.view_origin_clamped(x, y, view) else { return };
        if let Some(body) = WireWorld::view_origin_body(self.view_origin_sent, now) {
            self.send(S2C_INVIEW, &body);
        }
    }

    /// Record the view origin a `0x0007` at `(x, y)` carried.
    fn note_view_origin(&mut self, world: &WireWorld, x: u16, y: u16, view: Viewport) {
        if let Some(now) = world.view_origin_clamped(x, y, view) {
            self.view_origin_sent = now;
        }
    }

    /// Return whether the eye's turf entered a different area than last sent,
    /// ensuring that area's appearance has been published and recording it.
    fn take_area_change(&mut self, world: &WireWorld, x: u16, y: u16, z: u16) -> bool {
        let area_ref = world.eye_area_ref(x, y, z);
        let changed = self.area_sent != Some(area_ref);
        if changed {
            if let Some(appid) = world.area_appids.get(area_ref) {
                self.ensure_appid(world, appid);
            }
            self.area_sent = Some(area_ref);
        }
        changed
    }

    /// Send the map cache centred on `(x, y, z)` in full (`0x0061`/`0x0020`)
    /// with the appearance bodies its cells name.
    fn send_full_cache(&mut self, world: &WireWorld, x: u16, y: u16, z: u16, view: Viewport) {
        let (ox, oy, w, h) = world.cache_rect(x, y, view);
        let cells = world.cache_gain(x, y, view, (u16::MAX, u16::MAX));
        let (turfs, areas) = world.cell_appids(&cells, z);
        let mut whole = HashMap::new();
        for id in turfs {
            self.ensure_turf_look(&world.appearances, id, &mut whole);
        }
        self.trace_turfs_again();
        self.note_map_frame();
        self.send(S2C_MAPGRID, &world.map_grid_body_with(x, y, z, view));
        for id in areas {
            self.ensure_appid(world, id);
        }
        let mut bound = std::mem::take(&mut self.areas_bound);
        let area_grid = world.turf_grid_body_bound(x, y, z, view, &mut bound);
        self.areas_bound = bound;
        self.cache = Some((ox, oy, z, w, h));
        self.cache_centre = Some((x, y, z));
        self.sync_remote_anchors(world, Some(&area_grid));
        self.trace_named_cells(world, cells, z);
    }

    /// Keep the map cache around a moving eye, as DD's per-tick turf pass does:
    /// nothing while the eye stays within `CACHE_SLACK` tiles of the centre
    /// the cache was sent for; past that, a `0x0014` with only the cells the
    /// client lacks (a full `0x0061` on a z change).
    fn follow_eye(&mut self, world: &WireWorld, x: u16, y: u16, z: u16, view: Viewport) {
        let Some((cx, cy, cz)) = self.cache_centre else { return };
        if cz == z && x.abs_diff(cx) <= CACHE_SLACK && y.abs_diff(cy) <= CACHE_SLACK {
            return;
        }
        let old = self.cache.filter(|c| c.2 == z && cz == z);
        let Some((oox, ooy, _, _, _)) = old else {
            self.send_full_cache(world, x, y, z, view);
            return;
        };
        // DD keeps the cache, and its centre, while the recentred footprint
        // still has the same origin (the eye near a world edge).
        if world.cache_origin(x, y, view) == (oox, ooy) {
            return;
        }
        let cells = world.cache_gain(x, y, view, (oox, ooy));
        let (turfs, areas) = world.cell_appids(&cells, z);
        let mut whole = HashMap::new();
        for id in turfs {
            self.ensure_turf_look(&world.appearances, id, &mut whole);
        }
        self.trace_turfs_again();
        self.note_map_frame();
        let mut bound = std::mem::take(&mut self.areas_bound);
        let (map, area_grid) = world.cache_delta_bodies(x, y, z, view, (oox, ooy), &mut bound);
        self.areas_bound = bound;
        self.send(S2C_MAPGRID_DELTA, &map);
        for id in areas {
            self.ensure_appid(world, id);
        }
        let (ox, oy, w, h) = world.cache_rect(x, y, view);
        self.cache = Some((ox, oy, z, w, h));
        self.cache_centre = Some((x, y, z));
        self.sync_remote_anchors(world, Some(&area_grid));
        if crate::net::trace("map") {
            self.log(format!("cache follows eye to ({x},{y},{z}): {} new cells", cells.len()));
        }
        self.trace_named_cells(world, cells, z);
    }

    /// For a test link marked refreshed without a world burst: record the bounds that
    /// burst would have announced, as every real refreshed link has.
    #[cfg(test)]
    fn assume_bounds(&mut self, world: &WireWorld, viewport: Viewport) {
        self.bounds_sent = bounds_view_words(&world.bounds_body_with(true, viewport));
    }

    fn viewport_in(&self, world: &WireWorld) -> Viewport {
        self.view.as_ref()
            .filter(|view| view.view_w > 0 && view.view_h > 0)
            .map(|view| view.viewport())
            .unwrap_or_else(|| world.viewport())
    }

    fn hold(&mut self, table: Table, o: &WireObject) {
        let old = self.held_by_object.insert(o.object_id, (table, o.reference));
        match old {
            Some(old) if old == (table, o.reference) => {}
            Some(old) => {
                self.held.remove(&old);
                self.anim_pending.push(o.object_id);
            }
            None => self.anim_pending.push(o.object_id),
        }
        let held = Held::of(o);
        let old_key = self.held.insert((table, o.reference), held).map(|h| h.key);
        // A new record, or one under a new key (the client tears the old atom down,
        // vis_contents included), needs its vis_contents again, and holders naming it
        // need its reference.
        if old != Some((table, o.reference)) || old_key != Some(held.key) {
            self.vis_touched.insert(o.object_id);
            self.vis_sent.remove(&o.object_id);
            // The client's new atom starts without particles.
            self.particles_sent.remove(&o.object_id);
            self.particles_records_dirty = true;
        }
    }

    /// Forget every record this connection holds (a world resend).
    fn reset_records(&mut self) {
        self.held.clear();
        self.held_by_object.clear();
        self.image_children.clear();
        self.vis_required.clear();
        self.vis_remote.clear();
        self.vis_remote_sent.clear();
        self.vis_sent.clear();
        self.vis_touched.clear();
        self.vis_resize_clears.clear();
        self.pending_resize_ready = false;
        self.vis_full = true;
        self.particles_sent.clear();
        self.particles_records_dirty = true;
    }

    fn unhold(&mut self, object: u32) -> Option<(Table, u32, u16)> {
        let &(table, reference) = self.held_by_object.get(&object)?;
        self.held_by_object.remove(&object);
        self.image_children.remove(&object);
        self.vis_touched.insert(object);
        self.vis_sent.remove(&object);
        self.particles_sent.remove(&object);
        self.particles_records_dirty = true;
        let held = self.held.remove(&(table, reference))?;
        Some((table, reference, held.key))
    }

    /// Bring the records this connection holds in line with the scene.
    ///
    /// `only = None` is a full pass over the client's map cache, retracting
    /// every held record outside it; `Some(ids)` checks just those atoms. New
    /// or changed records go out as table frames (objs in `0x0008`, mobs in a
    /// header-less `0x0007`) after their appearance bodies; records that left
    /// the cache get an OffView `pos`. The own mob is drawn by `0x0007` only
    /// while it still sits directly on a turf; when it enters a container its
    /// record is retracted and the next `0x0007` replaces it with one bare
    /// `new`. An eye atom keeps its ordinary map record. Nothing is sent before
    /// the world burst.
    fn sync_objects(&mut self, world: &WireWorld, only: Option<&[u32]>) {
        if !self.sent_refresh {
            return;
        }
        let view = self.viewport_in(world);
        let (ox, oy, w, h) = world.cache_rect(self.player_x, self.player_y, view);
        let z = self.player_z;
        let eye = self.draw_view(world, view);
        let inside = |o: &WireObject| world.objects.drawn_in_rect_one(o, ox, oy, w, h, z, eye);
        self.sync_remote_anchors(world, None);
        let me = self.self_mob;
        let mut updates: Vec<WireObject> = Vec::new();
        let mut gone: Vec<(Table, u32, u16)> = Vec::new();
        let consider = |c: &mut MapLink, o: &WireObject, updates: &mut Vec<WireObject>| {
            let table = Table::for_kind(o.kind);
            if c.held.get(&(table, o.reference)) != Some(&Held::of(o)) {
                updates.push(o.clone());
            }
        };
        match only {
            None => {
                let visible = world.objects.drawn_in_rect(ox, oy, w, h, z, eye);
                let mut keep: HashSet<(Table, u32)> = HashSet::with_capacity(visible.len());
                for o in visible {
                    if Some(o.object_id) == me {
                        continue;
                    }
                    keep.insert((Table::for_kind(o.kind), o.reference));
                    consider(self, o, &mut updates);
                }
                let mut stale: Vec<u32> = self.held.iter()
                    .filter(|(k, held)| !keep.contains(k)
                        && !self.vis_required.contains(&held.object)
                        && !self.image_children.contains_key(&held.object))
                    .map(|(_, held)| held.object)
                    .collect();
                stale.sort_unstable();
                for object in stale {
                    if let Some(g) = self.unhold(object) {
                        gone.push(g);
                    }
                }
            }
            Some(ids) => {
                for &id in ids {
                    match world.objects.get(id) {
                        Some(o) if Some(id) != me && inside(o) => {
                            // A slot that changed tables or refs is a new record.
                            if self.held_by_object.get(&id)
                                .is_some_and(|&k| k != (Table::for_kind(o.kind), o.reference))
                            {
                                if let Some(g) = self.unhold(id) {
                                    gone.push(g);
                                }
                            }
                            consider(self, o, &mut updates);
                        }
                        // An image-only child lives outside the map and the
                        // screen list, so a visual change on it must not be
                        // mistaken for a map object leaving the cache: that
                        // would drop the record and the provenance DD's image
                        // rescan needs when the image is removed.
                        _ if self.vis_required.contains(&id)
                            || self.image_children.contains_key(&id) => {}
                        _ => {
                            if let Some(g) = self.unhold(id) {
                                gone.push(g);
                            }
                        }
                    }
                }
            }
        }
        // If the mob's positioned own record was retracted while it is
        // contained, the next `0x0007` needs one bare `new` to replace it. A
        // fresh link never had that record, and a mapped eye atom keeps its own.
        let mob_mapped = self.view.as_ref().map_or(true, |view| view.mob_mapped);
        if self.self_record_sent && !mob_mapped
            && gone.iter().any(|(_, object, _)| Some(*object) == me)
        {
            self.self_bare_pending = true;
        }
        if !gone.is_empty() {
            for table in [Table::Obj, Table::Mob] {
                let records: Vec<(u32, u16)> = gone.iter()
                    .filter(|(t, _, _)| *t == table)
                    .map(|&(_, r, k)| (r, k))
                    .collect();
                if !records.is_empty() {
                    self.send_frames(WireWorld::offview_frames(table, &records));
                }
            }
        }
        if updates.is_empty() {
            return;
        }
        for o in &updates {
            self.ensure_appid(world, o.appid);
        }
        let (appearance_only, full): (Vec<_>, Vec<_>) = updates.iter().partition(|o| {
            let current = Held::of(o);
            self.held.get(&(Table::for_kind(o.kind), o.reference)).is_some_and(|old|
                current == Held { appid: current.appid, ..*old })
        });
        for o in &updates {
            self.hold(Table::for_kind(o.kind), o);
        }
        self.send_frames(WireWorld::object_frames(&full));
        self.send_frames(WireWorld::appearance_updates(&appearance_only));
    }

    /// Publish a visual change on an atom that is visible only because a
    /// `client.images` image named it as a `vis_contents` child. Such an atom has
    /// no `world.objects` record, so `sync_objects` never reaches it; TG's radial
    /// slices live here, and `MouseEntered` changes their `icon_state`.
    fn sync_image_children(&mut self, world: &WireWorld, objects: &[(u32,u32)]) {
        if !self.sent_refresh {
            return;
        }
        let mut updates = Vec::new();
        for &(object,appid) in objects {
            let Some(&(table, reference)) = self.image_children.get(&object) else { continue };
            if self.held_by_object.get(&object) != Some(&(table, reference)) {
                continue;
            }
            let Some(old) = self.held.get(&(table, reference)).copied() else { continue };
            if old.object != object {
                continue;
            }
            if old.appid == appid {
                continue;
            }
            let kind = if table == Table::Mob { 0x08 } else { 0x09 };
            updates.push(WireObject {
                pixel: old.pixel,
                object_id: object,
                appid,
                x: old.x,
                y: old.y,
                z: old.z,
                dir: old.dir,
                kind,
                reference,
                key: old.key,
            });
        }
        if updates.is_empty() {
            return;
        }
        // Appearance bodies precede the records that name them, as for an
        // ordinary map movable.
        for o in &updates {
            self.ensure_appid(world, o.appid);
        }
        for o in &updates {
            self.hold(Table::for_kind(o.kind), o);
        }
        let refs: Vec<&WireObject> = updates.iter().collect();
        self.send_frames(WireWorld::object_frames(&refs));
    }

    /// Send the vis_contents records this connection should now have and doesn't.
    /// Returns how many entries could not be named for it.
    fn sync_vis(&mut self, world: &WireWorld, state: &VisState) -> usize {
        let (mut records, unsent) = self.vis_records(state, &|x, y, z| world.turf_appid(x, y, z));
        let clears = std::mem::take(&mut self.vis_resize_clears);
        if !clears.is_empty() {
            let mut combined = clears;
            combined.append(&mut records);
            records = combined;
        }
        for record in &records {
            if let super::vis::VisRecord::Turf { appid, .. } = *record && appid != 0xffff {
                self.ensure_appid(world, appid);
            }
        }
        for body in super::vis::cell_refresh_bodies(&records) {
            self.send(S2C_VIS_REFRESH, &body);
        }
        if std::mem::take(&mut self.pending_resize_ready) {
            self.send(S2C_CLIENT_READY, &[]);
        }
        unsent
    }

    fn known_vis_ref(&self, object: u32) -> Option<(Table, u32)> {
        if self.self_mob == Some(object) {
            return Some((Table::Mob, self.self_rec.reference));
        }
        if let Some(p) = self.hud_by_object.get(&object) {
            return Some((Table::for_wire_kind(p.kind), p.ref_id));
        }
        self.held_by_object.get(&object).copied()
    }

    fn vis_root(&self, world: &WireWorld, object: u32) -> bool {
        if self.self_mob == Some(object)
            || self.hud_by_object.contains_key(&object)
        {
            return true;
        }
        world.objects.get(object).is_some_and(|o| self.map_root_visible(world, o))
            && self.held_by_object.contains_key(&object)
    }

    /// A held off-map child may receive vis records but cannot root a graph.
    /// HUD and self root it regardless of map position.
    fn visible_holders(&self, state: &VisState, root_world: Option<&WireWorld>) -> Vec<u32> {
        let mut ids = Vec::new();
        if let Some((ox, oy, z, w, h)) = self.cache
            && w > 0
            && h > 0
        {
            let has_turfs = state.turf_holder_zs.contains_key(&z);
            let has_borders = state.native_border_zs.contains_key(&z);
            if has_turfs || has_borders {
                let last_x = ox.saturating_add(w - 1);
                if has_turfs {
                    for y in oy..=oy.saturating_add(h - 1) {
                        ids.extend(state.turfs.range((z, y, ox, 0)..=(z, y, last_x, u32::MAX))
                            .map(|&(_, _, _, id)| id));
                    }
                }
                if has_borders {
                    for y in oy..=oy.saturating_add(h - 1) {
                        ids.extend(state.native_borders.range((z, y, ox, 0)..=(z, y, last_x, u32::MAX))
                            .map(|&(_, _, _, id)| id));
                    }
                }
            }
        }
        if state.by_movable.is_empty() { return ids; }
        if let Some(object) = self.self_mob
            && let Some(holders) = state.by_movable.get(&object)
        {
            ids.extend_from_slice(holders);
        }
        if state.by_movable.len() < self.hud_by_object.len() {
            for (object, holders) in &state.by_movable {
                if self.hud_by_object.contains_key(object) {
                    ids.extend_from_slice(holders);
                }
            }
        } else {
            for &object in self.hud_by_object.keys() {
                if let Some(holders) = state.by_movable.get(&object) {
                    ids.extend_from_slice(holders);
                }
            }
        }
        if state.by_movable.len() < self.held_by_object.len() {
            for (&object, holders) in &state.by_movable {
                if self.held_by_object.contains_key(&object)
                    && root_world.is_none_or(|w| w.objects.get(object).is_some_and(|o| self.map_root_visible(w, o)))
                {
                    ids.extend_from_slice(holders);
                }
            }
        } else {
            for &object in self.held_by_object.keys() {
                if let Some(holders) = state.by_movable.get(&object)
                    && root_world.is_none_or(|w| w.objects.get(object).is_some_and(|o| self.map_root_visible(w, o)))
                {
                    ids.extend_from_slice(holders);
                }
            }
        }
        ids
    }

    /// Like `visible_holders`, but only returns non-pure-native (DM) vis holders:
    /// pure native see-through turfs and borders are already materialized at chunk
    /// granularity by `resolve_pending_native_see_through`.
    fn visible_dm_vis_holders(&self, state: &VisState, root_world: Option<&WireWorld>) -> Vec<u32> {
        let mut ids = Vec::new();
        if let Some((ox, oy, z, w, h)) = self.cache
            && w > 0
            && h > 0
            && state.dm_turf_holder_zs.contains_key(&z)
        {
            let last_x = ox.saturating_add(w - 1);
            for y in oy..=oy.saturating_add(h - 1) {
                ids.extend(
                    state
                        .dm_turfs
                        .range((z, y, ox, 0)..=(z, y, last_x, u32::MAX))
                        .map(|&(_, _, _, id)| id),
                );
            }
        }
        if state.by_movable.is_empty() { return ids; }
        if let Some(object) = self.self_mob
            && let Some(holders) = state.by_movable.get(&object)
        {
            ids.extend_from_slice(holders);
        }
        if state.by_movable.len() < self.hud_by_object.len() {
            for (object, holders) in &state.by_movable {
                if self.hud_by_object.contains_key(object) {
                    ids.extend_from_slice(holders);
                }
            }
        } else {
            for &object in self.hud_by_object.keys() {
                if let Some(holders) = state.by_movable.get(&object) {
                    ids.extend_from_slice(holders);
                }
            }
        }
        if state.by_movable.len() < self.held_by_object.len() {
            for (&object, holders) in &state.by_movable {
                if self.held_by_object.contains_key(&object)
                    && root_world.is_none_or(|w| w.objects.get(object).is_some_and(|o| self.map_root_visible(w, o)))
                {
                    ids.extend_from_slice(holders);
                }
            }
        } else {
            for &object in self.held_by_object.keys() {
                if let Some(holders) = state.by_movable.get(&object)
                    && root_world.is_none_or(|w| w.objects.get(object).is_some_and(|o| self.map_root_visible(w, o)))
                {
                    ids.extend_from_slice(holders);
                }
            }
        }
        ids
    }

    fn reachable_vis(&self, world: &WireWorld, state: &VisState) -> VisRequirements {
        let mut pending = self.visible_holders(state, Some(world));
        let mut visited = HashSet::new();
        let mut required = VisRequirements::default();
        while let Some(id) = pending.pop() {
            if !visited.insert(id) { continue; }
            if state.native_border_ids.contains(&id) {
                required.movables.insert(id);
            }
            if let Some(holder) = state.holders.get(&id) {
                for entry in &holder.items {
                    match *entry {
                        VisEntry::Movable(object) => {
                            required.movables.insert(object);
                            pending.push(object);
                        }
                        VisEntry::Turf { x, y, z, .. }
                            if x < world.width && y < world.height && z < world.depth
                            && !self.caches_cell(x, y, z) && required.turfs.insert((x, y, z)) =>
                        {
                            // A projected cell can itself be transparent. Its
                            // contents occupy their normal world coordinates.
                            if state.turf_holder_zs.contains_key(&z) {
                                pending.extend(state.turfs.range((z,y,x,0)..=(z,y,x,u32::MAX)).map(|p| p.3));
                            }
                            if state.native_border_zs.contains_key(&z) {
                                pending.extend(state.native_borders.range((z,y,x,0)..=(z,y,x,u32::MAX)).map(|p| p.3));
                            }
                            for object in world.objects.in_rect(x, y, 1, 1, z) {
                                required.movables.insert(object.object_id);
                                pending.push(object.object_id);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        required
    }

    /// The `0x00d8` records this connection needs now, in holder order, and how many
    /// entries it could not be told about. Only holders that changed, whose own or
    /// whose items' records this connection gained or lost, or (after a reset or a
    /// cache move) every holder, are looked at.
    fn vis_records(
        &mut self,
        state: &VisState,
        turf_appid: &dyn Fn(u16, u16, u16) -> u32,
    ) -> (Vec<super::vis::VisRecord>, usize) {
        use std::collections::BTreeSet;
        use super::vis::{turf_record, VisItem, VisRecord, VIS_MOB, VIS_OBJ, VIS_TURF};
        let cache_moved = self.cache != self.vis_cache_seen;
        self.vis_cache_seen = self.cache;
        let full = std::mem::take(&mut self.vis_full) || cache_moved;
        let touched = std::mem::take(&mut self.vis_touched);
        let ids: BTreeSet<u32> = if full {
            let mut ids: BTreeSet<_> = self.visible_holders(state, None).into_iter()
                .chain(self.vis_sent.keys().copied()).collect();
            for &(x, y, z) in self.vis_remote.keys() {
                if state.turf_holder_zs.contains_key(&z) {
                    ids.extend(state.turfs.range((z,y,x,0)..=(z,y,x,u32::MAX)).map(|p| p.3));
                }
                if state.native_border_zs.contains_key(&z) {
                    ids.extend(state.native_borders.range((z,y,x,0)..=(z,y,x,u32::MAX)).map(|p| p.3));
                }
            }
            ids
        } else {
            let mut ids: BTreeSet<u32> = state.changed.iter().copied().collect();
            for &object in &touched {
                ids.insert(object);
                if let Some(holders) = state.by_item.get(&object) {
                    ids.extend(holders.iter().copied());
                }
            }
            ids
        };
        let table_kind = |table: Table| if table == Table::Mob { VIS_MOB } else { VIS_OBJ };
        let mut unsent = 0;
        let mut records = Vec::new();
        for id in ids {
            let Some(holder) = state.holders.get(&id) else {
                // The holder emptied or was deleted: a connection that was shown its
                // contents is told they are gone, where it still has the record.
                let empty = match self.vis_sent.remove(&id) {
                    Some(VisRecord::Turf { x, y, z, items, .. }) if !items.is_empty()
                        && self.caches_cell(x, y, z) => {
                        Some(turf_record(x, y, z, 0xffff, Vec::new()))
                    }
                    Some(VisRecord::Turf { x, y, z, items, .. }) if !items.is_empty()
                        && self.vis_remote.contains_key(&(x, y, z)) => {
                        // Still a remote projected turf: let the remote-leaf pass below
                        // publish its current appearance with empty items instead of a
                        // duplicate 0xffff clear.
                        None
                    }
                    Some(VisRecord::Atom { kind, reference, items }) if !items.is_empty()
                        && self.known_vis_ref(id).is_some_and(|(t, r)| table_kind(t) == kind && r == reference) =>
                    {
                        Some(VisRecord::Atom { kind, reference, items: Vec::new() })
                    }
                    _ => None,
                };
                if let Some(record) = empty {
                    self.vis_sent.insert(id, record.clone());
                    records.push(record);
                }
                continue;
            };
            let mut items = Vec::with_capacity(holder.items.len());
            let mut skipped = 0;
            for entry in &holder.items {
                match *entry {
                    VisEntry::Turf { cell, x, y, z } if self.caches_cell(x, y, z)
                        || self.vis_remote.contains_key(&(x,y,z)) => {
                        items.push(VisItem { kind: VIS_TURF, value: cell });
                    }
                    VisEntry::Movable(object) => match self.known_vis_ref(object) {
                        Some((table, reference)) => items.push(VisItem { kind: table_kind(table), value: reference }),
                        None => skipped += 1,
                    },
                    _ => skipped += 1,
                }
            }
            let record = match holder.place {
                VisPlace::Turf(x, y, z) if self.caches_cell(x, y, z) => {
                    Some(turf_record(x, y, z, turf_appid(x, y, z), items))
                }
                VisPlace::Turf(x, y, z) if self.vis_remote.contains_key(&(x, y, z)) => {
                    if items.is_empty() {
                        unsent += skipped;
                        self.vis_sent.remove(&id);
                        continue;
                    }
                    Some(turf_record(x, y, z, turf_appid(x, y, z), items))
                }
                VisPlace::Movable(object) => self.known_vis_ref(object).map(|(table, reference)| {
                    VisRecord::Atom { kind: table_kind(table), reference, items }
                }),
                _ => None,
            };
            let Some(record) = record else {
                self.vis_sent.remove(&id);
                continue;
            };
            unsent += skipped;
            if self.vis_sent.get(&id) == Some(&record) {
                continue;
            }
            // A first record that holds nothing tells the client nothing new.
            let empty = match &record {
                VisRecord::Turf { items, .. } | VisRecord::Atom { items, .. } => items.is_empty(),
            };
            if empty && !self.vis_sent.contains_key(&id) {
                continue;
            }
            self.vis_sent.insert(id, record.clone());
            records.push(record);
        }
        // Stock dd.exe 516 registers each off-cache projected leaf turf in
        // `0x00d8` with its real appearance and `items = []` ahead of any
        // holder referencing it, re-emits it on appearance edits, and clears it
        // with `appid = 0xffff` when it leaves view.
        let mut remote_leaves = Vec::new();
        if !self.vis_remote.is_empty() || !self.vis_remote_sent.is_empty() {
            let has_sent_holder = |vis_sent: &HashMap<u32, VisRecord>, x: u16, y: u16, z: u16| {
                state.turfs.range((z, y, x, 0)..=(z, y, x, u32::MAX)).any(|&(_, _, _, tid)| {
                    matches!(vis_sent.get(&tid), Some(VisRecord::Turf { items, .. }) if !items.is_empty())
                })
            };
            let mut dropped: Vec<_> = self
                .vis_remote_sent
                .keys()
                .copied()
                .filter(|&(x, y, z)| {
                    !self.vis_remote.contains_key(&(x, y, z))
                        || has_sent_holder(&self.vis_sent, x, y, z)
                })
                .collect();
            dropped.sort_unstable_by_key(|&(x, y, z)| (z, y, x));
            for pos @ (x, y, z) in dropped {
                self.vis_remote_sent.remove(&pos);
                if !self.vis_remote.contains_key(&pos)
                    && !self.caches_cell(x, y, z)
                    && !has_sent_holder(&self.vis_sent, x, y, z)
                {
                    remote_leaves.push(VisRecord::Turf { x, y, z, appid: 0xffff, items: Vec::new() });
                }
            }
            let mut needed = Vec::new();
            for &(x, y, z) in self.vis_remote.keys() {
                if has_sent_holder(&self.vis_sent, x, y, z) {
                    continue;
                }
                let appid = turf_appid(x, y, z);
                if self.vis_remote_sent.get(&(x, y, z)) != Some(&appid) {
                    needed.push((z, y, x, appid));
                }
            }
            needed.sort_unstable();
            for (z, y, x, appid) in needed {
                self.vis_remote_sent.insert((x, y, z), appid);
                remote_leaves.push(VisRecord::Turf { x, y, z, appid, items: Vec::new() });
            }
        }
        if !self.vis_remote.is_empty() && records.len() > 1 {
            let (mut remote_holders, mut rest): (Vec<_>, Vec<_>) = records.into_iter().partition(|rec| {
                matches!(rec, VisRecord::Turf { x, y, z, .. } if self.vis_remote.contains_key(&(*x, *y, *z)))
            });
            remote_holders.append(&mut rest);
            records = remote_holders;
        }
        if !remote_leaves.is_empty() {
            remote_leaves.append(&mut records);
            records = remote_leaves;
        }
        (records, unsent)
    }

    /// Retract records whose atoms were destroyed.
    fn forget_objects(&mut self, ids: &[u32]) {
        let mut gone = Vec::new();
        for &id in ids {
            if let Some(g) = self.unhold(id) {
                gone.push(g);
            }
        }
        for table in [Table::Obj, Table::Mob] {
            let records: Vec<(u32, u16)> = gone.iter()
                .filter(|(t, _, _)| *t == table)
                .map(|&(_, r, k)| (r, k))
                .collect();
            if !records.is_empty() {
                self.send_frames(WireWorld::delete_frames(table, &records));
            }
        }
    }

    /// The VM atom a table ref names for this connection: its own mob, a map
    /// record it holds, or one of its screen atoms. Anything else is refused,
    /// so input can only name atoms the client was actually sent.
    fn resolve_ref(&self, table: Table, reference: u32) -> Option<u32> {
        if table == Table::Mob && reference == self.self_rec.reference {
            if let Some(mob) = self.self_mob {
                return Some(mob);
            }
        }
        if let Some(held) = self.held.get(&(table, reference)) {
            return Some(held.object);
        }
        self.hud_by_ref.get(&(table, reference)).map(|p| p.object_id)
    }

    /// Whether flat map cell `(x, y, z)` is inside the footprint this client
    /// was last sent.
    fn caches_cell(&self, x: u16, y: u16, z: u16) -> bool {
        self.cache.is_some_and(|(ox, oy, cz, w, h)| {
            cz == z && x >= ox && u32::from(x - ox) < u32::from(w)
                && y >= oy && u32::from(y - oy) < u32::from(h)
        })
    }


    fn send_raw_frame(&mut self, typ: u16, encrypted_body: Vec<u8>) {
        if let Some(frame) = encode_frame(typ, &encrypted_body) {
            if wire_log_enabled() && !self.require_hub_cert {
                eprintln!(
                    "{}",
                    super::format_wire_frame_tx(self.addr, typ, &frame, super::wire_log_secrets())
                );
            }
            self.queue_frame(&frame);
        }
    }

}

impl Client {
    fn skin_installed(&mut self) {
        self.map.mark_skin_installed();
        self.release_pending_frames();
    }

    fn release_pending_frames(&mut self) {
        let mut pending = std::mem::take(&mut self.pending_ui).into_iter();
        while let Some(file) = self.map.release_frames_until_file(&mut pending) {
            file.send(self);
        }
    }

    fn login_event(&self) -> ClientLogin {
        ClientLogin {
            connection: self.conn_id, key: self.display_key.clone(), gender: self.gender.clone(), addr: self.addr,
            version: self.client_version, build: self.build, computer_id: self.computer_id.clone(), topic: self.login_topic.clone(),
        }
    }

    fn redirect_to_door(&mut self, body: &[u8]) {
        // The operator-configured link is the sole pre-admission UI message.
        self.phase = Phase::AwaitingLogin;
        self.send(S2C_LINK, body);
        self.phase = Phase::Redirecting { deadline: Instant::now() + Duration::from_secs(2) };
    }

    fn check_admitted_size(&mut self, typ: u16, len: usize, limits: &ClientLimits, total_resources: usize) -> Result<(), String> {
        let max_plain = limits.max_frame_bytes(typ, total_resources);
        if len <= max_plain.saturating_add(1) { return Ok(()); }
        self.drops.frame_oversize += 1;
        self.log_limit("frame_size", || format!("refused oversize frame type=0x{typ:04x} len={len} max={max_plain}"));
        Err(self.send_quit(QuitReason::Unexpected, 0))
    }

    /// Stop at this header and its declared end. Dispatch can change the
    /// sequence prefix and the size policy before the next byte is read.
    fn read_next_frame(&mut self, pending_topic: bool, budget: &mut usize, now: Instant,
        admitted: Option<(&ClientLimits, usize)>)
        -> Result<Option<(u16, Frame)>, String>
    {
        match self.topic_io {
            TopicIo::Writing(_) => return Ok(None),
            TopicIo::HalfClosed(start) if now.duration_since(start) < Duration::from_secs(30) => return Ok(None),
            TopicIo::HalfClosed(_) => return Err("world topic peer closed while waiting for a reply".into()),
            TopicIo::Reading => {}
        }
        let mut buf = [0; 8192];
        loop {
            if let Some((limits, resources)) = admitted
                && let Some((typ, _, len)) = self.reader.header()? {
                self.check_admitted_size(typ, len, limits, resources)?;
            }
            let limit = self.reader.max_payload().unwrap_or(super::frame::K_MAX_EXT_PAYLOAD);
            let size = self.reader.limited_read_size(limit)?;
            if size == 0 { return self.reader.next(); }
            let read_len = size.min(*budget).min(buf.len());
            if read_len == 0 { return Ok(None); }
            match self.stream.read(&mut buf[..read_len]) {
                Ok(0) if pending_topic => {
                    self.topic_io = TopicIo::HalfClosed(now);
                    return Ok(None);
                }
                Ok(0) => return Err("peer closed".into()),
                Ok(n) => {
                    *budget -= n;
                    if pending_topic { return Err("unexpected data on world topic link".into()); }
                    self.last_input_at = now;
                    if !self.require_hub_cert && wire_log_enabled() && super::wire_log_secrets() {
                        eprintln!("[net] <- {} {}", self.addr, hex_dump(&buf[..n]));
                    }
                    self.reader.feed(&buf[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.to_string()),
            }
        }
    }

    /// A full transfer table (or another live transfer using the same wire
    /// ID) delays the offer. Its payload and queue node remain charged.
    fn offer_transfer(&mut self, rid: u32, t: Transfer, offer: Vec<u8>, slots: usize) {
        if self.out_overflow { return; }
        let load_rsc_active = !t.is_load_rsc && self.transfers.values().any(|tr| tr.is_load_rsc);
        let queued = load_rsc_active
            || (!t.is_load_rsc && !self.waiting_offers.is_empty())
            || self.transfers.len() >= slots
            || self.transfers.contains_key(&rid);
        let overhead = if queued { Self::offer_charge(&offer) } else { 0 };
        let charge = t.held_file_bytes.saturating_add(overhead);
        let needed = self.total_queued_bytes().saturating_add(charge);
        if needed > self.out_queue_cap {
            self.note_out_overflow("transfer", needed);
            return;
        }
        let next = self.pushed_transfer_bytes + charge;
        self.set_pushed_transfer_bytes(next);
        if queued {
            self.waiting_offers.push_back((rid, t, offer));
        } else {
            self.start_offer(rid, t, &offer);
        }
    }

    fn offer_charge(offer: &[u8]) -> usize {
        offer.len() + std::mem::size_of::<(u32, Transfer, Vec<u8>)>()
    }

    fn start_offer(&mut self, rid: u32, mut t: Transfer, offer: &[u8]) {
        self.send(S2C_RESOURCE, offer);
        t.last_activity = Instant::now();
        t.write_end = self.queued_write_end();
        self.transfers.insert(rid, t);
    }

    fn resume_offers(&mut self, slots: usize) {
        let load_rsc_active = self.transfers.values().any(|t| t.is_load_rsc);
        while self.transfers.len() < slots && !self.out_overflow {
            let Some((rid, t, _)) = self.waiting_offers.front() else { break };
            if (!t.is_load_rsc && load_rsc_active) || self.transfers.contains_key(rid) { break; }
            let (rid, transfer, offer) = self.waiting_offers.pop_front().unwrap();
            let next = self.pushed_transfer_bytes - Self::offer_charge(&offer);
            self.set_pushed_transfer_bytes(next);
            self.start_offer(rid, transfer, &offer);
        }
    }

    fn pull_waits_for_output(&self, body: &[u8]) -> bool {
        if self.out.is_empty() { return false; }
        let Some(pull) = parse_resource_pull(body) else { return false };
        let Some(t) = self.transfers.get(&pull.rid) else { return false };
        if pull.next_pkt == 0 || pull.next_pkt >= t.total { return false; }
        let bit = (pull.next_pkt - 1) as usize;
        if t.sent_packets[bit / 64] & (1 << (bit % 64)) != 0 { return false; }
        let len = t.chunk.min(t.payload.len() - bit * t.chunk);
        let freed = if t.held_file_bytes > 0 { len } else { 0 };
        let plain = len + 20;
        let wire = MapLink::encrypted_frame_len(plain);
        self.total_queued_bytes().saturating_sub(freed).saturating_add(wire) > self.out_queue_cap
    }

    fn expire_transfers(&mut self, now: Instant, timeout: Duration) -> usize {
        if self.transfers.is_empty() {
            return 0;
        }
        let mut expired = 0usize;
        let mut freed_pushed = 0usize;
        let map = &mut self.map;
        self.transfers.retain(|&rid, t| {
            // An empty `##action=load_rsc` offer holds a 20-byte static payload
            // (0 heap bytes) and gates queued pushed offers while the client has
            // not pulled it. Stock keeps it open until pulled or link close.
            if t.is_load_rsc && rid == u32::MAX && t.held_file_bytes == 0 {
                return true;
            }
            // TCP may accept the last packet into its kernel buffer well
            // before the peer receives it. Budget transit at 4 KiB/s in
            // addition to the idle timeout. Initial idle offers still use 60s.
            let transit = Duration::from_secs(t.last_packet_len.div_ceil(4096) as u64);
            if now.saturating_duration_since(t.last_activity) >= timeout.saturating_add(transit) {
                expired += 1;
                freed_pushed += t.held_file_bytes;
                if !t.ordinals.is_empty() {
                    for ord in &t.ordinals { map.declared_ordinals.remove(ord); }
                    map.res_decl_credits = map.res_decl_credits.saturating_add(1);
                }
                false
            } else {
                true
            }
        });
        if freed_pushed > 0 {
            let next = self.map.pushed_transfer_bytes.saturating_sub(freed_pushed);
            self.map.set_pushed_transfer_bytes(next);
        }
        if expired > 0 {
            self.map.drops.transfer_expired += expired as u64;
            self.map.log_limit("transfer_timeout", || {
                format!("dropped {expired} unpulled transfer(s) after {timeout:?}")
            });
        }
        expired
    }

    fn flush_socket(&mut self, logs: &mut super::log_limit::AddrConnLimiter) -> Result<(), LinkEnd> {
        let result = super::catch_link_panic(|| self.flush());
        self.finish_write(result, logs)
    }

    fn finish_write(
        &self,
        result: std::thread::Result<io::Result<()>>,
        logs: &mut super::log_limit::AddrConnLimiter,
    ) -> Result<(), LinkEnd> {
        match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => {
                self.log(format!("!! write error: {error}"));
                Err(LinkEnd::Transport)
            }
            Err(payload) => {
                let addr = self.addr;
                let msg = super::panic_payload_text(&*payload);
                for line in logs.event(addr, "write_panic", Instant::now(), ||
                    format!("[net] panic flushing {addr}: {msg}; ending link"))
                { eprintln!("{line}"); }
                Err(LinkEnd::Failed)
            }
        }
    }

    /// Flush as much of the output buffer as the socket accepts.
    fn flush(&mut self) -> io::Result<()> {
        let _send = if self.map.out.is_empty() { None } else { crate::serve_samples::SendTimer::start(true) };
        let before = self.map.out.written;
        while !self.map.out.is_empty() {
            let front = self.map.out.front_slice();
            match self.stream.write(front) {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::BrokenPipe, "connection closed")),
                Ok(n) => {
                    self.map.out.consume(n);
                    if let Some(trace) = &mut self.map.trace {
                        let after = self.map.out.written;
                        trace.written(after - n as u64, after);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        if self.map.out.written > before {
            if matches!(self.phase, Phase::Active | Phase::StartingClient) {
                self.ui_event("write", 0, (self.map.out.written - before) as usize);
            }
            let now = Instant::now();
            for t in self.transfers.values_mut().filter(|t| t.write_end > before) {
                t.last_activity = now;
            }
        }
        Ok(())
    }
}

/// How far the eye may drift from the centre the map cache was sent for before
/// DD recentres it: the cache half-size `view/2 + 5` minus the movable
/// window's half-size `(view + 2)/2`, which is 4 for any view (byond-re
/// ServerResizeClientMap 101caec0, 101e3f60).
const CACHE_SLACK: u16 = 4;

/// Behind the stock door, how long a link may stay connected without having sent its login.
/// A stock client sends it within a round trip or two of connecting; a link that does not
/// is only holding a place (and, once connection limits are merged, a pre-admission slot).
/// A world Topic link also waits in this state, so a `world/Topic` that sleeps longer than
/// this loses its reply in door mode.
const DOOR_LOGIN_LIMIT: Duration = Duration::from_secs(15);
const DOOR_GAME_CHECK_LIMIT: Duration = Duration::from_secs(30);

/// A dispatched input waiting for the socket write that delivers its response.
struct PendingLatency {
    received: Instant,
    kind: &'static str,
    trace: Option<crate::input_trace::CommandTrace>,
    target_written: Option<u64>,
}

/// Transport and host policy survive a round. All per-world references are
/// dropped before the next DMB is opened.
pub(crate) struct RebootLinks {
    pub(crate) listener: super::hosted_port::HostedPort,
    clients: Vec<Client>,
    next_conn_id: u64,
    door_passes: Option<super::door::SharedPasses>,
    limits: super::limits::LimitTracker,
    flood: lifecycle::TopicFlood,
    started: Instant,
}

pub struct Server {
    door_passes: Option<super::door::SharedPasses>,
    capture_dir: Option<std::path::PathBuf>,
    link_trace_dir: Option<std::path::PathBuf>,
    capture_serial: bool,
    link_workers: crate::engine::jobs::LinkWorkers,
    map_journal: MapJournal,
    listener: super::hosted_port::HostedPort,
    config: Arc<ServerConfig>,
    hub: String,
    profile_running: bool,
    verb_definitions: Arc<HashMap<u32, Vec<u8>>>,
    clients: Vec<Client>,
    /// O(1) lookup caches over `clients`; always validated against `clients[idx]`
    /// so tests that push directly into `clients` fall back seamlessly.
    conn_index: HashMap<u64, usize>,
    vm_client_index: HashMap<u32, usize>,
    self_mob_index: HashMap<u32, u32>,
    indexed_clients: usize,
    /// One long-lived mutable wire scene. VM journal entries patch it in place
    /// instead of replacing it with a fresh full snapshot after every tick.
    world: Option<WireWorld>,
    commands: Vec<ClientCommand>,
    /// Decoded verb-argument expansions (c2s 0x003f) and resolutions (c2s
    /// 0x0039), both of which need a VM call before a reply can be sent.
    verb_expands: Vec<VerbListInvocation>,
    verb_resolves: Vec<VerbListInvocation>,
    /// `in world` expansions (c2s 0x007c) and plain-name resolves (c2s
    /// 0x002d), both built from the VM's world atoms on a tick.
    world_args: Vec<WorldArgInvocation>,
    /// Decoded mouse commands waiting for the VM's `/client` mouse procs.
    mouse: Vec<MouseInvocation>,
    /// Decoded c2s 0x0002 subtype 7 calls (MouseDrag/MouseDrop/MouseWheel).
    mouse_ext: Vec<MouseExtInvocation>,
    /// Decoded topic hrefs waiting for the VM's `/client/Topic`.
    topics: Vec<TopicInvocation>,
    /// Completed logins waiting for the VM to start their `/client/New`.
    logins: Vec<ClientLogin>,
    /// Admitted non-door logins whose resource preload (`C2S_PRODUCED`) has
    /// finished and whose world header + skin are already on the wire.
    ready_logins: Vec<ClientLogin>,
    next_conn_id: u64,
    /// c2s 0x00a9 winget answers: (req id, decoded value), oldest first.
    winget_replies: Vec<(u32, String)>,
    /// c2s 0x006b stat tab selections: (VM client, index, token, name).
    stat_tabs: Vec<(u32, u16, u8, Option<String>)>,
    /// Outstanding s2c winget queries and when each was sent, for the refusal
    /// deadline in `poll`.
    winget_sent: HashMap<u32, (u64, Instant, Option<String>)>,
    /// Decoded `input()`/`alert()` answers waiting for the VM.
    prompt_replies: Vec<PromptReply>,
    // An Export result belongs to the connection, request and resource that received its offer.
    file_requests: HashMap<(u64, u32), (u32, u32, Instant)>,
    /// Parked prompts by id, with the choices the client may ask for.
    prompts: HashMap<u32, PromptRegistration>,
    /// Sound query id -> the VM client asked for its playing channels.
    sound_queries: HashMap<u32, u32>,
    /// Manifest ordinal -> corresponding DM file handle, including runtime uploads.
    sound_files: HashMap<u32, u32>,
    /// Resources stamped after boot (browse_rsc of files outside the .rsc).
    /// Their ordinals continue after `config.resources`.
    dynamic_resources: Vec<ResourceFile>,
    /// Content id -> first ordinal across `config.resources` and
    /// `dynamic_resources` (`resource_ordinal`).
    resource_ordinals: HashMap<u32, u32>,
    /// Movables whose wire state changed since the last `flush_object_deltas`.
    changed_objects: Vec<u32>,
    /// Image-only children whose appearance changed. They have no map record of
    /// their own, so `sync_objects` cannot publish their refresh.
    changed_image_children: Vec<u32>,
    /// Movables destroyed since the last `flush_object_deltas`.
    deleted_objects: Vec<u32>,
    /// Mobs whose step was already serialized by `apply_moved_mob`. The journal
    /// also records the VM loc change; without this marker it would send the
    /// teleport form a second time and cancel the movement frames.
    key_moved_mobs: HashSet<u32>,
    /// VM `/client` ids whose wire connection closed, waiting for the VM to run
    /// their `/client/Del` and destroy the object.
    closed_clients: Vec<u32>,
    failed_links: Vec<u64>,
    /// Ordinary closures. Failed gated links use failed_links instead.
    /// The VM drains both before dispatching any more work.
    closed_connections: Vec<u64>,
    /// Login gate, input ticks and world Topic queue (`server_lifecycle.rs`).
    lifecycle: lifecycle::LinkGate,
    /// Pre-admission connection, rate, connection-test and proof-failure limits.
    limits: super::limits::LimitTracker,
    /// Monotonic origin for `monotonic_secs()` (immune to wall-clock jumps).
    started: Instant,
    #[cfg(test)]
    clock_offset: Duration,
    #[cfg(test)]
    injected_accept_errors: std::collections::VecDeque<io::Error>,
    /// The animate() step lists clients were last sent, with their appearance ids.
    animations: super::animate::AnimCache,
    terrain_animations: super::snapshot::Shared<std::collections::BTreeMap<u32, TerrainAnimation>>,
    /// `client.images` ids, appearances and what each connection holds.
    images: super::images::ImageCache,
    /// Image frames recorded before the animation pass and sent at their VM order.
    pending_image_frames: Vec<PendingImageFrame>,
    image_child_looks: ImageChildLooks,
    /// Every vis_contents holder the VM has, as the wire sees it (`flush_vis_contents`).
    vis: super::snapshot::Shared<VisState>,
    /// Exact VM-side `vis_contents` per holder, kept separate so native see-through
    /// projections merge cleanly with DM `vis_contents` without losing either side.
    dm_vis: HashMap<u32, VisHolder>,
    native_see_through: NativeSeeThroughState,
    vis_scanned: bool,
    vis_objects: HashMap<u32, WireObject>,
    vis_dirty: HashSet<u32>,
    /// Monotonic epoch incremented whenever `vis`, `pending_objects`, or a vis
    /// movable changes; gates per-client and per-view pending-vis resolution.
    vis_pending_epoch: u64,
    vis_revision_seen: u64,
    /// Monotonic counters incremented only when a new pending object is deferred
    /// (never on removals), gating `NativeSeeThroughState::resolved_views`.
    pending_insert_epoch: u64,
    pending_insert_epoch_by_z: Vec<u64>,
    /// Per-z counters incremented when a `vis.by_movable` object moves onto or
    /// is placed on `z`, so players walking on `z=7` do not invalidate `z=6,5`.
    dm_vis_movable_epoch_by_z: Vec<u64>,
    /// Cached answer to whether any `vis` holder references a pending z-level or
    /// pending movable (`None` = recompute lazily).
    vis_has_pending_edge: Option<bool>,
    resolved_vis_views: HashSet<(u16, u16, u16, u16, u16)>,
    resolved_vis_views_epoch: u64,
    #[cfg(test)]
    pub(crate) test_vis_pending_client_scans: usize,
    #[cfg(test)]
    pub(crate) test_vis_pending_view_scans: usize,
    #[cfg(test)]
    pub(crate) test_hud_objects_rebuilt: usize,
    #[cfg(test)]
    pub(crate) test_identity_rebuilds: usize,
    #[cfg(test)]
    pub(crate) test_pending_objects_resolved: usize,
    #[cfg(test)]
    pub(crate) test_native_st_tile_scans: usize,
    #[cfg(test)]
    pub(crate) test_native_st_materialized: usize,
    /// What each movable's `particles` currently is on the wire (`flush_particles`).
    particles: Arc<ParticleDefs>,
    /// The VM's particle write count `particles` was built at.
    particles_seen: Option<u64>,
    /// A link may still hold a definition: publish once more after the last one goes.
    particles_live: bool,
    particles_version: u64,
    pending_tiles: super::wire::PendingTiles,
    /// Movables on unviewed tiles/levels, spatially bucketed into 16x16 chunks
    /// (plus per-z `whole_z` for potentially wide objects); materialized into
    /// `world.objects` only for chunks around an entering viewport or `vis_contents`.
    pending_objects: PendingObjects,
    /// Dispatched commands whose response flush has not happened yet.
    pending_latency: HashMap<u64, Vec<PendingLatency>>,
    last_log_flush: Option<Instant>,
    /// Per-link rate limiter for default per-message diagnostics.
    diag_log: super::log_limit::LinkDiagLimiter,
    /// Per-address flood collapser for connect/disconnect lines.
    conn_log: super::log_limit::AddrConnLimiter,
    /// Test hook: force a panic after `handle_frame` for `(conn_id, c2s_type)`.
    #[cfg(test)]
    panic_on_c2s: Option<(u64, u16)>,
}

const PENDING_CHUNK_SHIFT: u16 = 4;
const PENDING_VIEW_PAD_TILES: u16 = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingBucket {
    Chunk(u16, u16, u16),
    WholeZ(u16),
}

impl PendingBucket {
    fn z(self) -> u16 {
        match self {
            Self::Chunk(z, _, _) | Self::WholeZ(z) => z,
        }
    }
}

#[derive(Default)]
struct PendingObjects {
    chunks: HashMap<(u16, u16, u16), HashSet<u32>>,
    whole_z: HashMap<u16, HashSet<u32>>,
    z_counts: HashMap<u16, usize>,
    by_object: HashMap<u32, PendingBucket>,
}

impl PendingObjects {
    fn is_empty(&self) -> bool {
        self.by_object.is_empty()
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.by_object.len()
    }

    fn clear(&mut self) {
        self.chunks.clear();
        self.whole_z.clear();
        self.z_counts.clear();
        self.by_object.clear();
    }

    fn has_z(&self, z: u16) -> bool {
        self.z_counts.contains_key(&z)
    }

    fn has_whole_z(&self, z: u16) -> bool {
        self.whole_z.contains_key(&z)
    }

    fn has_chunk(&self, z: u16, cx: u16, cy: u16) -> bool {
        self.chunks.contains_key(&(z, cx, cy))
    }

    fn zs(&self) -> impl Iterator<Item = u16> + '_ {
        self.z_counts.keys().copied()
    }

    fn contains(&self, id: u32) -> bool {
        self.by_object.contains_key(&id)
    }

    fn bucket_of(&self, id: u32) -> Option<PendingBucket> {
        self.by_object.get(&id).copied()
    }

    fn dec_z(&mut self, z: u16, n: usize) {
        if let Some(count) = self.z_counts.get_mut(&z) {
            if *count <= n {
                self.z_counts.remove(&z);
            } else {
                *count -= n;
            }
        }
    }

    fn insert(&mut self, id: u32, bucket: PendingBucket) -> bool {
        let prev = self.by_object.insert(id, bucket);
        if prev == Some(bucket) {
            return false;
        }
        if let Some(old) = prev {
            match old {
                PendingBucket::Chunk(oz, cx, cy) => {
                    if let Some(set) = self.chunks.get_mut(&(oz, cx, cy)) {
                        set.remove(&id);
                        if set.is_empty() {
                            self.chunks.remove(&(oz, cx, cy));
                        }
                    }
                }
                PendingBucket::WholeZ(oz) => {
                    if let Some(set) = self.whole_z.get_mut(&oz) {
                        set.remove(&id);
                        if set.is_empty() {
                            self.whole_z.remove(&oz);
                        }
                    }
                }
            }
            self.dec_z(old.z(), 1);
        }
        match bucket {
            PendingBucket::Chunk(z, cx, cy) => {
                self.chunks.entry((z, cx, cy)).or_default().insert(id);
            }
            PendingBucket::WholeZ(z) => {
                self.whole_z.entry(z).or_default().insert(id);
            }
        }
        *self.z_counts.entry(bucket.z()).or_insert(0) += 1;
        true
    }

    fn remove(&mut self, id: u32) -> bool {
        let Some(old) = self.by_object.remove(&id) else {
            return false;
        };
        match old {
            PendingBucket::Chunk(oz, cx, cy) => {
                if let Some(set) = self.chunks.get_mut(&(oz, cx, cy)) {
                    set.remove(&id);
                    if set.is_empty() {
                        self.chunks.remove(&(oz, cx, cy));
                    }
                }
            }
            PendingBucket::WholeZ(oz) => {
                if let Some(set) = self.whole_z.get_mut(&oz) {
                    set.remove(&id);
                    if set.is_empty() {
                        self.whole_z.remove(&oz);
                    }
                }
            }
        }
        self.dec_z(old.z(), 1);
        true
    }

    fn take_z(&mut self, z: u16) -> Vec<u32> {
        if !self.has_z(z) {
            return Vec::new();
        }
        let mut ids = Vec::new();
        if let Some(set) = self.whole_z.remove(&z) {
            ids.extend(set);
        }
        let chunk_keys: Vec<_> = self.chunks.keys().copied().filter(|&(cz, _, _)| cz == z).collect();
        for key in chunk_keys {
            if let Some(set) = self.chunks.remove(&key) {
                ids.extend(set);
            }
        }
        for &id in &ids {
            self.by_object.remove(&id);
        }
        self.z_counts.remove(&z);
        ids
    }

    fn take_rect(&mut self, z: u16, x0: u16, y0: u16, x1_excl: u16, y1_excl: u16) -> Vec<u32> {
        if !self.has_z(z) || x0 >= x1_excl || y0 >= y1_excl {
            return Vec::new();
        }
        let mut ids = Vec::new();
        if let Some(set) = self.whole_z.remove(&z) {
            ids.extend(set);
        }
        let cx0 = x0 >> PENDING_CHUNK_SHIFT;
        let cy0 = y0 >> PENDING_CHUNK_SHIFT;
        let cx1 = (x1_excl - 1) >> PENDING_CHUNK_SHIFT;
        let cy1 = (y1_excl - 1) >> PENDING_CHUNK_SHIFT;
        for cy in cy0..=cy1 {
            for cx in cx0..=cx1 {
                if let Some(set) = self.chunks.remove(&(z, cx, cy)) {
                    ids.extend(set);
                }
            }
        }
        if !ids.is_empty() {
            for &id in &ids {
                self.by_object.remove(&id);
            }
            self.dec_z(z, ids.len());
        }
        ids
    }

    fn has_in_rect(&self, z: u16, x0: u16, y0: u16, x1_excl: u16, y1_excl: u16) -> bool {
        if !self.has_z(z) || x0 >= x1_excl || y0 >= y1_excl {
            return false;
        }
        if self.whole_z.contains_key(&z) {
            return true;
        }
        let cx0 = x0 >> PENDING_CHUNK_SHIFT;
        let cy0 = y0 >> PENDING_CHUNK_SHIFT;
        let cx1 = (x1_excl - 1) >> PENDING_CHUNK_SHIFT;
        let cy1 = (y1_excl - 1) >> PENDING_CHUNK_SHIFT;
        for cy in cy0..=cy1 {
            for cx in cx0..=cx1 {
                if self.chunks.contains_key(&(z, cx, cy)) {
                    return true;
                }
            }
        }
        false
    }

    fn has_overlap_with_ids(&self, ids: &HashMap<u32, Vec<u32>>) -> bool {
        if ids.is_empty() || self.by_object.is_empty() {
            return false;
        }
        if ids.len() <= self.by_object.len() {
            ids.keys().any(|id| self.by_object.contains_key(id))
        } else {
            self.by_object.keys().any(|id| ids.contains_key(id))
        }
    }
}

/// Where a vis_contents holder is, for the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VisPlace {
    /// A turf at a 0-based cell.
    Turf(u16, u16, u16),
    /// A movable: sent only to connections that hold its record.
    Movable(u32),
    /// An image or anything else: not sent yet.
    Other,
}

/// One vis_contents entry, for the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VisEntry {
    /// A turf: its flat cell index, and its 0-based cell.
    Turf { cell: u32, x: u16, y: u16, z: u16 },
    /// An obj or mob: its record, when the connection holds one.
    Movable(u32),
    /// An image, or an atom off the map grid.
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct VisHolder {
    place: VisPlace,
    items: Vec<VisEntry>,
}

#[derive(Default)]
struct VisRequirements {
    movables: HashSet<u32>,
    turfs: std::collections::BTreeSet<(u16, u16, u16)>,
}

/// Synthetic wire-only object IDs for native see-through border holders live in
/// `0x6000_0000..0x7fff_ffff`, disjoint from both VM heap objects and `TILE_BASE`.
const NATIVE_BORDER_BASE: u32 = 0x6000_0000;

#[derive(Clone, Debug)]
struct NativeBorder {
    id: u32,
    below: (u16, u16, u16),
    below_cell: u32,
    record: WireObject,
}

#[derive(Default)]
struct NativeSeeThroughState {
    active_turfs: std::collections::BTreeMap<(u16, u16, u16), (u32, (u16, u16, u16), u32)>,
    active_borders: std::collections::BTreeMap<(u16, u16, u16), NativeBorder>,
    borders_by_id: HashMap<u32, (u16, u16, u16)>,
    free_border_ids: Vec<u32>,
    next_border_id: u32,
    border_appid: Option<u32>,
    last_gen: u64,
    last_dims: (u16, u16, u16),
    last_views: Vec<(u16, u16, u16, u16, u16)>,
    last_z_links: Vec<(u16, Option<u16>)>,
    dm_vis_dirty: bool,
    chunk_cache_gen: u64,
    chunk_cache_dims: (u16, u16, u16),
    level_may_have_st: Vec<bool>,
    dense_chunk_masks: HashMap<(u16, u16, u16), Option<[u16; 16]>>,
    chunk_has_st_ring: HashMap<(u16, u16, u16), bool>,
    scratch_rects_in: Vec<(u16, u16, u16, u16, u16)>,
    scratch_rects: Vec<(u16, u16, u16, u16, u16, u16)>,
    scratch_visited: HashSet<(u16, u16, u16, u16, u16)>,
    scratch_projected: Vec<(u16, u16, u16, u16, u16)>,
    scratch_dm_vis: Vec<(u16, u16, u16, u16, u16)>,
    resolve_epoch: u64,
    resolved_views: HashSet<(u16, u16, u16, u16, u16)>,
    resolved_key_gen: u64,
    resolved_key_dims: (u16, u16, u16),
    resolved_key_below: Vec<Option<u16>>,
    resolved_key_pending_z: Vec<(u16, u64)>,
    resolved_key_check_dm_vis: bool,
    resolved_key_dm_rev: u64,
    resolved_key_pending_global: u64,
    resolved_key_movable_z: Vec<(u16, u64)>,
    below_movable_cache_valid: bool,
    below_movable_cache_rev: u64,
    below_movable_cache_z: Vec<(u16, u64, u64)>,
    below_movable_holders: Vec<u32>,
    fast_valid: bool,
    fast_below_from_lights_only: bool,
    fast_any_below_link: bool,
    fast_any_pending_below: bool,
    fast_dm_rev: u64,
    fast_pending_global: u64,
    fast_movable_z: Vec<(u16, u64)>,
    debug_stats: StPendingDebugStats,
}

#[derive(Default)]
struct StPendingDebugStats {
    calls: u64,
    fast_hits: u64,
    fast_view_hits: u64,
    slow_calls: u64,
    check_dm_vis_true: u64,
    key_misses: u64,
    inner_calls: u64,
    may_need_true: u64,
    materialized: u64,
}

fn debug_st_pending_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RUSTYOND_DEBUG_ST_PENDING").is_some())
}

impl NativeSeeThroughState {
    fn alloc_border_id(&mut self) -> u32 {
        if let Some(id) = self.free_border_ids.pop() {
            return id;
        }
        let id = NATIVE_BORDER_BASE + self.next_border_id;
        self.next_border_id = self.next_border_id.wrapping_add(1) & 0x1fff_ffff;
        id
    }

    fn record_for(&self, id: u32) -> Option<&WireObject> {
        let pos = self.borders_by_id.get(&id)?;
        self.active_borders.get(pos).map(|b| &b.record)
    }

    fn bump_resolve_epoch(&mut self) {
        self.resolve_epoch = self.resolve_epoch.wrapping_add(1).max(1);
        self.resolved_views.clear();
        self.resolved_key_dims = (0, 0, 0);
        self.below_movable_cache_valid = false;
        self.fast_valid = false;
    }

    fn invalidate(&mut self) {
        self.last_dims = (0, 0, 0);
        self.dm_vis_dirty = true;
        self.chunk_cache_dims = (0, 0, 0);
        self.level_may_have_st.clear();
        self.dense_chunk_masks.clear();
        self.chunk_has_st_ring.clear();
        self.bump_resolve_epoch();
    }
}

/// The wire's view of every non-empty vis_contents.
#[derive(Clone, Default, Debug)]
struct VisState {
    /// Holders with something in their vis_contents, in id order.
    holders: std::collections::BTreeMap<u32, VisHolder>,
    /// Ordered (z, y, x, holder) supports one bounded lookup per visible row.
    turfs: std::collections::BTreeSet<(u16, u16, u16, u32)>,
    /// Ordered (z, y, x, synthetic_id) for wire-only native see-through border holders.
    native_borders: std::collections::BTreeSet<(u16, u16, u16, u32)>,
    native_border_ids: HashSet<u32>,
    /// Reference counts of `native_borders` per z-level.
    native_border_zs: HashMap<u16, u32>,
    /// Reference counts of `VisPlace::Turf(_, _, z)` per z-level.
    turf_holder_zs: HashMap<u16, u32>,
    /// Reference counts of `VisEntry::Turf { z, .. }` per target z-level.
    turf_entry_zs: HashMap<u16, u32>,
    /// Holders created solely by native see-through (pure native turfs and synthetic
    /// borders). Their pending-object materialization is owned by
    /// `resolve_pending_native_see_through` rather than the DM vis graph walk.
    pure_native: HashSet<u32>,
    /// Subset of `turfs` that have DM `vis_contents` (not `pure_native`).
    dm_turfs: std::collections::BTreeSet<(u16, u16, u16, u32)>,
    /// Reference counts of non-`pure_native` `VisPlace::Turf(_, _, z)` per z-level.
    dm_turf_holder_zs: HashMap<u16, u32>,
    /// Reference counts of non-`pure_native` `VisEntry::Turf { z, .. }` per target z-level.
    dm_turf_entry_zs: HashMap<u16, u32>,
    by_movable: HashMap<u32, Vec<u32>>,
    /// Movable item -> the holders that name it.
    by_item: HashMap<u32, Vec<u32>>,
    /// Holders that changed (emptied and deleted ones included) in this flush.
    changed: Vec<u32>,
    /// Monotonic counter bumped whenever `holders` actually changes.
    revision: u64,
    /// Monotonic counter bumped only when a non-`pure_native` DM vis holder changes.
    dm_revision: u64,
    /// Monotonic counter bumped when `by_movable` membership changes.
    by_movable_revision: u64,
}

impl VisState {
    fn set_native_turf(&mut self, id: u32, holder: VisHolder, is_pure_native: bool) {
        self.set_changed_inner(id, Some(holder), is_pure_native);
    }

    fn set_native_border(&mut self, id: u32, pos: (u16, u16, u16), below: VisEntry) {
        let holder = VisHolder {
            place: VisPlace::Movable(id),
            items: vec![below],
        };
        if self.holders.get(&id) != Some(&holder) || !self.pure_native.contains(&id) {
            self.set_changed_inner(id, Some(holder), true);
        }
        if self.native_borders.insert((pos.2, pos.1, pos.0, id)) {
            *self.native_border_zs.entry(pos.2).or_insert(0) += 1;
        }
        self.native_border_ids.insert(id);
    }

    fn remove_native_border(&mut self, id: u32, pos: (u16, u16, u16)) {
        if self.native_borders.remove(&(pos.2, pos.1, pos.0, id)) {
            Self::dec_z(&mut self.native_border_zs, pos.2);
        }
        self.native_border_ids.remove(&id);
        if self.holders.contains_key(&id) {
            self.set_changed_inner(id, None, false);
        }
    }

    fn dec_z(map: &mut HashMap<u16, u32>, z: u16) {
        if let Some(count) = map.get_mut(&z) {
            if *count <= 1 {
                map.remove(&z);
            } else {
                *count -= 1;
            }
        }
    }

    /// Update flat turf cell IDs in place after pure XY growth without
    /// rescanning the VM heap.
    fn rebase_turf_cells(&mut self, width: u16, height: u16) {
        let w = u32::from(width);
        let h = u32::from(height);
        for holder in self.holders.values_mut() {
            for entry in &mut holder.items {
                if let VisEntry::Turf { cell, x, y, z } = entry {
                    *cell = (u32::from(*z) * h + u32::from(*y)) * w + u32::from(*x);
                }
            }
        }
    }

    /// Record `holder`'s new contents; `None` (or an empty list) drops it.
    fn set(&mut self, id: u32, holder: Option<VisHolder>) {
        self.set_changed_inner(id, holder, false);
    }

    fn set_changed_inner(&mut self, id: u32, holder: Option<VisHolder>, is_pure_native: bool) -> bool {
        let holder = holder.filter(|h| !h.items.is_empty());
        let pure_native = holder.is_some() && is_pure_native;
        self.changed.push(id);
        if self.holders.get(&id) == holder.as_ref() && self.pure_native.contains(&id) == pure_native {
            return false;
        }
        let was_pure_native = self.pure_native.remove(&id);
        let had_old = self.holders.contains_key(&id);
        let has_new = holder.is_some();
        if let Some(old) = self.holders.remove(&id) {
            match old.place {
                VisPlace::Turf(x, y, z) => {
                    self.turfs.remove(&(z, y, x, id));
                    Self::dec_z(&mut self.turf_holder_zs, z);
                    if !was_pure_native {
                        self.dm_turfs.remove(&(z, y, x, id));
                        Self::dec_z(&mut self.dm_turf_holder_zs, z);
                    }
                }
                VisPlace::Movable(object) if object < NATIVE_BORDER_BASE => {
                    if let Some(holders) = self.by_movable.get_mut(&object) {
                        holders.retain(|&h| h != id);
                        if holders.is_empty() { self.by_movable.remove(&object); }
                        self.by_movable_revision = self.by_movable_revision.wrapping_add(1);
                    }
                }
                VisPlace::Movable(_) | VisPlace::Other => {}
            }
            for entry in old.items {
                match entry {
                    VisEntry::Turf { z, .. } => {
                        Self::dec_z(&mut self.turf_entry_zs, z);
                        if !was_pure_native {
                            Self::dec_z(&mut self.dm_turf_entry_zs, z);
                        }
                    }
                    VisEntry::Movable(item) => {
                        if let Some(list) = self.by_item.get_mut(&item) {
                            list.retain(|&h| h != id);
                            if list.is_empty() {
                                self.by_item.remove(&item);
                            }
                        }
                    }
                    VisEntry::Other => {}
                }
            }
        }
        if let Some(holder) = holder {
            if pure_native {
                self.pure_native.insert(id);
            }
            match holder.place {
                VisPlace::Turf(x, y, z) => {
                    self.turfs.insert((z, y, x, id));
                    *self.turf_holder_zs.entry(z).or_insert(0) += 1;
                    if !pure_native {
                        self.dm_turfs.insert((z, y, x, id));
                        *self.dm_turf_holder_zs.entry(z).or_insert(0) += 1;
                    }
                }
                VisPlace::Movable(object) if object < NATIVE_BORDER_BASE => {
                    self.by_movable.entry(object).or_default().push(id);
                    self.by_movable_revision = self.by_movable_revision.wrapping_add(1);
                }
                VisPlace::Movable(_) | VisPlace::Other => {}
            }
            for entry in &holder.items {
                match *entry {
                    VisEntry::Turf { z, .. } => {
                        *self.turf_entry_zs.entry(z).or_insert(0) += 1;
                        if !pure_native {
                            *self.dm_turf_entry_zs.entry(z).or_insert(0) += 1;
                        }
                    }
                    VisEntry::Movable(item) => {
                        let list = self.by_item.entry(item).or_default();
                        if !list.contains(&id) {
                            list.push(id);
                        }
                    }
                    VisEntry::Other => {}
                }
            }
            self.holders.insert(id, holder);
        }
        self.revision = self.revision.wrapping_add(1);
        if (had_old && !was_pure_native) || (has_new && !pure_native) {
            self.dm_revision = self.dm_revision.wrapping_add(1);
        }
        true
    }
}

fn image_vis_table(kind: u8) -> Option<Table> {
    match kind {
        2 => Some(Table::Obj),
        3 => Some(Table::Mob),
        _ => None,
    }
}

/// Every movable atom DD's image rescan reaches from `images`, in the order the
/// image frames name them. It follows `vis_contents` through each child too
/// (`FUN_101cd8e0`), not just the refs named in the image frame.
fn image_child_entries(
    vm: &Vm<'_>,
    world: &WireWorld,
    images: &[WireImage],
) -> Vec<(u32, Table, u32)> {
    let mut pending = std::collections::VecDeque::new();
    for image in images {
        for &(kind, reference) in &image.vis {
            if let Some(table) = image_vis_table(kind) {
                pending.push_back((table, reference));
            }
        }
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    while let Some((table, reference)) = pending.pop_front() {
        let Some(object) = world.refs.owner(table, reference) else { continue };
        if !seen.insert((table, object)) {
            continue;
        }
        let Some(kind @ (0x08 | 0x09)) = live_object_kind(vm, object) else { continue };
        if Table::for_kind(kind) != table {
            continue;
        }
        let Some((current, _)) = world.refs.get(table, object) else { continue };
        if current != reference {
            continue;
        }
        out.push((object, table, reference));
        for child in vm.vis_contents_of(object) {
            let Some(child_kind @ (0x08 | 0x09)) = live_object_kind(vm, child) else { continue };
            let child_table = Table::for_kind(child_kind);
            if let Some((child_ref, _)) = world.refs.get(child_table, child) {
                pending.push_back((child_table, child_ref));
            }
        }
    }
    out
}

/// The same children keyed by VM object, for comparing an image list before
/// and after a batch of image events.
fn image_child_records(
    vm: &Vm<'_>,
    world: &WireWorld,
    images: &[WireImage],
) -> HashMap<u32, (Table, u32)> {
    image_child_entries(vm, world, images).into_iter()
        .map(|(object, table, reference)| (object, (table, reference)))
        .collect()
}

/// Every published image child owns one scene look, independently of map
/// objects, area bindings and cell looks. A pending frame can still name the
/// old look after a child changes or is deleted.
#[derive(Default)]
struct ImageChildLooks {
    current: HashMap<u32, u32>,
    retired: Vec<u32>,
}

impl ImageChildLooks {
    fn replace(&mut self, object: u32, appid: u32, world: &mut WireWorld) -> bool {
        match self.current.insert(object, appid) {
            Some(old) if old == appid => {
                world.release_appearance(appid); // redundant acquisition for the same owner
                false
            }
            Some(old) => { self.retired.push(old); true }
            None => true,
        }
    }

    fn remove(&mut self, object: u32) {
        if let Some(id) = self.current.remove(&object) { self.retired.push(id); }
    }

    /// All queued image frames have either encoded their bytes or captured a
    /// Looks snapshot. A retracted/deleted child no longer needs its own user.
    fn finish(&mut self, world: &mut WireWorld, desired: &HashMap<u64, HashMap<u32, (Table, u32)>>) {
        if !self.current.is_empty() {
            let held: HashSet<u32> = desired.values().flat_map(|children| children.keys().copied()).collect();
            self.current.retain(|object, appid| {
                if held.contains(object) { return true; }
                self.retired.push(*appid);
                false
            });
        }
        for appid in self.retired.drain(..) { world.release_appearance(appid); }
    }
}

/// The atom records for those children, sent just after the image frame that
/// names them. The holder itself is not an atom record, so these are not
/// reachable through the ordinary vis pass.
fn image_vis_records(
    vm: &Vm<'_>,
    resources: &[ResourceFile],
    world: &mut WireWorld,
    looks: &mut ImageChildLooks,
    children: &[(u32, Table, u32)],
    recycled: &mut Vec<u32>,
) -> Vec<WireObject> {
    let mut out = Vec::new();
    for &(object, table, _reference) in children {
        let Some(kind @ (0x08 | 0x09)) = live_object_kind(vm, object) else { continue };
        if Table::for_kind(kind) != table {
            continue;
        }
        let Some(body) = map_body(vm, resources, world, object, 0, recycled) else { continue };
        let (appid, _, reused) = world.intern_appearance(body);
        if reused {
            recycled.push(appid);
        }
        looks.replace(object, appid, world);
        let (reference, key) = world.refs.ensure(table, object);
        let (x, y, z) = vm_movable_wire_coords(vm, object).unwrap_or((0xffff, 0xffff, 0xffff));
        out.push(WireObject {
            object_id: object, appid, reference, key, kind, x, y, z,
            dir: vm_dir(vm, object).unwrap_or(2), pixel: super::wire::pixel_offsets(vm, object),
        });
    }
    out
}

/// The children each connection's images name after this pass. DD recomputes
/// this from the live image list whenever an image create, modify or delete
/// marks the link dirty; rustyond does the same before retracting, so a child
/// dropped by a `0x0035` or by a rapid hide/show is not left behind.
fn desired_image_children(
    vm: &Vm<'_>,
    world: &WireWorld,
    held: &HashMap<u64, super::images::Held>,
) -> HashMap<u64, HashMap<u32, (Table, u32)>> {
    held.iter().filter(|(_, h)| h.has_children())
        .map(|(&conn, h)| (conn, image_child_records(vm, world, &h.images))).collect()
}

/// Image children that no image in the final state names, emitted when a
/// `0x0034` announces a removal instead of waiting for the state-based pass.
/// DD's rescan retracts them in the same pump, and a radial menu must stop
/// being clickable on that frame, not a later tick. The connection's published
/// provenance is the source of truth here, not the removed image's current DM
/// values: those children can have moved or changed since they were sent.
fn image_retractions_for_removed(
    world: &WireWorld,
    client: &MapLink,
    desired: Option<&HashMap<u32, (Table, u32)>>,
) -> Vec<ImageRetraction> {
    // DD's rescan after a `0x0034` works from the client's published records,
    // not by re-resolving the deleted image's DM values in the current VM. A
    // radial menu's slice objects can have changed since the image was sent, so
    // reading their refs back out of the VM here misses the very children the
    // client still has on screen. Use the provenance recorded when they were
    // published instead, and retract every image child the final state no
    // longer names, exactly as the later state-based pass would.
    let mut out = Vec::new();
    for (&object, &(table, reference)) in client.image_children.iter() {
        if desired.is_some_and(|w| w.get(&object) == Some(&(table, reference))) {
            continue;
        }
        // An ordinary vis holder or a live map record can still make the atom
        // visible; this only ends its image provenance.
        if client.vis_required.contains(&object)
            || client.vis_root(world, object)
            || world.objects.get(object)
                .is_some_and(|o| client.caches_cell(o.x, o.y, o.z))
        {
            continue;
        }
        if client.held_by_object.get(&object) != Some(&(table, reference)) {
            continue;
        }
        let Some(record) = client.held.get(&(table, reference)) else { continue };
        out.push(ImageRetraction { object, table, reference, key: record.key });
    }
    out.sort_by_key(|r| r.object);
    out
}

fn native_border_holder_body(vm: &Vm<'_>) -> Vec<u8> {
    let mut record = super::appearance::AppearanceRecord::template(super::world::APP_OBSTACLE)
        .expect("built-in obj appearance template");
    record.id = 0;
    record.name = b"z holder".to_vec();
    record.suffix.clear();
    record.icon = 0xffff;
    record.icon_state.clear();
    record.text.clear();
    record.maptext.clear();
    record.verbs.clear();
    record.overlays.clear();
    record.underlays.clear();
    record.layer = 3.0;
    record.dir = 2;
    let (plane, app_flags) = vm
        .class_paths
        .iter()
        .position(|p| p == "/obj/effect/abstract/z_holder")
        .map(|ci| {
            let class = ci as u32;
            let plane = crate::engine::level::bridge::class_field(vm, class, "plane")
                .filter(|v| v.tag == 0x2a && v.as_f32().is_finite())
                .map_or(0i16, |v| v.as_f32() as i16);
            let flags = crate::engine::level::bridge::class_field(vm, class, "appearance_flags")
                .filter(|v| v.tag == 0x2a && v.as_f32().is_finite())
                .map_or(32u32, |v| v.as_f32().clamp(0.0, 65535.0) as u32);
            (plane, flags)
        })
        .unwrap_or((0, 32));
    record.word = (record.word & !(1 | 2 | 0x3000 | (0x7ff << 21)))
        | 4
        | (3 << 12)
        | ((app_flags & 0x7ff) << 21);
    record.vars = super::appearance::AppearanceVars::default();
    record.vars.plane = plane;
    if app_flags & (1 << 11) != 0 {
        record.vars.flags2 |= 1;
    }
    record.encode([vm.world.tile_w, vm.world.tile_h])
}

fn vis_holder(vm: &Vm<'_>, world: &WireWorld, holder: u32) -> VisHolder {
    let place = match live_object_kind(vm, holder) {
        Some(0x0a) => vm_turf_wire_coords(vm, holder)
            .map_or(VisPlace::Other, |(x, y, z)| VisPlace::Turf(x, y, z)),
        Some(0x08 | 0x09) => VisPlace::Movable(holder),
        _ => VisPlace::Other,
    };
    let items = vm.vis_contents_of(holder).into_iter().map(|item| match live_object_kind(vm, item) {
        Some(0x0a) => match (vm_turf_cell(vm, world, item), vm_turf_wire_coords(vm, item)) {
            (Some(cell), Some((x, y, z))) => VisEntry::Turf { cell: cell as u32, x, y, z },
            _ => VisEntry::Other,
        },
        Some(0x08 | 0x09) => VisEntry::Movable(item),
        _ => VisEntry::Other,
    }).collect();
    VisHolder { place, items }
}

/// Printed once: vis_contents entries the wire cannot name yet.
fn note_unsent_vis(count: usize) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static NOTED: AtomicBool = AtomicBool::new(false);
    if count > 0 && !NOTED.swap(true, Ordering::Relaxed) {
        eprintln!(
            "[rustyond] vis_contents: {count} entries have no publishable atom or map record"
        );
    }
}

/// Wire (zero-based) coordinates of a VM turf, from the VM's own turf index.
/// Every map cell holds its own turf object, so this is one lookup instead of
/// a scan of the grid.
fn vm_turf_wire_coords(vm: &Vm<'_>, turf: u32) -> Option<(u16, u16, u16)> {
    let (x, y, z) = vm.world.grid.borrow().positions.coords(turf)?;
    if x < 1 || y < 1 || z < 1 {
        return None;
    }
    Some(((x - 1) as u16, (y - 1) as u16, (z - 1) as u16))
}

fn explicit_turf_eye(vm: &Vm<'_>, mob: u32, eye: u32) -> Option<(u16, u16, u16)> {
    if eye == mob || super::wire::live_object_kind(vm, eye) != Some(0x0a) {
        return None;
    }
    vm_turf_wire_coords(vm, eye)
}

/// Flat wire cell of a VM turf.
pub(super) fn vm_turf_cell(vm: &Vm<'_>, world: &WireWorld, turf: u32) -> Option<usize> {
    let (x, y, z) = vm_turf_wire_coords(vm, turf)?;
    if x >= world.width || y >= world.height || z >= world.depth {
        return None;
    }
    Some((z as usize * world.height as usize + y as usize) * world.width as usize + x as usize)
}

/// BYOND direction between two adjacent wire cells, or `None` when the step
/// spans more than one tile, changes z, or cannot be resolved. The journal can
/// coalesce several moves before the net layer drains it, so a non-adjacent
/// pair must stay on the teleport path.
fn adjacent_step_dir(from: (u16, u16, u16), to: (u16, u16, u16)) -> Option<u8> {
    let (fx, fy, fz) = from;
    let (tx, ty, tz) = to;
    if fz != tz {
        return None;
    }
    match (i32::from(tx) - i32::from(fx), i32::from(ty) - i32::from(fy)) {
        (0, 1) => Some(1),    // North
        (0, -1) => Some(2),   // South
        (1, 0) => Some(4),    // East
        (-1, 0) => Some(8),   // West
        (1, 1) => Some(5),    // Northeast
        (-1, 1) => Some(9),   // Northwest
        (1, -1) => Some(6),   // Southeast
        (-1, -1) => Some(10), // Southwest
        _ => None,
    }
}

/// Whether a step makes `Atom_SetDir` create a new appearance (101f9510): only
/// a nonzero direction that differs from the atom's current direction.
fn step_changes_appearance(current_dir: u8, dir: u8) -> bool {
    dir != 0 && current_dir != dir
}

/// Direction of a journaled one-tile turf-to-turf move.
fn moved_step_dir(vm: &Vm<'_>, from: Option<u32>, to: Option<u32>) -> Option<u8> {
    adjacent_step_dir(vm_turf_wire_coords(vm, from?)?, vm_turf_wire_coords(vm, to?)?)
}

/// Where a movable stands on the map, if it is directly on a turf.
fn vm_movable_wire_coords(vm: &Vm<'_>, object: u32) -> Option<(u16, u16, u16)> {
    let (x, y, z) = vm.object_coords(object)?;
    if x < 1 || y < 1 || z < 1 {
        return None;
    }
    Some(((x - 1) as u16, (y - 1) as u16, (z - 1) as u16))
}

/// A movable's live `dir`.
fn vm_dir(vm: &Vm<'_>, object: u32) -> Option<u8> {
    vm.field_by_name(Val::object(object), "dir")
        .filter(|v| v.tag == 0x2a)
        .map(|v| v.as_f32() as u8)
}

/// The facing a movement frame publishes.
///
/// TG's `atom/movable/Move()` reduces a diagonal request to cardinal `step()`
/// calls, and a failed second half calls `setDir()` with the cardinal first
/// step. The VM result is what DD serializes; the input or coordinate-derived
/// direction would make DreamSeeker turn diagonally, then the tick's view sync
/// would turn it back with a second, same-tile `0x0007`.
pub(crate) fn published_move_dir(vm: &Vm<'_>, object: u32, fallback: u8) -> u8 {
    choose_published_dir(vm_dir(vm, object), fallback)
}

fn choose_published_dir(vm_dir: Option<u8>, fallback: u8) -> u8 {
    vm_dir.filter(|dir| *dir != 0).unwrap_or(fallback)
}

/// Whether the only visible difference from the last sent view is `dir`.
///
/// TG's diagonal move can split into two cardinal steps, then call `setDir()`
/// when the second step fails. That turn changes the mob's facing without a new
/// turf, so `resync_view` must send a compact `0x0007` self record instead of
/// treating it as a reason to rebuild the viewport and map cache.
fn only_dir_changed(sent: &ClientView, view: &ClientView) -> bool {
    sent.dir != view.dir && ClientView { dir: sent.dir, ..view.clone() } == *sent
}

/// Min/max effective client pixel offsets (`pixel_x + pixel_w`, `pixel_y + pixel_z`)
/// across the client's current fields and every active animation step endpoint.
fn client_pixel_extents(vm: &Vm<'_>, client_id: u32) -> (i32, i32, i32, i32) {
    let sum = |p: [i16; 4]| (i32::from(p[0]) + i32::from(p[2]), i32::from(p[1]) + i32::from(p[3]));
    let (mut min_x, mut min_y) = sum(super::wire::pixel_offsets(vm, client_id));
    let (mut max_x, mut max_y) = (min_x, min_y);
    vm.for_each_active_client_pixel_bounds(client_id, |[lx, hx, ly, hy]| {
        min_x = min_x.min(lx);
        max_x = max_x.max(hx);
        min_y = min_y.min(ly);
        max_y = max_y.max(hy);
    });
    (min_x, max_x, min_y, max_y)
}

/// One stat-panel value in DD's `0x006a` value grammar: `[06][text\0]`,
/// `[2a][f32]`, `[01][turf][appid]`, `[02|03][ref][key u16][appid]`,
/// `[0f][u16 n][values]`, else `[00]`. An atom's appearance is sent first.
fn put_stat_value(c: &mut MapLink, world: Option<&WireWorld>, w: &mut Writer, v: &crate::runtime::statpanel::StatValue) {
    use crate::runtime::statpanel::StatValue;
    match v {
        StatValue::Null => {
            w.u8(0);
        }
        StatValue::Text(text) => {
            // DD's stat writer sends this with sGetProtoStr + NetMsg::PutStr.
            w.u8(0x06).cstr_wire(text);
        }
        StatValue::Num(n) => {
            w.u8(0x2a).f32le(*n);
        }
        StatValue::Turf { cell } => {
            let appid = world.and_then(|w| w.turf_appid_at_cell(*cell as usize)).unwrap_or(0);
            if let Some(world) = world {
                c.ensure_appid(world, appid);
            }
            w.u8(0x01).u32le(*cell).u32le(appid);
        }
        StatValue::Movable { object, kind } => {
            let mapped = if c.self_mob == Some(*object) {
                let appid = c.identity_appid
                    .or_else(|| world.map(|w| w.player_appid(c.player_dir)))
                    .unwrap_or(0xffff);
                Some((3u8, c.self_rec.reference, c.self_rec.key, appid))
            } else if let Some(&(table, reference)) = c.held_by_object.get(object) {
                c.held.get(&(table, reference)).map(|h| {
                    (if table == Table::Mob { 3 } else { 2 }, reference, h.key, h.appid)
                })
            } else {
                c.hud_by_object.get(object)
                    .map(|p| (*kind, p.ref_id, p.ver, p.appid))
            };
            match mapped {
                Some((kind, reference, key, appid)) => {
                    if let Some(world) = world {
                        c.ensure_appid(world, appid);
                    }
                    w.u8(kind).u32le(reference).u16le(key).u32le(appid);
                }
                None => {
                    // DD adds the atom to the link's object bag so its record
                    // goes out (FUN_101d8480); rustyond has no record path for an
                    // atom off this connection's map, so the row is null.
                    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
                    if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                        eprintln!("[rustyond] stat value object={object} is not on this client's map; sent as null (DD sends its record)");
                    }
                    w.u8(0);
                }
            }
        }
        StatValue::List(items) => {
            // DD back-patches the item count as a u16 after writing every item,
            // so a list past 65535 items wraps the count (FUN_101d8480).
            w.u8(0x0f).u16le(items.len() as u16);
            for item in items {
                put_stat_value(c, world, w, item);
            }
        }
    }
}

/// The `0x006a` body of a finished stat cycle.
fn stat_frame_body(c: &mut MapLink, world: Option<&WireWorld>, frame: &crate::runtime::statpanel::StatFrame) -> Vec<u8> {
    let mut w = Writer::with_capacity(64);
    w.u8(frame.flags).u8(frame.token);
    if let Some(statobj) = &frame.statobj {
        put_stat_value(c, world, &mut w, statobj);
    }
    if let Some(tabs) = &frame.tabs {
        w.u16le(tabs.len() as u16);
        for tab in tabs {
            w.cstr_wire(tab);
        }
    }
    if let Some(selected) = frame.selected {
        w.u16le(selected);
    }
    if let Some(loc) = &frame.loc {
        put_stat_value(c, world, &mut w, loc);
    }
    w.u16le(frame.rows.len() as u16);
    for (name, value, ordinal) in &frame.rows {
        w.cstr_wire(name);
        put_stat_value(c, world, &mut w, value);
        w.u16le(*ordinal);
    }
    w.u16le(if frame.clears_uncounted { 0 } else { frame.clears.len() as u16 });
    for ordinal in &frame.clears {
        w.u16le(*ordinal);
    }
    w.into_vec()
}

/// Sort and dedup the closed-connection list so removal in descending order
/// never shifts an index that is still to be removed.
/// A map atom's live `0x0026`, with the bodies of overlay and underlay appearance
/// values not yet on the scene interned into `world` first (once per value). Ids
/// that interning recycled from another body are pushed to `recycled`, so the
/// caller can make clients take them again.
///
/// The scene keeps a map record until the atom changes again. Run-time icons
/// are declared at the start of each network pass, so a record can name one
/// without an ordinal only when this build converted the icon itself; such a
/// record is journaled again and rebuilt after the next declaration
/// (`flush_map_mutations`). `snapshot` builds (animation steps, built from
/// recorded fields) are not.
fn map_body(
    vm: &Vm<'_>,
    resources: &[ResourceFile],
    world: &mut WireWorld,
    object: u32,
    appid: u32,
    recycled: &mut Vec<u32>,
) -> Option<Vec<u8>> {
    let missed = vm.icon_store.missed_ordinals();
    #[cfg(feature = "vm-counters")]
    let _scope = crate::vm_counters::scopes::native("wire map body");
    let body = map_body_snapshot(vm, resources, world, object, appid, recycled);
    if vm.icon_store.missed_ordinals() != missed {
        vm.world.note_mutation(MapMutation::Visual(object));
    }
    body
}

/// Create the binding when an area first acquires a published turf. An area can
/// be allocated and edited long before it has any cells in a client's map.
fn ensure_live_area(
    vm: &Vm<'_>,
    resources: &[ResourceFile],
    world: &mut WireWorld,
    area: u32,
    recycled: &mut Vec<u32>,
) -> Option<u32> {
    let index = world.area_index.get(&area).copied();
    if let Some(index) = index
        && world.area_appids.contains(index)
    {
        return Some(index);
    }
    let body = map_body(vm, resources, world, area, 0, recycled)?;
    let (appid, _, fresh) = world.intern_appearance(body);
    if let Some(old) = world.visual_appid(area) {
        world.release_appearance(old);
    }
    let index = index.unwrap_or_else(|| {
        world.area_index.values().copied().max().unwrap_or(0).saturating_add(1)
    });
    world.area_index.insert(area, index);
    world.area_appids.push((index, appid));
    world.set_visual_appid(area, appid);
    if fresh {
        recycled.push(appid);
    }
    Some(index)
}

fn map_body_snapshot(
    vm: &Vm<'_>,
    resources: &[ResourceFile],
    world: &mut WireWorld,
    object: u32,
    appid: u32,
    recycled: &mut Vec<u32>,
) -> Option<Vec<u8>> {
    let mut sink = LiveOverlays::new(world);
    let body = map_appearance_body(vm, resources, object, appid, &mut sink);
    recycled.append(&mut sink.recycled);
    body
}

/// `RUSTYOND_WIRE_LOG=hud`: every 500 per-client HUD refreshes, the mean time
/// spent on the screen fingerprint and on rebuilds, and how many were skipped.
fn hud_timing(fingerprint: Duration, build: Option<Duration>) {
    use std::cell::Cell;
    thread_local! {
        static SUMS: Cell<(u32, u32, Duration, Duration)> = const { Cell::new((0, 0, Duration::ZERO, Duration::ZERO)) };
    }
    SUMS.with(|sums| {
        let (mut n, mut builds, mut fp, mut b) = sums.get();
        n += 1;
        fp += fingerprint;
        if let Some(build) = build {
            builds += 1;
            b += build;
        }
        if n == 500 {
            eprintln!(
                "[hud] {n} refreshes: fingerprint {:.1} us each; {builds} rebuilds, {:.1} us each; {} skipped",
                fp.as_secs_f64() * 1e6 / f64::from(n),
                if builds == 0 { 0.0 } else { b.as_secs_f64() * 1e6 / f64::from(builds) },
                n - builds,
            );
            (n, builds, fp, b) = (0, 0, Duration::ZERO, Duration::ZERO);
        }
        sums.set((n, builds, fp, b));
    });
}

/// `RUSTYOND_WIRE_LOG=hud_detail`: one line per rebuilt HUD snapshot, with the
/// raw `client.screen` list (including duplicates and deleted IDs) beside the
/// placements the wire snapshot actually carries. This is diagnostic only;
/// it changes no state and no frames.
fn hud_detail_trace(vm: &Vm<'_>, connection: u64, client_id: u32, hud: &WireHud) {
    if !crate::net::trace("hud_detail") {
        return;
    }
    let Some(screen) = vm.field_by_name(Val::object(client_id), "screen")
        .filter(|v| v.tag == 0x28)
    else {
        eprintln!("[hud_detail] conn={connection} client={client_id} no screen list");
        return;
    };
    let items = vm.lists().with_positions(screen.data, <[Val]>::to_vec);
    let heap = vm.heap();
    let mut parts = Vec::with_capacity(items.len());
    for item in items {
        if item.tag != 0x29 {
            continue;
        }
        let (state, path) = match heap.allocated_class(item.data) {
            Some(crate::runtime::DELETED_CLASS) => ("DELETED", String::new()),
            None => ("MISSING", "?".to_string()),
            Some(class) => (
                "alive",
                vm.class_paths.get(class as usize)
                    .cloned()
                    .unwrap_or_else(|| "?".to_string()),
            ),
        };
        let short = path.rsplit('/').next().filter(|s| !s.is_empty()).unwrap_or(&path);
        parts.push(format!("{}:{state}:{short}", item.data));
    }
    let placements: Vec<u32> = hud.placements.iter().map(|p| p.object_id).collect();
    eprintln!(
        "[hud_detail] conn={connection} client={client_id} screen=[{}] placements={placements:?}",
        parts.join(",")
    );
}

fn removal_order(mut closed: Vec<usize>) -> Vec<usize> {
    closed.sort_unstable();
    closed.dedup();
    closed.reverse();
    closed
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LinkEnd {
    Transport,
    Failed,
    Refusal,
    Kick,
    Shutdown,
}

enum InputFailure {
    Protocol(String),
    Panic(String),
}

impl From<String> for InputFailure {
    fn from(error: String) -> Self { Self::Protocol(error) }
}

/// An unwind in these handlers can only discard this socket's buffers and
/// connection-tagged entries. Unknown/future handlers, shared prompt and
/// winget completion, and session-wide Topic accounting fail closed.
fn link_local_frame(phase: Phase, typ: u16) -> bool {
    match phase {
        Phase::Handshake => typ == C2S_HANDSHAKE,
        Phase::AwaitingLogin => typ == C2S_HANDSHAKE,
        Phase::AwaitingRebootHandshake | Phase::DoorHold { .. } | Phase::AwaitingAdmission | Phase::StartingClient
        | Phase::AwaitingCertificate { .. } | Phase::Redirecting { .. } | Phase::Quitting { .. } => false,
        Phase::Active => matches!(typ,
            C2S_HANDSHAKE | C2S_RESDECLARE | C2S_RESOURCE |
            C2S_VERB_REQUEST | C2S_KEEPALIVE | C2S_SYNC_MARKER | C2S_IDLE_REPLY |
            C2S_APPEARANCE_REQUEST | C2S_APPEARANCE_REQUEST_ONE | C2S_APPEARANCE_DROPPED |
            C2S_RESYNC_MOB | C2S_RESYNC_OBJ | C2S_GROUP_REQUEST | C2S_CLIENT_RATE |
            C2S_AREA_QUERY | C2S_PRODUCED | 0x000d | C2S_TOPIC | C2S_INPUT_EXPAND |
            C2S_ATOM_ARG_RESOLVE | C2S_WORLD_ARG_EXPAND | C2S_INPUT_RESOLVE |
            C2S_POLL_MOBS | C2S_POLL_OBJS | C2S_INPUT | C2S_VERB_EXPAND |
            C2S_LIST_RESOLVE | C2S_CERT_ANSWER | C2S_STAT_TAB),
    }
}

impl Server {
    pub(crate) fn scene_memory(&self, vm: &Vm<'_>) -> Option<serde_json::Value> {
        use crate::engine::memory::{map_bytes, vec_bytes};
        let w = self.world.as_ref()?;
        let level_bytes = |levels: &super::snapshot::LevelGrid| {
            vec_bytes(levels) + levels.iter().map(|v| vec_bytes(v)).sum::<usize>()
        };
        let bytes = level_bytes(&w.turf_ids) + level_bytes(&w.turf_appids) + level_bytes(&w.turf_area_index)
            + map_bytes(&self.image_child_looks.current) + vec_bytes(&self.image_child_looks.retired)
            + w.area_appids.memory_bytes() + map_bytes(&w.area_index) + map_bytes(&w.visual_appids)
            + map_bytes(&w.layered_appids) + map_bytes(&w.layered_missed) + w.objects.memory_bytes()
            + w.appearances.values().map(|v| vec_bytes(v) + size_of::<(u32, Vec<u8>)>()).sum::<usize>()
            + w.appids.memory_bytes() + w.refs.memory_bytes() + w.overlay_owner_bytes()
            + self.clients.iter().map(|c| map_bytes(&c.hud_members) + c.hud_members.values().map(vec_bytes).sum::<usize>()
                + vec_bytes(&c.identity_members)).sum::<usize>();
        // Per-link retained capacity, including the caches that can grow as a
        // client moves. Shared scene versions and in-flight worker plans are excluded.
        let link_bytes: usize = self.clients.iter().map(|c| {
            c.out.buf.capacity() + vec_bytes(&c.pending_ui) + c.pending_ui.iter().map(|entry| match entry {
                PendingUi::Frame(frame) => vec_bytes(frame),
                PendingUi::BrowserFile(file) => file.pending_bytes(),
            }).sum::<usize>()
                + map_bytes(&c.hud_members) + c.hud_members.values().map(vec_bytes).sum::<usize>()
                + vec_bytes(&c.identity_members) + map_bytes(&c.held) + map_bytes(&c.held_by_object)
                + map_bytes(&c.image_children) + map_bytes(&c.hud_by_ref) + map_bytes(&c.hud_by_object)
                + vec_bytes(&c.anim_pending) + map_bytes(&c.vis_sent)
                + (c.sent_appids.capacity() + c.areas_bound.capacity() + c.declared_ordinals.capacity()
                    + c.anim_delivered.capacity() + c.terrain_animations_seen.capacity()
                    + c.vis_required.capacity() + c.vis_touched.capacity()
                    + c.screen_repaired.capacity()) * size_of::<u32>()
        }).sum();
        Some(serde_json::json!({"cells": w.total_cells(), "objects": w.objects.len(),
            "appearances": w.appearances.len(), "bytes": bytes,
            "links": self.clients.len(), "link_capacity_bytes": link_bytes,
            "images": self.images.census(), "animations": self.animations.census(vm),
            "unlinked_image_holders": self.images.unlinked_holders(vm),
            "allocator": w.appids.census(),
            "overlay_looks": w.layered_appids.len(), "incomplete_overlay_looks": w.layered_missed.len(),
            "visual_appids": w.visual_appids.len(), "vis_objects": self.vis_objects.len(),
            "image_child_looks": self.image_child_looks.current.len(),
            "pending_child_look_releases": self.image_child_looks.retired.len(),
            "manifest_count": self.config.resources.len(), "manifest_bytes": self.config.resources.iter().map(|r| r.data.len()).sum::<usize>()}))
    }

    pub(crate) fn send_queue_size(&self) -> (usize, usize) {
        (self.clients.len(), self.clients.iter().map(|c| c.out.len() + c.pending_ui_bytes).sum())
    }

    pub(crate) fn finish_overlay_publication(&mut self) {
        // Only the outer send pass owns this boundary. An early map join
        // before a prompt reply can still have image/animation input to build.
        if self.pending_image_frames.is_empty() && self.changed_objects.is_empty()
            && self.deleted_objects.is_empty() && self.changed_image_children.is_empty()
            && self.clients.iter().all(|c| c.plan.is_none())
            && let Some(world) = &mut self.world
        {
            world.finish_overlay_publication();
        }
    }

    pub fn bind(config: ServerConfig) -> io::Result<Self> {
        Self::bind_round(config, None, None)
    }

    pub(crate) fn recycle_links(self) -> RebootLinks {
        let mut clients = Vec::new();
        for mut client in self.clients {
            if !self.lifecycle.admitted(&client) || client.vm_client.is_none() { continue; }
            client.send(WORLD_REBOOT, &[]);
            if client.flush().is_err() { continue; }
            client.ui_event("world_reboot_sent", WORLD_REBOOT, 0);
            let mut next = Client::new(client.stream, client.map.addr, client.map.conn_id, &self.config);
            // The link keeps the menu setting its client already has until the next world changes it.
            next.show_popup_menus = client.show_popup_menus;
            next.reader = client.reader;
            next.reader.set_max_payload(Some(self.limits.config().max_preadmit_frame_bytes));
            next.door_pass = client.door_pass;
            next.map.out = client.map.out;
            next.map.trace = client.map.trace;
            if let Some(trace) = &mut next.map.trace { trace.reset_world(); }
            next.map.phase = Phase::AwaitingRebootHandshake;
            next.map.key = client.map.key;
            next.map.client_version = client.map.client_version;
            next.map.build = client.map.build;
            next.map.require_hub_cert = client.map.require_hub_cert;
            clients.push(next);
        }
        RebootLinks { listener: self.listener, clients, next_conn_id: self.next_conn_id,
            door_passes: self.door_passes, limits: self.limits, flood: self.lifecycle.flood, started: self.started }
    }

    pub(crate) fn bind_round(config: ServerConfig, links: Option<RebootLinks>, hosted: Option<super::hosted_port::HostedPort>) -> io::Result<Self> {
        let (listener, mut clients, next_conn_id, door_passes, limits, flood, started) = match links {
            Some(old) => (old.listener, old.clients, old.next_conn_id, old.door_passes, old.limits, old.flood, old.started),
            None => {
                let listener = match hosted {
                    Some(listener) => listener,
                    None => super::hosted_port::HostedPort::bind(config.listen)?,
                };
                let passes = config.door.as_ref().map(super::door::start).transpose()?;
                (listener, Vec::new(), 1, passes, super::limits::LimitTracker::new(config.limits.clone()),
                    lifecycle::TopicFlood::from_limits(&config.limits), Instant::now())
            }
        };
        let mut resource_ordinals = HashMap::new();
        for (i, r) in config.resources.iter().enumerate() {
            resource_ordinals.entry(r.id).or_insert(i as u32);
        }
        // Replay captures include the session key. Keep strict sessions out of them.
        let capture_dir = if config.strict_login() {
            None
        } else {
            match capture::Capture::directory() {
                Ok(dir) => dir,
                Err(error) => {
                    eprintln!("[map-capture] disabled: {error}");
                    None
                }
            }
        };
        let capture_serial = std::env::var_os("RUSTYOND_MAP_CAPTURE_SERIAL").is_some();
        let link_trace_dir = link_trace::directory().unwrap_or_else(|error| {
            eprintln!("[link-trace] disabled: {error}");
            None
        });
        let topic_trust = super::limits::effective_topic_trust(
            config.listen.ip(),
            config.limits.topic_trust.as_deref(),
        );
        let hub = config.hub.clone();
        let profile_running = config.world_flags & PROFILE_RUNNING != 0;
        let verb_definitions = Arc::new(config.verb_definitions.clone());
        for c in &mut clients {
            c.map.verb_definitions = Arc::clone(&verb_definitions);
        }
        let mut conn_index = HashMap::with_capacity(clients.len());
        let mut vm_client_index = HashMap::new();
        let mut self_mob_index = HashMap::new();
        for (i, c) in clients.iter().enumerate() {
            conn_index.insert(c.conn_id, i);
            if let Some(id) = c.vm_client { vm_client_index.insert(id, i); }
            if let Some(mob) = c.self_mob { *self_mob_index.entry(mob).or_insert(0) += 1; }
        }
        let indexed_clients = clients.len();
        Ok(Self {
            resource_ordinals,
            map_journal: MapJournal::default(),
            door_passes, capture_dir, link_trace_dir, capture_serial, link_workers: Default::default(),
            listener, config: Arc::new(config), hub, profile_running, verb_definitions, clients,
            conn_index, vm_client_index, self_mob_index, indexed_clients, world: None,
            commands: Vec::new(), verb_expands: Vec::new(), verb_resolves: Vec::new(),
            world_args: Vec::new(),
            mouse: Vec::new(), mouse_ext: Vec::new(), topics: Vec::new(), logins: Vec::new(), ready_logins: Vec::new(), next_conn_id,
            winget_replies: Vec::new(), winget_sent: HashMap::new(), stat_tabs: Vec::new(),
            file_requests: HashMap::new(),
            prompt_replies: Vec::new(), prompts: HashMap::new(), dynamic_resources: Vec::new(),
            sound_queries: HashMap::new(), sound_files: HashMap::new(),
            changed_objects: Vec::new(),
            changed_image_children: Vec::new(),
            images: Default::default(),
            pending_image_frames: Vec::new(),
            image_child_looks: ImageChildLooks::default(),
            deleted_objects: Vec::new(),
            key_moved_mobs: HashSet::new(),
            closed_clients: Vec::new(),
            closed_connections: Vec::new(),
            failed_links: Vec::new(),
            lifecycle: lifecycle::LinkGate::new(flood, topic_trust),
            limits,
            started,
            #[cfg(test)]
            clock_offset: Duration::ZERO,
            #[cfg(test)]
            injected_accept_errors: std::collections::VecDeque::new(),
            vis: Default::default(),
            dm_vis: HashMap::new(),
            native_see_through: NativeSeeThroughState::default(),
            vis_scanned: false,
            vis_objects: HashMap::new(),
            vis_dirty: HashSet::new(),
            vis_pending_epoch: 1,
            vis_revision_seen: 0,
            pending_insert_epoch: 0,
            pending_insert_epoch_by_z: Vec::new(),
            dm_vis_movable_epoch_by_z: Vec::new(),
            vis_has_pending_edge: Some(false),
            resolved_vis_views: HashSet::new(),
            resolved_vis_views_epoch: 0,
            #[cfg(test)]
            test_vis_pending_client_scans: 0,
            #[cfg(test)]
            test_vis_pending_view_scans: 0,
            #[cfg(test)]
            test_hud_objects_rebuilt: 0,
            #[cfg(test)]
            test_identity_rebuilds: 0,
            #[cfg(test)]
            test_pending_objects_resolved: 0,
            #[cfg(test)]
            test_native_st_tile_scans: 0,
            #[cfg(test)]
            test_native_st_materialized: 0,
            particles: Default::default(),
            particles_seen: None,
            particles_live: false,
            particles_version: 0,
            pending_tiles: Default::default(),
            pending_objects: PendingObjects::default(),
            animations: Default::default(),
            terrain_animations: Default::default(),
            pending_latency: HashMap::new(),
            last_log_flush: None,
            diag_log: Default::default(),
            conn_log: Default::default(),
            #[cfg(test)]
            panic_on_c2s: None,
        })
    }

    pub(super) fn now_instant(&self) -> Instant {
        #[cfg(test)]
        {
            Instant::now() + self.clock_offset
        }
        #[cfg(not(test))]
        {
            Instant::now()
        }
    }

    pub(super) fn monotonic_secs(&self) -> u64 {
        self.now_instant().saturating_duration_since(self.started).as_secs()
    }

    pub(super) fn log_reject(&mut self, addr: SocketAddr, reason: impl std::fmt::Display) {
        let now = self.now_instant();
        if let Some(suppressed) = self.limits.should_log_reject(addr.ip(), now) {
            if suppressed > 0 {
                eprintln!("[net] rejected {addr}: {reason} (+{suppressed} suppressed)");
            } else {
                eprintln!("[net] rejected {addr}: {reason}");
            }
        }
    }

    fn accept_next(&mut self) -> io::Result<(TcpStream, SocketAddr)> {
        #[cfg(test)]
        if let Some(err) = self.injected_accept_errors.pop_front() {
            return Err(err);
        }
        self.listener.accept()
    }

    /// Counters for connection/rate/test/ban rejections and accept errors.
    #[allow(dead_code)]
    pub fn limit_stats(&self) -> &super::limits::LimitStats {
        self.limits.stats()
    }

    /// Number of accept errors observed since this server started.
    #[allow(dead_code)]
    pub fn accept_errors(&self) -> u64 {
        self.limits.stats().accept_errors
    }

    /// Check whether `ip` is currently banned after repeated identity proof
    /// failures (WP-100 hook: call before querying the identity source).
    #[allow(dead_code)]
    pub fn is_proof_banned(&mut self, ip: std::net::IpAddr) -> bool {
        let now = self.now_instant();
        let banned = self.limits.is_proof_banned(ip, now);
        if banned {
            self.limits.record_proof_ban_refusal();
        }
        banned
    }

    /// Record one identity proof failure for `ip` (WP-100 hook). Returns `true`
    /// when `ip` is now banned for `proof_ban_secs` (default 5 min after 10
    /// failures in 1 min).
    #[allow(dead_code)]
    pub fn record_proof_failure(&mut self, ip: std::net::IpAddr) -> bool {
        let now = self.now_instant();
        let banned = self.limits.record_proof_failure(ip, now);
        if banned
            && let Some(suppressed) = self.limits.should_log_reject(ip, now)
        {
            if suppressed > 0 {
                eprintln!("[net] {ip} identity proof refused by failure limiter (+{suppressed} suppressed)");
            } else {
                eprintln!("[net] {ip} identity proof refused by failure limiter");
            }
        }
        banned
    }

    #[cfg(test)]
    pub(crate) fn advance_clock(&mut self, delta: Duration) {
        self.clock_offset += delta;
    }

    #[cfg(test)]
    pub(crate) fn inject_accept_error(&mut self, err: io::Error) {
        self.injected_accept_errors.push_back(err);
    }

    /// Populate `self.vis` for any dirty `vis_contents` holders (without
    /// clearing the VM dirty set) so `send_world_burst` can publish HUD
    /// `0x00d8` frames right after `0x0076` and before the initial map grids.
    pub fn sync_vis_holders(&mut self, vm: &Vm<'_>) {
        let Some(world) = self.world.as_ref() else { return };
        let mut holders = vm.peek_vis_dirty();
        if !self.vis_scanned {
            holders.extend(vm.vis_holders());
        }
        for holder in holders {
            let entry = vis_holder(vm, world, holder);
            if entry.items.is_empty() {
                self.dm_vis.remove(&holder);
            } else {
                self.dm_vis.insert(holder, entry.clone());
            }
            self.native_see_through.dm_vis_dirty = true;
            self.vis.set(holder, Some(entry));
        }
    }

    fn clear_native_see_through(&mut self, release_world_state: bool) {
        let active_turfs = std::mem::take(&mut self.native_see_through.active_turfs);
        for (_, (turf_id, _, _)) in active_turfs {
            let dm = self.dm_vis.get(&turf_id).cloned();
            if self.vis.holders.get(&turf_id) != dm.as_ref() {
                self.vis.set(turf_id, dm);
            }
        }
        let active_borders = std::mem::take(&mut self.native_see_through.active_borders);
        self.native_see_through.borders_by_id.clear();
        for (pos, border) in active_borders {
            self.vis.remove_native_border(border.id, pos);
            if release_world_state
                && let Some(world) = self.world.as_mut()
            {
                world.refs.release(border.id);
            }
            self.native_see_through.free_border_ids.push(border.id);
        }
        if release_world_state
            && let Some(appid) = self.native_see_through.border_appid.take()
            && let Some(world) = self.world.as_mut()
        {
            world.release_appearance(appid);
        } else if !release_world_state {
            self.native_see_through.border_appid = None;
        }
        self.native_see_through.last_dims = (0, 0, 0);
        self.native_see_through.last_views.clear();
        self.native_see_through.last_z_links.clear();
        self.native_see_through.dm_vis_dirty = false;
        self.native_see_through.chunk_cache_dims = (0, 0, 0);
        self.native_see_through.level_may_have_st.clear();
        self.native_see_through.dense_chunk_masks.clear();
        self.native_see_through.bump_resolve_epoch();
    }

    /// Reconcile active native see-through projections and border holders for
    /// connected clients' views. Returns `true` when non-view inputs (`st_gen`,
    /// `dims`, `z_links`, or `dm_vis_dirty`) changed or active state was cleared.
    fn sync_native_see_through(&mut self, vm: &Vm<'_>, recycled: &mut Vec<u32>) -> bool {
        let _span = crate::slow_tick::span("native_see_through_sync");
        let Some(tiles) = vm.world.tiles.as_deref() else {
            if !self.native_see_through.active_turfs.is_empty()
                || !self.native_see_through.active_borders.is_empty()
            {
                self.clear_native_see_through(true);
                return true;
            }
            return false;
        };
        if !tiles.see_through.active() {
            if !self.native_see_through.active_turfs.is_empty()
                || !self.native_see_through.active_borders.is_empty()
            {
                self.clear_native_see_through(true);
                return true;
            }
            return false;
        }
        let Some(world) = self.world.as_ref() else { return false };
        let dims = (world.width, world.height, world.depth);
        let st_gen = tiles.see_through.generation();
        let mut views: Vec<(u16, u16, u16, u16, u16)> = self
            .clients
            .iter()
            .filter(|c| c.sent_refresh)
            .filter_map(|c| c.cache)
            .collect();
        views.sort_unstable();
        views.dedup();
        if views.is_empty() {
            if !self.native_see_through.active_turfs.is_empty()
                || !self.native_see_through.active_borders.is_empty()
            {
                self.clear_native_see_through(true);
                return true;
            }
            return false;
        }
        // Snapshot the below_z mapping for every z reachable from active views so raw
        // SSmapping edits are caught even if rd_light_stack was not called.
        let mut z_links: Vec<(u16, Option<u16>)> = Vec::new();
        {
            let mut z_queue: Vec<u16> = views.iter().map(|v| v.2).collect();
            let mut z_seen = HashSet::new();
            while let Some(z0) = z_queue.pop() {
                if !z_seen.insert(z0) {
                    continue;
                }
                let below0 = crate::engine::level::see_through::below_z(vm, z0 + 1)
                    .map(|b| b - 1)
                    .filter(|&b| b < dims.2);
                z_links.push((z0, below0));
                if let Some(b0) = below0 {
                    z_queue.push(b0);
                }
            }
            z_links.sort_unstable();
        }
        let non_view_change = self.native_see_through.dm_vis_dirty
            || self.native_see_through.last_gen != st_gen
            || self.native_see_through.last_dims != dims
            || self.native_see_through.last_z_links != z_links;
        if !non_view_change && self.native_see_through.last_views == views {
            return false;
        }
        let below_of = |z0: u16| -> Option<u16> {
            z_links
                .binary_search_by_key(&z0, |&(z, _)| z)
                .ok()
                .and_then(|i| z_links[i].1)
        };
        let is_st = |x0: u16, y0: u16, z0: u16| -> bool {
            x0 < dims.0
                && y0 < dims.1
                && z0 < dims.2
                && tiles
                    .see_through
                    .is_tile(tiles, crate::engine::tiles::tile_id(x0 + 1, y0 + 1, z0 + 1))
        };
        let flat_cell = |x0: u16, y0: u16, z0: u16| -> u32 {
            (u32::from(z0) * u32::from(dims.1) + u32::from(y0)) * u32::from(dims.0) + u32::from(x0)
        };

        let mut desired_turfs: std::collections::BTreeMap<(u16, u16, u16), (u32, (u16, u16, u16), u32)> =
            std::collections::BTreeMap::new();
        let mut desired_borders: std::collections::BTreeMap<(u16, u16, u16), ((u16, u16, u16), u32)> =
            std::collections::BTreeMap::new();
        let mut pending: Vec<(u16, u16, u16)> = Vec::new();
        let mut visited: HashSet<(u16, u16, u16)> = HashSet::new();
        for &(ox, oy, z0, w, h) in &views {
            if z0 >= dims.2 || w == 0 || h == 0 {
                continue;
            }
            let x_end = ox.saturating_add(w).min(dims.0);
            let y_end = oy.saturating_add(h).min(dims.1);
            for y0 in oy..y_end {
                for x0 in ox..x_end {
                    if visited.insert((x0, y0, z0)) {
                        pending.push((x0, y0, z0));
                    }
                }
            }
        }

        let contents = vm.world.contents.borrow();
        let dm_projects = |x0: u16, y0: u16, z0: u16, target: (u16, u16, u16)| -> bool {
            let tid = crate::engine::tiles::tile_id(x0 + 1, y0 + 1, z0 + 1);
            let matches_target = |holder: &VisHolder| {
                holder.items.iter().any(|it| {
                    matches!(*it, VisEntry::Turf { x, y, z, .. } if (x, y, z) == target)
                })
            };
            if self.dm_vis.get(&tid).is_some_and(matches_target) {
                return true;
            }
            contents
                .get(tid)
                .iter()
                .any(|&occ| self.dm_vis.get(&occ).is_some_and(matches_target))
        };

        while let Some((x0, y0, z0)) = pending.pop() {
            // Also follow any existing DM vis_contents on this cell so a legacy transparent
            // tile directly above a native see-through level stacks cleanly.
            let tid = crate::engine::tiles::tile_id(x0 + 1, y0 + 1, z0 + 1);
            for holder in self.dm_vis.get(&tid).into_iter().chain(
                contents
                    .get(tid)
                    .iter()
                    .filter_map(|occ| self.dm_vis.get(occ)),
            ) {
                for entry in &holder.items {
                    if let VisEntry::Turf { x, y, z, .. } = *entry
                        && x < dims.0
                        && y < dims.1
                        && z < dims.2
                        && visited.insert((x, y, z))
                    {
                        pending.push((x, y, z));
                    }
                }
            }
            let Some(bz0) = below_of(z0) else {
                continue;
            };
            let target = (x0, y0, bz0);
            let target_cell = flat_cell(x0, y0, bz0);
            if is_st(x0, y0, z0) {
                desired_turfs.insert((x0, y0, z0), (tid, target, target_cell));
                if visited.insert(target) {
                    pending.push(target);
                }
                continue;
            }
            // Opaque cell: check if any of the 8 neighbors on z0 is a native see-through tile.
            let x_lo = x0.saturating_sub(1);
            let x_hi = (x0 + 1).min(dims.0.saturating_sub(1));
            let y_lo = y0.saturating_sub(1);
            let y_hi = (y0 + 1).min(dims.1.saturating_sub(1));
            let mut touches_st = false;
            'nbr: for ny in y_lo..=y_hi {
                for nx in x_lo..=x_hi {
                    if (nx != x0 || ny != y0) && is_st(nx, ny, z0) {
                        touches_st = true;
                        break 'nbr;
                    }
                }
            }
            if touches_st && !dm_projects(x0, y0, z0, target) {
                desired_borders.insert((x0, y0, z0), (target, target_cell));
                if visited.insert(target) {
                    pending.push(target);
                }
            }
        }
        drop(contents);

        // Reconcile direct turf projections.
        let removed_turfs: Vec<((u16, u16, u16), u32)> = self
            .native_see_through
            .active_turfs
            .iter()
            .filter(|(pos, _)| !desired_turfs.contains_key(*pos))
            .map(|(&pos, &(tid, _, _))| (pos, tid))
            .collect();
        for (pos, tid) in removed_turfs {
            self.native_see_through.active_turfs.remove(&pos);
            let dm = self.dm_vis.get(&tid).cloned();
            if self.vis.holders.get(&tid) != dm.as_ref() {
                self.vis.set(tid, dm);
            }
        }
        for (&pos, &(tid, below, below_cell)) in &desired_turfs {
            let has_dm = self.dm_vis.contains_key(&tid);
            let mut merged = self.dm_vis.get(&tid).cloned().unwrap_or(VisHolder {
                place: VisPlace::Turf(pos.0, pos.1, pos.2),
                items: Vec::new(),
            });
            let entry = VisEntry::Turf {
                cell: below_cell,
                x: below.0,
                y: below.1,
                z: below.2,
            };
            if !merged.items.contains(&entry) {
                merged.items.push(entry);
            }
            self.vis.set_native_turf(tid, merged, !has_dm);
        }
        self.native_see_through.active_turfs = desired_turfs;

        // Reconcile synthetic wire-only border holders. Allocate new borders before
        // releasing removed ones so refs are never recycled within the same tick.
        if !desired_borders.is_empty() && self.native_see_through.border_appid.is_none() {
            let body = native_border_holder_body(vm);
            let world = self.world.as_mut().unwrap();
            let (appid, _, reused) = world.intern_appearance(body);
            if reused {
                recycled.push(appid);
            }
            self.native_see_through.border_appid = Some(appid);
        }
        let border_appid = self.native_see_through.border_appid;
        for (&pos, &(below, below_cell)) in &desired_borders {
            let entry = VisEntry::Turf {
                cell: below_cell,
                x: below.0,
                y: below.1,
                z: below.2,
            };
            if let Some(existing) = self.native_see_through.active_borders.get_mut(&pos) {
                if existing.below != below || existing.below_cell != below_cell {
                    existing.below = below;
                    existing.below_cell = below_cell;
                    self.vis.set_native_border(existing.id, pos, entry);
                }
            } else {
                let id = self.native_see_through.alloc_border_id();
                let world = self.world.as_mut().unwrap();
                let (reference, key) = world.refs.ensure(Table::Obj, id);
                let record = WireObject {
                    object_id: id,
                    appid: border_appid.expect("border appearance interned"),
                    reference,
                    key,
                    kind: 0x09,
                    x: pos.0,
                    y: pos.1,
                    z: pos.2,
                    dir: 2,
                    pixel: [0; 4],
                };
                self.native_see_through.borders_by_id.insert(id, pos);
                self.native_see_through.active_borders.insert(
                    pos,
                    NativeBorder {
                        id,
                        below,
                        below_cell,
                        record,
                    },
                );
                self.vis.set_native_border(id, pos, entry);
            }
        }
        let removed_borders: Vec<(u16, u16, u16)> = self
            .native_see_through
            .active_borders
            .keys()
            .copied()
            .filter(|pos| !desired_borders.contains_key(pos))
            .collect();
        for pos in removed_borders {
            if let Some(border) = self.native_see_through.active_borders.remove(&pos) {
                self.native_see_through.borders_by_id.remove(&border.id);
                self.vis.remove_native_border(border.id, pos);
                if let Some(world) = self.world.as_mut() {
                    world.refs.release(border.id);
                }
                self.native_see_through.free_border_ids.push(border.id);
            }
        }
        self.native_see_through.last_gen = st_gen;
        self.native_see_through.last_dims = dims;
        self.native_see_through.last_views = views;
        self.native_see_through.last_z_links = z_links;
        self.native_see_through.dm_vis_dirty = false;
        non_view_change
    }

    /// Bring every connection's view of vis_contents in line with the VM: the holders
    /// that changed, and holders that came into a connection's view or records, go out
    /// as `0x00d8` (`super::vis`). Call after `flush_object_deltas`, so the item records
    /// are already on the wire.
    pub fn flush_vis_contents(&mut self, vm: &Vm<'_>) {
        let _wire = crate::serve_samples::WireStage::Visibility.time();
        if self.clients.is_empty() && self.capture_dir.is_none() {
            let _ = vm.take_vis_dirty();
            self.vis_dirty.clear();
            self.dm_vis.clear();
            self.clear_native_see_through(true);
            if !self.vis.holders.is_empty() {
                self.vis = Default::default();
            }
            if !self.vis_objects.is_empty()
                && let Some(world) = self.world.as_mut()
            {
                for (_, old) in self.vis_objects.drain() {
                    world.release_appearance(old.appid);
                }
            }
            self.vis_scanned = false;
            return;
        }
        let Some(world) = self.world.as_ref() else { return };
        let mut changed = vm.take_vis_dirty();
        if !self.vis_scanned {
            self.vis_scanned = true;
            changed.extend(vm.vis_holders());
        }
        self.vis.changed.clear();
        for &holder in &changed {
            let entry = vis_holder(vm, world, holder);
            if entry.items.is_empty() {
                self.dm_vis.remove(&holder);
                self.native_see_through.dm_vis_dirty = true;
                if !self
                    .native_see_through
                    .active_turfs
                    .values()
                    .any(|&(tid, _, _)| tid == holder)
                {
                    self.vis.set(holder, None);
                }
            } else {
                self.dm_vis.insert(holder, entry.clone());
                self.native_see_through.dm_vis_dirty = true;
                if !self
                    .native_see_through
                    .active_turfs
                    .values()
                    .any(|&(tid, _, _)| tid == holder)
                {
                    self.vis.set(holder, Some(entry));
                }
            }
        }
        self.sync_vis_revision();
        if !changed.is_empty() && !self.pending_objects.is_empty() {
            for &holder in &changed {
                if let Some(PendingBucket::Chunk(z, _, _)) = self.pending_objects.bucket_of(holder)
                    && self.vis.holders.contains_key(&holder)
                {
                    if self.z_has_viewer(z) {
                        self.resolve_pending_object(vm, holder);
                    } else {
                        self.defer_pending_object(holder, PendingBucket::WholeZ(z));
                    }
                }
            }
        }
        // Replacing a holder's vis_contents changes its draw index. Stock
        // keeps that membership across a visual-only write to a child.
        if !changed.is_empty() {
            let world = self.world.as_mut().unwrap();
            for holder in changed {
                if world.refresh_draw_bounds(vm, &self.config.resources, holder) {
                    self.changed_objects.push(holder);
                }
            }
            self.flush_vm_object_deltas(vm);
        }
        self.resolve_pending_native_see_through(vm, None, true);
        let mut recycled = Vec::new();
        let non_view_st_change = self.sync_native_see_through(vm, &mut recycled);
        if !non_view_st_change && self.vis.revision != self.vis_revision_seen {
            // View-only native see-through updates touch only pure-native turfs
            // and borders (never DM vis tables or `by_item`), so keep static
            // clients and `vis_has_pending_edge` clean.
            self.vis_revision_seen = self.vis.revision;
        } else if non_view_st_change {
            self.vis_has_pending_edge = None;
        }
        self.resolve_pending_vis_zs_inner(vm, None, false);
        if !self.changed_objects.is_empty() {
            self.flush_vm_object_deltas(vm);
        }
        let world = self.world.as_ref().unwrap();
        let state = &*self.vis;
        let requirements: Vec<_> = if state.holders.is_empty() {
            (0..self.clients.len()).map(|_| VisRequirements::default()).collect()
        } else if self.capture_serial || self.clients.len() <= 1 {
            self.clients.iter().map(|c| {
                if c.sent_refresh { c.reachable_vis(world, state) } else { VisRequirements::default() }
            }).collect()
        } else {
            let links: Vec<_> = self.clients.iter_mut()
                .map(|c| std::sync::Mutex::new((&mut c.map, VisRequirements::default()))).collect();
            vm.engine.jobs.run_link_jobs(&self.link_workers, links.len(), |i| {
                let mut slot = links[i].lock().unwrap();
                if slot.0.sent_refresh { slot.1 = slot.0.reachable_vis(world, state); }
            });
            links.into_iter().map(|slot| slot.into_inner().unwrap().1).collect()
        };
        let needed: std::collections::BTreeSet<u32> = requirements.iter()
            .flat_map(|required| required.movables.iter().copied()).collect();
        if self.pending_tiles.any() {
            let mut cells = Vec::new();
            for required in &requirements {
                for &(x, y, z) in &required.turfs {
                    cells.extend(self.pending_tiles.drain_view(z, x, y, 1, 1));
                }
            }
            self.resolve_pending_cells(vm, cells);
        }
        let dirty = std::mem::take(&mut self.vis_dirty);
        let resources = &self.config.resources;
        let world = self.world.as_mut().unwrap();
        let mut stale: Vec<_> = self.vis_objects.keys().copied()
            .filter(|id| !needed.contains(id) || world.objects.get(*id).is_some()).collect();
        stale.sort_unstable();
        for id in stale {
            if let Some(old) = self.vis_objects.remove(&id) {
                world.release_appearance(old.appid);
            }
        }
        let mut records = HashMap::new();
        for id in needed {
            if let Some(record) = self.native_see_through.record_for(id) {
                records.insert(id, record.clone());
                continue;
            }
            if let Some(record) = world.objects.get(id) {
                records.insert(id, record.clone());
                continue;
            }
            let Some(kind @ (0x08 | 0x09)) = live_object_kind(vm, id) else { continue };
            if !self.vis_objects.contains_key(&id) || dirty.contains(&id) {
                let Some(body) = map_body(vm, resources, world, id, 0, &mut recycled) else { continue };
                let (appid, _, reused) = world.intern_appearance(body);
                if reused { recycled.push(appid); }
                if let Some(old) = self.vis_objects.get(&id) {
                    world.release_appearance(old.appid);
                }
                let (reference, key) = world.refs.ensure(Table::for_kind(kind), id);
                let (x, y, z) = vm_movable_wire_coords(vm, id).unwrap_or((0xffff, 0xffff, 0xffff));
                self.vis_objects.insert(id, WireObject {
                    object_id: id, appid, reference, key, kind, x, y, z,
                    dir: vm_dir(vm, id).unwrap_or(2), pixel: super::wire::pixel_offsets(vm, id),
                });
            }
            if let Some(record) = self.vis_objects.get(&id) {
                records.insert(id, record.clone());
            }
        }
        let staged = self.clients.iter().any(|c| c.plan.is_some());
        if staged {
            let batch = Arc::new((self.vis.clone(), records, recycled, world.send_snapshot()));
            for (c, required) in self.clients.iter_mut().zip(requirements) {
                if !c.sent_refresh { continue; }
                let batch = batch.clone();
                if !required.turfs.is_empty() {
                    c.note_area_bindings();
                }
                c.publish(move |link| {
                    let (state, records, recycled, scene) = &*batch;
                    link.publish_vis(scene, state, records, recycled, required);
                });
            }
        } else {
            for (c, required) in self.clients.iter_mut().zip(requirements) {
                if c.sent_refresh { c.publish_vis(world, &self.vis, &records, &recycled, required); }
            }
        }
        if !staged { self.vis.changed.clear(); }
    }

    /// Bring every connection's particles in line with the VM. Stock sends a
    /// movable's `/particles` datum in array ten of its record frame when it is
    /// attached, again in full when one of its vars changes, and as particle id
    /// `0xffff` when the var is cleared (`super::wire::particles`). Call after
    /// `flush_object_deltas` and `flush_vis_contents`, so a record that came
    /// into view on this pass is already on the wire.
    pub fn flush_particles(&mut self, vm: &Vm<'_>) {
        let epoch = vm.world.particles_epoch.get();
        if self.particles_seen != Some(epoch) {
            self.particles_seen = Some(epoch);
            vm.world.particle_classes.get_or_init(|| {
                vm.class_paths.iter().map(|path| super::wire::particles::is_particles_path(path)).collect()
            });
            let missed = vm.icon_store.missed_ordinals();
            let holders: Vec<u32> = vm.world.particle_holders.borrow().iter().copied().collect();
            let mut defs = ParticleDefs::new();
            let mut by_datum: HashMap<u32, Option<Arc<super::wire::particles::Definition>>> = HashMap::new();
            for holder in holders {
                let datum = match live_object_kind(vm, holder) {
                    Some(0x08 | 0x09) => vm.field_by_name(Val::object(holder), "particles").filter(|v| v.tag == 0x29),
                    _ => None,
                };
                // The id may belong to a deleted atom, or to a new one that reuses it.
                let Some(datum) = datum else {
                    vm.world.particle_holders.borrow_mut().remove(&holder);
                    continue;
                };
                let definition = by_datum.entry(datum.data).or_insert_with(|| {
                    super::wire::particles::definition(vm, &self.config.resources, datum.data).map(Arc::new)
                });
                let Some(definition) = definition else { continue };
                // Keep the old allocation for an unchanged definition: links compare it by pointer first.
                let definition = match self.particles.get(&holder) {
                    Some(old) if **old == **definition => old.clone(),
                    _ => definition.clone(),
                };
                defs.insert(holder, definition);
            }
            if vm.icon_store.missed_ordinals() != missed {
                // A run-time icon had no ordinal yet: build again after the next declaration.
                self.particles_seen = None;
            }
            self.particles = Arc::new(defs);
            self.particles_version = self.particles_version.wrapping_add(1);
        }
        if self.particles.is_empty() && !self.particles_live {
            return;
        }
        let was_live = self.particles_live;
        self.particles_live = !self.particles.is_empty();
        if was_live != self.particles_live {
            self.particles_version = self.particles_version.wrapping_add(1);
        }
        let version = self.particles_version;
        for c in &mut self.clients {
            if !c.sent_refresh { continue; }
            if c.plan.is_none() && c.particles_version_seen == version && !c.particles_records_dirty {
                continue;
            }
            let defs = self.particles.clone();
            c.publish(move |link| link.publish_particles_versioned(version, &defs));
        }
    }

    /// Install the initial VM-derived wire scene. Live updates patch this scene
    /// in place; a full snapshot should only be installed once at boot.
    pub fn set_world(&mut self, mut world: WireWorld) {
        self.clear_native_see_through(false);
        self.pending_tiles = Default::default();
        self.pending_objects.clear();
        self.bump_vis_pending_epoch();
        self.vis_has_pending_edge = Some(false);
        self.image_child_looks = Default::default();
        // Cached animation ids belong to the old scene's allocator.
        self.animations = Default::default();
        self.terrain_animations = Default::default();
        // Make every compatibility check against the fresh allocation table
        // before the first surviving HUD reserves any of its external IDs.
        let compatible: Vec<_> = self.clients.iter().map(|c|
            self.world.as_ref().zip(c.hud.as_deref())
                .is_none_or(|(old,hud)| world.can_keep_hud(old,hud))).collect();
        for (client, keep_hud) in self.clients.iter_mut().zip(compatible) {
            client.pending_vis_checked_epoch = 0;
            client.pending_st_checked_epoch = 0;
            client.pending_st_cache_seen = None;
            client.hud_object_digests.clear();
            client.identity_meta = None;
            client.identity_digest = None;
            // These acquisitions were made in the previous allocator.
            client.hud_members.clear();
            client.desktop_appid = None;
            client.desktop_appid_cache.clear();
            client.pending_empty_worldstate = false;
            client.identity_members.clear();
            client.sent_contents.clear();
            client.terrain_animations_seen.clear();
            if let Some(hud) = client.hud.clone() {
                if !keep_hud {
                    // Retract obsolete placements before a new map frame can
                    // bind their numeric child IDs to another appearance.
                    if client.plan.is_some() {
                        client.set_hud(Arc::new(WireHud::default()));
                        client.hud_fingerprint = None;
                    }
                    client.publish(|link| {
                        link.update_hud(None, WireHud::default());
                        link.hud_fingerprint = None;
                    });
                } else {
                    world.reserve_appids(hud.appearances.iter().map(|(id,_)| *id)
                        .chain(hud.placements.iter().map(|p| p.appid)));
                    client.retain_hud_members(&mut world, &hud, true);
                }
            }
            if client.phase == Phase::Handshake {
                client.player_x = world.player.x;
                client.player_y = world.player.y;
                client.player_z = world.player.z;
                client.player_dir = world.player.dir;
                client.view = Some(ClientView::new(&world));
            } else if let Some(view) = client.view.as_mut() {
                // Keep the live viewport negotiated from `client.view`. A fresh
                // snapshot is built from the DMB's compile-time view size and
                // would otherwise undo TG's runtime square/widescreen/zoom
                // changes. New connections still take `ClientView::new` below.
                if view.view_w == 0 || view.view_h == 0 {
                    view.set_world_dimensions(&world);
                }
                // The replacement snapshot has different appids and map data.
                // Force the next view sync to republish it instead of treating
                // the old coordinates as already sent. Appids can be reused for
                // different visuals, so the "already published" set must reset
                // as well; otherwise the client keeps a stale body for an id
                // the new grids reference.
                client.trace_note("snapshot_replaced", String::new);
                client.view_sent = None;
                client.sent_appids.clear();
                client.screen_repaired.clear();
                client.screen_stale = false;
                client.screen_due = None;
                client.reset_records();
                client.cache = None;
                client.cache_centre = None;
                client.area_sent = None;
                client.areas_bound.clear();
            }
            // The replacement snapshot owns a different player appid and name.
            // Republish the live identity on the next sync instead of leaving
            // the client bound to the old snapshot's boot mob.
            client.identity_mob = None;
            client.identity_appid = None;
            client.identity_body = None;
        }
        self.world = Some(world);
    }

    /// Republish `world.name` after boot. DD's `BroadcastWorldName` sends a fresh
    /// 0x72 whenever DM assigns the var; our login scene is captured before TG's
    /// MC initialization, so the station name arrives later. Return whether the
    /// name changed; new logins also take it from the updated snapshot.
    pub fn update_world_name(&mut self, name: &str) -> bool {
        let Some(world) = self.world.as_mut() else {
            return false;
        };
        if world.world_name == name {
            return false;
        }
        world.world_name = name.to_owned();
        let body = world_info(name);
        self.send_to_clients(&[], 0x0072, &body);
        true
    }

    /// Keep the hub string carried by `0x00ef` (`skin_resource`) and `0x00af`
    /// (`skin_text`) in step with runtime `world.hub` assignments.
    pub fn update_world_hub(&mut self, hub: &str) -> bool {
        if self.hub == hub {
            return false;
        }
        self.hub.clear();
        self.hub.push_str(hub);
        true
    }

    /// Intern the private /client appearance after a verb, cursor or colour
    /// change. Each connection pins its current binding plus a small LRU of
    /// recent bindings until eviction or disconnect so toggling cursor or
    /// colour across ticks rebinds with `0x0038` instead of freeing, recycling,
    /// and resending the full `/client` `0x0026`.
    pub fn refresh_client_appearance(&mut self, vm: &Vm<'_>, object: u32, verbs: &[u32], cursor: Val) -> Option<u32> {
        let idx = self.clients.iter().position(|c| c.vm_client == Some(object)
            && matches!(c.phase, Phase::StartingClient | Phase::Active))?;
        let world = self.world.as_mut()?;
        let mut sink = LiveOverlays::new(world);
        let body = super::wire::client_appearance_body(vm, &self.config.resources, object, verbs, cursor,
            [0; 4], vm.world.animations.client_matrix(object), &mut sink)?;
        let mut stale = sink.recycled;
        let (id, _, recycled) = world.intern_appearance(body);
        if recycled { stale.push(id); }
        let client = &mut self.clients[idx];
        let unchanged = if client.desktop_appid == Some(id) {
            // `desktop_appid` already owns a reference to `id`; drop the one
            // `intern_appearance` just added.
            world.release_appearance(id);
            true
        } else if client.desktop_appid.is_none() && client.sent_refresh && id == world.client_appid {
            // The initial world burst already bound `world.client_appid`.
            client.desktop_appid = Some(id);
            true
        } else {
            if let Some(pos) = client.desktop_appid_cache.iter().position(|&cached| cached == id) {
                client.desktop_appid_cache.remove(pos);
                // The cache entry already owned a reference to `id`.
                world.release_appearance(id);
            }
            if let Some(old) = client.desktop_appid.replace(id) {
                client.desktop_appid_cache.push_back(old);
                while client.desktop_appid_cache.len() > CLIENT_DESKTOP_CACHE_LIMIT {
                    if let Some(evicted) = client.desktop_appid_cache.pop_front() {
                        world.release_appearance(evicted);
                    }
                }
            }
            false
        };
        for obsolete in stale { self.invalidate_appid(obsolete); }
        if unchanged {
            return Some(id);
        }
        let client = &mut self.clients[idx];
        if client.phase == Phase::Active && (client.identity_bound_sent || client.sent_refresh) {
            let looks = self.world.as_ref()?.appearances.clone();
            client.pending_empty_worldstate = true;
            client.publish(move |link| {
                link.ensure_look(&looks, id);
                link.send(S2C_CLIENTBIND, &WireWorld::clientbind_body(id));
                link.needs_empty_worldstate = true;
            });
        }
        Some(id)
    }

    /// `client.color` changed. The colour rides on the client's own appearance;
    /// `refresh_client_appearance` rebinds it and flags `needs_empty_worldstate`
    /// so the tick ends with an empty `0x0007` when no real `0x0007` runs.
    pub fn refresh_client_color(&mut self, vm: &Vm<'_>, object: u32, verbs: &[u32], cursor: Val) {
        self.refresh_client_appearance(vm, object, verbs, cursor);
    }

    /// Emit stock DD's empty 17-byte `0x0007` once per tick for any active
    /// client that received `0x0038` (`S2C_CLIENTBIND`) and did not already
    /// receive a `0x0007` map/movement/vision update in the same tick.
    pub fn flush_empty_worldstates(&mut self) {
        for client in &mut self.clients {
            if !client.pending_empty_worldstate {
                continue;
            }
            client.pending_empty_worldstate = false;
            if client.phase != Phase::Active || !client.sent_refresh {
                continue;
            }
            client.publish(|link| {
                if link.needs_empty_worldstate {
                    link.send(S2C_WORLDSTATE, &EMPTY_TABLE_BODY);
                }
            });
        }
    }

    /// Bound address, useful when `config.listen` uses port 0.
    #[cfg(test)]
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Remember a dispatched command until the next response flush, so the
    /// end-to-end input latency can be recorded there.
    pub fn note_command_dispatched(
        &mut self,
        connection: u64,
        received: Instant,
        kind: &'static str,
        trace: Option<crate::input_trace::CommandTrace>,
    ) {
        self.pending_latency.entry(connection).or_default().push(PendingLatency {
            received,
            kind,
            trace,
            target_written: None,
        });
    }

    fn anchor_pending_latency(&mut self) {
        if self.pending_latency.is_empty() {
            return;
        }
        for client in &self.clients {
            if let Some(entries) = self.pending_latency.get_mut(&client.conn_id) {
                let end = client.out.written.saturating_add(client.out.len() as u64);
                for entry in entries {
                    entry.target_written.get_or_insert(end);
                }
            }
        }
    }

    fn complete_pending_latency(&mut self) {
        if self.pending_latency.is_empty() {
            return;
        }
        let written_by_conn: HashMap<u64, u64> = self
            .clients
            .iter()
            .map(|c| (c.conn_id, c.out.written))
            .collect();
        self.pending_latency.retain(|conn_id, entries| {
            let Some(&written) = written_by_conn.get(conn_id) else {
                return false;
            };
            let mut remaining = Vec::new();
            for entry in entries.drain(..) {
                if entry.target_written.is_some_and(|target| written >= target) {
                    crate::latency::record(entry.kind, entry.received.elapsed());
                    if let Some(trace) = entry.trace {
                        trace.record("flush_boundary", None, 0, None, None);
                    }
                } else {
                    remaining.push(entry);
                }
            }
            *entries = remaining;
            !entries.is_empty()
        });
    }

    /// Verbs and arrow-key steps decoded since the previous poll, in the
    /// order they arrived.
    pub fn take_commands(&mut self) -> Vec<ClientCommand> {
        std::mem::take(&mut self.commands)
    }

    /// Verb-argument expansion requests (c2s 0x003f) since the previous poll.
    pub fn take_verb_expands(&mut self) -> Vec<VerbListInvocation> {
        std::mem::take(&mut self.verb_expands)
    }

    /// Verb-argument resolution requests (c2s 0x0039) since the previous poll.
    pub fn take_verb_resolves(&mut self) -> Vec<VerbListInvocation> {
        std::mem::take(&mut self.verb_resolves)
    }

    /// Expansions and resolutions in the order the client sent them.
    pub fn take_world_args(&mut self) -> Vec<WorldArgInvocation> {
        std::mem::take(&mut self.world_args)
    }

    /// Mouse commands decoded since the previous poll, for the main thread.
    pub fn take_mouse(&mut self) -> Vec<MouseInvocation> {
        std::mem::take(&mut self.mouse)
    }

    /// Subtype 7 mouse calls decoded since the previous poll.
    pub fn take_mouse_ext(&mut self) -> Vec<MouseExtInvocation> {
        std::mem::take(&mut self.mouse_ext)
    }

    /// Topic hrefs decoded since the previous poll, for `/client/Topic`.
    pub fn take_topics(&mut self) -> Vec<TopicInvocation> {
        std::mem::take(&mut self.topics)
    }

    /// Winget answers decoded since the previous poll: (req id, value).
    pub fn take_winget_replies(&mut self) -> Vec<(u32, String)> {
        std::mem::take(&mut self.winget_replies)
    }

    pub fn has_stat_tabs(&self) -> bool {
        !self.stat_tabs.is_empty()
    }

    /// Stat tab selections since the previous poll: (VM client, index, token, name).
    pub fn take_stat_tabs(&mut self) -> Vec<(u32, u16, u8, Option<String>)> {
        std::mem::take(&mut self.stat_tabs)
    }

    /// Send the `0x006a` frame of a finished stat cycle to that client. False
    /// when no connection can take it, so the VM sends its contents again.
    pub fn send_stat_frame(&mut self, client: u32, frame: &crate::runtime::statpanel::StatFrame) -> bool {
        let Some(idx) = self.client_index_by_vm(client) else { return false };
        let world = self.world.as_ref();
        let c = &mut self.clients[idx];
        if !c.sent_refresh {
            return false;
        }
        if c.plan.is_some() {
            let frame = frame.clone();
            let scene = world.map(WireWorld::send_snapshot);
            c.publish(move |link| {
                let body = stat_frame_body(link,scene.as_ref(),&frame);
                link.send(S2C_STAT_PANEL,&body);
            });
        } else {
            let body = stat_frame_body(c, world, frame);
            c.send(S2C_STAT_PANEL, &body);
        }
        true
    }

    /// Publish a `0x000a` inventory delta for `client.mob.contents` on the
    /// client's stat cycle whenever carried objs/mobs were added, removed, or
    /// changed appearance.
    pub fn sync_client_contents(&mut self, vm: &Vm<'_>, client: u32) {
        let Some(idx) = self.client_index_by_vm(client).filter(|&i| self.clients[i].sent_refresh) else {
            return;
        };
        let config = Arc::clone(&self.config);
        let items: Vec<u32> = vm.field_by_name(Val::object(client), "mob")
            .filter(|v| v.tag == 0x29)
            .map(|mob| vm.world.contents.borrow().get(mob.data).to_vec())
            .unwrap_or_default();
        let mut recycled = Vec::new();
        let mut next_contents: std::collections::BTreeMap<(Table, u32), (u32, u32, Vec<u32>)> =
            std::collections::BTreeMap::new();
        for id in items {
            let table = match live_object_kind(vm, id) {
                Some(0x09) => Table::Obj,
                Some(0x08) => Table::Mob,
                _ => continue,
            };
            let on_screen = self.clients[idx].hud_by_object.contains_key(&id)
                || matches!(
                    vm.field_by_name(Val::object(id), "screen_loc"),
                    Some(Val { tag: 0x06 | 0x0d, data }) if !vm.string_of(data).is_empty()
                );
            let Some(world) = self.world.as_mut() else { return };
            let (reference, _) = world.refs.ensure(table, id);
            if next_contents.contains_key(&(table, reference)) {
                continue;
            }
            let probe = if on_screen {
                let missed = vm.icon_store.missed_ordinals();
                let mut sink = LiveOverlays::new(world);
                let body = screen_appearance_body(vm, &config.resources, id, &mut sink);
                recycled.append(&mut sink.recycled);
                if vm.icon_store.missed_ordinals() != missed {
                    vm.world.note_mutation(MapMutation::Visual(id));
                }
                body
            } else {
                map_body(vm, &config.resources, world, id, 0, &mut recycled)
            };
            let Some(probe) = probe else {
                continue;
            };
            let (appid, body, fresh) = world.intern_appearance(probe);
            if fresh {
                recycled.push(appid);
            }
            let members = world.acquire_members(appid, &body);
            next_contents.insert((table, reference), (id, appid, members));
        }
        for obsolete in recycled {
            self.invalidate_appid(obsolete);
        }
        let mut obj_rem = Vec::new();
        let mut obj_add = Vec::new();
        let mut mob_rem = Vec::new();
        let mut mob_add = Vec::new();
        let old_contents = std::mem::replace(&mut self.clients[idx].sent_contents, next_contents);
        let cur_contents = &self.clients[idx].sent_contents;
        for (&(table, reference), _) in &old_contents {
            if !cur_contents.contains_key(&(table, reference)) {
                match table {
                    Table::Obj => obj_rem.push(reference),
                    Table::Mob => mob_rem.push(reference),
                }
            }
        }
        for (&(table, reference), &(_, appid, _)) in cur_contents {
            if old_contents.get(&(table, reference)).map(|&(_, old_id, _)| old_id) != Some(appid) {
                match table {
                    Table::Obj => obj_add.push((reference, appid)),
                    Table::Mob => mob_add.push((reference, appid)),
                }
            }
        }
        if let Some(world) = self.world.as_mut() {
            for (_, (_, appid, members)) in old_contents {
                world.release_appearance(appid);
                for child in members {
                    world.release_after_publication(child);
                }
            }
        }
        if obj_rem.is_empty() && obj_add.is_empty() && mob_rem.is_empty() && mob_add.is_empty() {
            return;
        }
        let body = contents_delta(&obj_rem, &obj_add, &mob_rem, &mob_add);
        let Some(world) = self.world.as_ref() else { return };
        let c = &mut self.clients[idx];
        if c.plan.is_some() {
            let looks = world.appearances.clone();
            let appids: Vec<u32> = obj_add.iter().chain(&mob_add).map(|&(_, id)| id).collect();
            c.publish(move |link| {
                for id in appids {
                    link.ensure_look(&looks, id);
                }
                link.send(S2C_CONTENTS, &body);
            });
        } else {
            for &(_, id) in obj_add.iter().chain(&mob_add) {
                c.ensure_appid(world, id);
            }
            c.send(S2C_CONTENTS, &body);
        }
    }

    /// The VM clients whose connections have had the world burst and so can
    /// take stat frames (DD's logged-in link state).
    pub fn stat_ready_clients(&self) -> Vec<u32> {
        self.clients.iter().filter(|c| c.sent_refresh).filter_map(|c| c.vm_client).collect()
    }

    /// `input()`/`alert()` answers decoded since the previous poll.
    pub fn take_prompt_replies(&mut self) -> Vec<PromptReply> {
        self.file_requests.retain(|_, &mut (_, id, last)| {
            if last.elapsed() < Duration::from_secs(60) { return true; }
            self.prompt_replies.push(PromptReply { id, answer: PromptAnswer::Null });
            false
        });
        std::mem::take(&mut self.prompt_replies)
    }

    /// Completed logins since the previous poll, for the VM to start.
    pub fn take_logins(&mut self) -> Vec<ClientLogin> {
        std::mem::take(&mut self.logins)
    }

    /// Admitted non-door logins whose client finished resource preload
    /// (`C2S_PRODUCED`) and received the pre-`/client/New` world header + skin.
    pub fn take_ready_logins(&mut self) -> Vec<ClientLogin> {
        std::mem::take(&mut self.ready_logins)
    }

    /// Park an admitted non-door login until `C2S_PRODUCED` arrives when the
    /// server has resources to negotiate. Returns `true` if parked, `false` if
    /// `/client/New` should run immediately (empty manifest or already preloaded).
    pub fn defer_login_until_preload(&mut self, login: ClientLogin) -> bool {
        let Some(idx) = self.clients.iter().position(|c| c.conn_id == login.connection) else {
            return false;
        };
        if self.clients[idx].res_sent > 0 && !self.clients[idx].preload_done {
            self.clients[idx].admitted_login = Some(login);
            return true;
        }
        false
    }

    /// Send stock DreamDaemon's pre-`/client/New` world header (timing, tile
    /// size, default bounds, client script, skin text, world info) if it has
    /// not gone out yet on this link.
    pub fn ensure_world_header(&mut self, connection: u64) {
        if let Some(idx) = self.clients.iter().position(|c| c.conn_id == connection) {
            self.send_world_header(idx);
        }
    }

    /// Emit `0x0071` (`S2C_SELFREF`) when built-in `/client/New` `..()` binds
    /// the client's mob, right before `mob/Login()` runs.
    pub fn emit_login_selfref(&mut self, client: u32, mob: u32) {
        let Some(idx) = self.clients.iter().position(|c| {
            c.vm_client == Some(client)
                && c.phase == Phase::Active
                && c.header_sent
                && !c.sent_refresh
        }) else {
            return;
        };
        self.bind_self_mob(idx, mob);
        let c = &mut self.clients[idx];
        if !c.selfref_sent {
            let me = c.self_rec;
            c.send(S2C_SELFREF, &WireWorld::self_ref_body(me.reference));
            c.selfref_sent = true;
        }
    }

    /// Emit initial `0x0009` (`S2C_REFBIND`) and `0x0038` (`S2C_CLIENTBIND`)
    /// when built-in `/client/New` `..()` finishes `mob/Login()`, right before
    /// post-`..()` code runs.
    pub fn emit_login_bind(&mut self, vm: &Vm<'_>, client: u32, fallback_mob: u32) {
        let Some(idx) = self.clients.iter().position(|c| {
            c.vm_client == Some(client)
                && c.phase == Phase::Active
                && c.header_sent
                && !c.sent_refresh
                && !c.identity_bound_sent
        }) else {
            return;
        };
        let mob = vm.field_by_name(Val::object(client), "mob")
            .filter(|v| v.tag == 0x29)
            .map_or(fallback_mob, |v| v.data);
        self.bind_self_mob(idx, mob);
        if !self.clients[idx].selfref_sent {
            let me = self.clients[idx].self_rec;
            self.clients[idx].send(S2C_SELFREF, &WireWorld::self_ref_body(me.reference));
            self.clients[idx].selfref_sent = true;
        }
        let config = Arc::clone(&self.config);
        let dir = vm.field_by_name(Val::object(mob), "dir")
            .map_or(super::wire::DIR_SOUTH, |v| v.as_f32() as u8);
        let interned = self.own_mob_body(vm, &config.resources, mob, 0, dir, false)
            .and_then(|probe| self.intern_identity_body(idx, probe));
        if let Some((appid, body)) = interned {
            if let Some(world) = self.world.as_mut() {
                self.clients[idx].retain_identity_members(world, appid, &body);
            }
            if let Some(world) = self.world.as_ref() {
                let c = &mut self.clients[idx];
                let me = c.self_rec;
                c.send_appearance(world, &body);
                c.sent_appids.insert(appid);
                c.send(S2C_REFBIND, &WireWorld::refbind_body(me.reference, appid));
                c.identity_mob = Some(mob);
                c.identity_appid = Some(appid);
                c.identity_body = Some(body.into());
            }
        } else if let Some(world) = self.world.as_ref() {
            let c = &mut self.clients[idx];
            let me = c.self_rec;
            let appid = world.player.appid;
            let display_key = c.display_key.clone();
            if let Some(body) = world.appearance_body(appid)
                .map(|b| WireWorld::appearance_with_name(b, &display_key))
            {
                c.send_appearance(world, &body);
                c.sent_appids.insert(appid);
            }
            c.send(S2C_REFBIND, &WireWorld::refbind_body(me.reference, appid));
        }
        let verbs = super::wire::live_verb_ids(vm, Val::object(client));
        let cursor = vm.field_by_name(Val::object(client), "mouse_pointer_icon")
            .unwrap_or_else(Val::null);
        self.send_client_verb_definitions(client, &verbs);
        // `identity_bound_sent` is still false here, so `refresh_client_appearance`
        // interns and updates `desktop_appid` without double-sending `0x0038`.
        let _ = self.refresh_client_appearance(vm, client, &verbs, cursor);
        if let Some(world) = self.world.as_ref() {
            let c = &mut self.clients[idx];
            let client_appid = c.desktop_appid.unwrap_or(world.client_appid);
            c.ensure_appid(world, client_appid);
            c.send(S2C_CLIENTBIND, &WireWorld::clientbind_body(client_appid));
            c.identity_bound_sent = true;
        }
    }

    /// Bind a freshly created VM `/client` to one live connection.
    pub fn bind_vm_client(&mut self, connection: u64, object: u32) -> bool {
        let Some(idx) = self.client_index_by_conn(connection) else {
            return false;
        };
        let client = &mut self.clients[idx];
        if client.require_hub_cert && !matches!(client.phase, Phase::Active | Phase::StartingClient) {
            return false;
        }
        if let Some(old) = client.vm_client && old != object {
            self.vm_client_index.remove(&old);
        }
        client.vm_client = Some(object);
        self.vm_client_index.insert(object, idx);
        true
    }

    /// A client's own mob's `0x0026` at `appid` (`live_mob_appearance`), with its
    /// overlay and underlay members interned into the scene first. Build at id 0
    /// for callers that will intern the result and pick the appid themselves.
    pub fn own_mob_body(
        &mut self,
        vm: &Vm<'_>,
        resources: &[ResourceFile],
        mob: u32,
        appid: u32,
        dir: u8,
        moved: bool,
    ) -> Option<Vec<u8>> {
        #[cfg(test)]
        {
            self.test_identity_rebuilds += 1;
        }
        let world = self.world.as_mut()?;
        let mut sink = LiveOverlays::new(world);
        let body = super::wire::live_mob_appearance(vm, resources, mob, appid, dir, moved, &mut sink);
        for id in sink.recycled {
            self.invalidate_appid(id);
        }
        body
    }

    /// Whether this connection already holds a live own-mob identity built for
    /// the exact `(mob, dir, moved, atom_digest)` without needing a rebuild.
    pub fn identity_matches_digest(
        &self,
        connection: u64,
        mob: u32,
        dir: u8,
        moved: bool,
        digest: u64,
    ) -> bool {
        let Some(idx) = self.client_index_by_conn(connection) else {
            return false;
        };
        let c = &self.clients[idx];
        c.identity_mob == Some(mob)
            && c.identity_appid.is_some()
            && c.identity_digest == Some((mob, dir, moved, digest))
    }

    /// Cache metadata and atom digest for the identity just installed on `connection`.
    pub fn record_identity_cache(
        &mut self,
        connection: u64,
        mob: u32,
        appid: u32,
        dir: u8,
        moved: bool,
        digest: u64,
    ) {
        if let Some(idx) = self.client_index_by_conn(connection) {
            let c = &mut self.clients[idx];
            if c.identity_mob == Some(mob) && c.identity_appid == Some(appid) {
                c.identity_meta = Some((appid, dir, moved));
                c.identity_digest = Some((mob, dir, moved, digest));
            }
        }
    }

    /// The live identity this connection already holds for `mob`: its appid,
    /// the dir recorded in that body, and whether it carries `Atom_SetDir`'s
    /// `0x200` flag. The sync path must build on top of this instead of falling
    /// back to the boot appid on every tick, which would undo a movement frame.
    pub fn client_identity_for(&self, connection: u64, mob: u32) -> Option<(u32, u8, bool)> {
        let idx = self.client_index_by_conn(connection)?;
        let c = &self.clients[idx];
        if c.identity_mob != Some(mob) {
            return None;
        }
        let appid = c.identity_appid?;
        if let Some((meta_appid, dir, moved)) = c.identity_meta
            && meta_appid == appid
        {
            return Some((appid, dir, moved));
        }
        let (dir, moved) = c.identity_body.as_deref()
            .and_then(|body| AppearanceRecord::decode(body, wide_verb_ids()))
            .map_or((0, false), |record| (record.dir, record.word & 0x200 != 0));
        Some((appid, dir, moved))
    }

    /// Refresh the desktop's self/player record after `client.mob` changes.
    ///
    /// `appid` is the appearance this connection will bind with `0x0009`. Before
    /// the world burst, stage the new identity only: the burst publishes the body
    /// and binding after `0x0071` establishes the self ref. Sending them earlier
    /// would give one appid two different bodies when the burst renames it.
    pub fn set_player_identity(
        &mut self,
        connection: u64,
        mob: u32,
        appid: u32,
        body: &[u8],
    ) -> bool {
        let Some(idx) = self.client_index_by_conn(connection) else {
            return false;
        };
        self.bind_self_mob(idx, mob);
        let c = &mut self.clients[idx];
        if c.identity_mob == Some(mob)
            && c.identity_appid == Some(appid)
            && c.identity_body.as_deref() == Some(body)
        {
            return false;
        }
        c.identity_meta = None;
        c.identity_digest = None;
        if let Some(world) = &mut self.world { c.retain_identity_members(world, appid, body); }
        let c = &mut c.map;
        if c.plan.is_some() {
            c.identity_mob = Some(mob);
            c.identity_appid = Some(appid);
            c.identity_body = Some(body.into());
        }
        let body = body.to_vec();
        match self.world.as_ref() {
            Some(world) => c.publish_scene(world, move |link, world| { link.identity(Some(world), mob, appid, &body); }),
            None => c.publish(move |link| { link.identity(None, mob, appid, &body); }),
        }
        true
    }

    /// Intern `probe` (built with id 0) as this connection's next identity body.
    ///
    /// Shared by the tick refresh and the movement path: both keep the id
    /// already bound when the look is unchanged, and otherwise intern a body,
    /// release the old user count and invalidate recycled ids on every link.
    fn intern_identity_body(&mut self, idx: usize, probe: Vec<u8>) -> Option<(u32, Vec<u8>)> {
        if probe.len() < 4 {
            return None;
        }
        let previous = self.clients.get(idx)?.identity_appid;
        let previous_body = self.clients.get(idx)?.identity_body.clone();
        // DD's appearance tree interns by body, not by mob or direction.
        let unchanged = previous.filter(|_| {
            previous_body.as_deref().is_some_and(|body| body.len() >= 4 && body[4..] == probe[4..])
        });
        let (appid, body, recycled) = if let Some(old) = unchanged {
            let mut body = probe;
            body[..4].copy_from_slice(&old.to_le_bytes());
            (old, body, false)
        } else {
            self.world.as_mut()?.intern_appearance(probe)
        };
        let released = previous.filter(|old| *old != appid);
        if let Some(old) = released {
            if let Some(world) = self.world.as_mut() {
                world.release_appearance(old);
            }
            // Other links may still hold this id legitimately. Only the link
            // changing identity must forget it; a recycled id is handled below.
            if let Some(c) = self.clients.get_mut(idx) {
                c.forget_appid(old);
            }
        }
        if recycled {
            // The id may still carry its former body on other links.
            self.invalidate_appid(appid);
        }
        Some((appid, body))
    }

    /// Intern a live own-mob appearance and publish it as this client's identity.
    ///
    /// The boot snapshot's player appid is a permanent id whose body is already
    /// in every client's appearance tree. A live `client.mob` whose overlays,
    /// icon or name differ is a different appearance: DD interns a new id rather
    /// than rewriting the boot id, because a link sends each appid only once and
    /// DreamSeeker keeps the body it first bound to. Reusing the boot id left
    /// clothes and hair hidden until a direction change happened to intern a
    /// fresh look.
    pub fn set_live_player_identity(
        &mut self,
        connection: u64,
        mob: u32,
        body: Vec<u8>,
    ) -> Option<u32> {
        let idx = self.client_index_by_conn(connection)?;
        let (appid, body) = self.intern_identity_body(idx, body)?;
        self.set_player_identity(connection, mob, appid, &body);
        Some(appid)
    }

    /// The mob-table record a connection uses for its own mob. The boot
    /// preview mob keeps ref 0; any other mob gets its own ref, so two
    /// clients never share a self record.
    fn self_rec_for(world: &mut WireWorld, mob: u32) -> SelfRec {
        if mob != 0 && mob == world.player.object_id {
            return world.preview_self();
        }
        let (reference, key) = world.refs.ensure(Table::Mob, mob);
        SelfRec { reference, key }
    }

    /// Make `mob` this connection's own mob. After the world burst a change
    /// re-announces the self ref (`0x0071`) and retracts the old self record;
    /// the next object sync shows the old mob again as an ordinary mob if it is
    /// still in view.
    fn bind_self_mob(&mut self, idx: usize, mob: u32) {
        let Some(world) = self.world.as_mut() else { return };
        let c = &mut self.clients[idx];
        if c.self_mob == Some(mob) {
            return;
        }
        if let Some(old_mob) = c.self_mob
            && let Some(count) = self.self_mob_index.get_mut(&old_mob)
        {
            if *count <= 1 {
                self.self_mob_index.remove(&old_mob);
            } else {
                *count -= 1;
            }
        }
        *self.self_mob_index.entry(mob).or_insert(0) += 1;
        c.pending_vis_checked_epoch = 0;
        let me = Self::self_rec_for(world, mob);
        if c.plan.is_some() { c.self_mob = Some(mob); c.self_rec = me; c.unhold(mob); }
        c.publish(move |link| link.bind_self(mob, me));
    }

    fn reserve_hud_appids(&mut self, hud: &WireHud) {
        let ids: Vec<u32> = hud.appearances.iter()
            .map(|(id, _)| *id)
            .chain(hud.placements.iter().map(|p| p.appid))
            .collect();
        // The HUD builder took a contiguous run from the allocator's unused
        // range; claim it so map and client appearances continue after it.
        if let Some(world) = self.world.as_mut() {
            world.reserve_appids(ids);
        }
    }

    /// Regenerate one connection's `client.screen` snapshot from the VM and
    /// install it (before the burst) or send only what changed (after).
    pub fn refresh_client_hud(
        &mut self,
        vm: &Vm<'_>,
        resources: &[ResourceFile],
        connection: u64,
        client_id: u32,
    ) -> bool {
        self.refresh_hud_with_fingerprint(vm, resources, connection, client_id, None, &HashMap::new())
    }

    fn hud_unchanged_objects(client: &Client, obj_digests: &[(u32, u64)]) -> HashSet<u32> {
        let mut unchanged = HashSet::new();
        let Some(prev) = client.hud.as_deref() else { return unchanged };
        if client.hud_object_digests.is_empty() || client.hud_fingerprint.is_none() {
            return unchanged;
        }
        for &(id, digest) in obj_digests {
            if client.hud_object_digests.get(&id) == Some(&digest)
                && let Some(old_p) = client.hud_by_object.get(&id)
                && (prev.appearances.binary_search_by_key(&old_p.appid, |(a, _)| *a).is_ok()
                    || prev.appearances.iter().any(|(a, _)| *a == old_p.appid))
            {
                unchanged.insert(id);
            }
        }
        unchanged
    }

    pub(crate) fn refresh_client_huds(&mut self, vm: &Vm<'_>, resources: &[ResourceFile]) {
        self.declare_vm_resources(vm);
        let clients: Vec<(u64, u32, Option<u64>)> = self.clients.iter()
            .filter(|c| c.phase == Phase::Active)
            .filter_map(|c| c.vm_client.map(|id| (c.conn_id, id, c.hud.is_some().then_some(c.hud_fingerprint).flatten())))
            .collect();
        // Each digest reads only the frozen VM, including for a between-tick
        // input flush. Wire plans are needed for publication, not for reading.
        // HUD traces time each individual digest and retain that measurement.
        let parallel = clients.len() > 1 && !self.capture_serial && self.world.is_some()
            && !crate::net::trace("hud");
        let fingerprints = parallel.then(|| super::wire::hud_fingerprints_with_objects(vm, &clients, &self.link_workers))
            .unwrap_or_default();
        // Collect only the individual screen objects whose digest changed (or are
        // new) across dirty clients, instead of preparing all ~100 objects per client.
        let mut dirty_objects = HashSet::new();
        if parallel {
            let active = self.clients.iter().filter(|c| c.phase == Phase::Active && c.vm_client.is_some());
            for (c, fp) in active.zip(&fingerprints) {
                if let Some(super::wire::HudFingerprintResult::Changed(_, obj_digests)) = fp {
                    let unchanged = Self::hud_unchanged_objects(c, obj_digests);
                    for &(id, _) in obj_digests {
                        if !unchanged.contains(&id) {
                            dirty_objects.insert(id);
                        }
                    }
                }
            }
        }
        let fields = super::wire::prepare_hud_fields_for_objects(vm, dirty_objects, &self.link_workers);
        let mut fingerprints = fingerprints.into_iter();
        for (conn, client, _) in clients {
            self.refresh_hud_with_fingerprint(vm, resources, conn, client, fingerprints.next().flatten(), &fields);
        }
    }

    fn refresh_hud_with_fingerprint(
        &mut self,
        vm: &Vm<'_>,
        resources: &[ResourceFile],
        connection: u64,
        client_id: u32,
        prepared: Option<super::wire::HudFingerprintResult>,
        fields: &HashMap<u32, super::wire::PreparedAppearanceFields>,
    ) -> bool {
        let Some(idx) = self.client_index_by_conn(connection) else {
            return false;
        };
        let Some(world) = self.world.as_mut() else { return false };
        // Rebuilding walks every screen atom and its overlays; skip it while
        // nothing the snapshot is built from changed.
        let timing = crate::net::trace("hud").then(Instant::now);
        let prev_fp = self.clients[idx].hud.is_some().then_some(self.clients[idx].hud_fingerprint).flatten();
        let fp_result = prepared.or_else(|| super::wire::hud_fingerprint_with_objects(vm, client_id, prev_fp));
        let fingerprinted = timing.map(|t| t.elapsed());
        let fingerprint = fp_result.as_ref().map(super::wire::HudFingerprintResult::screen);
        if self.clients[idx].hud.is_some() && fingerprint.is_some()
            && self.clients[idx].hud_fingerprint == fingerprint
        {
            if let Some(spent) = fingerprinted {
                hud_timing(spent, None);
            }
            return true;
        }
        let obj_digests = match fp_result {
            Some(super::wire::HudFingerprintResult::Changed(_, objs)) => Some(objs),
            _ => None,
        };
        let unchanged = obj_digests.as_deref()
            .map(|objs| Self::hud_unchanged_objects(&self.clients[idx], objs))
            .unwrap_or_default();
        let previous = self.clients[idx].hud.as_deref();
        let missed = vm.icon_store.missed_ordinals();
        let built = Instant::now();
        let mut rebuilt = 0usize;
        let (hud, recycled) = world.hud_from_vm_incremental(
            vm, resources, client_id, previous, fields, &unchanged, &mut rebuilt,
        );
        #[cfg(test)]
        {
            self.test_hud_objects_rebuilt += rebuilt;
        }
        let membership_changed = previous.is_none_or(|prev| {
            prev.placements.len() != hud.placements.len()
                || prev.placements.iter().zip(&hud.placements).any(|(a, b)| {
                    a.object_id != b.object_id || a.kind != b.kind || a.ref_id != b.ref_id
                })
        });
        if membership_changed {
            self.clients[idx].publish(|link| link.vis_full = true);
        }
        if let Some(spent) = fingerprinted {
            hud_timing(spent, Some(built.elapsed()));
        }
        hud_detail_trace(vm, connection, client_id, &hud);
        let complete = vm.icon_store.missed_ordinals() == missed;
        self.clients[idx].hud_fingerprint = fingerprint.filter(|_| complete);
        let fingerprint = self.clients[idx].hud_fingerprint;
        if self.clients[idx].plan.is_some() { self.clients[idx].publish(move |link| link.hud_fingerprint = fingerprint); }
        for id in recycled {
            self.invalidate_appid(id);
        }
        let ok = if self.clients[idx].hud.is_none() {
            self.set_client_hud(connection, hud)
        } else {
            self.update_client_hud(connection, hud)
        };
        if let Some(idx) = self.client_index_by_conn(connection) {
            if complete && let Some(objs) = obj_digests {
                let map = &mut self.clients[idx].hud_object_digests;
                map.clear();
                map.reserve(objs.len());
                for (id, digest) in objs {
                    map.insert(id, digest);
                }
            } else {
                self.clients[idx].hud_object_digests.clear();
            }
        }
        ok
    }

    /// Replay the VM's `client.images` changes since the last call as
    /// `0x0033`/`0x0034`/`0x0035` frames, in the order dd.exe sends them
    /// (`src/net/images.rs`). A connection that just became ready gets every
    /// image already in its list.
    pub fn refresh_client_images(&mut self, vm: &Vm<'_>, resources: &[ResourceFile]) {
        self.declare_vm_resources(vm);
        self.refresh_client_images_events(vm, resources, vm.take_plain_image_events());
    }

    /// One image can have several historical looks in the same tick and several
    /// links can name one snapshot. Borrow only the immutable pointee, so the
    /// VM keeps ownership of its Rc and every live icon/overlay side effect.
    fn prepare_recorded_looks<'a>(
        &self, vm: &Vm<'_>,
        requests: impl Iterator<Item = (u32, &'a crate::runtime::Fields)>,
    ) -> HashMap<(u32, usize), super::wire::PreparedAppearanceFields> {
        let mut results = HashMap::new();
        if self.capture_serial { return results; }
        let mut seen = HashSet::new();
        let batch: Vec<_> = requests.filter(|(id, fields)| {
            seen.insert((*id, std::ptr::from_ref(*fields) as usize))
        }).collect();
        // A couple of endpoints take less work than handing off a worker loan.
        if batch.len() < 4 { return results; }
        let plan = super::wire::AppearanceFieldPlan::new(vm);
        let slots: Vec<_> = batch.iter().map(|_| std::sync::OnceLock::new()).collect();
        let jobs = &vm.engine.jobs;
        jobs.with_frozen_world(vm.world.shared(), |world, _| {
            jobs.run_link_jobs(&self.link_workers, batch.len(), |i| {
                let (id, fields) = batch[i];
                if let Some(look) = plan.prepare(world, id, Some(fields)) {
                    assert!(slots[i].set(look).is_ok());
                }
            });
        });
        for ((id, fields), slot) in batch.into_iter().zip(slots) {
            if let Some(look) = slot.into_inner() {
                results.insert((id, std::ptr::from_ref(fields) as usize), look);
            }
        }
        results
    }

    fn refresh_client_images_events(
        &mut self,
        vm: &Vm<'_>,
        resources: &[ResourceFile],
        vm_events: Vec<crate::runtime::ImageEvent>,
    ) {
        use super::images::{client_image_objects, replay, Event, Held, Out, Record};
        let ready: Vec<(usize, u64, u32)> = self.clients.iter().enumerate()
            .filter(|(_, c)| c.phase == Phase::Active && (c.sent_refresh || c.selfref_sent))
            .filter_map(|(i, c)| c.vm_client.map(|id| (i, c.conn_id, id)))
            .collect();
        let live: HashSet<u64> = ready.iter().map(|&(_, conn, _)| conn).collect();
        let client_index: HashMap<u64, usize> = ready.iter()
            .map(|&(idx, conn, _)| (conn, idx)).collect();
        let stale: Vec<_> = self.images.held.keys().filter(|&conn| !live.contains(conn)).copied().collect();
        let purged = !stale.is_empty();
        for conn in stale {
            self.images.forget_connection(conn);
        }
        let fresh: Vec<(u64, u32)> = ready.iter()
            .filter(|(_, conn, _)| !self.images.held.contains_key(conn))
            .map(|&(_, conn, client)| (conn, client))
            .collect();
        if (vm_events.is_empty() && fresh.is_empty() && !purged) || (ready.is_empty() && !purged) {
            return;
        }
        let conn_of: HashMap<u32, u64> = ready.iter().map(|&(_, conn, client)| (client, conn)).collect();
        let mut events: Vec<Event> = Vec::new();
        let mut add_clocks = HashMap::new();
        for &(conn, _) in &fresh {
            self.images.held.insert(conn, Held::default());
        }
        let mut touched: HashSet<u64> = HashSet::new();
        for event in vm_events {
            use crate::runtime::ImageEvent;
            let mapped = match event {
                ImageEvent::Add { client, image, fields, filters, order, send_time } => conn_of.get(&client)
                    .map(|&conn| {
                        add_clocks.insert(order, send_time);
                        Event::Add { conn, object: image, fields, filters, order }
                    }),
                ImageEvent::Remove { client, image, order } => conn_of.get(&client)
                    .map(|&conn| Event::Remove { conn, object: image, order }),
                ImageEvent::Update { image, fields, filters, order, .. } => {
                    Some(Event::Update { object: image, fields, filters, order })
                }
            };
            match mapped {
                Some(event) => {
                    if let Event::Add { conn, .. } | Event::Remove { conn, .. } = &event {
                        touched.insert(*conn);
                    }
                    events.push(event);
                }
                None => {}
            }
        }
        // Membership changes already in this batch keep their actual order, including
        // an add in Login followed by more animate() calls. Fill only missing images
        // accumulated before the connection was ready. replay ignores duplicate adds.
        for &(conn, client) in &fresh {
            let times = vm.take_initial_image_times(client);
            for object in client_image_objects(vm, client) {
                let order = vm.world.next_vm_order();
                if let Some(&time) = times.get(&object) {
                    add_clocks.insert(order, time);
                }
                events.push(Event::add(vm, conn, object, order));
            }
        }
        let order: Vec<u64> = ready.iter().map(|&(_, conn, _)| conn).collect();
        let prepared = self.prepare_recorded_looks(vm, events.iter().filter_map(|e| match e {
            Event::Add { object, fields, .. } | Event::Update { object, fields, .. } => Some((*object, fields.as_ref())),
            Event::Remove { .. } => None,
        }));
        let clients = &mut self.clients;
        let Some(world) = self.world.as_mut() else { return };
        let mut recycled = Vec::new();
        let mut held = std::mem::take(&mut self.images.held);
        let mut records: HashMap<(u32, usize, usize), Option<super::images::WireImage>> = HashMap::new();
        let cache = &mut self.images;
        let frames = replay(&mut held, &order, &events, |object, look| {
            let (fields, filters) = match look {
                Record::Add(fields, filters) | Record::Update(fields, filters) => (fields, filters),
            };
            let prep_key = (object, std::rc::Rc::as_ptr(fields) as usize);
            let key = (object, prep_key.1, filters.map_or(0, |f| std::rc::Rc::as_ptr(f) as usize));
            records.entry(key)
                .or_insert_with(|| cache.record_snapshot(
                    vm, resources, world, object, fields, filters.map(|f| f.as_ref()),
                    prepared.get(&prep_key), &mut recycled,
                ))
                .clone()
        });
        // Stock DD publishes an image's `vis_contents` children after the image
        // frame, not before it: the `0x0033`/`0x0035` names the refs, then the
        // image rescan marks the shared obj/mob caches whose records arrive
        // next. Retractions from removed images ride with their `0x0034`; the
        // state-based pass after the flush still catches a `0x0035` dropping a
        // child without deleting its image.
        let desired = desired_image_children(vm, world, &held);
        let mut retracted_links = HashSet::new();
        let pending_frames: Vec<_> = frames.into_iter().map(|(order, conn, frame)| {
            if let Out::Create { image, .. } = &frame {
                vm.watch_wire_image(image.object);
            }
            let children = match &frame {
                Out::Create { image, .. } | Out::Modify(image) => {
                    let records = image_child_entries(vm, world, std::slice::from_ref(image));
                    image_vis_records(vm, resources, world, &mut self.image_child_looks, &records, &mut recycled)
                }
                Out::Delete(_) => Vec::new(),
            };
            let removed: &[WireImage] = match &frame {
                Out::Create { flush, .. } | Out::Delete(flush) => flush,
                Out::Modify(_) => &[],
            };
            // The first deletion on this link considers every published image child.
            // Resolve it against the authoritative link at this point in its stream,
            // then consume those generation keys when its ordered frame is emitted.
            let retracted = if !removed.is_empty() && retracted_links.insert(conn) {
                client_index.get(&conn).map(|&idx| {
                    let slot = Arc::new(std::sync::OnceLock::new());
                    let result = Arc::clone(&slot);
                    let wanted = desired.get(&conn).cloned();
                    clients[idx].publish_scene(world, move |link, scene| {
                        let rows = image_retractions_for_removed(scene, link, wanted.as_ref());
                        result.set(rows).expect("image publication prepared once");
                    });
                    slot
                })
            } else {
                None
            };
            PendingImageFrame { order, added_at: add_clocks.get(&order).copied(), conn, frame, children, retracted }
        }).collect();
        self.images.held = held;
        for &(_, conn, client) in &ready {
            if touched.contains(&conn) {
                self.images.check_in_step(conn, &client_image_objects(vm, client));
            }
        }
        for appid in recycled {
            self.invalidate_appid(appid);
        }
        // Hold the frames until the animation flush reaches their VM order. The
        // held state above is already updated, so a later animate() call can name
        // the right image id and appid even though the client has not seen it yet.
        self.pending_image_frames.extend(pending_frames);
    }

    /// The stable VM order preserves link order among frames from a single write.
    fn ordered_image_frames(&mut self) -> std::vec::IntoIter<PendingImageFrame> {
        let mut pending = std::mem::take(&mut self.pending_image_frames);
        pending.sort_by_key(|frame| frame.order);
        pending.into_iter()
    }

    fn flush_image_frames(&mut self, send_time: f64) {
        for frame in self.ordered_image_frames() {
            self.send_image_frame(frame, send_time);
        }
    }

    /// Retract the atom records an image removal took out of view. DD's map
    /// rescan names them in the bare `new` array, obj table before mob table.
    fn send_image_retractions(client: &mut MapLink, retracted: &[ImageRetraction]) {
        for table in [Table::Obj, Table::Mob] {
            let records: Vec<(u32, u16)> = retracted.iter()
                .filter(|r| r.table == table)
                .map(|r| (r.reference, r.key))
                .collect();
            if !records.is_empty() {
                client.send_frames(WireWorld::delete_frames(table, &records));
            }
        }
        // Keep rustyond's view in step with the retraction so a later re-add
        // publishes the child record again instead of treating it as unchanged.
        for r in retracted {
            if client.held.get(&(r.table, r.reference)).is_some_and(|h| h.key == r.key) {
                client.unhold(r.object);
            }
        }
    }

    /// Retract image-only child records no image names after this pass, then
    /// forget their provenance. DD does this in its map-table writer after the
    /// image frames; doing it here also catches a `0x0035` that drops a child
    /// without deleting the image, and a hide/show in the same batch.
    fn reconcile_image_children(
        &mut self,
        desired: &HashMap<u64, HashMap<u32, (Table, u32)>>,
    ) {
        let Some(world) = self.world.as_ref() else { return };
        if self.clients.iter().all(|c| c.plan.is_none()) {
            for link in &mut self.clients {
                let wanted = desired.get(&link.conn_id);
                link.reconcile_children(world, wanted);
            }
            return;
        }
        let desired = desired.clone();
        self.map_journal.publish_version(&mut self.clients, world, WireWorld::send_snapshot, move |link, scene| {
            link.reconcile_children(scene, desired.get(&link.conn_id));
        });
    }

    fn send_image_frame(&mut self, pending: PendingImageFrame, send_time: f64) {
        let Some(idx) = self.client_index_by_conn(pending.conn) else { return };
        let Some(world) = self.world.as_ref() else { return };
        let client = &mut self.clients[idx];
        let send_time = pending.added_at.unwrap_or(send_time);
        let replay = if let super::images::Out::Create { image, .. } = &pending.frame {
            let steps = self.animations.before_create(image.object, pending.order);
            (!steps.is_empty()).then(|| (image.object, image.image_id, image.appid, AnimFrame {
                call_id: pending.order, continued: false, steps,
            }))
        } else { None };
        client.publish_looks(&world.appearances, move |link, looks| {
            if link.capture.is_some() {
                link.record("image-input", &serde_json::json!({
                    "order": pending.order, "frame": format!("{:?}", pending.frame),
                    "children": format!("{:?}", pending.children),
                }));
            }
            if let Some((object, id, appid, frame)) = replay {
                // The create's current look precedes any other endpoints of its chain.
                link.ensure_look(looks, appid);
                link.animation(looks, object, &frame, send_time, Some((0x0d, id, 0)));
            }
            link.image_frame(looks, pending);
        });
    }

    /// Record pending `client.images` changes and animation steps, then send
    /// their frames in the VM's order. A prompt answer can resume TG's runechat
    /// callback here: its old-message fades must go out before its new image
    /// create, even though those frames come from different queues.
    pub fn flush_images_then_animations(&mut self, vm: &Vm<'_>) {
        self.flush_images_and_selected_animations(vm, false);
    }

    /// Flush plain `client.images` additions recorded during `mob/Login()`
    /// right before `0x0009`/`0x0038` (`Outbound::ClientBind`), matching
    /// stock's login order and avoiding a trailing empty `0x0008`/`0x0007`
    /// map-table refresh after `send_world_burst`.
    pub fn flush_login_images(&mut self, vm: &Vm<'_>) {
        let config = Arc::clone(&self.config);
        let plain = vm.take_plain_image_events();
        let dirty = self.image_dirty_connections(&plain, &[]);
        self.refresh_client_images_events(vm, &config.resources, plain);
        self.flush_image_frames(vm.world.time.get());
        if let Some(world) = self.world.as_mut() {
            self.images.finish_publication(
                world,
                vm.take_deleted_wire_images(),
                |object| vm.released_wire_image(object),
            );
        }
        if self.images.held.values().any(|h| h.has_children())
            || !self.image_child_looks.current.is_empty()
            || self.clients.iter().any(|c| !c.image_children.is_empty())
        {
            let desired = self.world.as_ref()
                .map(|world| desired_image_children(vm, world, &self.images.held))
                .unwrap_or_default();
            self.reconcile_image_children(&desired);
            self.flush_image_child_deltas();
            if let Some(world) = &mut self.world {
                self.image_child_looks.finish(world, &desired);
            }
        } else {
            self.flush_image_child_deltas();
        }
        self.send_map_table_refresh(dirty);
    }

    pub fn flush_between_tick_image_animations(&mut self, vm: &Vm<'_>) {
        if vm.has_dirty_image_animations() {
            let _send = crate::serve_samples::SendTimer::start(false);
            self.declare_vm_resources(vm);
            self.flush_images_and_selected_animations(vm, true);
            self.finish_overlay_publication();
        }
    }

    fn flush_images_and_selected_animations(&mut self, vm: &Vm<'_>, images_only: bool) {
        let _pressure = crate::serve_samples::Phase::Images.enter();
        let _wire = crate::serve_samples::WireStage::Images.time();
        let config = Arc::clone(&self.config);
        let plain = vm.take_plain_image_events();
        let animate_images = vm.take_animate_image_events();
        let mut dirty = self.image_dirty_connections(&plain, &animate_images);
        let refresh_span = crate::slow_tick::span("images_refresh");
        self.refresh_client_images_events(vm, &config.resources, plain);
        drop(refresh_span);
        // The HUD pass has already turned most of the tick's changes into frames.
        dirty.extend(self.pending_image_frames.iter().map(|frame| frame.conn));
        let update_span = crate::slow_tick::span("images_animate_updates");
        let update_frames = self.record_animate_image_updates(vm, &config.resources, animate_images);
        drop(update_span);
        let animations = if images_only { vm.take_image_animations() } else { vm.take_animations() };
        let animation_phase = crate::serve_samples::Phase::Animations.enter();
        let animation_timer = crate::serve_samples::WireStage::Animations.time();
        self.send_animations(vm, animations, &update_frames);
        drop(animation_timer);
        drop(animation_phase);
        let frames_span = crate::slow_tick::span("image_frames");
        self.flush_image_frames(vm.world.time.get());
        drop(frames_span);
        let children_span = crate::slow_tick::span("image_publication_children");
        if let Some(world) = self.world.as_mut() {
            self.images.finish_publication(world, vm.take_deleted_wire_images(), |object| vm.released_wire_image(object));
        }
        if self.images.held.values().any(|h| h.has_children())
            || !self.image_child_looks.current.is_empty()
            || self.clients.iter().any(|c| !c.image_children.is_empty())
        {
            let desired = self.world.as_ref()
                .map(|world| desired_image_children(vm, world, &self.images.held))
                .unwrap_or_default();
            self.reconcile_image_children(&desired);
            // Image frames have now named their children, so a stale overlay that
            // was republished earlier in this pass can finally carry its new look.
            self.flush_image_child_deltas();
            if let Some(world) = &mut self.world { self.image_child_looks.finish(world, &desired); }
        } else {
            self.flush_image_child_deltas();
        }
        drop(children_span);
        self.send_map_table_refresh(dirty);
    }

    /// The links whose `client.images` appearances changed in this pass. DD's
    /// image and animation writers mark the link's map tables dirty, so its next
    /// map pass emits the empty obj/mob pair even when no record moved
    /// (byond-re 10218870, 101d6d30, 101e3f60).
    fn image_dirty_connections(
        &self,
        plain: &[crate::runtime::ImageEvent],
        animate: &[crate::runtime::ImageEvent],
    ) -> HashSet<u64> {
        use crate::runtime::ImageEvent;
        let mut dirty = HashSet::new();
        if plain.is_empty() && animate.is_empty() {
            return dirty;
        }
        let conn_of: HashMap<u32, u64> = self.clients.iter()
            .filter_map(|c| c.vm_client.map(|client| (client, c.conn_id)))
            .collect();
        let mut updated = HashSet::new();
        for event in plain.iter().chain(animate.iter()) {
            match event {
                ImageEvent::Add { client, .. } | ImageEvent::Remove { client, .. } => {
                    if let Some(conn) = conn_of.get(client) {
                        dirty.insert(*conn);
                    }
                }
                ImageEvent::Update { image, .. } => {
                    updated.insert(*image);
                }
            }
        }
        if !updated.is_empty() {
            for (&conn, held) in &self.images.held {
                if updated.iter().any(|id| held.targets().contains_key(id)) {
                    dirty.insert(conn);
                }
            }
        }
        dirty
    }

    /// Send DD's empty obj/mob table refresh to the links named by an image or
    /// animation change. It follows the `0x0033`/`0x0035` and `0x00f0` frames,
    /// exactly as DD's end-of-tick map pass follows its immediate animate send.
    fn send_map_table_refresh(&mut self, conns: HashSet<u64>) {
        for conn in conns {
            let Some(idx) = self.client_index_by_conn(conn) else { continue };
            let client = &mut self.clients[idx];
            if client.phase != Phase::Active || !client.sent_refresh {
                continue;
            }
            client.send(S2C_INVIEW, &EMPTY_TABLE_BODY);
            client.send(S2C_WORLDSTATE, &EMPTY_TABLE_BODY);
        }
    }

    /// Intern the looks published by animate()'s image writes and group them by
    /// the call id that made them. Each client holding the image is told its new
    /// appid here; the frame itself is sent by the animation flush at that call.
    fn record_animate_image_updates(
        &mut self,
        vm: &Vm<'_>,
        resources: &[ResourceFile],
        events: Vec<crate::runtime::ImageEvent>,
    ) -> HashMap<u64, Vec<(u64, super::images::WireImage)>> {
        use crate::runtime::ImageEvent;
        let mut frames = HashMap::new();
        if events.is_empty() || self.images.held.is_empty() {
            return frames;
        }
        let prepared = self.prepare_recorded_looks(vm, events.iter().filter_map(|event| match event {
            ImageEvent::Update { image, fields, .. } => Some((*image, fields.as_ref())),
            _ => None,
        }));
        let Some(world) = self.world.as_mut() else { return frames };
        // Which links hold each updated image, and where, in the order the links are
        // walked. One pass over the held lists instead of a scan per event and link:
        // a landing picture writes ~30k image looks to ~1k images held by 8 links.
        // Replacing a held image in place moves nothing, so the positions stay valid.
        let updated: HashSet<u32> = events.iter().filter_map(|event| match event {
            ImageEvent::Update { image, .. } => Some(*image),
            _ => None,
        }).collect();
        let mut holders: HashMap<u32, Vec<(u64, Option<usize>)>> = HashMap::new();
        if !updated.is_empty() {
            for (&conn, held) in &self.images.held {
                for (at, held_image) in held.images.iter().enumerate() {
                    let object = held_image.object;
                    if !updated.contains(&object) || !held.targets().contains_key(&object) { continue; }
                    let links = holders.entry(object).or_default();
                    // position() found the first entry for an object.
                    if links.last().is_none_or(|&(last, _)| last != conn) {
                        links.push((conn, Some(at)));
                    }
                }
                for object in held.removed_objects().filter(|id| updated.contains(id)) {
                    holders.entry(object).or_default().push((conn, None));
                }
            }
        }
        let mut recycled = Vec::new();
        for event in events {
            let ImageEvent::Update { image, fields, filters, call_id, .. } = event else { continue };
            let Some(record) = self.images.record_snapshot(
                vm, resources, world, image, &fields, filters.as_deref(),
                prepared.get(&(image, std::rc::Rc::as_ptr(&fields) as usize)), &mut recycled,
            ) else { continue };
            let Some(links) = holders.get(&image) else { continue };
            for &(conn, at) in links {
                let Some(held) = self.images.held.get_mut(&conn) else { continue };
                if !held.was_visible_at(image, call_id) { continue; }
                if let Some(at) = at && call_id >= held.last_plain_write(image) {
                    held.replace(at, record.clone());
                }
                frames.entry(call_id).or_insert_with(Vec::new).push((conn, record.clone()));
            }
        }
        for appid in recycled {
            self.invalidate_appid(appid);
        }
        frames
    }

    /// Install a fresh generated `client.screen` snapshot for one connection.
    /// Call this before releasing the world burst.
    pub fn set_client_hud(&mut self, connection: u64, hud: WireHud) -> bool {
        self.reserve_hud_appids(&hud);
        let Some(idx) = self.client_index_by_conn(connection) else {
            return false;
        };
        let client = &mut self.clients[idx];
        client.pending_vis_checked_epoch = 0;
        client.hud_object_digests.clear();
        if let Some(world) = &mut self.world { client.retain_hud_members(world, &hud, true); }
        if client.plan.is_some() { client.set_hud(Arc::new(hud.clone())); }
        client.publish(move |link| {
            link.anim_pending.extend(hud.placements.iter().map(|p| p.object_id));
            link.set_hud(Arc::new(hud));
            link.vis_full = true;
        });
        true
    }

    /// Resolve the table refs one input command names, against what this
    /// connection holds or what an atom-table poll just re-bound. Unknown refs
    /// are simply absent from the map.
    fn client_ref_map(&self, idx: usize, wanted: &[(u8, u32)]) -> WireRefMap {
        let mut map = WireRefMap::new();
        let Some(c) = self.clients.get(idx) else { return map };
        let world = self.world.as_ref();
        for &(kind, reference) in wanted {
            let Some(table) = Table::for_input_kind(kind) else { continue };
            let mut object = c.resolve_ref(table, reference);
            if object.is_none() {
                // `answer_poll` sends a 0x0009/0x0024 bind for any ref the world
                // still owns, even when this connection no longer holds the map
                // record. A right-click verb on such a cached atom names that
                // ref, so it must resolve here instead of arriving as null.
                if let Some(world) = world {
                    object = world.refs.owner(table, reference);
                    if object.is_none()
                        && table == Table::Mob
                        && world.refs.is_reserved(Table::Mob, reference)
                    {
                        object = c.self_mob;
                    }
                }
            }
            if let Some(object) = object {
                map.insert((table, reference), object);
            }
        }
        map
    }

    /// Send only what changed between the stored and new `client.screen`
    /// snapshot: updated appearances, then `0x0076` removals and adds.
    pub fn update_client_hud(&mut self, connection: u64, hud: WireHud) -> bool {
        let Some(idx) = self.client_index_by_conn(connection) else {
            return false;
        };
        self.reserve_hud_appids(&hud);
        let c = &mut self.clients[idx];
        let membership_changed = c.hud.as_deref().is_none_or(|prev| {
            prev.placements.len() != hud.placements.len()
                || prev.placements.iter().zip(&hud.placements).any(|(a, b)| {
                    a.object_id != b.object_id || a.kind != b.kind || a.ref_id != b.ref_id
                })
        });
        if membership_changed {
            c.pending_vis_checked_epoch = 0;
        }
        c.hud_object_digests.clear();
        if let Some(world) = &mut self.world { c.retain_hud_members(world, &hud, false); }
        if c.plan.is_some() { c.set_hud(Arc::new(hud.clone())); }
        match self.world.as_ref() {
            Some(world) => c.publish_scene(world, move |link, world| { link.update_hud(Some(world), hud); }),
            None => c.publish(move |link| { link.update_hud(None, hud); }),
        }
        true
    }

    /// Active connections paired with their VM `/client` object, for syncing
    /// each client's view after VM work.
    pub fn active_vm_clients(&self) -> Vec<(u64, u32)> {
        self.clients.iter()
            .filter(|c| c.phase == Phase::Active)
            .filter_map(|c| c.vm_client.map(|id| (c.conn_id, id)))
            .collect()
    }

    fn viewport_for(&self, idx: usize, snapshot: Option<&WireWorld>, radius: (u16, u16)) -> Viewport {
        let current_margin = self.clients[idx].view.as_ref()
            .map_or(super::wire::BASE_MARGIN, |view| view.margin);
        if radius.0 > 0 && radius.1 > 0 {
            Viewport::from_view(radius.0, radius.1).with_margin(current_margin)
        } else {
            self.clients[idx].view.as_ref()
                .filter(|view| view.view_w > 0 && view.view_h > 0)
                .map(|view| view.viewport())
                .or_else(|| snapshot.map(|world| world.viewport().with_margin(current_margin)))
                .unwrap_or_else(|| Viewport::from_view(15, 15).with_margin(current_margin))
        }
    }

    fn viewport_for_vm(
        &self,
        idx: usize,
        vm: &Vm<'_>,
        snapshot: Option<&WireWorld>,
        radius: (u16, u16),
    ) -> Viewport {
        let base = self.viewport_for(idx, snapshot, radius);
        let (Some(client_id), Some(world)) = (self.clients[idx].vm_client, snapshot) else {
            return base;
        };
        let (min_x, max_x, min_y, max_y) = client_pixel_extents(vm, client_id);
        let margin = super::wire::overscan_margin(
            base.margin, world.tile_w, world.tile_h, min_x, max_x, min_y, max_y,
        );
        base.with_margin(margin)
    }

    /// Whether any active client's overscan margin differs from its current
    /// viewport (e.g. a click handler just started `shake_camera`).
    pub fn needs_margin_sync(&self, vm: &Vm<'_>) -> bool {
        let Some(world) = self.world.as_ref() else { return false };
        self.clients.iter().any(|c| {
            if c.phase != Phase::Active || !c.sent_refresh { return false; }
            let Some(client_id) = c.vm_client else { return false };
            let cur = c.view.as_ref().map_or(super::wire::BASE_MARGIN, |v| v.margin);
            let (min_x, max_x, min_y, max_y) = client_pixel_extents(vm, client_id);
            super::wire::overscan_margin(cur, world.tile_w, world.tile_h, min_x, max_x, min_y, max_y) != cur
        })
    }

    /// Bring one client's view in line with its bound mob. Movement already
    /// updates the view, so this only sends a refresh when the mob, position,
    /// z or `client.view` changed underneath the client.
    pub fn resync_view(&mut self, vm: &Vm<'_>, connection: u64, target: ViewTarget) -> bool {
        let Some(idx) = self.client_index_by_conn(connection) else {
            return false;
        };
        self.sync_perspective(idx, target.eye_perspective);
        self.bind_self_mob(idx, target.mob);
        self.clients[idx].publish(move |link| link.note_self_change(target.mob, target.eye, target.mob_mapped));
        // An eye in nullspace keeps the last view; there is no turf to centre on.
        let Some((x, y, z)) = target.pos else { return false };
        let viewport = self.viewport_for_vm(idx, vm, self.world.as_ref(), target.view);
        let client_pixel = self.clients[idx]
            .vm_client
            .map_or([0; 4], |client| super::wire::pixel_offsets(vm, client));
        self.resolve_tiles(vm, (x, y, z), viewport, client_pixel);
        self.resolve_pending_object(vm, target.eye);
        let Some(world) = self.world.as_ref() else { return false };
        let c = &mut self.clients[idx].map;
        let eye = eye_state_for_vm(vm, target.mob, world.view_mode).map(|mut eye| {
            if c.vm_client.is_some() { eye.pixel = client_pixel; }
            eye.eye_ref = wire_eye_ref(world, target.eye, target.mob);
            eye.turf_eye = explicit_turf_eye(vm, target.mob, target.eye);
            eye
        });
        if self.capture_dir.is_some() {
            c.publish(move |link| link.record("view-input",&serde_json::json!({
                "mob":target.mob,"eye":target.eye,"position":[x,y,z],"dir":target.dir,
                "view":target.view,"eye_perspective":target.eye_perspective,"mob_mapped":target.mob_mapped,
                "vision":format!("{eye:?}")
            })));
        }
        if c.plan.is_some() {
            // A move or a second resync can be published before this one runs.
            // Capture its eye binding and geometry from the same desired view.
            c.set_desired_view(target, (x,y,z), viewport, eye);
            c.note_pending_cache(world, (x,y,z), viewport);
        }
        c.publish_eye_scene(world, Some(target.eye), move |link, world| { link.resync(world, target, (x,y,z), viewport, eye); });
        true
    }

    /// Bind a client to the mob its `/client/New` created or reused, so map
    /// refreshes and movement follow the real player instead of the lobby
    /// fixture's stand-in mob.
    ///
    /// This also releases a world burst that was deferred because the VM had
    /// not yet said where the client's mob is: stock DD centres the viewport on
    /// the client's own mob, so sending the burst earlier parks the map at the
    /// snapshot's pre-login fallback position. A mob in nullspace still gets
    /// its burst (skin, UI, HUD and the map at the fallback position) rather
    /// than waiting forever.
    pub fn bind_vm_mob(&mut self, vm: &Vm<'_>, connection: u64, target: ViewTarget) -> bool {
        let mut margin = None;
        let client = self.vm_client_for(connection);
        let client_pixel = client.map_or([0; 4], |cl| super::wire::pixel_offsets(vm, cl));
        if let Some(idx) = self.client_index_by_conn(connection) {
            let view = self.viewport_for_vm(idx, vm, self.world.as_ref(), target.view);
            margin = Some(view.margin);
            if let Some(pos) = target.pos.or_else(|| self.world.as_ref().map(|w| (w.player.x, w.player.y, w.player.z))) {
                self.resolve_tiles(vm, pos, view, client_pixel);
            }
            self.resolve_pending_object(vm, target.eye);
        }
        let eye = self.world.as_ref()
            .and_then(|world| eye_state_for_vm(vm, target.mob, world.view_mode))
            .map(|mut eye| {
                eye.turf_eye = explicit_turf_eye(vm, target.mob, target.eye);
                if client.is_some() {
                    eye.pixel = client_pixel;
                }
                eye
            });
        self.bind_target_with_margin(connection, target, eye, margin)
    }

    /// `bind_vm_mob` with the eye/vision values already read from the VM.
    fn bind_target(&mut self, connection: u64, target: ViewTarget, eye: Option<EyeState>) -> bool {
        self.bind_target_with_margin(connection, target, eye, None)
    }

    fn bind_target_with_margin(
        &mut self,
        connection: u64,
        target: ViewTarget,
        eye: Option<EyeState>,
        margin: Option<[u16; 4]>,
    ) -> bool {
        let Some(idx) = self.client_index_by_conn(connection) else {
            return false;
        };
        self.sync_perspective(idx, target.eye_perspective);
        self.bind_self_mob(idx, target.mob);
        self.clients[idx].note_self_change(target.mob, target.eye, target.mob_mapped);
        let mut viewport = self.viewport_for(idx, self.world.as_ref(), target.view);
        if let Some(margin) = margin {
            viewport = viewport.with_margin(margin);
        }
        let fallback = self.world.as_ref()
            .map(|world| (world.player.x, world.player.y, world.player.z));
        let eye = eye.map(|mut eye| {
            if let Some(world) = self.world.as_ref() {
                eye.eye_ref = wire_eye_ref(world, target.eye, target.mob);
            }
            eye
        });
        {
            let client = &mut self.clients[idx];
            let (x, y, z) = target.pos
                .or(fallback)
                .unwrap_or((client.player_x, client.player_y, client.player_z));
            let dir = target.dir;
            client.player_x = x;
            client.player_y = y;
            client.player_z = z;
            client.player_dir = dir;
            client.player_ready = true;
            let refreshed = client.sent_refresh;
            let view = client.view.get_or_insert_with(|| {
                ClientView::from_viewport(target.mob, x, y, z, dir, viewport)
            });
            view.mob = target.mob;
            view.eye = target.eye;
            view.mob_mapped = target.mob_mapped;
            if let Some(eye) = eye {
                view.eye_state = eye;
            }
            view.focus_turf(i32::from(x) + 1, i32::from(y) + 1, i32::from(z) + 1);
            view.dir = dir;
            // A link that already has the world keeps the viewport its last `0x003e`
            // announced: a move or teleport before the next view sync builds its grids
            // from this view. That sync installs the new size and announces it.
            if !refreshed {
                view.set_viewport(viewport);
            }
            // Binding usually follows the lobby snapshot, which was sent for a
            // different position. Invalidate the "what the client received" record
            // so the next sync actually refreshes the map.
            client.trace_note("mob_bind", || format!(
                "mob={} view={}x{} refreshed={}", target.mob, viewport.view_w, viewport.view_h, u8::from(refreshed)
            ));
            client.view_sent = None;
            if target.pos.is_none() {
                client.log("bound mob is in nullspace; using the fallback view");
            }
        }
        if self.clients[idx].pending_world {
            self.send_world_burst(idx);
        }
        true
    }

    /// The VM `/client` object owned by a connection, for verb routing.
    /// Sources advertised to this connection beyond its own mob and inventory.
    pub(crate) fn any_map_verb_source(&self, connection: u64, vm: &Vm<'_>, mut check: impl FnMut(u32) -> bool) -> bool {
        let Some(c) = self.clients.iter().find(|c| c.conn_id == connection) else { return false };
        if c.held_by_object.keys().copied().chain(c.hud_by_ref.values().map(|p| p.object_id)).any(&mut check) {
            return true;
        }
        let Some((ox, oy, z, w, h)) = c.cache else { return false };
        let mut areas = HashSet::new();
        for y in i32::from(oy)..i32::from(oy) + i32::from(h) {
            for x in i32::from(ox)..i32::from(ox) + i32::from(w) {
                if let Some(turf) = vm.turf_at(x + 1, y + 1, i32::from(z) + 1) {
                    if check(turf) { return true; }
                    if let Some(area) = vm.field_by_name(Val::object(turf), "loc").filter(|v| v.tag == 0x29)
                        && areas.insert(area.data) && check(area.data) { return true; }
                }
            }
        }
        false
    }

    pub fn vm_client_for(&self, connection: u64) -> Option<u32> {
        let idx = self.client_index_by_conn(connection)?;
        self.clients[idx].vm_client
    }

    /// Every atom-table ref this connection still holds. A list expansion can
    /// name any of them, not just the src and already-supplied args in the
    /// request, so a resolve reply has to translate through this whole map.
    pub(crate) fn client_held_refs(&self, connection: u64) -> WireRefMap {
        let Some(client) = self.clients.iter().find(|c| c.conn_id == connection) else {
            return WireRefMap::new();
        };
        let mut refs: WireRefMap = client.held.iter()
            .map(|(&(table, reference), held)| ((table, reference), held.object))
            .collect();
        // `bind_self_mob` unholds the mob and gives it a self record instead,
        // but DS can still pick it by that mob-table ref. Mirror `resolve_ref`.
        if let Some(mob) = client.self_mob {
            refs.insert((Table::Mob, client.self_rec.reference), mob);
        }
        refs
    }

    /// The TopicData a connection logged in with (the connect URL's query, one
    /// leading `#`/`?` dropped). DD passes it to `client/New(TopicData)`,
    /// whose default calls `client/Topic` with it when it is set.
    #[allow(dead_code)] // The VM side (`client/New(TopicData)`) is not wired yet.
    pub fn login_topic(&self, connection: u64) -> Option<&str> {
        self.clients.iter().find(|c| c.conn_id == connection).map(|c| c.login_topic.as_str())
    }

    /// VM clients whose connection closed since the previous call.
    pub fn take_closed_clients(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.closed_clients)
    }

    /// Connection ids whose link ended since the previous call, so the serve
    /// loop can remove per-connection state (`hover_state`, command queues).
    pub fn take_closed_connections(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.closed_connections)
    }

    pub(crate) fn advance_tick_after_poll(&mut self) {
        for c in &mut self.clients {
            c.intake.advance_tick_after_poll();
        }
    }

    /// Advance a test clock between polls.
    #[cfg(test)]
    pub fn new_tick(&mut self) {
        for c in &mut self.clients {
            c.intake.new_tick();
        }
    }

    #[cfg(test)]
    pub fn test_add_active_link(&mut self, vm_client: Option<u32>) -> u64 {
        let (mut c, _peer) = tests::loopback_client();
        let conn_id = self.next_conn_id;
        self.next_conn_id = self.next_conn_id.wrapping_add(1);
        c.conn_id = conn_id;
        c.phase = Phase::Active;
        c.key = Some(0x1357_2468);
        c.skin_sent = true;
        c.vm_client = vm_client;
        c.verb_definitions = Arc::clone(&self.verb_definitions);
        c.apply_limits(&self.config.client_limits);
        self.push_client(c);
        // Tests may mutate `clients[i].self_mob` directly after adding a link.
        self.indexed_clients = 0;
        conn_id
    }

    #[cfg(test)]
    pub fn test_client_drops(&self, conn: u64) -> Option<ClientDropCounters> {
        self.clients.iter().find(|c| c.conn_id == conn).map(|c| c.drops.clone())
    }

    #[cfg(test)]
    pub fn test_client_out_len(&self, conn: u64) -> Option<usize> {
        self.clients.iter().find(|c| c.conn_id == conn).map(|c| c.out.len())
    }

    /// Record a world-arg request refused by the VM dispatcher (no client,
    /// no matching `in world` verb, or per-tick cap exceeded).
    pub fn note_world_arg_refused(&mut self, connection: u64, kind: &'static str, detail: &str) {
        if let Some(c) = self.clients.iter_mut().find(|c| c.conn_id == connection) {
            c.drops.world_arg_dropped += 1;
            c.log_limit(kind, || detail.to_owned());
        }
    }

    /// Own the removed socket so no second teardown can release its references.
    fn finish_link(&mut self, mut c: Client, mut end: LinkEnd, report_vm_client: bool) {
        let label = match end {
            LinkEnd::Kick => "kicked",
            LinkEnd::Refusal => "ended link",
            LinkEnd::Shutdown => "shutdown",
            LinkEnd::Transport | LinkEnd::Failed => "disconnect",
        };
        // The poll loop already flushed ordinary transport closures. A failed
        // handler may have left a partial reply which must never be flushed.
        if matches!(end, LinkEnd::Kick | LinkEnd::Refusal | LinkEnd::Shutdown)
            && let Err(LinkEnd::Failed) = c.flush_socket(&mut self.conn_log)
        {
            end = LinkEnd::Failed;
        }
        if end == LinkEnd::Failed {
            let _ = c.stream.shutdown(std::net::Shutdown::Both);
        } else {
            // Queue FIN behind the final reply. On Windows, closing with a
            // small unread body still in the socket can reset even a sent quit.
            // Discard only immediately available bytes, with a fixed work cap.
            let _ = c.stream.shutdown(std::net::Shutdown::Write);
            let mut discard = [0u8; 4096];
            for _ in 0..16 {
                if !matches!(c.stream.read(&mut discard), Ok(n) if n > 0) { break; }
            }
        }
        if let Some(world) = self.world.as_mut() && let Some(id) = c.identity_appid {
            world.release_appearance(id);
        }
        if let Some(world) = &mut self.world {
            if let Some(id) = c.desktop_appid.take() { world.release_appearance(id); }
            for id in c.desktop_appid_cache.drain(..) { world.release_appearance(id); }
            for child in c.hud_members.drain().flat_map(|(_, children)| children).chain(c.identity_members.drain(..)) {
                world.release_after_publication(child);
            }
            for (_, (_, appid, members)) in std::mem::take(&mut c.sent_contents) {
                world.release_appearance(appid);
                for child in members {
                    world.release_after_publication(child);
                }
            }
        }
        self.lifecycle.held.remove(&c.conn_id);
        self.lifecycle.last_input.remove(&c.conn_id);
        self.lifecycle.topic_pending.remove(&c.conn_id);
        self.images.forget_connection(c.conn_id);
        self.pending_image_frames.retain(|frame| frame.conn != c.conn_id);
        self.purge_link_queues(c.conn_id, c.vm_client);
        if end == LinkEnd::Failed && self.lifecycle.gate {
            self.failed_links.push(c.conn_id);
        } else {
            self.closed_connections.push(c.conn_id);
        }
        if report_vm_client && let Some(object) = c.vm_client {
            self.closed_clients.push(object);
        }
        // Behind the door every login leaves one event line. A link that never sent its
        // login leaves this one, so a player who reached the game port and went no
        // further can be told from one who never arrived.
        if self.config.door.is_some() && super::door::events_enabled() {
            match c.phase {
                Phase::Handshake => eprintln!("[door] link closed before handshake"),
                Phase::AwaitingLogin => eprintln!("[door] link closed before login"),
                _ => {}
            }
        }
        let extra = self.diag_log.take_disconnect_summary(c.conn_id);
        for line in self.conn_log.log_disconnect(label, c.addr, c.connected.elapsed(), extra, Instant::now()) {
            eprintln!("{line}");
        }
    }

    /// Close the connection owned by one VM `/client` (a DM-side kick such as
    /// setting the attached mob's key empty).
    pub fn disconnect_vm_client(&mut self, object: u32) -> bool {
        let Some(i) = self.client_index_by_vm(object) else {
            return false;
        };
        // DD's `del client` deallocates the link and shuts the socket down: the
        // client sees EOF, no message. (s2c 0x001e is the world-reboot frame,
        // which makes DreamSeeker reconnect.)
        let client = self.remove_client(i);
        self.finish_link(client, LinkEnd::Kick, false);
        true
    }

    /// Record a rate-limited per-link diagnostic (at most one stderr line per
    /// link per minute, reporting the exact accumulated count).
    pub fn log_link_diag(
        &mut self,
        conn_id: u64,
        kind: super::DiagKind,
        detail: impl FnOnce() -> String,
    ) {
        let Some(addr) = self.conn_addr(conn_id) else { return };
        let now = Instant::now();
        if let Some(report) = self.diag_log.record(conn_id, addr, kind, now, detail) {
            for line in self.conn_log.diagnostic(report, now) { eprintln!("{line}"); }
        }
    }

    pub fn log_peer_event(&mut self, addr: SocketAddr, kind: &'static str, detail: impl FnOnce() -> String) {
        for line in self.conn_log.event(addr, kind, Instant::now(), detail) { eprintln!("{line}"); }
    }

    /// Peer socket address of a live connection, if still connected.
    pub fn conn_addr(&self, conn_id: u64) -> Option<SocketAddr> {
        let idx = self.client_index_by_conn(conn_id)?;
        Some(self.clients[idx].addr)
    }

    /// Stable connection id for a bound VM `/client` object, if still connected.
    pub fn connection_for_vm_client(&self, client_id: u32) -> Option<u64> {
        let idx = self.client_index_by_vm(client_id)?;
        Some(self.clients[idx].conn_id)
    }

    /// Never resume a possibly half-mutated VM, shared appearance pool or
    /// another client's output. Unwind the worker, dropping all sockets, and
    /// let main terminate the process after waking foreign library callers.
    pub fn dispatch_shared<T>(&mut self, conn: u64, operation: &str, work: impl FnOnce(&mut Self) -> T) -> T {
        let addr = self.conn_addr(conn);
        super::catch_link_panic(|| work(self)).unwrap_or_else(|payload| {
            let msg = super::panic_payload_text(&*payload);
            std::panic::resume_unwind(Box::new(format!(
                "shared game state during {operation} for {addr:?} (conn={conn}): {msg}"
            )))
        })
    }

    pub fn take_failed_links(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.failed_links)
    }

    fn purge_link_queues(&mut self, conn_id: u64, client: Option<u32>) {
        self.file_requests.retain(|&(owner, _), &mut (_, id, _)| {
            if owner != conn_id { return true; }
            self.prompt_replies.push(PromptReply { id, answer: PromptAnswer::Null });
            false
        });
        self.winget_sent.retain(|&req, (owner, _, _)| {
            if *owner != conn_id { return true; }
            self.winget_replies.push((req, String::new()));
            false
        });
        self.commands.retain(|cmd| cmd.connection() != conn_id);
        self.topics.retain(|t| t.connection != conn_id);
        self.verb_expands.retain(|v| v.connection != conn_id);
        self.verb_resolves.retain(|v| v.connection != conn_id);
        self.mouse.retain(|m| m.connection != conn_id);
        self.mouse_ext.retain(|m| m.connection != conn_id);
        if let Some(client) = client {
            self.stat_tabs.retain(|(owner, ..)| *owner != client);
            self.sound_queries.retain(|&id, owner| {
                if *owner != client { return true; }
                self.prompt_replies.push(PromptReply { id, answer: PromptAnswer::Null });
                false
            });
            self.prompts.retain(|&id, prompt| {
                if prompt.client != client { return true; }
                self.prompt_replies.push(PromptReply { id, answer: PromptAnswer::Null });
                false
            });
        }
        self.logins.retain(|l| l.connection != conn_id);
        self.world_args.retain(|w| w.connection != conn_id);
        self.lifecycle.world_topics.retain(|t| t.connection != conn_id);
        self.pending_latency.remove(&conn_id);
    }

    fn flush_log_limiters(&mut self) {
        let now = Instant::now();
        if self.last_log_flush.is_some_and(|last| now.duration_since(last) < Duration::from_secs(1)) { return; }
        self.last_log_flush = Some(now);
        for report in self.diag_log.flush_due(now) {
            for line in self.conn_log.diagnostic(report, now) { eprintln!("{line}"); }
        }
        for line in self.conn_log.flush_due(now) {
            eprintln!("{line}");
        }
    }

    /// Send a frame to the clients a VM outbound action targets: the ids name
    /// `/client` objects; an empty slice is a `world` broadcast.
    pub fn send_to_clients(&mut self, targets: &[u32], typ: u16, body: &[u8]) {
        if let [single] = targets {
            if let Some(idx) = self.client_index_by_vm(*single) {
                let c = &mut self.clients[idx];
                if !(self.lifecycle.admitted(c) ||
                    (c.phase == Phase::StartingClient &&
                     (skin_dependent(typ) || constructor_output(typ) || typ == S2C_TIMING))) {
                    c.browser_event("refused", typ, body);
                    if c.phase == Phase::StartingClient && ui_frame(typ) { c.ui_event("drop_admission", typ, body.len()); }
                    return;
                }
                c.send(typ, body);
            }
            return;
        }
        for c in &mut self.clients {
            if targets.is_empty() || c.vm_client.is_some_and(|id| targets.contains(&id)) {
                if !(self.lifecycle.admitted(c) ||
                    (c.phase == Phase::StartingClient && !targets.is_empty() &&
                     (skin_dependent(typ) || constructor_output(typ) || typ == S2C_TIMING))) {
                    c.browser_event("refused", typ, body);
                    if c.phase == Phase::StartingClient && ui_frame(typ) { c.ui_event("drop_admission", typ, body.len()); }
                    continue;
                }
                c.send(typ, body);
            }
        }
    }

    /// Reply to one c2s request by its stable connection id. Unlike a VM
    /// outbound this is tied to the socket that asked, even if another client
    /// was created or removed while the VM evaluated the verb argument.
    pub fn send_to_connection(&mut self, connection: u64, typ: u16, body: &[u8]) -> bool {
        let Some(idx) = self.client_index_by_conn(connection) else {
            return false;
        };
        self.clients[idx].send(typ, body);
        true
    }

    /// Drop markers whose move produced no journal record, so a later teleport
    /// of the same mob is not mistaken for a duplicate.
    pub fn clear_key_moves(&mut self) {
        self.key_moved_mobs.clear();
    }

    /// An appid is about to carry a different body: every connection must
    /// receive it again before a frame names it.
    fn invalidate_appid(&mut self, appid: u32) {
        self.map_journal.publish(&mut self.clients, move |link| { link.sent_appids.remove(&appid); });
    }

    /// Apply one VM journal entry to the long-lived wire scene. Movable changes
    /// are collected and sent by `flush_object_deltas`, so call that after a
    /// batch of mutations.
    ///
    /// Positions are read from the live VM rather than from the entry, so a
    /// journal that keeps only one entry per atom (or repeats one) still ends
    /// in the right place.
    pub fn apply_map_mutation(
        &mut self,
        vm: &Vm<'_>,
        resources: &[ResourceFile],
        mutation: MapMutation,
    ) {
        if self.capture_dir.is_some() {
            self.scene_event("mutation",serde_json::json!({"tick":vm.now.get(), "entry":format!("{mutation:?}")}));
        }
        // Packed turfs have stable coordinate handles. Build an off-screen
        // turf's current body when a view first covers it. Live edits can
        // change overlays independently of the installed prototype look.
        if let MapMutation::Visual(id) = mutation
            && crate::engine::tiles::is_tile(id)
            && vm.world.tiles.is_some()
        {
            let (x, y, z) = crate::engine::tiles::tile_xyz(id);
            if !self.clients.iter().any(|c| c.may_cache_cell(x - 1, y - 1, z - 1)) {
                self.pending_tiles.mark_visual(z, x, y);
                return;
            }
        }
        if !self.clients.is_empty() || !self.vis_objects.is_empty() {
            match &mutation {
                MapMutation::Visual(id) | MapMutation::Created(id) | MapMutation::Deleted(id)
                    | MapMutation::Moved { id, .. } => { self.vis_dirty.insert(*id); }
                _ => {}
            }
        }
        match mutation {
            MapMutation::Visual(object) => self.apply_visual_mutation(vm, object),
            MapMutation::Created(object) => self.place_movable(vm, object),
            MapMutation::Deleted(object) => self.apply_deleted_mutation(object),
            MapMutation::Moved { id, from, to } => {
                self.apply_moved_mutation(vm, resources, id, from, to)
            }
            MapMutation::WorldResized => self.apply_world_resize(vm),
            MapMutation::TilesReplaced { z, x, y, w, h } => {
                self.pending_tiles.mark(z, x, y, w, h);
                if let Some(world) = self.world.as_mut() {
                    for (_, appid) in self.pending_tiles.looks.drain() { world.release_appearance(appid); }
                }
                for i in 0..self.clients.len() {
                    let c = &self.clients[i];
                    let Some((cx, cy, cz, cw, ch)) = c.cache else { continue };
                    if !c.sent_refresh || cz + 1 != z { continue; }
                    let Some(centre) = c.cache_centre else { continue };
                    let Some(world) = self.world.as_ref() else { continue };
                    let view = c.viewport_in(world);
                    let remote = world.objects.remote_in_rect(c.draw_view(world, view), cz);
                    let affected: Vec<_> = remote.iter().filter(|o|
                        o.x.checked_sub(x - 1).is_some_and(|dx| dx < w)
                        && o.y.checked_sub(y - 1).is_some_and(|dy| dy < h))
                        .map(|o| (o.x, o.y, o.z)).collect();
                    if affected.is_empty() && (cx >= (x - 1).saturating_add(w) || x - 1 >= cx.saturating_add(cw)
                        || cy >= (y - 1).saturating_add(h) || y - 1 >= cy.saturating_add(ch)) { continue; }
                    let pixel = c.view.as_ref().map_or([0; 4], |v| v.eye_state.pixel);
                    let mut anchors = Vec::new();
                    for (ax, ay, az) in &affected {
                        anchors.extend(self.pending_tiles.drain_view(*az, *ax, *ay, 1, 1));
                    }
                    if !anchors.is_empty() { self.resolve_pending_cells(vm, anchors); }
                    self.resolve_tiles(vm, centre, view, pixel);
                    if let Some(world) = self.world.as_ref() {
                        // Refresh only the overlap with the cache sent to this connection.
                        let left = cx.max(x - 1);
                        let right = cx.saturating_add(cw).min(x - 1 + w).min(world.width);
                        let bottom = cy.max(y - 1);
                        let top = cy.saturating_add(ch).min(y - 1 + h).min(world.height);
                        self.clients[i].note_area_bindings();
                        self.clients[i].publish_scene(world, move |c, world| {
                            let mut cells = Vec::new();
                            let mut bindings = Vec::new();
                            let mut whole = HashMap::new();
                            for row in bottom..top {
                                for col in left..right {
                                    let cell = (u32::from(cz) * u32::from(world.height) + u32::from(row))
                                        * u32::from(world.width) + u32::from(col);
                                    let app = world.turf_appid(col, row, cz);
                                    let area = world.turf_area_index_at_cell(cell as usize).unwrap_or(0xffff);
                                    c.ensure_turf_look(&world.appearances, app, &mut whole);
                                    if area != 0xffff && c.areas_bound.insert(area)
                                        && let Some(id) = world.area_appids.get(area) {
                                        c.ensure_appid(world, id);
                                        bindings.push((area, id));
                                    }
                                    cells.push((cell, app, area));
                                }
                            }
                            c.trace_turfs_again();
                            for body in WireWorld::cell_refresh_bodies(&cells, &bindings) {
                                c.send(S2C_CELL_REFRESH, &body);
                            }
                            if !affected.is_empty() { c.sync_remote_anchors(world, None); }
                        });
                    }
                }
            }
        }
    }

    fn z_has_viewer(&self, z: u16) -> bool {
        self.capture_dir.is_some() || self.clients.iter().any(|c| c.may_view_z(z))
    }

    fn cell_has_viewer(&self, x: u16, y: u16, z: u16) -> bool {
        self.capture_dir.is_some()
            || self.clients.iter().any(|c| c.may_view_cell(x, y, z, PENDING_VIEW_PAD_TILES))
    }

    fn pending_bucket_for(&self, vm: &Vm<'_>, object: u32, x: u16, y: u16, z: u16) -> PendingBucket {
        let isometric = self.world.as_ref().is_some_and(|w| w.map_format == super::wire::MAP_ISOMETRIC);
        if isometric || super::wire::is_potentially_wide(vm, object) {
            PendingBucket::WholeZ(z)
        } else {
            PendingBucket::Chunk(z, x >> PENDING_CHUNK_SHIFT, y >> PENDING_CHUNK_SHIFT)
        }
    }

    fn client_index_by_conn(&self, conn: u64) -> Option<usize> {
        if let Some(&idx) = self.conn_index.get(&conn)
            && self.clients.get(idx).is_some_and(|c| c.conn_id == conn)
        {
            return Some(idx);
        }
        self.clients.iter().position(|c| c.conn_id == conn)
    }

    fn client_index_by_vm(&self, client: u32) -> Option<usize> {
        if let Some(&idx) = self.vm_client_index.get(&client)
            && self.clients.get(idx).is_some_and(|c| c.vm_client == Some(client))
        {
            return Some(idx);
        }
        self.clients.iter().position(|c| c.vm_client == Some(client))
    }

    fn has_self_mob(&self, mob: u32) -> bool {
        if self.clients.len() > 4 && self.indexed_clients == self.clients.len() {
            return self.self_mob_index.contains_key(&mob);
        }
        self.clients.iter().any(|c| c.sent_refresh && c.self_mob == Some(mob))
    }

    fn push_client(&mut self, c: Client) {
        let idx = self.clients.len();
        self.conn_index.insert(c.conn_id, idx);
        if let Some(id) = c.vm_client {
            self.vm_client_index.insert(id, idx);
        }
        if let Some(mob) = c.self_mob {
            *self.self_mob_index.entry(mob).or_insert(0) += 1;
        }
        self.clients.push(c);
        self.indexed_clients += 1;
    }

    fn remove_client(&mut self, idx: usize) -> Client {
        let c = self.clients.remove(idx);
        self.rebuild_client_indices();
        c
    }

    fn rebuild_client_indices(&mut self) {
        self.conn_index.clear();
        self.vm_client_index.clear();
        self.self_mob_index.clear();
        for (i, c) in self.clients.iter().enumerate() {
            self.conn_index.insert(c.conn_id, i);
            if let Some(id) = c.vm_client {
                self.vm_client_index.insert(id, i);
            }
            if let Some(mob) = c.self_mob {
                *self.self_mob_index.entry(mob).or_insert(0) += 1;
            }
        }
        self.indexed_clients = self.clients.len();
    }

    fn bump_vis_pending_epoch(&mut self) {
        self.vis_pending_epoch = self.vis_pending_epoch.wrapping_add(1).max(1);
        self.vis_has_pending_edge = None;
    }

    fn sync_vis_revision(&mut self) {
        if self.vis.revision != self.vis_revision_seen {
            self.vis_revision_seen = self.vis.revision;
            self.bump_vis_pending_epoch();
        }
    }

    fn has_pending_vis_edge(&mut self, vm: &Vm<'_>) -> bool {
        self.sync_vis_revision();
        if self.pending_objects.is_empty()
            || (self.vis.dm_turf_holder_zs.is_empty()
                && self.vis.dm_turf_entry_zs.is_empty()
                && self.vis.by_item.is_empty())
        {
            self.vis_has_pending_edge = Some(false);
            return false;
        }
        if let Some(cached) = self.vis_has_pending_edge {
            return cached;
        }
        let mut overlap = false;
        for z in self.pending_objects.zs() {
            if self.vis.dm_turf_holder_zs.contains_key(&z)
                || self.vis.dm_turf_entry_zs.contains_key(&z)
            {
                overlap = true;
                break;
            }
        }
        if !overlap
            && !self.vis.dm_turf_entry_zs.is_empty()
            && let Some(tiles) = vm.world.tiles.as_deref().filter(|t| t.see_through.active())
            && let Some(depth) = self.world.as_ref().map(|w| w.depth)
        {
            'dm_st: for &tz in self.vis.dm_turf_entry_zs.keys() {
                let mut cur = tz;
                let mut hops = 0u16;
                while cur < depth && hops < depth && tiles.level_may_have_see_through(cur) {
                    let Some(bz) = crate::engine::level::see_through::below_z(vm, cur + 1)
                        .map(|b| b - 1)
                        .filter(|&b| b < depth)
                    else {
                        break;
                    };
                    if self.pending_objects.has_z(bz) {
                        overlap = true;
                        break 'dm_st;
                    }
                    cur = bz;
                    hops += 1;
                }
            }
        }
        if !overlap {
            overlap = self.pending_objects.has_overlap_with_ids(&self.vis.by_item);
        }
        self.vis_has_pending_edge = Some(overlap);
        overlap
    }

    #[inline]
    fn pending_insert_epoch_at(&self, z: u16) -> u64 {
        self.pending_insert_epoch_by_z.get(usize::from(z)).copied().unwrap_or(0)
    }

    #[inline]
    fn bump_pending_insert_epoch_at(&mut self, z: u16) {
        let zi = usize::from(z);
        if self.pending_insert_epoch_by_z.len() <= zi {
            self.pending_insert_epoch_by_z.resize(zi + 1, 0);
        }
        let ep = &mut self.pending_insert_epoch_by_z[zi];
        *ep = ep.wrapping_add(1).max(1);
    }

    #[inline]
    fn dm_vis_movable_epoch_at(&self, z: u16) -> u64 {
        self.dm_vis_movable_epoch_by_z.get(usize::from(z)).copied().unwrap_or(0)
    }

    #[inline]
    fn bump_dm_vis_movable_epoch_at(&mut self, z: u16) {
        let zi = usize::from(z);
        if self.dm_vis_movable_epoch_by_z.len() <= zi {
            self.dm_vis_movable_epoch_by_z.resize(zi + 1, 0);
        }
        let ep = &mut self.dm_vis_movable_epoch_by_z[zi];
        *ep = ep.wrapping_add(1).max(1);
    }

    fn dm_holder_may_reach_pending(&self, holder_id: u32, below_slice: &[Option<u16>]) -> bool {
        let Some(holder) = self.vis.holders.get(&holder_id) else {
            return false;
        };
        holder.items.iter().any(|entry| match *entry {
            VisEntry::Movable(id) => {
                self.pending_objects.contains(id) || self.vis.holders.contains_key(&id)
            }
            VisEntry::Turf { z, .. } => {
                self.pending_objects.has_z(z)
                    || self.vis.dm_turf_holder_zs.contains_key(&z)
                    || below_slice.get(usize::from(z)).copied().flatten().is_some()
            }
            VisEntry::Other => false,
        })
    }

    fn defer_pending_object(&mut self, object: u32, bucket: PendingBucket) {
        if self.pending_objects.insert(object, bucket) {
            self.pending_insert_epoch = self.pending_insert_epoch.wrapping_add(1).max(1);
            self.bump_pending_insert_epoch_at(bucket.z());
            self.bump_vis_pending_epoch();
        }
    }

    fn drop_pending_object(&mut self, object: u32) -> bool {
        if self.pending_objects.remove(object) {
            if self.pending_objects.is_empty() {
                self.vis_has_pending_edge = Some(false);
            } else if self.vis_has_pending_edge != Some(false) {
                self.vis_has_pending_edge = None;
            }
            return true;
        }
        false
    }

    fn materialize_pending_ids(&mut self, vm: &Vm<'_>, mut ids: Vec<u32>) {
        if ids.is_empty() {
            return;
        }
        if self.pending_objects.is_empty() {
            self.vis_has_pending_edge = Some(false);
        } else if self.vis_has_pending_edge != Some(false) {
            self.vis_has_pending_edge = None;
        }
        #[cfg(test)]
        {
            self.test_pending_objects_resolved += ids.len();
        }
        ids.sort_unstable();
        self.declare_vm_resources(vm);
        let mut retry = Vec::new();
        for id in ids {
            let missed = vm.icon_store.missed_ordinals();
            self.place_movable_now(vm, id);
            if vm.icon_store.missed_ordinals() != missed {
                retry.push(id);
            }
        }
        if !retry.is_empty() {
            self.declare_vm_resources(vm);
            for id in retry {
                self.refresh_movable(vm, id);
            }
        }
    }

    fn resolve_pending_objects_for_z(&mut self, vm: &Vm<'_>, z: u16) {
        let ids = self.pending_objects.take_z(z);
        self.materialize_pending_ids(vm, ids);
    }

    fn resolve_pending_objects_for_view(
        &mut self,
        vm: &Vm<'_>,
        (x, y, z): (u16, u16, u16),
        view: Viewport,
        pixel: [i16; 4],
    ) {
        if !self.pending_objects.has_z(z) {
            return;
        }
        if self.capture_dir.is_some() {
            self.resolve_pending_objects_for_z(vm, z);
            return;
        }
        let Some((x0, y0, x1, y1)) = self.world.as_ref().map(|w| {
            let (ox, oy, rw, rh) = w.cache_rect(x, y, view);
            let tw = i32::from(w.tile_w.max(1));
            let th = i32::from(w.tile_h.max(1));
            let [px, py, pw, pz] = pixel;
            let dx_px = i32::from(px) + i32::from(pw);
            let dy_px = i32::from(py) + i32::from(pz);
            let pad_l = PENDING_VIEW_PAD_TILES
                .saturating_add(if dx_px < 0 { ((-dx_px + tw - 1) / tw) as u16 } else { 0 });
            let pad_r = PENDING_VIEW_PAD_TILES
                .saturating_add(if dx_px > 0 { ((dx_px + tw - 1) / tw) as u16 } else { 0 });
            let pad_b = PENDING_VIEW_PAD_TILES
                .saturating_add(if dy_px < 0 { ((-dy_px + th - 1) / th) as u16 } else { 0 });
            let pad_t = PENDING_VIEW_PAD_TILES
                .saturating_add(if dy_px > 0 { ((dy_px + th - 1) / th) as u16 } else { 0 });
            (
                ox.saturating_sub(pad_l),
                oy.saturating_sub(pad_b),
                ox.saturating_add(rw).saturating_add(pad_r).min(w.width),
                oy.saturating_add(rh).saturating_add(pad_t).min(w.height),
            )
        }) else {
            return;
        };
        let ids = self.pending_objects.take_rect(z, x0, y0, x1, y1);
        self.materialize_pending_ids(vm, ids);
    }

    fn resolve_pending_object(&mut self, vm: &Vm<'_>, object: u32) {
        if !self.drop_pending_object(object) {
            return;
        }
        #[cfg(test)]
        {
            self.test_pending_objects_resolved += 1;
        }
        self.declare_vm_resources(vm);
        let missed = vm.icon_store.missed_ordinals();
        self.place_movable_now(vm, object);
        if vm.icon_store.missed_ordinals() != missed {
            self.declare_vm_resources(vm);
            self.refresh_movable(vm, object);
        }
    }

    fn collect_pending_vis_targets_from_queue(
        &self,
        vm: &Vm<'_>,
        mut queue: Vec<u32>,
    ) -> (Vec<(u16, u16, u16)>, Vec<u32>, Vec<(u16, u16, u16)>) {
        let mut needed_turfs: Vec<(u16, u16, u16)> = Vec::new();
        let mut needed_movables: Vec<u32> = Vec::new();
        let mut needed_st_cells: Vec<(u16, u16, u16)> = Vec::new();
        let world = self.world.as_ref();
        let (ww, wh) = world.map_or((0, 0), |w| (w.width, w.height));
        let tiles = vm.world.tiles.as_deref().filter(|t| t.see_through.active());
        let mut visited: HashSet<u32> = HashSet::new();
        while let Some(id) = queue.pop() {
            if !visited.insert(id) {
                continue;
            }
            let Some(holder) = self.vis.holders.get(&id) else {
                continue;
            };
            if let VisPlace::Turf(x, y, z) = holder.place
                && x < ww
                && y < wh
                && self.pending_objects.has_in_rect(z, x, y, x + 1, y + 1)
            {
                needed_turfs.push((x, y, z));
            }
            for item in &holder.items {
                match *item {
                    VisEntry::Turf { x, y, z, .. } => {
                        if x < ww && y < wh && self.pending_objects.has_in_rect(z, x, y, x + 1, y + 1) {
                            needed_turfs.push((x, y, z));
                        }
                        if self.vis.turf_holder_zs.contains_key(&z) {
                            queue.extend(
                                self.vis
                                    .turfs
                                    .range((z, y, x, 0)..=(z, y, x, u32::MAX))
                                    .map(|&(_, _, _, hid)| hid),
                            );
                        }
                        if self.vis.native_border_zs.contains_key(&z) {
                            queue.extend(
                                self.vis
                                    .native_borders
                                    .range((z, y, x, 0)..=(z, y, x, u32::MAX))
                                    .map(|&(_, _, _, hid)| hid),
                            );
                        }
                        if let Some(tiles) = tiles
                            && tiles.level_may_have_see_through(z)
                        {
                            needed_st_cells.push((x, y, z));
                        }
                        if !self.vis.by_movable.is_empty()
                            && let Some(w) = world
                        {
                            for obj in w.objects.in_rect(x, y, 1, 1, z) {
                                if let Some(holders) = self.vis.by_movable.get(&obj.object_id) {
                                    queue.extend_from_slice(holders);
                                }
                            }
                        }
                    }
                    VisEntry::Movable(child) => {
                        if self.pending_objects.contains(child) {
                            needed_movables.push(child);
                        }
                        if let Some(holders) = self.vis.by_movable.get(&child) {
                            queue.extend_from_slice(holders);
                        }
                    }
                    VisEntry::Other => {}
                }
            }
        }
        (needed_turfs, needed_movables, needed_st_cells)
    }

    fn materialize_pending_vis_targets(
        &mut self,
        vm: &Vm<'_>,
        mut turfs: Vec<(u16, u16, u16)>,
        mut movables: Vec<u32>,
    ) -> bool {
        let Some((ww, wh)) = self.world.as_ref().map(|w| (w.width, w.height)) else {
            return false;
        };
        let mut ids = Vec::new();
        turfs.sort_unstable_by_key(|&(x, y, z)| (z, y >> PENDING_CHUNK_SHIFT, x >> PENDING_CHUNK_SHIFT));
        turfs.dedup_by_key(|&mut (x, y, z)| (z, y >> PENDING_CHUNK_SHIFT, x >> PENDING_CHUNK_SHIFT));
        for (x, y, z) in turfs {
            if x < ww && y < wh {
                ids.extend(self.pending_objects.take_rect(z, x, y, x + 1, y + 1));
            }
        }
        movables.sort_unstable();
        movables.dedup();
        for child in movables {
            if self.pending_objects.remove(child) {
                ids.push(child);
            }
        }
        if ids.is_empty() {
            return false;
        }
        self.materialize_pending_ids(vm, ids);
        true
    }

    fn resolve_pending_vis_for_view(&mut self, vm: &Vm<'_>, (x, y, z): (u16, u16, u16), view: Viewport) {
        self.resolve_pending_native_see_through(vm, Some((x, y, z, view)), false);
        if self.pending_objects.is_empty() || self.vis.holders.is_empty() {
            return;
        }
        if self.capture_dir.is_some() {
            self.resolve_pending_vis_zs(vm, None);
            return;
        }
        if !self.has_pending_vis_edge(vm) {
            return;
        }
        let Some((ox, oy, rw, rh)) = self.world.as_ref().map(|w| {
            let (ox, oy, rw, rh) = w.cache_rect(x, y, view);
            (ox, oy, rw.min(w.width.saturating_sub(ox)), rh.min(w.height.saturating_sub(oy)))
        }) else {
            return;
        };
        if rw == 0 || rh == 0 {
            return;
        }
        if self.resolved_vis_views_epoch != self.vis_pending_epoch {
            self.resolved_vis_views.clear();
            self.resolved_vis_views_epoch = self.vis_pending_epoch;
        }
        if !self.resolved_vis_views.insert((ox, oy, z, rw, rh)) {
            return;
        }
        #[cfg(test)]
        {
            self.test_vis_pending_view_scans += 1;
        }
        loop {
            let mut queue: Vec<u32> = Vec::new();
            if let Some(w) = self.world.as_ref() {
                if self.vis.dm_turf_holder_zs.contains_key(&z) {
                    let last_x = ox + rw - 1;
                    for row in oy..oy + rh {
                        queue.extend(
                            self.vis
                                .dm_turfs
                                .range((z, row, ox, 0)..=(z, row, last_x, u32::MAX))
                                .map(|&(_, _, _, id)| id),
                        );
                    }
                }
                if !self.vis.by_movable.is_empty() {
                    for obj in w.objects.in_rect(ox, oy, rw, rh, z) {
                        if let Some(holders) = self.vis.by_movable.get(&obj.object_id) {
                            queue.extend_from_slice(holders);
                        }
                    }
                }
            }
            let (turfs, movables, st_cells) = self.collect_pending_vis_targets_from_queue(vm, queue);
            let mut progressed = self.materialize_pending_vis_targets(vm, turfs, movables);
            if !st_cells.is_empty() && !self.pending_objects.is_empty() {
                let st_rects = st_cells.into_iter().map(|(sx, sy, sz)| (sx, sy, sz, 1, 1)).collect();
                progressed |= self.resolve_pending_native_see_through_rects(vm, st_rects, false);
            }
            if !progressed {
                break;
            }
            if !self.has_pending_vis_edge(vm) {
                break;
            }
        }
    }

    fn refresh_native_st_tile_cache(
        &mut self,
        tiles: &crate::engine::tiles::TileMap,
        dims: (u16, u16, u16),
    ) {
        let st_gen = tiles.see_through.generation();
        if self.native_see_through.chunk_cache_gen == st_gen
            && self.native_see_through.chunk_cache_dims == dims
        {
            return;
        }
        self.native_see_through.chunk_cache_gen = st_gen;
        self.native_see_through.chunk_cache_dims = dims;
        self.native_see_through.dense_chunk_masks.clear();
        self.native_see_through.chunk_has_st_ring.clear();
        self.native_see_through.level_may_have_st.clear();
        self.native_see_through
            .level_may_have_st
            .reserve(usize::from(dims.2));
        for z0 in 0..dims.2 {
            self.native_see_through
                .level_may_have_st
                .push(tiles.level_may_have_see_through(z0));
        }
    }

    /// Materialize deferred objects on levels shown through engine see-through
    /// tiles inside a viewer's cache rect, scoped to only the projected chunks
    /// (and border ring). `include_clients` checks every refreshed client's
    /// cache; otherwise only `extra_view` (a view being entered) is checked.
    fn resolve_pending_native_see_through(
        &mut self,
        vm: &Vm<'_>,
        extra_view: Option<(u16, u16, u16, Viewport)>,
        include_clients: bool,
    ) {
        let _stage = crate::serve_samples::WireStage::NativeSeeThroughPending.time();
        let _span = crate::slow_tick::span("native_see_through_pending");
        if self.pending_objects.is_empty() {
            return;
        }
        let Some(tiles) = vm.world.tiles.as_deref().filter(|t| t.see_through.active()) else {
            return;
        };
        let Some((width, height, depth)) = self.world.as_ref().map(|w| (w.width, w.height, w.depth)) else {
            return;
        };
        let dims = (width, height, depth);
        let st_gen = tiles.see_through.generation();
        let dbg_on = debug_st_pending_enabled();
        if dbg_on {
            self.native_see_through.debug_stats.calls += 1;
            if self.native_see_through.debug_stats.calls % 20_000 == 0 {
                let s = &self.native_see_through.debug_stats;
                eprintln!(
                    "[st-pending] calls={} fast_hits={} fast_view_hits={} slow={} check_dm_vis={} key_misses={} inner={} may_need={} mat={}",
                    s.calls, s.fast_hits, s.fast_view_hits, s.slow_calls,
                    s.check_dm_vis_true, s.key_misses, s.inner_calls, s.may_need_true, s.materialized
                );
            }
        }
        // Ultra-fast path: when tile generation, dimensions, lighting-derived
        // below links, reachable pending/movable epochs, and DM vis state are
        // unchanged since the last check, skip all world-wide setup.
        if self.native_see_through.fast_valid
            && self.native_see_through.fast_below_from_lights_only
            && self.native_see_through.chunk_cache_gen == st_gen
            && self.native_see_through.chunk_cache_dims == dims
            && self.native_see_through.resolved_key_gen == st_gen
            && self.native_see_through.resolved_key_dims == dims
            && self.native_see_through.fast_dm_rev == self.vis.dm_revision
            && self.native_see_through.fast_pending_global == self.pending_insert_epoch
            && self
                .native_see_through
                .resolved_key_pending_z
                .iter()
                .all(|&(bz, ep)| self.pending_insert_epoch_at(bz) == ep)
            && self
                .native_see_through
                .fast_movable_z
                .iter()
                .all(|&(bz, ep)| self.dm_vis_movable_epoch_at(bz) == ep)
        {
            if dbg_on {
                self.native_see_through.debug_stats.fast_hits += 1;
            }
            if !self.native_see_through.fast_any_below_link
                || (!self.native_see_through.fast_any_pending_below
                    && !self.native_see_through.resolved_key_check_dm_vis)
            {
                return;
            }
            if !include_clients {
                let Some((x, y, z, view)) = extra_view else {
                    return;
                };
                if usize::from(z) >= self.native_see_through.resolved_key_below.len()
                    || self.native_see_through.resolved_key_below[usize::from(z)].is_none()
                {
                    return;
                }
                let Some(w) = self.world.as_ref() else {
                    return;
                };
                let (ox, oy, rw, rh) = w.cache_rect(x, y, view);
                let nw = rw.min(width.saturating_sub(ox));
                let nh = rh.min(height.saturating_sub(oy));
                if nw == 0 || nh == 0 {
                    return;
                }
                let norm = (ox, oy, z, nw, nh);
                if !self.native_see_through.resolved_views.insert(norm) {
                    if dbg_on {
                        self.native_see_through.debug_stats.fast_view_hits += 1;
                    }
                    return;
                }
                let below_cached = std::mem::take(&mut self.native_see_through.resolved_key_below);
                let check_dm_vis = self.native_see_through.resolved_key_check_dm_vis;
                self.resolve_pending_native_see_through_rects_inner(
                    vm,
                    &[norm],
                    true,
                    Some(&below_cached),
                    check_dm_vis,
                );
                self.native_see_through.resolved_key_below = below_cached;
                return;
            }
            let epoch = self.native_see_through.resolve_epoch;
            let below_cached = std::mem::take(&mut self.native_see_through.resolved_key_below);
            let mut rects = std::mem::take(&mut self.native_see_through.scratch_rects_in);
            rects.clear();
            for c in &mut self.clients {
                if !c.sent_refresh {
                    continue;
                }
                let Some(rect) = c.cache else {
                    continue;
                };
                if c.pending_st_checked_epoch == epoch && c.pending_st_cache_seen == Some(rect) {
                    continue;
                }
                c.pending_st_checked_epoch = epoch;
                c.pending_st_cache_seen = Some(rect);
                let (ox, oy, z0, rw, rh) = rect;
                let x_end = ox.saturating_add(rw).min(width);
                let y_end = oy.saturating_add(rh).min(height);
                if z0 >= depth || ox >= x_end || oy >= y_end {
                    continue;
                }
                if below_cached.get(usize::from(z0)).copied().flatten().is_none() {
                    continue;
                }
                let norm = (ox, oy, z0, x_end - ox, y_end - oy);
                if self.native_see_through.resolved_views.insert(norm) {
                    rects.push(norm);
                }
            }
            if let Some((x, y, z, view)) = extra_view
                && z < depth
                && below_cached.get(usize::from(z)).copied().flatten().is_some()
                && let Some(w) = self.world.as_ref()
            {
                let (ox, oy, rw, rh) = w.cache_rect(x, y, view);
                let nw = rw.min(width.saturating_sub(ox));
                let nh = rh.min(height.saturating_sub(oy));
                if nw > 0 && nh > 0 {
                    let norm = (ox, oy, z, nw, nh);
                    if self.native_see_through.resolved_views.insert(norm) {
                        rects.push(norm);
                    }
                }
            }
            if !rects.is_empty() {
                let check_dm_vis = self.native_see_through.resolved_key_check_dm_vis;
                self.resolve_pending_native_see_through_rects_inner(
                    vm,
                    &rects,
                    true,
                    Some(&below_cached),
                    check_dm_vis,
                );
            }
            rects.clear();
            self.native_see_through.scratch_rects_in = rects;
            self.native_see_through.resolved_key_below = below_cached;
            return;
        }
        if dbg_on {
            self.native_see_through.debug_stats.slow_calls += 1;
        }
        self.refresh_native_st_tile_cache(tiles, dims);
        if !self.native_see_through.level_may_have_st.iter().any(|&v| v) {
            let nst = &mut self.native_see_through;
            nst.resolve_epoch = 0;
            nst.resolved_key_gen = st_gen;
            nst.resolved_key_dims = dims;
            nst.resolved_key_pending_z.clear();
            nst.fast_movable_z.clear();
            nst.fast_valid = true;
            nst.fast_below_from_lights_only = true;
            nst.fast_any_below_link = false;
            nst.fast_any_pending_below = false;
            nst.resolved_key_check_dm_vis = false;
            nst.fast_dm_rev = self.vis.dm_revision;
            nst.fast_pending_global = self.pending_insert_epoch;
            return;
        }
        if !include_clients {
            let Some((_, _, ez, _)) = extra_view else {
                return;
            };
            if ez >= depth || !self.native_see_through.level_may_have_st[usize::from(ez)] {
                return;
            }
        }
        let mut below_stack: [Option<u16>; 64] = [None; 64];
        let mut below_heap: Vec<Option<u16>> = Vec::new();
        let below_slice: &mut [Option<u16>] = if usize::from(depth) <= below_stack.len() {
            &mut below_stack[..usize::from(depth)]
        } else {
            below_heap.resize(usize::from(depth), None);
            &mut below_heap
        };
        let mut any_below_link = false;
        let mut below_from_lights_only = true;
        for z0 in 0..depth {
            if !self.native_see_through.level_may_have_st[usize::from(z0)] {
                continue;
            }
            let z1 = z0 + 1;
            let b = if let Some(light_b) = vm.world.light_below_z(i32::from(z1)) {
                light_b
                    .filter(|&b| b >= 1 && b <= depth && b != z1)
                    .map(|b| b - 1)
            } else {
                below_from_lights_only = false;
                crate::engine::level::see_through::below_z(vm, z1)
                    .map(|b| b - 1)
                    .filter(|&b| b < depth)
            };
            if b.is_some() {
                any_below_link = true;
            }
            below_slice[usize::from(z0)] = b;
        }
        if !any_below_link {
            let nst = &mut self.native_see_through;
            nst.resolve_epoch = 0;
            nst.resolved_key_gen = st_gen;
            nst.resolved_key_dims = dims;
            nst.resolved_key_below.clear();
            nst.resolved_key_below.extend_from_slice(below_slice);
            nst.resolved_key_pending_z.clear();
            nst.fast_movable_z.clear();
            nst.fast_valid = below_from_lights_only;
            nst.fast_below_from_lights_only = below_from_lights_only;
            nst.fast_any_below_link = false;
            nst.fast_any_pending_below = false;
            nst.resolved_key_check_dm_vis = false;
            nst.fast_dm_rev = self.vis.dm_revision;
            nst.fast_pending_global = self.pending_insert_epoch;
            return;
        }
        if !include_clients
            && let Some((_, _, ez, _)) = extra_view
            && below_slice[usize::from(ez)].is_none()
        {
            return;
        }
        let mut any_pending_below = false;
        let mut any_dm_turf_below = false;
        let mut reachable_stack: [u16; 64] = [0; 64];
        let mut reachable_len = 0usize;
        let mut reachable_heap: Vec<u16> = Vec::new();
        for z0 in 0..depth {
            let Some(mut cur) = below_slice[usize::from(z0)] else {
                continue;
            };
            let mut hops = 0u16;
            loop {
                if !any_pending_below && self.pending_objects.has_z(cur) {
                    any_pending_below = true;
                }
                if !any_dm_turf_below && self.vis.dm_turf_holder_zs.contains_key(&cur) {
                    if self
                        .vis
                        .dm_turfs
                        .range((cur, 0, 0, 0)..=(cur, u16::MAX, u16::MAX, u32::MAX))
                        .any(|&(_, _, _, id)| self.dm_holder_may_reach_pending(id, below_slice))
                    {
                        any_dm_turf_below = true;
                    }
                }
                let seen = if reachable_heap.is_empty() {
                    reachable_stack[..reachable_len].contains(&cur)
                } else {
                    reachable_heap.contains(&cur)
                };
                if !seen {
                    if reachable_heap.is_empty() && reachable_len < reachable_stack.len() {
                        reachable_stack[reachable_len] = cur;
                        reachable_len += 1;
                    } else {
                        if reachable_heap.is_empty() {
                            reachable_heap.extend_from_slice(&reachable_stack[..reachable_len]);
                        }
                        reachable_heap.push(cur);
                    }
                }
                hops += 1;
                if hops >= depth || !self.native_see_through.level_may_have_st[usize::from(cur)] {
                    break;
                }
                let Some(next_b) = below_slice[usize::from(cur)] else {
                    break;
                };
                cur = next_b;
            }
        }
        let reachable_slice: &[u16] = if reachable_heap.is_empty() {
            &reachable_stack[..reachable_len]
        } else {
            &reachable_heap
        };
        let has_dm_edge = !self.vis.holders.is_empty() && self.has_pending_vis_edge(vm);
        let any_dm_movable_below = if has_dm_edge && !self.vis.by_movable.is_empty() {
            let cache_hit = {
                let nst = &self.native_see_through;
                nst.below_movable_cache_valid
                    && nst.below_movable_cache_rev == self.vis.by_movable_revision
                    && nst.below_movable_cache_z.len() == reachable_slice.len()
                    && nst
                        .below_movable_cache_z
                        .iter()
                        .zip(reachable_slice.iter())
                        .all(|(&(bz, mep, pep), &rbz)| {
                            bz == rbz
                                && self.dm_vis_movable_epoch_at(bz) == mep
                                && self.pending_insert_epoch_at(bz) == pep
                        })
            };
            if !cache_hit {
                let mut holders_below = std::mem::take(&mut self.native_see_through.below_movable_holders);
                holders_below.clear();
                for (&obj, holders) in &self.vis.by_movable {
                    let on_reachable = self
                        .world
                        .as_ref()
                        .and_then(|w| w.objects.get(obj))
                        .is_some_and(|o| reachable_slice.contains(&o.z))
                        || self
                            .pending_objects
                            .bucket_of(obj)
                            .is_some_and(|b| reachable_slice.contains(&b.z()));
                    if on_reachable {
                        holders_below.extend_from_slice(holders);
                    }
                }
                let nst = &mut self.native_see_through;
                let p_epochs = &self.pending_insert_epoch_by_z;
                let m_epochs = &self.dm_vis_movable_epoch_by_z;
                nst.below_movable_holders = holders_below;
                nst.below_movable_cache_valid = true;
                nst.below_movable_cache_rev = self.vis.by_movable_revision;
                nst.below_movable_cache_z.clear();
                for &bz in reachable_slice {
                    nst.below_movable_cache_z.push((
                        bz,
                        m_epochs.get(usize::from(bz)).copied().unwrap_or(0),
                        p_epochs.get(usize::from(bz)).copied().unwrap_or(0),
                    ));
                }
            }
            self.native_see_through
                .below_movable_holders
                .iter()
                .any(|&h| self.dm_holder_may_reach_pending(h, below_slice))
        } else {
            false
        };
        let check_dm_vis = has_dm_edge && (any_dm_turf_below || any_dm_movable_below);
        if dbg_on && check_dm_vis {
            self.native_see_through.debug_stats.check_dm_vis_true += 1;
        }
        if !any_pending_below && !check_dm_vis {
            let nst = &mut self.native_see_through;
            let p_epochs = &self.pending_insert_epoch_by_z;
            let m_epochs = &self.dm_vis_movable_epoch_by_z;
            nst.resolve_epoch = 0;
            nst.resolved_key_gen = st_gen;
            nst.resolved_key_dims = dims;
            nst.resolved_key_below.clear();
            nst.resolved_key_below.extend_from_slice(below_slice);
            nst.resolved_key_pending_z.clear();
            nst.fast_movable_z.clear();
            for &bz in reachable_slice {
                nst.resolved_key_pending_z
                    .push((bz, p_epochs.get(usize::from(bz)).copied().unwrap_or(0)));
                nst.fast_movable_z
                    .push((bz, m_epochs.get(usize::from(bz)).copied().unwrap_or(0)));
            }
            nst.fast_valid = below_from_lights_only;
            nst.fast_below_from_lights_only = below_from_lights_only;
            nst.fast_any_below_link = true;
            nst.fast_any_pending_below = false;
            nst.resolved_key_check_dm_vis = false;
            nst.fast_dm_rev = self.vis.dm_revision;
            nst.fast_pending_global = self.pending_insert_epoch;
            return;
        }
        let key_matches = {
            let nst = &self.native_see_through;
            nst.resolve_epoch != 0
                && nst.resolved_key_gen == st_gen
                && nst.resolved_key_dims == dims
                && nst.resolved_key_below.as_slice() == below_slice
                && nst.resolved_key_check_dm_vis == check_dm_vis
                && nst.resolved_key_pending_z.len() == reachable_slice.len()
                && nst
                    .resolved_key_pending_z
                    .iter()
                    .zip(reachable_slice.iter())
                    .all(|(&(bz, ep), &rbz)| bz == rbz && self.pending_insert_epoch_at(bz) == ep)
                && (!check_dm_vis
                    || (nst.resolved_key_dm_rev == self.vis.dm_revision
                        && nst.resolved_key_pending_global == self.pending_insert_epoch
                        && nst.resolved_key_movable_z.len() == reachable_slice.len()
                        && nst
                            .resolved_key_movable_z
                            .iter()
                            .zip(reachable_slice.iter())
                            .all(|(&(bz, ep), &rbz)| {
                                bz == rbz && self.dm_vis_movable_epoch_at(bz) == ep
                            })))
        };
        if !key_matches {
            if dbg_on {
                self.native_see_through.debug_stats.key_misses += 1;
            }
            let nst = &mut self.native_see_through;
            let p_epochs = &self.pending_insert_epoch_by_z;
            let m_epochs = &self.dm_vis_movable_epoch_by_z;
            nst.resolve_epoch = nst.resolve_epoch.wrapping_add(1).max(1);
            nst.resolved_views.clear();
            nst.resolved_key_gen = st_gen;
            nst.resolved_key_dims = dims;
            nst.resolved_key_below.clear();
            nst.resolved_key_below.extend_from_slice(below_slice);
            nst.resolved_key_check_dm_vis = check_dm_vis;
            nst.resolved_key_pending_z.clear();
            for &bz in reachable_slice {
                nst.resolved_key_pending_z
                    .push((bz, p_epochs.get(usize::from(bz)).copied().unwrap_or(0)));
            }
            nst.resolved_key_dm_rev = self.vis.dm_revision;
            nst.resolved_key_pending_global = self.pending_insert_epoch;
            nst.resolved_key_movable_z.clear();
            if check_dm_vis {
                for &bz in reachable_slice {
                    nst.resolved_key_movable_z
                        .push((bz, m_epochs.get(usize::from(bz)).copied().unwrap_or(0)));
                }
            }
        }
        {
            let nst = &mut self.native_see_through;
            let m_epochs = &self.dm_vis_movable_epoch_by_z;
            nst.fast_movable_z.clear();
            for &bz in reachable_slice {
                nst.fast_movable_z
                    .push((bz, m_epochs.get(usize::from(bz)).copied().unwrap_or(0)));
            }
            nst.fast_valid = below_from_lights_only;
            nst.fast_below_from_lights_only = below_from_lights_only;
            nst.fast_any_below_link = true;
            nst.fast_any_pending_below = any_pending_below;
            nst.fast_dm_rev = self.vis.dm_revision;
            nst.fast_pending_global = self.pending_insert_epoch;
        }
        let epoch = self.native_see_through.resolve_epoch;
        let mut rects = std::mem::take(&mut self.native_see_through.scratch_rects_in);
        rects.clear();
        if include_clients {
            for c in &mut self.clients {
                if !c.sent_refresh {
                    continue;
                }
                let Some(rect) = c.cache else {
                    continue;
                };
                if c.pending_st_checked_epoch == epoch && c.pending_st_cache_seen == Some(rect) {
                    continue;
                }
                c.pending_st_checked_epoch = epoch;
                c.pending_st_cache_seen = Some(rect);
                let (ox, oy, z0, rw, rh) = rect;
                let x_end = ox.saturating_add(rw).min(width);
                let y_end = oy.saturating_add(rh).min(height);
                if z0 >= depth || ox >= x_end || oy >= y_end {
                    continue;
                }
                if below_slice[usize::from(z0)].is_none() {
                    continue;
                }
                let norm = (ox, oy, z0, x_end - ox, y_end - oy);
                if self.native_see_through.resolved_views.insert(norm) {
                    rects.push(norm);
                }
            }
        }
        if let Some((x, y, z, view)) = extra_view
            && z < depth
            && below_slice[usize::from(z)].is_some()
            && let Some(w) = self.world.as_ref()
        {
            let (ox, oy, rw, rh) = w.cache_rect(x, y, view);
            let nw = rw.min(width.saturating_sub(ox));
            let nh = rh.min(height.saturating_sub(oy));
            if nw > 0 && nh > 0 {
                let norm = (ox, oy, z, nw, nh);
                if self.native_see_through.resolved_views.insert(norm) {
                    rects.push(norm);
                }
            }
        }
        if rects.is_empty() {
            self.native_see_through.scratch_rects_in = rects;
            return;
        }
        self.resolve_pending_native_see_through_rects_inner(
            vm,
            &rects,
            true,
            Some(below_slice),
            check_dm_vis,
        );
        rects.clear();
        self.native_see_through.scratch_rects_in = rects;
    }

    fn resolve_pending_native_see_through_rects(
        &mut self,
        vm: &Vm<'_>,
        initial_rects: Vec<(u16, u16, u16, u16, u16)>,
        follow_dm_vis: bool,
    ) -> bool {
        let _stage = crate::serve_samples::WireStage::NativeSeeThroughPending.time();
        let _span = crate::slow_tick::span("native_see_through_pending");
        if self.pending_objects.is_empty() || initial_rects.is_empty() {
            return false;
        }
        let Some(tiles) = vm.world.tiles.as_deref().filter(|t| t.see_through.active()) else {
            return false;
        };
        let Some(dims) = self.world.as_ref().map(|w| (w.width, w.height, w.depth)) else {
            return false;
        };
        self.refresh_native_st_tile_cache(tiles, dims);
        let check_dm_vis = follow_dm_vis && !self.vis.holders.is_empty() && self.has_pending_vis_edge(vm);
        self.resolve_pending_native_see_through_rects_inner(vm, &initial_rects, follow_dm_vis, None, check_dm_vis)
    }

    fn resolve_pending_native_see_through_rects_inner(
        &mut self,
        vm: &Vm<'_>,
        initial_rects: &[(u16, u16, u16, u16, u16)],
        _follow_dm_vis: bool,
        below_cache: Option<&[Option<u16>]>,
        check_dm_vis: bool,
    ) -> bool {
        if self.pending_objects.is_empty() || initial_rects.is_empty() {
            return false;
        }
        let Some(tiles) = vm.world.tiles.as_deref().filter(|t| t.see_through.active()) else {
            return false;
        };
        let Some((width, height, depth)) = self.world.as_ref().map(|w| (w.width, w.height, w.depth)) else {
            return false;
        };
        let below0 = |z0: u16| {
            if let Some(cache) = below_cache {
                cache.get(usize::from(z0)).copied().flatten()
            } else {
                crate::engine::level::see_through::below_z(vm, z0 + 1)
                    .map(|b| b - 1)
                    .filter(|&b| b < depth)
            }
        };
        let mut materialized_any = false;
        let dbg_on = debug_st_pending_enabled();
        if dbg_on {
            self.native_see_through.debug_stats.inner_calls += 1;
        }
        let mut visited_rects = std::mem::take(&mut self.native_see_through.scratch_visited);
        visited_rects.clear();
        let mut rects = std::mem::take(&mut self.native_see_through.scratch_rects);
        rects.clear();
        rects.extend(
            initial_rects
                .iter()
                .map(|&(ox, oy, z0, rw, rh)| (ox, oy, z0, rw, rh, 0)),
        );
        let mut projected = std::mem::take(&mut self.native_see_through.scratch_projected);
        let mut dm_vis_rects = std::mem::take(&mut self.native_see_through.scratch_dm_vis);
        while !rects.is_empty() && !self.pending_objects.is_empty() {
            projected.clear();
            dm_vis_rects.clear();
            while let Some((ox, oy, z0, rw, rh, hops)) = rects.pop() {
                if z0 >= depth || rw == 0 || rh == 0 || hops > depth {
                    continue;
                }
                let x_end = ox.saturating_add(rw).min(width);
                let y_end = oy.saturating_add(rh).min(height);
                if ox >= x_end || oy >= y_end {
                    continue;
                }
                if !self
                    .native_see_through
                    .level_may_have_st
                    .get(usize::from(z0))
                    .copied()
                    .unwrap_or(false)
                {
                    continue;
                }
                let Some(bz0) = below0(z0) else {
                    continue;
                };
                if !visited_rects.is_empty() || !rects.is_empty() || hops > 0 {
                    if !visited_rects.insert((ox, oy, z0, x_end - ox, y_end - oy)) {
                        continue;
                    }
                }
                // Fast negative check: skip tile inspection when no reachable level below
                // has any pending objects in a chunk that can project through the chain
                // starting at `z0` (or DM vis holders when `check_dm_vis`).
                let mut may_need = false;
                if check_dm_vis {
                    let mut cur = bz0;
                    let mut d_hops = 0u16;
                    loop {
                        if self.pending_objects.has_in_rect(cur, ox, oy, x_end, y_end)
                            || self.vis.dm_turf_holder_zs.contains_key(&cur)
                            || !self.vis.by_movable.is_empty()
                        {
                            may_need = true;
                            break;
                        }
                        d_hops += 1;
                        if d_hops >= depth
                            || !self
                                .native_see_through
                                .level_may_have_st
                                .get(usize::from(cur))
                                .copied()
                                .unwrap_or(false)
                        {
                            break;
                        }
                        let Some(next_bz) = below0(cur) else {
                            break;
                        };
                        cur = next_bz;
                    }
                } else {
                    let mut chain_stack = [(0u16, 0u16); 16];
                    let mut chain_len = 0usize;
                    let mut chain_heap: Vec<(u16, u16)> = Vec::new();
                    let mut prev = z0;
                    let mut cur = bz0;
                    let mut d_hops = 0u16;
                    let mut any_pending_on_chain = false;
                    let mut any_whole = false;
                    loop {
                        if self.pending_objects.has_z(cur) {
                            any_pending_on_chain = true;
                            if self.pending_objects.has_whole_z(cur) {
                                any_whole = true;
                            }
                        }
                        if chain_heap.is_empty() && chain_len < chain_stack.len() {
                            chain_stack[chain_len] = (prev, cur);
                            chain_len += 1;
                        } else {
                            if chain_heap.is_empty() {
                                chain_heap.extend_from_slice(&chain_stack[..chain_len]);
                            }
                            chain_heap.push((prev, cur));
                        }
                        d_hops += 1;
                        if d_hops >= depth
                            || !self
                                .native_see_through
                                .level_may_have_st
                                .get(usize::from(cur))
                                .copied()
                                .unwrap_or(false)
                        {
                            break;
                        }
                        let Some(next_bz) = below0(cur) else {
                            break;
                        };
                        prev = cur;
                        cur = next_bz;
                    }
                    if any_pending_on_chain {
                        let chain: &[(u16, u16)] = if chain_heap.is_empty() {
                            &chain_stack[..chain_len]
                        } else {
                            &chain_heap
                        };
                        let cx0 = ox >> PENDING_CHUNK_SHIFT;
                        let cy0 = oy >> PENDING_CHUNK_SHIFT;
                        let cx1 = (x_end - 1) >> PENDING_CHUNK_SHIFT;
                        let cy1 = (y_end - 1) >> PENDING_CHUNK_SHIFT;
                        'chunks: for cy in cy0..=cy1 {
                            for cx in cx0..=cx1 {
                                if !any_whole
                                    && !chain
                                        .iter()
                                        .any(|&(_, lz)| self.pending_objects.has_chunk(lz, cx, cy))
                                {
                                    continue;
                                }
                                for &(uz, lz) in chain {
                                    let (has_st, scanned) = tiles.chunk_has_see_through_with_ring(
                                        uz,
                                        cx,
                                        cy,
                                        width,
                                        height,
                                        &mut self.native_see_through.dense_chunk_masks,
                                        &mut self.native_see_through.chunk_has_st_ring,
                                    );
                                    #[cfg(test)]
                                    {
                                        self.test_native_st_tile_scans += scanned;
                                    }
                                    #[cfg(not(test))]
                                    let _ = scanned;
                                    if !has_st {
                                        break;
                                    }
                                    if self.pending_objects.has_chunk(lz, cx, cy)
                                        || self.pending_objects.has_whole_z(lz)
                                    {
                                        may_need = true;
                                        break 'chunks;
                                    }
                                }
                            }
                        }
                    }
                }
                if !may_need {
                    continue;
                }
                if dbg_on {
                    self.native_see_through.debug_stats.may_need_true += 1;
                }
                if visited_rects.is_empty() {
                    visited_rects.insert((ox, oy, z0, x_end - ox, y_end - oy));
                }
                let (bounds, scanned) = tiles.see_through_projected_bounds(
                    z0,
                    ox,
                    oy,
                    x_end,
                    y_end,
                    width,
                    height,
                    &mut self.native_see_through.dense_chunk_masks,
                );
                #[cfg(test)]
                {
                    self.test_native_st_tile_scans += scanned;
                }
                #[cfg(not(test))]
                let _ = scanned;
                if let Some((px0, py0, px1, py1)) = bounds {
                    if self.pending_objects.has_in_rect(bz0, px0, py0, px1, py1) {
                        projected.push((bz0, px0, py0, px1, py1));
                    }
                    if check_dm_vis
                        && (self.vis.dm_turf_holder_zs.contains_key(&bz0)
                            || !self.vis.by_movable.is_empty())
                    {
                        dm_vis_rects.push((bz0, px0, py0, px1, py1));
                    }
                    if below0(bz0).is_some()
                        && self
                            .native_see_through
                            .level_may_have_st
                            .get(usize::from(bz0))
                            .copied()
                            .unwrap_or(false)
                    {
                        rects.push((px0, py0, bz0, px1 - px0, py1 - py0, hops + 1));
                    }
                }
            }
            if !projected.is_empty() {
                let mut ids = Vec::new();
                for &(bz0, px0, py0, px1, py1) in &projected {
                    ids.extend(self.pending_objects.take_rect(bz0, px0, py0, px1, py1));
                }
                if !ids.is_empty() {
                    #[cfg(test)]
                    {
                        self.test_native_st_materialized += ids.len();
                    }
                    if dbg_on {
                        self.native_see_through.debug_stats.materialized += ids.len() as u64;
                    }
                    self.materialize_pending_ids(vm, ids);
                    materialized_any = true;
                }
            }
            if check_dm_vis && !dm_vis_rects.is_empty() && !self.pending_objects.is_empty() {
                let mut queue = Vec::new();
                if let Some(w) = self.world.as_ref() {
                    for &(bz0, px0, py0, px1, py1) in &dm_vis_rects {
                        if self.vis.dm_turf_holder_zs.contains_key(&bz0) {
                            let last_x = px1 - 1;
                            for row in py0..py1 {
                                queue.extend(
                                    self.vis
                                        .dm_turfs
                                        .range((bz0, row, px0, 0)..=(bz0, row, last_x, u32::MAX))
                                        .map(|&(_, _, _, id)| id),
                                );
                            }
                        }
                        if !self.vis.by_movable.is_empty() {
                            for obj in w.objects.in_rect(px0, py0, px1 - px0, py1 - py0, bz0) {
                                if let Some(holders) = self.vis.by_movable.get(&obj.object_id) {
                                    queue.extend_from_slice(holders);
                                }
                            }
                        }
                    }
                }
                if !queue.is_empty() {
                    let (turfs, movables, st_cells) = self.collect_pending_vis_targets_from_queue(vm, queue);
                    if self.materialize_pending_vis_targets(vm, turfs, movables) {
                        materialized_any = true;
                    }
                    for (sx, sy, sz) in st_cells {
                        rects.push((sx, sy, sz, 1, 1, 0));
                    }
                }
            }
        }
        visited_rects.clear();
        rects.clear();
        projected.clear();
        dm_vis_rects.clear();
        self.native_see_through.scratch_visited = visited_rects;
        self.native_see_through.scratch_rects = rects;
        self.native_see_through.scratch_projected = projected;
        self.native_see_through.scratch_dm_vis = dm_vis_rects;
        materialized_any
    }

    fn resolve_pending_vis_zs(&mut self, vm: &Vm<'_>, extra_view: Option<(u16, u16, u16, Viewport)>) {
        self.resolve_pending_vis_zs_inner(vm, extra_view, true);
    }

    fn resolve_pending_vis_zs_inner(
        &mut self,
        vm: &Vm<'_>,
        extra_view: Option<(u16, u16, u16, Viewport)>,
        run_native_see_through: bool,
    ) {
        if self.pending_objects.is_empty() {
            return;
        }
        if run_native_see_through {
            self.resolve_pending_native_see_through(vm, extra_view, true);
        }
        if self.pending_objects.is_empty() || self.vis.holders.is_empty() {
            return;
        }
        if self.capture_dir.is_some() {
            let mut needed_zs = Vec::new();
            for holder in self.vis.holders.values() {
                if let VisPlace::Turf(_, _, z) = holder.place
                    && self.pending_objects.has_z(z)
                    && !needed_zs.contains(&z)
                {
                    needed_zs.push(z);
                }
                for item in &holder.items {
                    match *item {
                        VisEntry::Turf { z, .. } if self.pending_objects.has_z(z) => {
                            if !needed_zs.contains(&z) {
                                needed_zs.push(z);
                            }
                        }
                        VisEntry::Movable(id) => {
                            if let Some(bucket) = self.pending_objects.bucket_of(id)
                                && !needed_zs.contains(&bucket.z())
                            {
                                needed_zs.push(bucket.z());
                            }
                        }
                        _ => {}
                    }
                }
            }
            needed_zs.sort_unstable();
            for z in needed_zs {
                self.resolve_pending_objects_for_z(vm, z);
            }
            return;
        }
        if !self.has_pending_vis_edge(vm) {
            return;
        }
        // Only resolve pending chunks/movables reachable from a viewer's visible
        // cache, HUD/self/held movables, or a newly entered cache rect. Unviewed
        // levels and far-away chunks stay deferred until viewed.
        let mut iteration = 0usize;
        loop {
            let epoch = self.vis_pending_epoch;
            let dirty_indices: Vec<usize> = self.clients.iter().enumerate()
                .filter_map(|(i, c)| {
                    let dirty = iteration > 0
                        || extra_view.is_some()
                        || c.pending_vis_checked_epoch != epoch
                        || c.pending_vis_cache_seen != c.cache
                        || c.pending_vis_self_seen != c.self_mob
                        || c.pending_vis_held_len != c.held_by_object.len()
                        || c.pending_vis_hud_len != c.hud_by_object.len()
                        || c.pending_vis_refresh_seen != c.sent_refresh;
                    dirty.then_some(i)
                })
                .collect();
            if dirty_indices.is_empty() && extra_view.is_none() {
                break;
            }
            #[cfg(test)]
            {
                self.test_vis_pending_client_scans += dirty_indices.len();
            }
            let mut queue: Vec<u32> = Vec::new();
            {
                let world = self.world.as_ref();
                let state = &*self.vis;
                let collect_map = |c: &MapLink| -> Vec<u32> {
                    if c.sent_refresh {
                        c.visible_dm_vis_holders(state, world)
                    } else {
                        let mut out = Vec::new();
                        if let Some(id) = c.self_mob
                            && let Some(holders) = state.by_movable.get(&id)
                        {
                            out.extend_from_slice(holders);
                        }
                        if !state.by_movable.is_empty() {
                            if state.by_movable.len() < c.hud_by_object.len() {
                                for (id, holders) in &state.by_movable {
                                    if c.hud_by_object.contains_key(id) {
                                        out.extend_from_slice(holders);
                                    }
                                }
                            } else {
                                for &id in c.hud_by_object.keys() {
                                    if let Some(holders) = state.by_movable.get(&id) {
                                        out.extend_from_slice(holders);
                                    }
                                }
                            }
                        }
                        out
                    }
                };
                if !self.capture_serial && dirty_indices.len() > 1 {
                    let mut dirty_mask = vec![false; self.clients.len()];
                    for &i in &dirty_indices {
                        dirty_mask[i] = true;
                    }
                    let links: Vec<_> = self.clients.iter_mut().enumerate()
                        .filter(|(i, _)| dirty_mask[*i])
                        .map(|(_, c)| std::sync::Mutex::new((&mut c.map, Vec::<u32>::new())))
                        .collect();
                    vm.engine.jobs.run_link_jobs(&self.link_workers, links.len(), |k| {
                        let mut slot = links[k].lock().unwrap();
                        slot.1 = collect_map(slot.0);
                    });
                    for slot in links {
                        queue.extend(slot.into_inner().unwrap().1);
                    }
                } else {
                    for &i in &dirty_indices {
                        queue.extend(collect_map(&self.clients[i].map));
                    }
                }
                if let Some((x, y, z, view)) = extra_view
                    && let Some(w) = world
                {
                    let (ox, oy, rw, rh) = w.cache_rect(x, y, view);
                    let rw = rw.min(w.width.saturating_sub(ox));
                    let rh = rh.min(w.height.saturating_sub(oy));
                    if rw > 0 && rh > 0 {
                        if state.dm_turf_holder_zs.contains_key(&z) {
                            let last_x = ox + rw - 1;
                            for row in oy..oy + rh {
                                queue.extend(
                                    state
                                        .dm_turfs
                                        .range((z, row, ox, 0)..=(z, row, last_x, u32::MAX))
                                        .map(|&(_, _, _, id)| id),
                                );
                            }
                        }
                        if !state.by_movable.is_empty() {
                            for obj in w.objects.in_rect(ox, oy, rw, rh, z) {
                                if let Some(holders) = state.by_movable.get(&obj.object_id) {
                                    queue.extend_from_slice(holders);
                                }
                            }
                        }
                    }
                }
            }
            for &i in &dirty_indices {
                let c = &mut self.clients[i];
                c.pending_vis_checked_epoch = epoch;
                c.pending_vis_cache_seen = c.cache;
                c.pending_vis_self_seen = c.self_mob;
                c.pending_vis_held_len = c.held_by_object.len();
                c.pending_vis_hud_len = c.hud_by_object.len();
                c.pending_vis_refresh_seen = c.sent_refresh;
            }
            let (turfs, movables, st_cells) = self.collect_pending_vis_targets_from_queue(vm, queue);
            let mut progressed = self.materialize_pending_vis_targets(vm, turfs, movables);
            if !st_cells.is_empty() && !self.pending_objects.is_empty() {
                let st_rects = st_cells.into_iter().map(|(sx, sy, sz)| (sx, sy, sz, 1, 1)).collect();
                progressed |= self.resolve_pending_native_see_through_rects(vm, st_rects, false);
            }
            if !progressed {
                break;
            }
            if !self.has_pending_vis_edge(vm) {
                break;
            }
            iteration += 1;
        }
    }

    fn resolve_tiles(&mut self, vm: &Vm<'_>, (x, y, z): (u16, u16, u16), view: Viewport, pixel: [i16; 4]) {
        self.resolve_pending_objects_for_view(vm, (x, y, z), view, pixel);
        self.resolve_pending_vis_for_view(vm, (x, y, z), view);
        if !self.pending_tiles.any() { return; }
        let Some(world) = self.world.as_ref() else { return };
        let (ox, oy, w, h) = world.cache_rect(x, y, view);
        let (w, h) = (w.min(world.width.saturating_sub(ox)), h.min(world.height.saturating_sub(oy)));
        let mut cells = self.pending_tiles.drain_view(z, ox, oy, w, h);
        let eye = world.draw_view_offset(x, y, view, pixel);
        for anchor in world.objects.remote_in_rect(eye, z) {
            cells.extend(self.pending_tiles.drain_view(z, anchor.x, anchor.y, 1, 1));
        }
        self.resolve_pending_cells(vm, cells);
    }

    fn resolve_pending_cells(&mut self, vm: &Vm<'_>, cells: Vec<(u32, bool)>) {
        let Some(world) = self.world.as_mut() else { return };
        let Some(tiles) = vm.world.tiles.as_deref() else { return };
        let mut fresh = Vec::new();
        let mut retry = Vec::new();
        for (turf, exact) in cells {
            let missed = vm.icon_store.missed_ordinals();
            let Some(cell) = vm_turf_cell(vm, world, turf) else { continue };
            let area = tiles.area_of(turf)
                .and_then(|a| ensure_live_area(vm, &self.config.resources, world, a, &mut fresh))
                .unwrap_or(0xffff);
            let key = if exact {
                None
            } else {
                tiles.look(turf).map(|k| (k, vm.world.liquid_visual_key(vm, turf)))
            };
            let appid = if let Some(id) = key.and_then(|k| self.pending_tiles.looks.get(&k).copied()) {
                world.appids.acquire(id);
                id
            } else {
                let Some(body) = map_body(vm, &self.config.resources, world, turf, 0, &mut fresh) else { continue };
                let (id, _, reused) = world.intern_appearance(body);
                if reused { fresh.push(id); }
                if let Some(key) = key {
                    world.appids.acquire(id);
                    self.pending_tiles.looks.insert(key, id);
                }
                id
            };
            if let Some(previous) = world.turf_appid_at_cell(cell) {
                world.release_appearance(previous);
            }
            world.set_turf_appid(cell, appid);
            world.set_visual_appid(turf, appid);
            world.set_turf_id(cell, turf);
            world.set_turf_area_index(cell, area);
            if vm.icon_store.missed_ordinals() != missed { retry.push(turf); }
        }
        for id in fresh { self.invalidate_appid(id); }
        if !retry.is_empty() {
            self.declare_vm_resources(vm);
            for turf in retry { self.apply_visual_mutation(vm, turf); }
        }
    }

    /// Flush visually dirty liquid cells and sea-level updates to the wire scene.
    /// Runs before `flush_vm_object_deltas` and `flush_vis_contents` so both direct
    /// viewers and stacked-level look-down (`vis_contents`) pick up updated liquid
    /// overlays without mutating DM `turf.overlays`.
    pub(crate) fn flush_liquid_visuals(&mut self, vm: &Vm<'_>) {
        let Some(reg) = vm.world.liquids.get() else {
            return;
        };
        if !reg.borrow().has_visual_dirty() {
            return;
        }
        let start = std::time::Instant::now();
        let (cells, sea_levels) = reg.borrow_mut().take_visual_dirty();
        let Some(world_dims) = self.world.as_ref().map(|w| (w.width, w.height, w.depth)) else {
            return;
        };
        let has_tiles = vm.world.tiles.is_some();
        let mut to_refresh: Vec<(u16, u16, u16)> = Vec::new();

        if !sea_levels.is_empty() {
            let (w, h, d) = world_dims;
            for z in sea_levels {
                if z < 1 || z > d {
                    continue;
                }
                if has_tiles {
                    let masks = reg.borrow().sea_chunk_masks(z);
                    for ((cx, cy), bits) in masks {
                        self.pending_tiles.mark_chunk_mask(z, cx, cy, w, h, bits);
                    }
                    for i in 0..self.clients.len() {
                        let Some((cx, cy, cz, cw, ch)) = self.clients[i].cache else {
                            continue;
                        };
                        if !self.clients[i].sent_refresh || cz + 1 != z {
                            continue;
                        }
                        let right = cx.saturating_add(cw).min(w);
                        let top = cy.saturating_add(ch).min(h);
                        for row in cy..top {
                            for col in cx..right {
                                if vm.world.liquid_is_sea_cell(vm, col + 1, row + 1, z) {
                                    to_refresh.push((col + 1, row + 1, z));
                                }
                            }
                        }
                    }
                } else {
                    for y in 1..=h {
                        for x in 1..=w {
                            if vm.world.liquid_is_sea_cell(vm, x, y, z) {
                                to_refresh.push((x, y, z));
                            }
                        }
                    }
                }
            }
        }

        for (x, y, z) in cells {
            if x < 1
                || y < 1
                || z < 1
                || x > world_dims.0
                || y > world_dims.1
                || z > world_dims.2
            {
                continue;
            }
            if has_tiles {
                let cached = self
                    .clients
                    .iter()
                    .any(|c| c.may_cache_cell(x - 1, y - 1, z - 1));
                if !cached {
                    self.pending_tiles.mark_liquid(z, x, y);
                    continue;
                }
            }
            to_refresh.push((x, y, z));
        }

        let mut refreshed = 0usize;
        if !to_refresh.is_empty() {
            to_refresh.sort_unstable();
            to_refresh.dedup();
            if has_tiles {
                for &(x, y, z) in &to_refresh {
                    let _ = self.pending_tiles.drain_view(z - 1, x - 1, y - 1, 1, 1);
                }
            }
            refreshed = self.refresh_liquid_tiles(vm, &to_refresh);
        }

        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        reg.borrow_mut().record_visual_flush(refreshed, elapsed_ms);
    }

    fn refresh_liquid_tiles(&mut self, vm: &Vm<'_>, coords: &[(u16, u16, u16)]) -> usize {
        let mut refreshed = 0usize;
        let mut fresh = Vec::new();
        let mut retry = Vec::new();
        let mut updates: Vec<((u16, u16, u16), u32, u32, u32, Option<u32>)> = Vec::new();
        {
            let Some(world) = self.world.as_mut() else {
                return 0;
            };
            let tiles = vm.world.tiles.as_deref();
            for &(x, y, z) in coords {
                let Some(turf) = (if tiles.is_some() {
                    Some(crate::engine::tiles::tile_id(x, y, z))
                } else {
                    vm.turf_at(i32::from(x), i32::from(y), i32::from(z))
                }) else {
                    continue;
                };
                let Some(cell) = vm_turf_cell(vm, world, turf) else {
                    continue;
                };
                let missed = vm.icon_store.missed_ordinals();
                let area = if let Some(tiles) = tiles {
                    tiles
                        .area_of(turf)
                        .and_then(|a| {
                            ensure_live_area(vm, &self.config.resources, world, a, &mut fresh)
                        })
                        .unwrap_or(0xffff)
                } else {
                    vm.heap()
                        .loc_of(turf)
                        .filter(|&loc| live_object_kind(vm, loc) == Some(0x0b))
                        .and_then(|a| {
                            ensure_live_area(vm, &self.config.resources, world, a, &mut fresh)
                        })
                        .unwrap_or(0xffff)
                };
                let previous_area = world.turf_area_index_at_cell(cell).unwrap_or(0xffff);
                let area_appid = world.area_appids.get(area);
                let look_key = tiles
                    .and_then(|t| t.look(turf))
                    .map(|k| (k, vm.world.liquid_visual_key(vm, turf)));
                let appid = if let Some(id) = look_key
                    .and_then(|k| self.pending_tiles.looks.get(&k).copied())
                {
                    world.appids.acquire(id);
                    id
                } else {
                    let Some(body) =
                        map_body(vm, &self.config.resources, world, turf, 0, &mut fresh)
                    else {
                        continue;
                    };
                    let (id, _, reused) = world.intern_appearance(body);
                    if reused {
                        fresh.push(id);
                    }
                    if let Some(k) = look_key {
                        world.appids.acquire(id);
                        self.pending_tiles.looks.insert(k, id);
                    }
                    id
                };
                let previous = world.turf_appid_at_cell(cell);
                if previous == Some(appid) {
                    world.release_appearance(appid);
                } else {
                    if let Some(prev) = previous {
                        world.release_appearance(prev);
                    }
                    world.set_turf_appid(cell, appid);
                }
                world.set_visual_appid(turf, appid);
                world.set_turf_id(cell, turf);
                world.set_turf_area_index(cell, area);
                if vm.icon_store.missed_ordinals() != missed {
                    retry.push(turf);
                }
                if previous != Some(appid) || area != previous_area {
                    if let Some((wx, wy, wz)) = world.cell_wire_coords(cell) {
                        updates.push(((wx, wy, wz), cell as u32, appid, area, area_appid));
                        refreshed += 1;
                    }
                }
            }
        }
        for id in fresh {
            self.invalidate_appid(id);
        }
        if !updates.is_empty()
            && let Some(world) = self.world.as_ref()
        {
            for ((wx, wy, wz), cell, appid, area, area_appid) in updates {
                self.map_journal.cell(
                    &mut self.clients,
                    &world.appearances,
                    (wx, wy, wz),
                    cell,
                    appid,
                    area,
                    area_appid,
                );
            }
        }
        if !retry.is_empty() {
            self.declare_vm_resources(vm);
            for turf in retry {
                self.apply_visual_mutation(vm, turf);
            }
        }
        refreshed
    }

    /// A newly visible large object can introduce a turf for which there has
    /// never been a grid refresh. Resolve its pending look before taking the
    /// immutable scene used by the link workers.
    pub(crate) fn flush_vm_object_deltas(&mut self, vm: &Vm<'_>) {
        if self.pending_tiles.any() && let Some(world) = &self.world {
            let mut pending = Vec::new();
            for &id in &self.changed_objects {
                if world.objects.has_draw_bounds(id) && let Some(o) = world.objects.get(id) {
                    pending.extend(self.pending_tiles.drain_view(o.z, o.x, o.y, 1, 1));
                }
            }
            if !pending.is_empty() { self.resolve_pending_cells(vm, pending); }
        }
        self.flush_object_deltas();
    }

    /// Send the movable changes collected since the last flush to every
    /// connection that holds or can now see them. Connections that have not had
    /// their world burst get nothing: the burst reads the scene as it is then.
    pub fn flush_object_deltas(&mut self) {
        let mut changed = std::mem::take(&mut self.changed_objects);
        let mut deleted = std::mem::take(&mut self.deleted_objects);
        if changed.is_empty() && deleted.is_empty() {
            return;
        }
        changed.sort_unstable();
        changed.dedup();
        deleted.sort_unstable();
        deleted.dedup();
        let Some(world) = self.world.as_ref() else { return };
        let changed: Arc<[u32]> = changed.into();
        let deleted: Arc<[u32]> = deleted.into();
        let scene = self.clients.iter().any(|c| c.plan.is_some()).then(|| Arc::new(world.send_snapshot()));
        for c in &mut self.clients {
            if !c.sent_refresh { continue; }
            if let Some(scene) = &scene {
                for id in deleted.iter() { c.unhold(*id); }
                if c.project_objects(world, Some(&changed)) {
                    c.pending_vis_checked_epoch = 0;
                }
                let (scene, changed, deleted) = (scene.clone(), changed.clone(), deleted.clone());
                c.publish(move |link| link.object_deltas(&scene, &changed, &deleted));
            } else {
                let touched_before = c.vis_touched.len();
                c.object_deltas(world,&changed,&deleted);
                if c.vis_touched.len() != touched_before {
                    c.pending_vis_checked_epoch = 0;
                }
            }
        }
    }

    /// Send the image-only child records whose look changed. This runs after
    /// image frames have been flushed: a fresh image names its children in
    /// `0x0033` before their obj/mob records go out, and a republished overlay
    /// has no client provenance until that frame arrives.
    pub fn flush_image_child_deltas(&mut self) {
        if self.changed_image_children.is_empty() {
            return;
        }
        self.changed_image_children.sort_unstable();
        self.changed_image_children.dedup();
        let Some(world) = self.world.as_ref() else {
            self.changed_image_children.clear();
            return;
        };
        // Take the list so the client loop can borrow `self` mutably. A visual
        // mutation arriving during this send is queued for the next pass.
        let objects: Vec<(u32,u32)> = self.changed_image_children.drain(..)
            .filter_map(|id| Some((id, *self.image_child_looks.current.get(&id)?))).collect();
        if !objects.is_empty() && self.clients.iter().any(|c| c.sent_refresh) {
            self.map_journal.publish_version(&mut self.clients, world, WireWorld::send_snapshot, move |link, scene| {
                if link.sent_refresh { link.sync_image_children(scene, &objects); }
            });
        }
    }

    fn apply_world_resize(&mut self, vm: &Vm<'_>) {
        let Some(world) = self.world.as_mut() else { return };
        let old_xy = (world.width, world.height);
        let old_depth = world.depth;
        if !world.resize_from_vm(vm) {
            return;
        }
        self.notify_world_resize(old_xy, old_depth);
    }

    fn notify_world_resize(&mut self, old_xy: (u16, u16), old_depth: u16) {
        let Some((new_w, new_h, new_depth)) = self.world.as_ref().map(|w| (w.width, w.height, w.depth)) else {
            return;
        };
        let new_xy = (new_w, new_h);
        let xy_changed = new_xy != old_xy;
        let z_shrunk = new_depth < old_depth;
        if xy_changed || z_shrunk {
            let pure_growth = new_xy.0 >= old_xy.0 && new_xy.1 >= old_xy.1 && !z_shrunk;
            let single_axis_growth = pure_growth && ((new_xy.0 > old_xy.0) ^ (new_xy.1 > old_xy.1));
            if pure_growth {
                // Keep vis holders without a full-heap VM rescan; only flat turf
                // cell IDs inside VisEntry::Turf change when XY grows.
                self.vis.rebase_turf_cells(new_xy.0, new_xy.1);
                let w = u32::from(new_xy.0);
                let h = u32::from(new_xy.1);
                for holder in self.dm_vis.values_mut() {
                    for entry in &mut holder.items {
                        if let VisEntry::Turf { cell, x, y, z } = entry {
                            *cell = (u32::from(*z) * h + u32::from(*y)) * w + u32::from(*x);
                        }
                    }
                }
                self.native_see_through.invalidate();
            } else {
                // Drop holders and items on cropped tiles or levels.
                self.dm_vis.clear();
                self.clear_native_see_through(true);
                self.vis = Default::default();
                self.vis_revision_seen = 0;
                self.vis_scanned = false;
                self.vis_pending_epoch = self.vis_pending_epoch.wrapping_add(1).max(1);
                self.vis_has_pending_edge = None;
            }
            let world = self.world.as_ref().unwrap();
            if xy_changed {
                let mut any_active = false;
                for client in &mut self.clients {
                    client.pending_vis_checked_epoch = 0;
                    client.pending_st_checked_epoch = 0;
                    client.pending_st_cache_seen = None;
                    if !client.sent_refresh {
                        continue;
                    }
                    any_active = true;
                    let viewport = client.viewport_in(world);
                    let pos = (client.player_x, client.player_y, client.player_z);
                    if pos.0 < world.width && pos.1 < world.height && pos.2 < world.depth {
                        let (ox, oy, w, h) = world.cache_rect(pos.0, pos.1, viewport);
                        let new_cache = (ox, oy, pos.2, w, h);
                        if !single_axis_growth || client.cache != Some(new_cache) {
                            client.note_pending_cache(world, pos, viewport);
                            client.note_area_bindings();
                            if client.plan.is_some() {
                                client.cache = Some(new_cache);
                                client.cache_centre = Some(pos);
                                client.project_objects(world, None);
                            }
                        }
                    } else if client.plan.is_some() {
                        client.cache = None;
                    }
                }
                if any_active {
                    self.map_journal.publish_version(
                        &mut self.clients,
                        world,
                        WireWorld::send_snapshot,
                        move |link, scene| {
                            link.handle_world_resize(scene, old_xy, single_axis_growth);
                        },
                    );
                }
            } else {
                for client in &mut self.clients {
                    if !client.sent_refresh {
                        continue;
                    }
                    if client.player_z >= world.depth
                        || client.cache.is_some_and(|(_, _, z, _, _)| z >= world.depth)
                    {
                        client.cache = None;
                        client.publish(|link| { link.cache = None; link.view_sent = None; });
                    }
                }
            }
        }
        if crate::net::trace("map") {
            eprintln!("[map] world resized");
        }
    }

    fn apply_visual_mutation(&mut self, vm: &Vm<'_>, object: u32) {
        let trace = crate::net::trace("map");
        let Some(kind) = live_object_kind(vm, object) else {
            if trace { eprintln!("[map] visual={object} no kind"); }
            return;
        };
        match kind {
            0x08 | 0x09 => return self.refresh_movable(vm, object),
            0x0a | 0x0b => {}
            _ => {
                if trace { eprintln!("[map] visual={object} ignored kind={kind:#x}"); }
                return;
            }
        }
        let config = Arc::clone(&self.config);
        let Some(world) = self.world.as_mut() else { return };
        let cell = vm_turf_cell(vm, world, object);
        let old_appid = world.visual_appid(object)
            .or_else(|| cell.and_then(|cell| world.turf_appid_at_cell(cell)));
        if trace {
            eprintln!("[map] visual={object} kind={kind:#x} old={old_appid:?} cell={cell:?}");
        }
        // Stock republishes an area's appearance silently in a world with no
        // visible area cells; there is no post-login frame for the minimal area
        // probe, so keep its id stable and only refresh the cached body.
        if kind == 0x0b {
            // Weather and other plane overlays live on the area appearance
            // (`area.overlays`). Keeping the old id and silently replacing its
            // cached body leaves every connected client with the old area, so
            // publish a fresh area body in the map's 0x00f1 binding section.
            let Some(index) = world.area_index.get(&object).copied() else {
                return;
            };
            let Some(old_area_appid) = world.area_appids.get(index) else {
                return;
            };
            let mut fresh = Vec::new();
            let Some(body) = map_body(vm, &config.resources, world, object, 0, &mut fresh) else { return };
            let (appid, _, recycled) = world.intern_appearance(body);
            world.release_appearance(old_area_appid);
            world.area_appids.set(index, appid);
            world.set_visual_appid(object, appid);
            for id in fresh {
                self.invalidate_appid(id);
            }
            if recycled {
                self.invalidate_appid(appid);
            }
            let Some(world) = self.world.as_ref() else { return };
            self.map_journal.area(&mut self.clients, &world.appearances, index, appid);
            return;
        }
        let Some(cell) = cell else { return };
        let Some(old_appid) = old_appid else { return };
        let area_object = vm.heap().loc_of(object)
            .filter(|&loc| live_object_kind(vm, loc) == Some(0x0b));
        let mut fresh = Vec::new();
        let area = match area_object {
            Some(area) => {
                let Some(index) = ensure_live_area(vm, &config.resources, world, area, &mut fresh) else { return };
                index
            }
            None => 0xffff,
        };
        let previous_area = world.turf_area_index_at_cell(cell).unwrap_or(0xffff);
        let area_appid = world.area_appids.get(area);
        let Some(probe) = map_body(vm, &config.resources, world, object, 0, &mut fresh) else { return };
        let (appid, _, recycled) = world.intern_appearance(probe);
        if !fresh.is_empty() {
            for id in fresh {
                self.invalidate_appid(id);
            }
        }
        let Some(world) = self.world.as_mut() else { return };
        // A turf replaced in place (ChangeTurf) is a new object in the same cell.
        world.set_turf_id(cell, object);
        let previous = world.turf_appid_at_cell(cell).unwrap_or(old_appid);
        if appid == previous {
            // Interning acquired a second use of the id this cell already has.
            world.release_appearance(appid);
        } else {
            world.release_appearance(previous);
            world.set_turf_appid(cell, appid);
        }
        world.set_visual_appid(object, appid);
        world.set_turf_area_index(cell, area);
        if appid == previous && area == previous_area {
            return;
        }
        let Some((x, y, z)) = world.cell_wire_coords(cell) else { return };
        if recycled {
            self.invalidate_appid(appid);
        }
        let Some(world) = self.world.as_ref() else { return };
        self.map_journal.cell(&mut self.clients, &world.appearances, (x,y,z), cell as u32, appid, area, area_appid);
        if trace {
            eprintln!("[map] turf={object} appid={appid} cell={cell} previous={previous}");
        }
    }

    /// A visual var changed on a movable: rebuild its appearance and queue the
    /// record for the connections that see it.
    fn refresh_movable(&mut self, vm: &Vm<'_>, object: u32) {
        if let Some(bucket) = self.pending_objects.bucket_of(object)
            && !self.image_child_looks.current.contains_key(&object)
            && !self.clients.iter().any(|c| c.image_children.contains_key(&object))
        {
            if let PendingBucket::Chunk(z, _, _) = bucket
                && super::wire::is_potentially_wide(vm, object)
            {
                if self.z_has_viewer(z) {
                    self.resolve_pending_object(vm, object);
                } else {
                    self.defer_pending_object(object, PendingBucket::WholeZ(z));
                }
            }
            return;
        }
        let config = Arc::clone(&self.config);
        let Some(world) = self.world.as_mut() else { return };
        let Some(current) = world.objects.get(object).cloned() else {
            return self.refresh_image_child(vm, object);
        };
        let mut fresh = Vec::new();
        let Some(probe) = map_body(vm, &config.resources, world, object, 0, &mut fresh) else { return };
        let dir = vm_dir(vm, object).unwrap_or(current.dir);
        let pixel = super::wire::pixel_offsets(vm, object);
        let (appid, _, recycled) = world.intern_appearance(probe);
        for id in fresh {
            self.invalidate_appid(id);
        }
        let Some(world) = self.world.as_mut() else { return };
        if appid == current.appid {
            world.release_appearance(appid);
            if dir == current.dir && pixel == current.pixel {
                if world.refresh_draw_bounds(vm, &config.resources, object) {
                    self.changed_objects.push(object);
                }
                return;
            }
        } else {
            world.release_appearance(current.appid);
        }
        world.objects.update(object, |o| {
            o.appid = appid;
            o.dir = dir;
            o.pixel = pixel;
        });
        world.refresh_draw_bounds(vm, &config.resources, object);
        if recycled {
            self.invalidate_appid(appid);
        }
        self.changed_objects.push(object);
    }

    /// A visual var changed on an atom that has no map record because it is
    /// published only as a `client.images` child. Rebuild its look under a new
    /// appid and queue the per-client record update; `sync_image_children` sends
    /// it to the links that still hold the child. This is the TG radial hover
    /// path: `MouseEntered` sets `radial_slice_focus` on such a child.
    fn refresh_image_child(&mut self, vm: &Vm<'_>, object: u32) {
        let Some(kind @ (0x08 | 0x09)) = live_object_kind(vm, object) else { return };
        let is_image_child = self.clients.iter()
            .any(|c| c.image_children.contains_key(&object));
        let was_image_child = self.image_child_looks.current.contains_key(&object);
        if !is_image_child && !was_image_child {
            return;
        }
        let config = Arc::clone(&self.config);
        let Some(world) = self.world.as_mut() else { return };
        let mut fresh = Vec::new();
        let Some(probe) = map_body(vm, &config.resources, world, object, 0, &mut fresh) else { return };
        let (appid, _, recycled) = world.intern_appearance(probe);
        for id in fresh {
            self.invalidate_appid(id);
        }
        let Some(world) = self.world.as_mut() else { return };
        if !self.image_child_looks.replace(object, appid, world) { return; }
        if recycled {
            self.invalidate_appid(appid);
        }
        self.changed_image_children.push(object);
        if crate::net::trace("map") {
            eprintln!("[map] image child visual={object} kind={kind:#x} appid={appid}");
        }
    }

    /// Put a movable where the VM says it is: on a turf it is (or becomes) a
    /// map record; inside a container or in nullspace it leaves the map.
    fn place_movable(&mut self, vm: &Vm<'_>, object: u32) {
        let Some(kind @ (0x08 | 0x09)) = live_object_kind(vm, object) else {
            self.drop_pending_object(object);
            return;
        };
        let Some(player_id) = self.world.as_ref().map(|w| w.player.object_id) else { return };
        let coords = vm_movable_wire_coords(vm, object);
        if object == player_id {
            // The boot preview mob only exists as a self record.
            if let Some((x, y, z)) = coords
                && let Some(world) = self.world.as_mut()
            {
                world.player.x = x;
                world.player.y = y;
                world.player.z = z;
            }
            return;
        }
        let Some((x, y, z)) = coords else {
            self.drop_pending_object(object);
            if let Some(world) = self.world.as_mut()
                && let Some(old) = world.objects.remove(object)
            {
                world.release_appearance(old.appid);
                if !self.clients.is_empty() {
                    self.changed_objects.push(object);
                }
            }
            return;
        };
        let already_placed = self.world.as_ref().is_some_and(|w| w.objects.get(object).is_some());
        if !already_placed {
            let bucket = self.pending_bucket_for(vm, object, x, y, z);
            let viewed = match bucket {
                PendingBucket::WholeZ(bz) => self.z_has_viewer(bz),
                PendingBucket::Chunk(bz, _, _) => self.cell_has_viewer(x, y, bz),
            };
            if !viewed {
                self.defer_pending_object(object, bucket);
                return;
            }
        }
        self.drop_pending_object(object);
        self.place_movable_at(vm, object, kind, x, y, z);
    }

    fn place_movable_now(&mut self, vm: &Vm<'_>, object: u32) {
        let Some(kind @ (0x08 | 0x09)) = live_object_kind(vm, object) else { return };
        let Some(player_id) = self.world.as_ref().map(|w| w.player.object_id) else { return };
        let Some((x, y, z)) = vm_movable_wire_coords(vm, object) else { return };
        if object == player_id {
            if let Some(world) = self.world.as_mut() {
                world.player.x = x;
                world.player.y = y;
                world.player.z = z;
            }
            return;
        }
        self.place_movable_at(vm, object, kind, x, y, z);
    }

    fn place_movable_at(&mut self, vm: &Vm<'_>, object: u32, kind: u8, x: u16, y: u16, z: u16) {
        let config = Arc::clone(&self.config);
        let Some(world) = self.world.as_mut() else { return };
        let dir = vm_dir(vm, object).unwrap_or(2);
        let pixel = super::wire::pixel_offsets(vm, object);
        if let Some(current) = world.objects.get(object) {
            if (current.x, current.y, current.z, current.dir, current.pixel) != (x, y, z, dir, pixel) {
                let pos_changed = (current.x, current.y, current.z) != (x, y, z);
                world.objects.update(object, |o| {
                    o.x = x;
                    o.y = y;
                    o.z = z;
                    o.dir = dir;
                    o.pixel = pixel;
                });
                world.refresh_draw_bounds(vm, &config.resources, object);
                self.changed_objects.push(object);
                if pos_changed && self.vis.by_movable.contains_key(&object) {
                    self.bump_dm_vis_movable_epoch_at(z);
                    // Moving an existing movable cannot change whether any DM vis edge
                    // targets a pending object; bump epoch without clearing `vis_has_pending_edge`.
                    self.vis_pending_epoch = self.vis_pending_epoch.wrapping_add(1).max(1);
                }
            } else if world.refresh_draw_bounds(vm, &config.resources, object) {
                self.changed_objects.push(object);
            }
            return;
        }
        let mut fresh = Vec::new();
        let Some(probe) = map_body(vm, &config.resources, world, object, 0, &mut fresh) else { return };
        let (appid, _, recycled) = world.intern_appearance(probe);
        for id in fresh {
            self.invalidate_appid(id);
        }
        let Some(world) = self.world.as_mut() else { return };
        let (reference, key) = world.refs.ensure(Table::for_kind(kind), object);
        world.objects.insert(WireObject { pixel, object_id: object, appid, x, y, z, dir, kind, reference, key });
        world.refresh_draw_bounds(vm, &config.resources, object);
        if recycled {
            self.invalidate_appid(appid);
        }
        self.changed_objects.push(object);
        if self.vis.by_movable.contains_key(&object) {
            self.bump_dm_vis_movable_epoch_at(z);
            self.vis_pending_epoch = self.vis_pending_epoch.wrapping_add(1).max(1);
        }
        if crate::net::trace("map") {
            eprintln!("[map] placed object={object} appid={appid} ref={reference} key={key}");
        }
    }

    fn apply_deleted_mutation(&mut self, object: u32) {
        if self.drop_pending_object(object) {
            self.image_child_looks.remove(object);
            if let Some(world) = self.world.as_mut() {
                world.visual_appids.remove(&object);
            }
            if !self.clients.is_empty() {
                self.deleted_objects.push(object);
            }
            return;
        }
        let Some(world) = self.world.as_mut() else { return };
        let had_object = if let Some(old) = world.objects.remove(object) {
            world.release_appearance(old.appid);
            true
        } else {
            false
        };
        world.refs.release(object);
        world.visual_appids.remove(&object);
        self.image_child_looks.remove(object);
        if had_object || !self.clients.is_empty() {
            self.deleted_objects.push(object);
        }
    }

    fn apply_moved_mutation(
        &mut self,
        vm: &Vm<'_>,
        resources: &[ResourceFile],
        id: u32,
        from: Option<u32>,
        to: Option<u32>,
    ) {
        if self
            .dm_vis
            .get(&id)
            .is_some_and(|h| h.items.iter().any(|it| matches!(it, VisEntry::Turf { .. })))
        {
            self.native_see_through.dm_vis_dirty = true;
        }
        self.place_movable(vm, id);
        // The input path already sent this connection the movement frames.
        if self.key_moved_mobs.remove(&id) {
            return;
        }
        // Only a connection following its own mob needs the step/teleport
        // frames below. All other map records were updated by place_movable.
        if !self.has_self_mob(id) {
            return;
        }
        // A one-tile move of a client's own mob is player movement, even when it
        // came from a VM verb (TG's keyDown/keyUp -> keyLoop -> `mob.Move()`)
        // rather than the built-in arrow keys. It needs the animated movement
        // frames; only jumps and coalesced multi-tile moves are teleports.
        let (Some(to), Some(step_dir)) = (to, moved_step_dir(vm, from, to)) else {
            self.apply_teleport_mutation(vm, id);
            return;
        };
        // TG's verb-driven Move() can end on a cardinal facing after a diagonal
        // journal entry. Publish the VM result so the tick's resync has no
        // direction left to correct with a second same-tile worldstate.
        let dir = published_move_dir(vm, id, step_dir);
        let connections: Vec<u64> = self.clients.iter()
            .filter(|c| c.sent_refresh && c.self_mob == Some(id))
            .map(|c| c.conn_id)
            .collect();
        if connections.is_empty() {
            return;
        }
        for connection in connections {
            self.prepare_moved_mob(vm, resources, connection, id, dir);
            self.apply_moved_mob(vm, connection, id, to, dir);
        }
        // `apply_moved_mob` marks the move for the duplicate-suppression set;
        // this journal entry is that move, so the marker has served its purpose.
        self.key_moved_mobs.remove(&id);
    }

    /// A connection's own mob moved without an arrow key: send the compact
    /// teleport frames to that connection only. Everyone else sees the mob
    /// through `flush_object_deltas`.
    fn apply_teleport_mutation(&mut self, vm: &Vm<'_>, id: u32) {
        if !self.has_self_mob(id) {
            return;
        }
        // Inside a container the view sync follows the outermost turf instead.
        let Some(pos) = vm_movable_wire_coords(vm, id) else { return };
        let mob_mapped = crate::net::wire::mob_has_map_appearance(vm, id);
        // A full-cache teleport marks its destination as already sent. Resolve
        // lazy terrain and unviewed-chunk movables before either the serial send or its worker snapshot.
        if self.pending_tiles.any() || !self.pending_objects.is_empty() {
            for i in 0..self.clients.len() {
                let c = &self.clients[i];
                if c.sent_refresh && c.self_mob == Some(id)
                    && let Some(world) = self.world.as_ref()
                {
                    let view = c.viewport_in(world);
                    let pixel = c.view.as_ref().map_or([0; 4], |v| v.eye_state.pixel);
                    self.resolve_tiles(vm, pos, view, pixel);
                }
            }
        }
        self.teleport_own_mob(id, pos, mob_mapped);
    }

    /// The teleport frames for every connection whose own mob is `id`, now at
    /// `(x, y, z)`. The `0x0008` header and the `0x0007` carry the clamped
    /// view origin against what this connection was last sent, and the
    /// record is what they carried.
    fn teleport_own_mob(&mut self, id: u32, (x, y, z): (u16, u16, u16), mob_mapped: bool) {
        let Some(world) = self.world.as_ref() else { return };
        for c in &mut self.clients {
            if !c.sent_refresh || c.self_mob != Some(id) {
                continue;
            }
            if c.plan.is_some() {
                let view = c.viewport_in(world);
                c.project_position(x,y,z);
                if let Some(view) = c.view.as_mut() { view.mob_mapped = mob_mapped; }
                c.project_follow(world,x,y,z,view);
                c.project_objects(world,None);
            }
            let eye = c.view.as_ref().map(|v| v.eye);
            c.publish_eye_scene(world, eye, move |link,scene| link.teleport(scene,id,(x,y,z),mob_mapped));
        }
    }

    /// Send the `0x00c7`/`0x006c` frame pair for a VM `flick()`. Screen atoms
    /// resolve through this client's live HUD snapshot; map atoms through the
    /// records this client holds. Both frames must name the same record
    /// ref/key and appearance id, or DreamSeeker ignores the flick.
    pub fn send_flick(&mut self, targets: &[u32], object: u32, kind: u8, effect: &FlickIcon) {
        if let [single] = targets {
            if let Some(idx) = self.client_index_by_vm(*single) {
                let world = self.world.as_ref();
                let c = &mut self.clients[idx];
                if !c.sent_refresh {
                    if matches!(c.phase, Phase::Active | Phase::StartingClient)
                        && c.pending_flicks.len() < 64
                    {
                        c.pending_flicks.push((object, kind, effect.clone()));
                    }
                    return;
                }
                if c.plan.is_some() {
                    let scene = world.map(WireWorld::send_snapshot);
                    let effect = effect.clone();
                    c.publish(move |link| link.flick(scene.as_ref(), object, kind, &effect));
                } else {
                    c.flick(world, object, kind, effect);
                }
            }
            return;
        }
        let world = self.world.as_ref();
        for c in &mut self.clients {
            if !targets.is_empty() && !c.vm_client.is_some_and(|id| targets.contains(&id)) {
                continue;
            }
            if !c.sent_refresh {
                if matches!(c.phase, Phase::Active | Phase::StartingClient)
                    && c.pending_flicks.len() < 64
                {
                    c.pending_flicks.push((object, kind, effect.clone()));
                }
                continue;
            }
            if c.plan.is_some() {
                let scene=world.map(WireWorld::send_snapshot);
                let effect = effect.clone();
                c.publish(move |link| link.flick(scene.as_ref(), object, kind, &effect));
            } else { c.flick(world, object, kind, effect); }
        }
    }

    /// Send `0x00f0` for every object whose animate() step list changed, and the
    /// current list to every client that started holding an animated object since
    /// the last call. Each new step's before and after appearances are built from the
    /// VM fields recorded at that step: with the HUD builder for a client's screen
    /// atom, the image builder for an `/image`, and the animation-step builder
    /// otherwise. Unlike a normal map record, the latter keeps a movable's pixel
    /// offsets in the appearance, as DD's effective appearance does. A client
    /// step carries its private desktop appearance, including verbs and cursor.
    pub fn send_animations(
        &mut self,
        vm: &Vm<'_>,
        updates: Vec<crate::runtime::animate::AnimUpdate>,
        image_updates: &HashMap<u64, Vec<(u64, super::images::WireImage)>>,
    ) {
        use super::animate::{AnimInput, AnimStepInput, WireAnimStep};
        // DD subtracts its saved tick clock, which is also world.time. During
        // the main tick a zero-delay step starts at this same clock value.
        let now = vm.world.time.get();
        let send_time = now;
        let config = Arc::clone(&self.config);
        let prepare_span = crate::slow_tick::span("anim_prepare_looks");
        let prepared = self.prepare_recorded_looks(vm, updates.iter()
            .filter(|update| update.cause != crate::runtime::animate::UpdateCause::Pruned)
            .flat_map(|update| {
            let object = update.object;
            update.steps.iter().flat_map(move |step| {
                [(step.from.as_deref(), step.from_filters.as_deref()),
                 (step.to.as_deref(), step.to_filters.as_deref())].into_iter().filter_map(move |(fields, filters)| {
                    let fields = fields?;
                    let historical = filters.and_then(|f| f.iter().rev().find(|(id, _)| *id == object));
                    Some((object, historical.map_or(fields, |(_, snapshot)| snapshot)))
                })
            })
        }));
        drop(prepare_span);
        let bodies_span = crate::slow_tick::span("anim_step_bodies");
        let mut inputs = Vec::with_capacity(updates.len());
        // Overlay ids interning recycled while step bodies were built.
        let mut fresh = Vec::new();
        // Screen atoms added during `/client/New` (before the first HUD
        // snapshot or `sent_refresh`) still belong to `AtomRole::Screen`, so
        // their cached step looks keep `screen_loc` when replayed on burst.
        let pending_screens: HashSet<u32> = if updates.is_empty() {
            HashSet::new()
        } else {
            self.clients.iter()
                .filter(|c| !c.sent_refresh)
                .filter_map(|c| c.vm_client)
                .flat_map(|client| super::wire::screen_objects(vm, client).unwrap_or_default())
                .collect()
        };
        for update in updates {
            let Some(world) = self.world.as_mut() else { return };
            let object = update.object;
            let on_hud = self.clients.iter().any(|c| c.hud_by_object.contains_key(&object))
                || pending_screens.contains(&object);
            let kind = live_object_kind(vm, object);
            let atom = matches!(kind, Some(0x08..=0x0b));
            let image = vm.is_image_object(object);
            let client = !atom && !image && vm.heap().class_of(object).is_some_and(|class| vm.class_is_client(class));
            let terrain = match kind {
                Some(0x0a) => vm_turf_wire_coords(vm, object).map(|(x, y, z)| TerrainAnimation::Turf(x, y, z)),
                Some(0x0b) => world.area_index.get(&object).copied().map(TerrainAnimation::Area),
                _ => None,
            };
            if self.terrain_animations.get(&object).copied() != terrain {
                if let Some(terrain) = terrain {
                    self.terrain_animations.insert(object, terrain);
                } else {
                    // The VM can reuse a deleted area's slot for a private image.
                    self.terrain_animations.remove(&object);
                }
            }
            let client_look = client.then(|| {
                let target = Val::object(object);
                (super::wire::live_verb_ids(vm, target), vm.field_by_name(target, "mouse_pointer_icon").unwrap_or_else(Val::null))
            });
            // Attached filters contribute steps to their owner's chain. An
            // unattached filter has no visible target.
            let animatable = atom || image || client;
            // A filter animation records both the owner's fields and its attached filters.
            let mut build = |fields: Option<&std::rc::Rc<crate::runtime::animate::StepFields>>,
                             filters: Option<&std::rc::Rc<crate::runtime::animate::FilterSnapshot>>,
                             client_matrix: Option<[f32; 6]>|
             -> Option<Vec<u8>> {
                let recorded = super::wire::RecordedAppearance {
                    vm, object, fields: fields?, filters: filters.map_or(&[][..], |f| f.as_slice()),
                };
                let owner = super::wire::AppearanceSource::recorded(&recorded, object)?;
                let snapshot = super::wire::PreparedAppearanceSource {
                    source: &recorded, object, fields: prepared.get(&(object, std::ptr::from_ref(owner) as usize)),
                };
                let mut sink = LiveOverlays::new(world);
                let body = if let Some((verbs, cursor)) = &client_look {
                    super::wire::client_appearance_body(&snapshot, &config.resources, object, verbs, *cursor,
                        super::wire::pixel_offsets(&snapshot, object), client_matrix, &mut sink)
                } else if image && !on_hud {
                    image_appearance_body(&snapshot, &config.resources, object, 0, &mut sink)
                } else if on_hud {
                    screen_appearance_body(&snapshot, &config.resources, object, &mut sink)
                } else {
                    animation_appearance_body(&snapshot, &config.resources, object, 0, &mut sink)
                };
                fresh.append(&mut sink.recycled);
                body
            };
            // A step whose uid is cached keeps its interned ids (send_animation_frames_with
            // takes them by uid), so its bodies would be built only to be dropped. A capture
            // records every input body, so it still builds them all.
            let cached = if self.capture_dir.is_none() { self.animations.cached_uids(object) } else { Default::default() };
            // A plain image body is a pure function of its fields. In a chain a step usually
            // starts from the fields the previous step ended on: reuse that body.
            let pure = image && !on_hud;
            let mut last_to: Option<(std::rc::Rc<crate::runtime::animate::StepFields>, Option<Vec<u8>>)> = None;
            let steps = if animatable {
                update.steps.iter().map(|step| {
                    let kept = cached.contains(&step.uid);
                    let from = if kept {
                        None
                    } else if let (Some((previous, body)), Some(fields), None) = (&last_to, step.from.as_ref(), step.from_filters.as_ref())
                        && (std::rc::Rc::ptr_eq(previous, fields) || previous.entries().eq(fields.entries()))
                    {
                        body.clone()
                    } else {
                        build(step.from.as_ref(), step.from_filters.as_ref(), step.client_matrices.as_ref().and_then(|m| m[0]))
                    };
                    let to = if kept { None } else {
                        build(step.to.as_ref(), step.to_filters.as_ref(), step.client_matrices.as_ref().and_then(|m| m[1]))
                    };
                    last_to = match (&step.to, &step.to_filters) {
                        (Some(fields), None) if pure && !kept => Some((std::rc::Rc::clone(fields), to.clone())),
                        _ => None,
                    };
                    (step, from, to)
                }).collect::<Vec<_>>().into_iter().map(|(step, from, to)| AnimStepInput {
                    uid: step.uid,
                    call_id: step.call_id,
                    continued: step.continued,
                    from,
                    to,
                    step: WireAnimStep {
                        from: 0xffff,
                        to: 0xffff,
                        time: step.time,
                        loops: step.loops,
                        easing: step.easing,
                        flags: step.flags,
                        start: step.start,
                        seq: step.seq,
                        tag: step.tag,
                        command: step.command.clone(),
                        slice: 0.0,
                    },
                    retain_until: step.end,
                }).collect()
            } else {
                Vec::new()
            };
            use crate::runtime::animate::UpdateCause;
            let send = match (update.cause, terrain) {
                (UpdateCause::Pruned, _) => false,
                // A bare cell needs no terminal refresh. An image anchored on the
                // turf keeps that refresh for *all* viewers of the cell, including
                // viewers to whom that image itself was never published.
                (UpdateCause::Expired, Some(TerrainAnimation::Turf(x, y, z))) =>
                    !world.objects.in_rect(x, y, 1, 1, z).is_empty() ||
                    vm_turf_cell(vm, world, object).is_some_and(|cell| self.images.held.values().any(|held|
                        held.images.iter().any(|image| image.loc_kind == 7 && image.loc_id as usize == cell))),
                _ => animatable,
            };
            inputs.push(AnimInput { object, steps, send, immediate: image });
        }
        for id in fresh {
            self.invalidate_appid(id);
        }
        drop(bodies_span);
        let _frames_span = crate::slow_tick::span("anim_frames");
        self.send_animation_frames_with(inputs, send_time, now, image_updates);
    }

    /// The VM-free half of `send_animations`, without image writes to interleave.
    #[cfg(test)]
    pub(crate) fn send_animation_frames(&mut self, inputs: Vec<super::animate::AnimInput>, send_time: f64) {
        self.send_animation_frames_with(inputs, send_time, send_time, &HashMap::new());
    }

    /// Intern the new steps' bodies and publish atom lists once per pass, or image
    /// steps once per call. A step already sent keeps its ids (by
    /// `uid`); a step retired by a new sequence keeps its ids until its animation
    /// would have finished, so an old look is not rebound while a client is still
    /// fading it. Image modifies queued for a call are sent just before that
    /// call's frame, not before the whole object's batch.
    pub(crate) fn send_animation_frames_with(
        &mut self,
        inputs: Vec<super::animate::AnimInput>,
        send_time: f64,
        now: f64,
        image_updates: &HashMap<u64, Vec<(u64, super::images::WireImage)>>,
    ) {
        use super::animate::CachedAnimStep;
        if self.capture_dir.is_some() {
            self.record_animation_inputs(send_time, now, &inputs);
        }
        // A frame may be built before a client can name its target: TG calls
        // animate() in SetElement() before show_to() publishes the holder's
        // vis_contents children. Track delivery per client, so the later replay
        // still reaches that client without duplicating a frame for clients that
        // did receive the original.
        let mut updated_calls = HashSet::new();
        // Frames from different objects are built in object order, but DD sent
        // them in the order their animate() calls ran.
        let mut outgoing: Vec<(u64, u32, AnimFrame, bool)> = Vec::new();
        let need_targets = !inputs.is_empty() || self.animations.snapshot().len() > 0;
        let targets: Arc<HashMap<_, _>> = if need_targets {
            Arc::new(self.images.held.iter_mut()
                .map(|(&conn, held)| (conn, held.animation_targets())).collect())
        } else {
            Arc::new(HashMap::new())
        };
        if let Some(world) = self.world.as_mut() {
            let _wire = crate::serve_samples::WireStage::RetiredAnimations.time();
            self.animations.prune(world, now);
        }
        for input in inputs {
            let Some(world) = self.world.as_mut() else { return };
            let object = input.object;
            let mut old: HashMap<u64, CachedAnimStep> = self.animations.take(object).into_iter()
                .map(|s| (s.uid, s)).collect();
            let mut steps: Vec<CachedAnimStep> = Vec::with_capacity(input.steps.len());
            let mut added: Vec<CachedAnimStep> = Vec::new();
            let mut recycled = Vec::new();
            for s in input.steps {
                let mut step = s.step;
                let fresh = if let Some(kept) = old.remove(&s.uid) {
                    step.from = kept.step.from;
                    step.to = kept.step.to;
                    false
                } else {
                    let from = s.from.map(|body| world.intern_appearance(body));
                    let to = s.to.map(|body| world.intern_appearance(body));
                    match (from, to) {
                        (Some((from, _, from_new)), Some((to, _, to_new))) => {
                            if from_new {
                                recycled.push(from);
                            }
                            if to_new {
                                recycled.push(to);
                            }
                            step.from = from;
                            step.to = to;
                        }
                        (Some((id, ..)), None) | (None, Some((id, ..))) => {
                            world.release_appearance(id);
                            continue;
                        }
                        (None, None) => continue,
                    }
                    true
                };
                let cached = CachedAnimStep {
                    uid: s.uid,
                    call_id: s.call_id,
                    continued: s.continued,
                    step,
                    retain_until: s.retain_until,
                };
                steps.push(cached.clone());
                if fresh {
                    added.push(cached);
                }
            }
            self.animations.retire(old.into_values(), now);
            for id in recycled {
                self.invalidate_appid(id);
            }
            if input.send {
                let frames = if steps.is_empty() {
                    vec![AnimFrame { call_id: 0, continued: false, steps: Vec::new() }]
                } else if !input.immediate || added.is_empty() {
                    // Map/screen atoms are queued once and send the complete current
                    // chain. Images retain their per-call publication below.
                    vec![AnimFrame {
                        call_id: added.first().unwrap_or(&steps[0]).call_id,
                        continued: false,
                        steps: steps.iter().map(|s| s.step.clone()).collect(),
                    }]
                } else {
                    let mut frames: Vec<AnimFrame> = Vec::new();
                    let image_links: Vec<_> = targets.values().filter(|t| t.tracks(object)).collect();
                    for cached in added {
                        // A chain built before the first viewer gets one packed replay on
                        // create. Avoid building a separate broadcast for every hidden step.
                        if !image_links.is_empty() && image_links.iter().all(|t| t.at(object, cached.call_id).is_none()) {
                            continue;
                        }
                        match frames.last_mut() {
                            Some(frame) if frame.call_id == cached.call_id => frame.steps.push(cached.step.clone()),
                            _ => frames.push(AnimFrame {
                                call_id: cached.call_id,
                                continued: cached.continued,
                                steps: vec![cached.step.clone()],
                            }),
                        }
                    }
                    frames
                };
                for frame in frames {
                    outgoing.push((frame.call_id, object, frame, input.immediate));
                }
            }
            self.animations.put(object, steps);
        }
        outgoing.sort_by_key(|&(order, _, _, _)| order);
        let mut images = self.ordered_image_frames().peekable();
        let mut batched = Vec::new();
        let flush_batched = |server: &mut Self, batch: &mut Vec<(u32, AnimFrame)>| {
            // The map pass drains dirty atoms most recently queued first.
            for (object, frame) in batch.drain(..).rev() {
                server.send_animation_to_clients(object, frame, send_time, Arc::clone(&targets));
            }
        };
        for (order, object, frame, immediate) in outgoing {
            // DD interleaves each call's look change with that call's frame:
            // the alpha 0 reset for a fade-out follows the stay step, not
            // every modify ahead of every frame. Sending whole batches by type
            // makes the client apply alpha 0 before the fade-in step it was
            // meant to start from.
            if immediate || images.peek().is_some_and(|image| image.order <= order) {
                flush_batched(self, &mut batched);
            }
            while let Some(image) = images.next_if(|image| image.order <= order) {
                self.send_image_frame(image, send_time);
            }
            if !immediate {
                batched.push((object, frame));
                continue;
            }
            self.send_image_modifies_for_calls(
                std::slice::from_ref(&frame), image_updates, &mut updated_calls,
            );
            self.send_animation_to_clients(object, frame, send_time, Arc::clone(&targets));
        }
        flush_batched(self, &mut batched);
        for image in images {
            self.send_image_frame(image, send_time);
        }
        let Some(world) = self.world.as_ref() else {
            self.map_journal.publish(&mut self.clients, |link| {
                if link.sent_refresh { link.anim_pending.clear(); }
            });
            return;
        };
        let chains = self.animations.snapshot();
        // Keep a stopped target's address until its empty frame has gone out.
        let finished: Vec<u32> = self.terrain_animations.keys().copied().filter(|id| chains.get(id).is_none()).collect();
        for id in finished { self.terrain_animations.remove(&id); }
        if chains.len() == 0 {
            self.map_journal.publish(&mut self.clients, |link| {
                if !link.sent_refresh { return; }
                link.anim_pending.clear();
                link.anim_delivered.clear();
                link.terrain_animations_seen.clear();
            });
            return;
        }
        let terrain = self.terrain_animations.clone();
        let dims = (world.width, world.height);
        self.map_journal.publish_version(&mut self.clients, &world.appearances, Clone::clone, move |link, looks| {
            // Do not drain `anim_pending` before `send_world_burst`: `link.animation`
            // drops frames while `!sent_refresh`, which would discard animations
            // queued during `/client/New` before the client has received its HUD.
            if !link.sent_refresh { return; }
            link.terrain_animations_seen.retain(|id| terrain.contains_key(id));
            let mut gained = Vec::new();
            for (&object, &address) in terrain.iter() {
                if let Some((kind, reference, _)) = address.target(link, dims.0, dims.1) {
                    if link.terrain_animations_seen.insert(object) && !link.anim_delivered.contains(&object) {
                        let cell = if kind == 1 { reference } else { 0 };
                        gained.push((kind == 1, std::cmp::Reverse(cell), object));
                    }
                } else { link.terrain_animations_seen.remove(&object); }
            }
            gained.sort_unstable(); // Area bindings first, then the cached turfs in reverse cell order.
            link.anim_pending.extend(gained.into_iter().map(|(_, _, object)| object));
            for object in std::mem::take(&mut link.anim_pending) {
                if link.anim_delivered.contains(&object) { continue; }
                if let Some(steps) = chains.get(&object) {
                    let frame = AnimFrame {
                        call_id:steps[0].call_id, continued:false,
                        steps:steps.iter().map(|s| s.step.clone()).collect(),
                    };
                    let target = terrain.get(&object).and_then(|t| t.target(link, dims.0, dims.1))
                        .or_else(|| targets.get(&link.conn_id)?.at(object, u64::MAX).map(|id| (0x0d, id, 0)));
                    link.animation(looks,object,&frame,send_time,target);
                }
            }
            link.anim_delivered.clear();
        });
    }

    /// Send the image modify frames recorded for these animation calls, just
    /// before each call's `0x00f0`. Each call is sent once even when it produced
    /// frames for more than one object.
    fn send_image_modifies_for_calls(
        &mut self,
        frames: &[AnimFrame],
        updates: &HashMap<u64, Vec<(u64, super::images::WireImage)>>,
        sent: &mut HashSet<u64>,
    ) {
        use super::images::S2C_IMAGE_MODIFY;
        let Some(world) = self.world.as_ref() else { return };
        for call_id in frames.iter().map(|frame| frame.call_id) {
            if !sent.insert(call_id) {
                continue;
            }
            let Some(frames) = updates.get(&call_id) else { continue };
            for &(conn, ref image) in frames {
                let Some(client) = self.clients.iter_mut().find(|c| c.conn_id == conn) else { continue };
                let appid = image.appid;
                let body = image.body();
                client.publish_looks(&world.appearances,move |link,looks| {
                    link.ensure_look(looks,appid);
                    link.send(S2C_IMAGE_MODIFY,&body);
                });
            }
        }
    }

    /// Send one object's list to every connection that shows it (or only `only`):
    /// its screen atom, its own mob, a map record it holds, or an image in its
    /// `client.images`. Images are named by kind `0x0d`, the image id from that
    /// client's `0x0033`, and a zero version (byond-re `ServerSendAnimateMsg`).
    fn send_animation_to_clients(
        &mut self, object: u32, frame: AnimFrame, send_time: f64,
        targets: Arc<HashMap<u64, super::images::ImageTargets>>,
    ) {
        let Some(world) = self.world.as_ref() else { return };
        if !self.clients.iter().any(|c| c.sent_refresh) { return; }
        let terrain = self.terrain_animations.get(&object).copied();
        let dims = (world.width, world.height);
        self.map_journal.publish_version(&mut self.clients, &world.appearances, Clone::clone, move |link, looks| {
            if link.sent_refresh {
                let target = terrain.and_then(|t| t.target(link, dims.0, dims.1))
                    .or_else(|| targets.get(&link.conn_id)?.at(object, frame.call_id).map(|id| (0x0d, id, 0)));
                link.animation(looks, object, &frame, send_time, target);
            }
        });
    }

    /// s2c 0x006d to each target. A sound that follows an atom names it by
    /// this client's own ref; a client that holds no record of the atom gets
    /// the play without the 0x400 atom block (DD writes its own id for every
    /// link).
    pub fn send_sound(&mut self, targets: &[u32], sound: &SoundFields) {
        self.catch_up_resource_lists(targets);
        if let [single] = targets {
            if let Some(idx) = self.client_index_by_vm(*single) {
                let c = &mut self.clients[idx];
                if !(self.lifecycle.admitted(c) || c.phase == Phase::StartingClient) {
                    return;
                }
                if c.plan.is_some() {
                    let sound = sound.clone();
                    c.publish(move |link| link.sound(&sound));
                } else {
                    c.sound(sound);
                }
            }
            return;
        }
        for c in &mut self.clients {
            if !(self.lifecycle.admitted(c) || (c.phase == Phase::StartingClient && !targets.is_empty())) {
                continue;
            }
            if !targets.is_empty() && !c.vm_client.is_some_and(|id| targets.contains(&id)) {
                continue;
            }
            if c.plan.is_some() {
                let sound = sound.clone();
                c.publish(move |link| link.sound(&sound));
            } else { c.sound(sound); }
        }
    }

    /// A whole-file push (`ftp`, `run`, `<< file`): the 0x009f offer now, the
    /// data packets as the client pulls them, like DD's FileSender.
    pub fn send_file(&mut self, targets: &[u32], res_id: u32, file_type: u8, name: &str, params: &str, data: Vec<u8>, completion: Option<u32>) {
        let mut delivered = false;
        let total = file_packet_count(data.len());
        let len = data.len();
        let packets: Vec<_> = data.chunks(FILE_PACKET).map(|chunk| Some(Arc::<[u8]>::from(chunk))).collect();
        drop(data);
        let now = Instant::now();
        let limits = self.config.client_limits.clone();
        let browser_document = completion.is_none() && !targets.is_empty()
            && matches!(params.split(';').next(), Some("##action=browse_file" | "##action=output_file"));
        for c in &mut self.clients {
            let pending_document = browser_document && c.phase == Phase::StartingClient;
            if !self.lifecycle.admitted(c) && !pending_document {
                continue;
            }
            if !targets.is_empty() && !c.vm_client.is_some_and(|id| targets.contains(&id)) {
                continue;
            }
            if !c.limits_applied {
                c.apply_limits(&limits);
            }
            let request = if let Some(id) = completion {
                let Some(request) = (0..u32::MAX).find(|req| !self.file_requests.contains_key(&(c.conn_id, *req))) else { continue };
                self.file_requests.insert((c.conn_id, request), (res_id, id, now));
                delivered = true;
                request
            } else { u32::MAX };
            let offer = file_offer(res_id, request, len, file_type, name, params);
            let transfer = (total > 1).then(|| {
                let mut transfer = Transfer::new(
                    total,
                    TransferPayload::File { packets: packets.clone(), len },
                    FILE_PACKET,
                    true,
                    now,
                );
                transfer.request = request;
                transfer
            });
            let offer = FileOffer { rid: res_id, body: offer, transfer, slots: limits.max_active_transfers };
            if pending_document {
                // Keep the bytes and the offer together in UI write order. No file
                // is registered for pulls until the accepted link gets its offer.
                let charge = offer.pending_bytes();
                let needed = c.total_queued_bytes().saturating_add(charge);
                if needed > c.out_queue_cap {
                    c.note_out_overflow("browser file", needed);
                    continue;
                }
                c.pending_ui_bytes += charge;
                c.pending_ui.push(PendingUi::BrowserFile(Box::new(offer)));
            } else {
                offer.send(c);
            }
        }
        if let Some(id) = completion.filter(|_| !delivered) {
            self.prompt_replies.push(PromptReply { id, answer: PromptAnswer::Null });
        }
    }

    /// Send unseen `0x0011` definitions before a refreshed client appearance.
    /// Stock DD's appearance sender calls ServerSendVerbMsg only for verb ids
    /// not yet sent to the connection; re-sending already-sent ids on every
    /// `client.verbs` write (or no-op toggle) floods `0x0011`.
    pub fn send_client_verb_definitions(&mut self, object: u32, ids: &[u32]) -> usize {
        let Some(client) = self.clients.iter_mut()
            .find(|c| c.vm_client == Some(object) && matches!(c.phase, Phase::StartingClient | Phase::Active))
        else {
            return 0;
        };
        if client.phase == Phase::StartingClient && !client.res_listed {
            client.constructor_verbs = ids.to_vec();
            return 0;
        }
        let mut sent = 0usize;
        if client.plan.is_some() {
            let mut to_send = Vec::new();
            for &id in ids {
                if !client.sent_verb_defs.contains(&id)
                    && self.config.verb_definitions.contains_key(&id)
                {
                    client.sent_verb_defs.insert(id);
                    to_send.push(id);
                    sent += 1;
                }
            }
            if !to_send.is_empty() {
                client.publish(move |link| {
                    for id in to_send {
                        link.ensure_verb_def(id);
                    }
                });
            }
        } else {
            for &id in ids {
                if client.sent_verb_defs.contains(&id) {
                    continue;
                }
                if let Some(frame) = self.config.verb_definitions.get(&id) {
                    client.send(0x0011, frame);
                    client.sent_verb_defs.insert(id);
                    sent += 1;
                }
            }
        }
        if sent > 0 && wire_log_enabled() {
            client.log(format!("sent {} new verb definitions", sent));
        }
        sent
    }

    /// Stamp a runtime file (browse_rsc) into the resource manifest after boot.
    /// Returns its absolute ordinal; declaration answers serve it from here.
    pub fn add_dynamic_resource(&mut self, file: &ResourceFile) -> u32 {
        let ordinal = (self.config.resources.len() + self.dynamic_resources.len()) as u32;
        self.dynamic_resources.push(file.clone());
        self.resource_ordinals.entry(file.id).or_insert(ordinal);
        ordinal
    }


    /// The absolute ordinal of a resource by content id, across the static and
    /// dynamic manifests. `None` when the bytes were never stamped.
    pub fn resource_ordinal(&self, id: u32) -> Option<u32> {
        self.resource_ordinals.get(&id).copied()
    }

    pub fn remember_sound_file(&mut self, ordinal: u32, file: u32) {
        self.sound_files.entry(ordinal).or_insert(file);
    }

    pub fn sound_query_file(&mut self, vm: &Vm<'_>, ordinal: u32) -> Val {
        if ordinal == SOUND_NO_FILE { return Val::null(); }
        if let Some(&id) = self.sound_files.get(&ordinal) {
            return Val { tag: 0x0c, data: id };
        }
        // The skin can play a manifest sound independently of DM sound output.
        let Some(file) = self.config.resources.iter().chain(&self.dynamic_resources).nth(ordinal as usize) else {
            return Val::null();
        };
        let handle = vm.icon_store.cache_keyed_file(file.name.clone(), (file.id, file.kind), Arc::clone(&file.data));
        self.sound_files.insert(ordinal, handle.data);
        handle
    }

    /// 0x00fe browse_rsc record: [ordinal u32][cache name cstring]. The client
    /// caches the file under `name` and pulls the bytes by ordinal. `targets`
    /// names the VM `/client` objects; empty means every active connection.
    ///
    /// A target first gets an incremental `0x000e` with every resource-list
    /// entry it has not seen, as stock DD appends a new resource right before
    /// naming it. Without it DreamSeeker has no such ordinal to declare back
    /// in `0x003c` and never pulls the file. Catching up per connection also
    /// covers resources first sent to another client or before this one
    /// connected (tgui's bundle for every client after the first).
    pub fn send_browse_rsc(&mut self, targets: &[u32], ordinal: u32, name: &str) {
        let body = browse_rsc(&[(ordinal, name)]);
        self.catch_up_resource_lists(targets);
        let index = ordinal as usize;
        let file = self.config.resources.get(index)
            .or_else(|| self.dynamic_resources.get(index.checked_sub(self.config.resources.len())?));
        for c in &mut self.clients {
            if targets.is_empty() || c.vm_client.is_some_and(|id| targets.contains(&id)) {
                if ui_events() && let Some(file) = file {
                    eprintln!("[ui-asset] link={} ordinal={ordinal} size={}", c.conn_id, file.data.len());
                }
                if !(self.lifecycle.admitted(c) || (c.phase == Phase::StartingClient && !targets.is_empty())) {
                    c.browser_event("refused", S2C_BROWSE_RSC, &body);
                    continue;
                }
                c.send_with_resource_size(S2C_BROWSE_RSC, &body, file.map(|f| f.data.len()));
            }
        }
    }

    /// Send each listed connection (`targets` names VM `/client`s; empty means
    /// all) the resource-list entries it has not seen, as incremental `0x000e`
    /// frames. A connection still in its login sequence gets them too once its
    /// burst's list went out, so its first map can name a resource made while
    /// `Login()` ran.
    fn catch_up_client_resources(
        lifecycle: &lifecycle::LinkGate,
        c: &mut Client,
        statics: &[ResourceFile],
        dynamics: &[ResourceFile],
        total: usize,
    ) {
        let listed = lifecycle.admitted(c)
            || (matches!(c.phase, Phase::AwaitingLogin | Phase::StartingClient) && c.res_listed);
        if !listed || c.res_sent >= total {
            return;
        }
        let missing: Vec<(u32, u8)> = statics
            .iter()
            .chain(dynamics)
            .skip(c.res_sent)
            .map(|r| (r.id, r.kind))
            .collect();
        const RESLIST_CHUNK: usize = 6400;
        for chunk in missing.chunks(RESLIST_CHUNK) {
            c.send(S2C_RESLIST, &res_list(chunk));
        }
        let chunks = missing.len().div_ceil(RESLIST_CHUNK) as u32;
        c.res_sent = total;
        c.res_decl_credits = c.res_decl_credits.saturating_add(chunks);
        if c.plan.is_some() {
            c.publish(move |link| {
                link.res_sent = total;
                link.res_decl_credits = link.res_decl_credits.saturating_add(chunks);
            });
        }
    }

    fn catch_up_resource_lists(&mut self, targets: &[u32]) {
        let statics = &self.config.resources;
        let dynamics = &self.dynamic_resources;
        let total = statics.len() + dynamics.len();
        if let [single] = targets {
            if let Some(idx) = self.client_index_by_vm(*single) {
                Self::catch_up_client_resources(&self.lifecycle, &mut self.clients[idx], statics, dynamics, total);
            }
            return;
        }
        for c in &mut self.clients {
            if targets.is_empty() || c.vm_client.is_some_and(|client| targets.contains(&client)) {
                Self::catch_up_client_resources(&self.lifecycle, c, statics, dynamics, total);
            }
        }
    }

    pub fn icon_resource_ordinal(&mut self, vm: &Vm<'_>, id: u32) -> Option<u32> {
        if id & 0x8000_0000 != 0 {
            // A resumed DM proc may queue a new icon after the regular declaration pass.
            self.declare_vm_resources(vm);
            vm.icon_store.client_ordinal(id)
        } else {
            let (crc, _) = vm.icon_store.resources().ok()?.cache_key(id)?;
            self.resource_ordinal(crc)
        }
    }

    /// Give every run-time icon the VM's appearances started using an ordinal
    /// in the resource list, and send the new entries to the clients before any
    /// appearance that names one goes out. The bytes are the icon's rendered
    /// DMI (kind 3); the engine sends a short DDMI operation string instead when
    /// it can (IconMath::SaveIcon), which rustyond does not build yet.
    pub fn declare_vm_resources(&mut self, vm: &Vm<'_>) {
        let pending = vm.icon_store.take_client_pending();
        if pending.is_empty() { return; }
        // A body built before one of these icons had an ordinal names no icon,
        // so its value was left in `layered_missed` for a later rebuild. Find
        // every published atom whose current body still names one of those
        // stale overlay ids while the old list is available: the ordinals set
        // below make the rebuild succeed, and the journal entries queued here
        // republish the affected records in this pass. TG's radial children are
        // exactly such atoms: they exist only as `client.images` children, so
        // no VM visual mutation names them on their own.
        let stale: HashSet<u32> = self.world.as_ref()
            .map(WireWorld::missed_overlay_ids)
            .unwrap_or_default();
        let mut republish = Vec::new();
        if !stale.is_empty() {
            if let Some(world) = self.world.as_ref() {
                for (&object, &appid) in world.visual_appids.iter().chain(&self.image_child_looks.current) {
                    let Some(body) = world.appearance_body(appid) else { continue };
                    if referenced_appids(body).iter().any(|id| stale.contains(id)) {
                        republish.push(object);
                    }
                }
            }
        }
        for (id, data) in pending {
            // The bytes stay shared with the icon store's cache entry.
            let mut file = ResourceFile::new("", data);
            file.kind = 3;
            let ordinal = self.resource_ordinal(file.id)
                .unwrap_or_else(|| self.add_dynamic_resource(&file));
            vm.icon_store.set_client_ordinal(id, ordinal);
            if self.capture_dir.is_some() {
                self.scene_event("resource", serde_json::json!({"id":id,"crc":file.id,"ordinal":ordinal}));
            }
        }
        republish.sort_unstable();
        for object in republish {
            vm.world.note_mutation(MapMutation::Visual(object));
        }
        self.catch_up_resource_lists(&[]);
    }

    /// The first query from a door constructor starts resource negotiation.
    /// That state belongs to the socket across ticks, outside a map worker plan.
    pub(crate) fn needs_constructor_interface(&self, client: u32) -> bool {
        self.clients.iter().any(|c|
            c.vm_client == Some(client) && c.phase == Phase::StartingClient && !c.res_listed)
    }

    /// s2c 0x00a9 winget/winexists query; the client's answer resumes the parked
    /// VM task. `flag` is 0 for winget and 1 for winexists. Only the connection
    /// that owns the querying `/client` gets the question.
    pub fn send_winget_query(&mut self, client: u32, control: &str, prop: &str, req: u32, flag: u8) {
        let body = winget_query(control, prop, req, flag);
        if let Some(idx) = self.clients.iter().position(|c|
            c.vm_client == Some(client) && matches!(c.phase, Phase::Active | Phase::StartingClient)) {
            // A verified game's constructor may synchronously ask about the
            // skin. Start the client's interface only when it needs that reply.
            if self.clients[idx].phase == Phase::StartingClient && !self.clients[idx].res_listed {
                self.send_init_burst(idx);
                self.send_initial_timing(self.clients[idx].conn_id);
            }
            let c = &mut self.clients[idx];
            c.send(S2C_WINGET, &body);
            let names = self.link_trace_dir.as_ref().map(|_| link_trace::controls(control.as_bytes()));
            self.winget_sent.insert(req, (c.conn_id, Instant::now(), names));
        } else {
            self.winget_replies.push((req, String::new()));
        }
    }

    /// s2c 0x00fc `client.MeasureText()` query. Only the connection that owns
    /// the parked `/client` sees the question. Its answer resumes the VM task
    /// through the ordinary prompt queue. A client that is gone before the
    /// query goes out gets DD's old-client result, the empty string, so the
    /// parked proc cannot wait forever.
    pub fn send_measure_text_query(&mut self, client: u32, text: &str, style: &str, width: u16, req: u32) {
        self.prompts.insert(req, PromptRegistration {
            client,
            choices: Vec::new(),
        });
        let body = measure_text_query(text, style, width, req);
        let mut delivered = false;
        for c in &mut self.clients {
            if matches!(c.phase, Phase::Active | Phase::StartingClient) && c.vm_client == Some(client) {
                c.send(S2C_MEASURE_TEXT, &body);
                delivered = true;
            }
        }
        if !delivered {
            self.prompts.remove(&req);
            self.prompt_replies.push(PromptReply {
                id: req,
                answer: PromptAnswer::Text(String::new()),
            });
        }
    }

    pub fn send_sound_query(&mut self, client: u32, req: u32) {
        if let Some(link) = self.clients.iter_mut().find(|c| c.vm_client == Some(client)
            && matches!(c.phase, Phase::Active | Phase::StartingClient)) {
            self.sound_queries.insert(req, client);
            link.send(S2C_SOUND_QUERY, &req.to_le_bytes());
        } else {
            self.prompt_replies.push(PromptReply { id: req, answer: PromptAnswer::Null });
        }
    }

    /// s2c 0x0062 `input()` prompt. Only the connection that owns the parked
    /// `/client` sees the dialog; its `in <list>` choices are registered so
    /// 0x0064 and 0x0063 can be answered without going back into the VM.
    #[allow(clippy::too_many_arguments)]
    pub fn send_input_prompt(
        &mut self,
        client: u32,
        id: u32,
        title: &str,
        default: &str,
        message: &str,
        mask: u32,
        filter: u8,
        filter_kind: u8,
        choices: &[(String, u8, u32)],
    ) {
        if !self.clients.iter().any(|c| c.phase == Phase::Active && c.vm_client == Some(client)) {
            self.prompt_replies.push(PromptReply { id, answer: PromptAnswer::Null });
            return;
        }
        let body = input_prompt(title, default, message, mask, filter, filter_kind, id);
        self.prompts.insert(id, PromptRegistration {
            client,
            choices: choices.to_vec(),
        });
        for c in &mut self.clients {
            if c.phase == Phase::Active && c.vm_client == Some(client) {
                c.send(S2C_INPUT_PROMPT, &body);
            }
        }
    }

    /// s2c 0x0092 `alert()` request, with stock's three button slots.
    pub fn send_alert_request(&mut self, client: u32, id: u32, message: &str, title: &str, buttons: &[String]) {
        if !self.clients.iter().any(|c| c.phase == Phase::Active && c.vm_client == Some(client)) {
            self.prompt_replies.push(PromptReply { id, answer: PromptAnswer::Null });
            return;
        }
        let body = alert_request(id, message, title, buttons);
        self.prompts.insert(id, PromptRegistration {
            client,
            choices: Vec::new(),
        });
        for c in &mut self.clients {
            if c.phase == Phase::Active && c.vm_client == Some(client) {
                c.send(S2C_ALERT, &body);
            }
        }
    }

    fn dispatch_frame(&mut self, idx: usize, typ: u16,
        work: impl FnOnce(&mut Self) -> Result<(), String>) -> Result<(), InputFailure>
    {
        let c = &self.clients[idx];
        let (phase, addr, conn) = (c.phase, c.addr, c.conn_id);
        match super::catch_link_panic(|| {
            let result = work(self);
            #[cfg(test)]
            if self.panic_on_c2s == Some((conn, typ)) { panic!("test fault after handling frame"); }
            result
        }) {
            Ok(result) => result.map_err(InputFailure::Protocol),
            Err(payload) => {
                let msg = super::panic_payload_text(&*payload);
                if !link_local_frame(phase, typ) {
                    std::panic::resume_unwind(Box::new(format!(
                        "shared frame handler 0x{typ:04x} for {addr} (conn={conn}): {msg}"
                    )));
                }
                Err(InputFailure::Panic(format!("c2s type=0x{typ:04x}: {msg}")))
            }
        }
    }

    fn poll_input(&mut self, idx: usize, had_work: &mut bool) -> Result<(), InputFailure> {
        let now = self.now_instant();
        let mut budget = self.clients[idx].reader.max_payload()
            .map_or(65536, |limit| limit.saturating_add(12).min(65536));
        if let Some(typ) = self.clients[idx].intake.pending_type() {
            self.dispatch_frame(idx, typ, |server| server.service_pending(idx))?;
        }
        const MAX_ADMITTED_FRAMES_PER_POLL: usize = 64;
        let resources = self.config.resources.len() + self.dynamic_resources.len();
        let mut preadmit_frames = 0;
        let mut admitted_frames = 0;
        while !self.clients[idx].intake.blocked() && !self.clients[idx].out_overflow {
            let c = &mut self.clients[idx];
            if matches!(c.phase, Phase::Quitting { .. }) { break; }
            let preadmit = !self.lifecycle.admitted(c);
            let pending_topic = self.lifecycle.topic_pending.contains(&c.conn_id);
            let before = budget;
            let frame = super::catch_link_panic(|| c.read_next_frame(pending_topic, &mut budget, now,
                (!preadmit).then_some((&self.config.client_limits, resources))))
                .map_err(|p| InputFailure::Panic(super::panic_payload_text(&*p)))??;
            *had_work |= before != budget;
            let Some((seq, frame)) = frame else { break };
            *had_work = true;
            self.dispatch_frame(idx, frame.typ, |server| server.handle_frame(idx, seq, frame))?;
            if preadmit {
                preadmit_frames += 1;
                if preadmit_frames >= 16 { break; }
            } else {
                admitted_frames += 1;
                if admitted_frames >= MAX_ADMITTED_FRAMES_PER_POLL { break; }
            }
        }
        Ok(())
    }

    /// One pass: accept new clients, read and handle frames, send keepalives, flush.
    /// Returns `Err` only when the listening socket itself has suffered a fatal
    /// error; per-connection and transient accept errors are logged and counted.
    pub fn poll(&mut self, timeout: Duration) -> io::Result<()> {
        self.poll_with_jobs(timeout, None)
    }

    pub(crate) fn poll_with_jobs(&mut self, timeout: Duration, jobs: Option<&crate::engine::jobs::JobSystem>) -> io::Result<()> {
        const MAX_ACCEPTS_PER_POLL: usize = 256;
        const MAX_TRANSIENT_ACCEPT_ERRORS_PER_POLL: usize = 8;

        let mut had_work = false;
        let mut transient_accept_errors = 0usize;
        // Build the occupancy snapshot only if accept succeeds. During this
        // loop new clients are the only change; all other transitions are read
        // from the live client list on the next poll.
        let mut occupancy = None;
        for _ in 0..MAX_ACCEPTS_PER_POLL {
            match self.accept_next() {
                Ok((s, addr)) => {
                    let now = self.now_instant();
                    let ip_norm = super::limits::normalize_ip(addr.ip());
                    let total_links = self.clients.len();
                    let (preadmit_total, by_ip) = occupancy.get_or_insert_with(|| {
                        let mut total = 0usize;
                        let mut by_ip = HashMap::new();
                        for c in self.clients.iter().filter(|c| !self.lifecycle.admitted(c)) {
                            total += 1;
                            *by_ip.entry(super::limits::normalize_ip(c.addr.ip())).or_insert(0usize) += 1;
                        }
                        (total, by_ip)
                    });
                    let preadmit_for_ip = by_ip.get(&ip_norm).copied().unwrap_or(0);
                    if let Err(reason) = self.limits.check_accept(
                        addr.ip(),
                        total_links,
                        *preadmit_total,
                        preadmit_for_ip,
                        now,
                    ) {
                        self.log_reject(addr, reason);
                        let _ = s.shutdown(std::net::Shutdown::Both);
                        drop(s);
                        had_work = true;
                        continue;
                    }
                    if let Err(e) = s.set_nonblocking(true) {
                        if let Some(suppressed) = self.limits.record_accept_error(now) {
                            let count = self.limits.stats().accept_errors;
                            if suppressed > 0 {
                                eprintln!("[net] accept socket setup error for {addr} (count={count}, +{suppressed} suppressed): {e}");
                            } else {
                                eprintln!("[net] accept socket setup error for {addr} (count={count}): {e}");
                            }
                        }
                        let _ = s.shutdown(std::net::Shutdown::Both);
                        drop(s);
                        continue;
                    }
                    let _ = s.set_nodelay(true);
                    let conn_id = self.next_conn_id;
                    self.next_conn_id = self.next_conn_id.wrapping_add(1);
                    let mut c = Client::new(s, addr, conn_id, &self.config);
                    c.map.verb_definitions = Arc::clone(&self.verb_definitions);
                    if let Some(dir) = &self.link_trace_dir {
                        match link_trace::LinkTrace::open(dir, conn_id) {
                            Ok(trace) => c.trace = Some(Box::new(trace)),
                            Err(error) => eprintln!("[link-trace] could not open link {conn_id}: {error}"),
                        }
                    }
                    c.require_hub_cert = self.config.strict_login();
                    c.map.connected = now;
                    c.reader
                        .set_max_payload(Some(self.limits.config().max_preadmit_frame_bytes));
                    if let Some(dir) = &self.capture_dir {
                        match capture::Capture::open(dir, conn_id) {
                            Ok(cap) => c.capture = Some(cap),
                            Err(e) => {
                                if let Some(suppressed) = self.limits.record_accept_error(now) {
                                    eprintln!("[map-capture] link {conn_id} failed to open: {e} (+{suppressed} suppressed)");
                                }
                            }
                        }
                    }
                    for line in self.conn_log.log_connect(c.addr, conn_id, Instant::now()) {
                        eprintln!("{line}");
                    }
                    *preadmit_total += 1;
                    *by_ip.entry(ip_norm).or_default() += 1;
                    self.push_client(c);
                    self.note_connect(conn_id);
                    had_work = true;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if super::limits::is_fatal_accept_error(&e) => {
                    let now = self.now_instant();
                    let _ = self.limits.record_accept_error(now);
                    let count = self.limits.stats().accept_errors;
                    eprintln!(
                        "[net] fatal listening socket error on {} (accept_errors={count}): {e}; stopping server",
                        self.config.listen
                    );
                    return Err(io::Error::new(
                        e.kind(),
                        format!("listening socket failed on {}: {e}", self.config.listen),
                    ));
                }
                Err(e) => {
                    let now = self.now_instant();
                    if let Some(suppressed) = self.limits.record_accept_error(now) {
                        let count = self.limits.stats().accept_errors;
                        if suppressed > 0 {
                            eprintln!("[net] accept error (count={count}, +{suppressed} suppressed): {e}");
                        } else {
                            eprintln!("[net] accept error (count={count}): {e}");
                        }
                    }
                    if super::limits::is_per_connection_accept_error(&e)
                        && transient_accept_errors < MAX_TRANSIENT_ACCEPT_ERRORS_PER_POLL
                    {
                        transient_accept_errors += 1;
                        continue;
                    }
                    break;
                }
            }
        }

        let mut closed = Vec::new();
        let mut panicked = Vec::new();
        let now = self.now_instant();
        for i in 0..self.clients.len() {
            let link = &mut self.clients[i];
            if self.door_passes.is_some() && (
                link.door_check_deadline.is_some_and(|limit| now >= limit)
                || (matches!(link.phase, Phase::Handshake | Phase::AwaitingLogin)
                    && now.duration_since(link.connected) >= DOOR_LOGIN_LIMIT)
            ) {
                closed.push(i);
                continue;
            }
            link.intake.begin_poll();
            if !link.limits_applied { link.apply_limits(&self.config.client_limits); }
            if link.out_overflow {
                closed.push(i);
                continue;
            }
            if let Err(reason) = self.poll_input(i, &mut had_work) {
                let c = &self.clients[i];
                match reason {
                    InputFailure::Protocol(msg) => c.log(format!("!! input: {msg}")),
                    InputFailure::Panic(msg) => {
                        let (addr, conn) = (c.addr, c.conn_id);
                        self.log_peer_event(addr, "input_panic", || format!(
                            "[net] panic handling input from {addr} (conn={conn}): {msg}; ending link"
                        ));
                        panicked.push(i);
                    }
                }
                closed.push(i);
            }
        }

        // 2b. Stock DS holds a skin-dependent winget for three seconds and then
        //     answers it with an empty string. Do the same for queries it never
        //     answers so a DM proc parked on winget/winexists cannot stall the
        //     login UI indefinitely. Also expire unpulled resource/file transfers.
        let now = Instant::now();
        let transfer_timeout = self.config.client_limits.transfer_timeout;
        for (i, client) in self.clients.iter_mut().enumerate() {
            if closed.contains(&i) { continue; }
            client.expire_transfers(now, transfer_timeout);
            client.resume_offers(self.config.client_limits.max_active_transfers);
        }
        let mut expired = Vec::new();
        self.winget_sent.retain(|&req, (_, sent, _)| {
            if now.duration_since(*sent) >= WINGET_TIMEOUT {
                expired.push(req);
                false
            } else {
                true
            }
        });
        for req in expired {
            if wire_log_enabled() {
                eprintln!("[net] winget timeout req={req}");
            }
            self.winget_replies.push((req, String::new()));
        }

        // A constructor can yield before binding its mob. The map worker
        // stages the resumed VM's view; publish it here after the worker joins.
        // Keep the bounded fallback for a VM that never provides a target.
        let ready: Vec<usize> = self.clients.iter().enumerate()
            .filter(|(i, c)| !panicked.contains(i) && c.phase == Phase::Active
                && c.pending_world && !c.sent_refresh
                && (c.player_ready || c.world_requested.is_some_and(|t| t.elapsed() >= BURST_WAIT)))
            .map(|(i, _)| i)
            .collect();
        for i in ready {
            if !self.clients[i].player_ready {
                let addr = self.clients[i].addr;
                self.log_peer_event(addr, "mob_not_placed", || format!("[net] {addr} mob not placed after {BURST_WAIT:?}; sending the world anyway"));
                let c = &mut self.clients[i];
                c.player_ready = true;
                if let Some(world) = &self.world {
                    (c.player_x, c.player_y, c.player_z) = (world.player.x, world.player.y, world.player.z);
                }
            }
            self.send_world_burst(i);
        }

        if self.door_passes.is_some() {
            let now = self.now_instant();
            for (i, client) in self.clients.iter_mut().enumerate() {
                match client.phase {
                    Phase::DoorHold { ready } if now >= ready && !closed.contains(&i) => {
                        client.phase = Phase::AwaitingAdmission;
                        self.logins.push(client.login_event());
                    }
                    Phase::Redirecting { deadline } if now >= deadline => closed.push(i),
                    _ => {}
                }
            }
        }

        let flush_time = self.now_instant();
        self.anchor_pending_latency();
        // 3. Keepalives and writes. A client that reached EOF may still have
        //    queued replies (for example the handshake answer); flush those too.
        let has_world = self.world.is_some();
        let mut writes = Vec::new();
        for (i, client) in self.clients.iter_mut().enumerate() {
            if panicked.contains(&i) {
                continue;
            }
            if client.out_overflow {
                if !closed.contains(&i) {
                    closed.push(i);
                }
                continue;
            }
            if !closed.contains(&i)
                && self.lifecycle.admitted(client)
                && client.last_keepalive.elapsed() >= Duration::from_secs(2)
            {
                client.last_keepalive = Instant::now();
                client.keepalive = client.keepalive.wrapping_add(1);
                // Stock DD does not repeat 0x0007 on its idle tick. Sending a
                // full eye frame here moves the viewport back to the boot tile
                // after every movement and leaves stray world-state records in
                // the client; the boot frame already established the eye.
                if !has_world {
                    client.send(S2C_WORLDSTATE, &[0u8; 12]);
                }
            }
            if client.out_overflow {
                if !closed.contains(&i) {
                    closed.push(i);
                }
                continue;
            }
            if !client.out.is_empty() {
                writes.push(std::sync::Mutex::new((i, client, None)));
            }
        }

        if !writes.is_empty() {
            // Keep the staging flush boundary: queued bytes still count against
            // the cap until this poll, including data queued before a peer EOF.
            let _send = crate::serve_samples::SendTimer::start(true);
            let flush = |index: usize| {
                let mut slot = writes[index].lock().unwrap();
                slot.2 = Some(super::catch_link_panic(|| slot.1.flush()));
            };
            if let Some(jobs) = jobs.filter(|_| !self.capture_serial) {
                jobs.run_link_jobs(&self.link_workers, writes.len(), flush);
            } else {
                for index in 0..writes.len() { flush(index); }
            }
            for slot in writes {
                let (i, client, result) = slot.into_inner().unwrap();
                if let Err(end) = client.finish_write(result.expect("link write completed"), &mut self.conn_log) {
                    if end == LinkEnd::Failed { panicked.push(i); }
                    closed.push(i);
                }
            }
        }
        for (i, client) in self.clients.iter().enumerate() {
            if let Phase::Quitting { deadline } = client.phase
                && (client.out.is_empty() || flush_time >= deadline)
            {
                closed.push(i);
            }
            if let TopicIo::Writing(start) = client.topic_io
                && (client.out.is_empty() || flush_time.duration_since(start) >= Duration::from_secs(10))
            {
                closed.push(i);
            }
        }

        for i in removal_order(closed) {
            let was_panicked = panicked.contains(&i);
            let c = self.remove_client(i);
            let end = if was_panicked { LinkEnd::Failed } else { LinkEnd::Transport };
            self.finish_link(c, end, true);
        }

        if self.config.require_hub_cert {
            let expired: Vec<_> = self.clients.iter().filter_map(|c| match c.phase {
                Phase::AwaitingCertificate { deadline } if now >= deadline => Some(c.conn_id),
                _ => None,
            }).collect();
            for conn in expired {
                self.refuse_certification(conn, QuitReason::CertificateFailed);
            }
        }
        self.flush_log_limiters();

        self.complete_pending_latency();
        crate::latency::maybe_report();

        if !had_work {
            std::thread::sleep(timeout.min(Duration::from_millis(20)));
        }
        Ok(())
    }

    fn handle_frame(&mut self, idx: usize, seq: u16, f: Frame) -> Result<(), String> {
        let typ = f.typ;
        if self.lifecycle.admitted(&self.clients[idx]) {
            let resources = self.config.resources.len() + self.dynamic_resources.len();
            self.clients[idx].check_admitted_size(typ, f.payload.len(), &self.config.client_limits, resources)?;
        }
        if !self.clients[idx].require_hub_cert && wire_log_enabled() && !super::wire_log_secrets() {
            eprintln!(
                "{}",
                super::format_wire_frame_rx(self.clients[idx].addr, seq, typ, &f.payload, false)
            );
        }
        if self.clients[idx].capture.is_some() && self.clients[idx].phase == Phase::Active {
            self.clients[idx].record("input",&serde_json::json!({"seq":seq,"type":typ,"payload":hex_dump(&f.payload)}));
        }

        // The first handshake is unsequenced and unencrypted. C2sFrameReader
        // strips the 2-byte sequence from every later frame.
        if self.clients[idx].phase == Phase::Handshake {
            if self.lifecycle.topic_pending.contains(&self.clients[idx].conn_id) {
                return Err("unexpected frame on world topic link".into());
            }
            if typ == C2S_CONNECTION_TEST {
                return Err(self.answer_connection_test(idx));
            }
            if typ == lifecycle::WORLD_TOPIC {
                return self.on_world_topic(idx, &f.payload);
            }
            if typ != C2S_HANDSHAKE {
                return Err(format!("expected handshake, got 0x{typ:04x}"));
            }
            self.on_handshake(idx, seq, &f.payload)?;
            return Ok(());
        }

        // All other bodies are encrypted with K_login.
        let key = self.clients[idx].key.ok_or("no session key")?;
        let plain = decrypt_body(&f.payload, key).map_err(|_| "bad body checksum".to_string())?;
        if self.clients[idx].phase == Phase::AwaitingRebootHandshake {
            // Track the lifecycle without recording any message bodies.
            self.clients[idx].ui_event("world_reboot_wait", typ, 0);
            // The transport is still sequenced under the old key. Only its
            // next opening handshake can start admission to the new world.
            return match typ {
                C2S_HANDSHAKE => self.on_handshake(idx, seq, &plain),
                C2S_QUIT => self.receive_command(idx, typ, plain),
                _ => Ok(()),
            };
        }
        if typ == C2S_CONNECTION_TEST {
            return Err(self.answer_connection_test(idx));
        }
        if typ == C2S_HANDSHAKE {
            return Err(self.clients[idx].send_quit(QuitReason::Unexpected, 0));
        }
        if self.clients[idx].phase == Phase::AwaitingLogin {
            if typ != C2S_LOGIN {
                return Err(format!("expected 0x1a login, got 0x{typ:04x}"));
            }
            self.refuse_if_topic_banned(idx)?;
            return self.on_login(idx, &plain);
        }
        if matches!(self.clients[idx].phase, Phase::AwaitingCertificate { .. }) {
            if typ == C2S_CERT_ANSWER {
                eprintln!("[net] certificate answer: {} application bytes; verifier unavailable", plain.len());
            }
            return Err(self.clients[idx].send_quit(QuitReason::CertificateFailed, 0));
        }
        if typ == C2S_TOPIC && (self.clients[idx].phase != Phase::Active || self.lifecycle.held.contains(&self.clients[idx].conn_id)) {
            self.clients[idx].ui_event("topic_before_admission", typ, plain.len());
            if let Some(trace) = &mut self.clients[idx].trace
                && let Some(href) = parse_topic_href(&plain, self.config.client_limits.max_topic_bytes) {
                trace.topic(&href, true);
            }
        }
        if self.clients[idx].phase == Phase::StartingClient {
            // IsBanned accepted this player. Only the resource loader and replies
            // to this link's skin queries may run while client/New is parked.
            // Both queries register their owning VM client before sending. A
            // constructor can ask them even before it needs the resource list.
            let query_reply = matches!(typ, C2S_MEASURE_TEXT | C2S_SOUND_QUERY);
            if query_reply || (self.clients[idx].res_listed && matches!(typ, C2S_RESDECLARE | C2S_RESOURCE | C2S_PRODUCED | S2C_WINGET | C2S_KEEPALIVE | C2S_SYNC_MARKER)) {
                let resources = self.config.resources.len() + self.dynamic_resources.len();
                self.clients[idx].check_admitted_size(typ, f.payload.len(), &self.config.client_limits, resources)?;
                return self.receive_command(idx, typ, plain);
            }
            return Ok(());
        }
        if matches!(self.clients[idx].phase, Phase::Redirecting { .. } | Phase::DoorHold { .. }) {
            return Ok(());
        }
        if self.clients[idx].phase == Phase::AwaitingAdmission {
            return Err(self.clients[idx].send_quit(QuitReason::Unexpected, 0));
        }
        if self.config.require_hub_cert && typ == C2S_CERT_ANSWER {
            return Err(self.clients[idx].send_quit(QuitReason::Unexpected, 0));
        }

        let c = &self.clients[idx];
        if self.lifecycle.held.contains(&c.conn_id) {
            if typ == C2S_KEEPALIVE && c.out.is_empty() { self.clients[idx].send(S2C_KEEPALIVE, &[]); }
            return Ok(());
        }
        self.receive_command(idx, typ, plain)
    }

    /// c2s `0x00bf`, a hub/host connection test, valid on a link in any
    /// state: DD answers `0x00bf [1]` and ends the link. Throttled to 5 per
    /// address per minute by default.
    fn answer_connection_test(&mut self, idx: usize) -> String {
        let addr = self.clients[idx].addr;
        let now = self.now_instant();
        if !self.limits.admit_connection_test(addr.ip(), now) {
            self.log_reject(addr, "connection test refused by limiter");
            return "connection test refused".to_owned();
        }
        let c = &mut self.clients[idx];
        if c.key.is_some() {
            c.send(S2C_CONNECTION_TEST, &[1]);
        } else {
            c.send_raw_frame(S2C_CONNECTION_TEST, vec![1]);
        }
        "connection test answered".to_owned()
    }

    fn on_handshake(&mut self, idx: usize, seq: u16, body: &[u8]) -> Result<(), String> {
        let hs = Handshake::decode(body).ok_or("malformed handshake body")?;
        // DD's version gate: a client below protocol 490 is told the version
        // it needs; one whose second word is 0x205 or more is told it is too
        // new. Both end the link.
        if hs.proto < MIN_CLIENT_VERSION {
            return Err(self.clients[idx].send_quit(QuitReason::VersionTooOld, MIN_CLIENT_VERSION));
        }
        if hs.field2 >= 0x205 {
            return Err(self.clients[idx].send_quit(QuitReason::VersionTooNew, hs.field2));
        }
        let seq = if seq != 0 { seq } else { hs.first_seq().max(1) };
        self.establish_key(idx, &hs, seq);
        self.clients[idx].log(format!(
            "handshake proto={} build={} seq={}", hs.proto, hs.build(), seq
        ));
        Ok(())
    }

    /// Send the encrypted 0x0001 reply and install K_login for both directions.
    fn establish_key(&mut self, idx: usize, hs: &Handshake, seq: u16) {
        let base = session_key(hs);
        // A restarted desktop uses a shorter opening frame. Its software
        // version belongs to the socket and was negotiated on first connect.
        if self.clients[idx].phase != Phase::AwaitingRebootHandshake {
            self.clients[idx].client_version = hs.proto;
            self.clients[idx].build = hs.build();
        }
        // Pick a K_login we control and encode the nonce so Fugue derives exactly it.
        let key = base.wrapping_add(0x1357_9bdf);
        let nonce = nonce_for_key(base, key);
        // Stock-style reply: field2=490 and three flag bytes. The third is 1, or
        // 3 when the world uses wide (4-byte) proc ids (DD's handshake writer;
        // stock 516.1667 sends [1, 1, 3] for TG and [1, 1, 1] for tests/live):
        // the client then reads verb ids in 0x0011, 0x0026 and writes them in
        // c2s 0x0002 at that width.
        let ids_flag = if super::appearance::wide_verb_ids() { 3 } else { 1 };
        let reply = make_reply_plain(self.config.version, 490, [1, 1, ids_flag], &nonce);
        let c = &mut self.clients[idx];
        c.send_raw_frame(S2C_HANDSHAKE, encrypt_body(&reply, base));
        c.reader.set_mode(C2sMode::Sequenced);
        c.key = Some(key);
        c.seq = seq;
        if c.capture.is_some() { c.record("session",&serde_json::json!({"key":key,"build":hs.build(),"seq":seq})); }
        c.phase = Phase::AwaitingLogin;
    }

    fn on_door_login(&mut self, idx: usize, login: LoginCredential) {
        let query = login.topic.strip_suffix("&retry=1");
        let pass = super::door::login_pass(query.unwrap_or(&login.topic));
        let door = &self.config.door.as_ref().unwrap().url;
        let redirect = if login.topic.is_empty() { link(door) } else { link(&format!("{door}?retry=1")) };
        let peer = self.clients[idx].addr.ip();
        // A pass that already admitted a player, offered again from the address it was
        // issued to. It admits nobody a second time. It does show that the door and this
        // address work together, so its presenter is sent to the door for a new pass even
        // when the query carries the retry bit, which only has to stop a fresh pass from
        // being refused in a loop.
        let mut returning = false;
        if let Some(pass) = pass && !self.is_proof_banned(peer) {
            // The retained marker lives as long as the link, even past the issue TTL.
            // Only a second presentation from the address the pass was issued to is in
            // doubt: either link could be the real player, so neither is kept. From any
            // other address the pass could never have been redeemed. That presenter is
            // refused below and the admitted link is left alone; otherwise anyone who once
            // read a spent pass off the wire could end that session from anywhere.
            let presenter = self.clients[idx].addr.ip().to_canonical();
            let mut duplicate = false;
            let mut racing = false;
            for (at, other) in self.clients.iter_mut().enumerate() {
                if other.door_pass == Some(pass) && other.addr.ip().to_canonical() == presenter {
                    // A link carried over a round restart still holds its pass and offers it
                    // again on the same socket: it is not a second presenter of its own pass.
                    // A link closing after its own quit is that player leaving, as a stock
                    // client does just before it reconnects. Nothing is left there to revoke.
                    if at == idx || matches!(other.phase, Phase::Quitting { .. }) { continue; }
                    racing |= matches!(other.phase, Phase::DoorHold { .. });
                    if !matches!(other.phase, Phase::Redirecting { .. }) {
                        other.redirect_to_door(&redirect);
                        other.phase = Phase::Redirecting { deadline: Instant::now() };
                    }
                    duplicate = true;
                }
            }
            if duplicate {
                eprintln!("[door] duplicate pass; revoking associated links");
                // Past its hold the older link was this player's session, and the newcomer
                // is most likely the same player coming back before the engine has noticed
                // a dead socket. Inside the hold the two are racing for one fresh pass, and
                // the retry bit still ends that.
                returning = !racing;
            } else {
                let now = self.now_instant();
                let verdict = self.door_passes.as_ref().unwrap().lock().ok()
                    .map(|mut store| store.redeem(&pass, peer, now).ok_or_else(|| store.returning(&pass, peer)));
                if let Some(Ok(key)) = verdict {
                    if super::door::events_enabled() { eprintln!("[door] pass redeemed"); }
                    let client = &mut self.clients[idx];
                    client.door_pass = Some(pass);
                    client.display_key = key;
                    client.gender = login.account_gender;
                    client.computer_id = login.computer_id.to_string();
                    client.phase = Phase::DoorHold { ready: now + Duration::from_secs(1) };
                    client.door_check_deadline = Some(now + DOOR_GAME_CHECK_LIMIT);
                    self.lifecycle.held.insert(client.conn_id);
                    return;
                }
                match verdict {
                    // A stock client that reconnects goes back to the address it was last
                    // sent to, spent pass included. That is a player returning, not a guess:
                    // it never counts towards the address's ban.
                    Some(Err(true)) => {
                        if super::door::events_enabled() { eprintln!("[door] returning pass"); }
                        returning = true;
                    }
                    Some(_) => { self.record_proof_failure(peer); }
                    None => {}
                }
            }
        }
        let client = &mut self.clients[idx];
        if query.is_some() && !returning {
            if super::door::events_enabled() { eprintln!("[door] sign-in retry refused"); }
            client.send(lifecycle::S2C_HOST_TEXT, b"Sign-in could not be completed. Please connect again.\n\0");
            client.send_quit(QuitReason::CertificateFailed, 0);
            client.phase = Phase::Redirecting { deadline: Instant::now() };
        } else {
            if super::door::events_enabled() { eprintln!("[door] redirect"); }
            client.redirect_to_door(&redirect);
        }
    }

    fn on_login(&mut self, idx: usize, body: &[u8]) -> Result<(), String> {
        let login = parse_login(body, &self.config.login_domain_key);
        if self.config.door.is_some() {
            self.on_door_login(idx, login);
            return Ok(());
        }
        if self.config.require_hub_cert {
            if login.account_key.is_some() {
                let c = &mut self.clients[idx];
                c.phase = Phase::AwaitingCertificate { deadline: Instant::now() + Duration::from_secs(5) };
                // No hub verifier is available. Keep even loopback member claims
                // out of the login queue and out of duplicate resolution.
                self.lifecycle.held.insert(c.conn_id);
                return Ok(());
            }
            if !login.guest_record || !login.guest_check {
                return Err(self.clients[idx].send_quit(QuitReason::BadKey, 0));
            }
            let ckey = crate::runtime::ckey(&format!("Guest-{}", login.computer_id));
            if self.clients.iter().any(|other| matches!(other.phase, Phase::Active | Phase::AwaitingAdmission)
                && crate::runtime::ckey(&other.display_key) == ckey)
            {
                return Err(self.clients[idx].send_quit(QuitReason::DuplicateKey, 0));
            }
        }
        let mut guest_check_warn = None;
        {
            let c = &mut self.clients[idx];
            c.phase = if (self.config.require_hub_cert || self.config.waits_for_client_new()) && self.lifecycle.gate {
                Phase::AwaitingAdmission
            } else {
                Phase::Active
            };
            c.computer_id = login.computer_id.to_string();
            // A mode-0 record gives us DD's locally decoded key. It is shown
            // as-is but never certified by the hub, so it is display-only.
            c.display_key = login.account_key.clone()
                .unwrap_or_else(|| format!("Guest-{}", c.computer_id));
            c.gender = login.account_gender;
            if !login.guest_check && login.account_key.is_none() {
                // DD refuses a *guest* key record whose check word is missing
                // or wrong (reason 6); a member record skips the check. Keep
                // unknown records as guests rather than dropping the link.
                guest_check_warn = Some((c.conn_id, body.len()));
            }
            c.log(super::format_wire_login_log(
                &c.display_key,
                &login.topic,
                body.len(),
                super::wire_log_secrets(),
            ));
            c.login_topic = login.topic;
        }
        if let Some((conn_id, body_len)) = guest_check_warn {
            self.log_link_diag(conn_id, super::DiagKind::GuestCheckMissing, || {
                format!(
                    "login credential has no valid guest check ({body_len} bytes); DD would refuse a guest record"
                )
            });
        }
        let c = &self.clients[idx];
        self.logins.push(c.login_event());
        if !self.hold_login(idx) {
            self.send_init_burst(idx);
        }
        Ok(())
    }

    /// First half of the stock login sequence: config, skin-by-resource,
    /// resource list, then the empty 0x00cd "continue" frame. Stock DreamDaemon
    /// sends these before it expects the client's 0x003c resource declaration.
    fn send_init_burst(&mut self, idx: usize) {
        if self.clients[idx].phase != Phase::StartingClient {
            self.clients[idx].reader.set_max_payload(self.limits.config().max_admitted_frame_bytes);
        }
        {
            let c = &mut self.clients[idx];
            // The skin resource id is handshake metadata: the desktop client
            // needs it before it will declare resources and send 0x00b7.
            let mut config_body = Self::client_config(&self.config, self.profile_running, c);
            if let Some(perspective) = c.constructor_perspective.take() {
                set_eye_perspective(&mut config_body, perspective);
            }
            c.perspective_sent = config_body.get(12..16)
                .and_then(le32)
                .is_some_and(|flags| flags & 0x0800_0000 != 0);
            c.send(S2C_CONFIG, &config_body);
            let skin = skin_resource(self.config.skin_id, &self.hub, c.control_freak);
            c.send(S2C_SKIN_RES, &skin);
        }
        let res_entries: Vec<(u32, u8)> = self.config.resources.iter().chain(&self.dynamic_resources)
            .map(|r| (r.id, r.kind)).collect();
        // A reboot re-handshake starts the client's list over, so reset even
        // when there is no static list.
        const RESLIST_CHUNK: usize = 6400;
        self.clients[idx].res_sent = res_entries.len();
        self.clients[idx].res_listed = true;
        self.clients[idx].load_rsc_sent = false;
        self.clients[idx].preload_done = res_entries.is_empty();
        self.clients[idx].header_sent = false;
        self.clients[idx].selfref_sent = false;
        self.clients[idx].identity_bound_sent = false;
        self.clients[idx].admitted_login = None;
        if !res_entries.is_empty() {
            self.clients[idx].res_decl_credits = self.clients[idx]
                .res_decl_credits
                .saturating_add(res_entries.len().div_ceil(RESLIST_CHUNK) as u32);
            let c = &mut self.clients[idx];
            // Stock DreamDaemon batches up to 6400 entries (32000 B) per 0x000e frame.
            for chunk in res_entries.chunks(RESLIST_CHUNK) {
                c.send(S2C_RESLIST, &res_list(chunk));
            }
        }
        {
            let c = &mut self.clients[idx];
            c.send(S2C_CLIENT_READY, &[]);
            for line in &self.config.motd {
                c.send(S2C_OUTPUT, &output(line, ""));
            }
            // Stock DD emits `0x0011` lazily via `ServerSendAppearanceMsg` /
            // `ServerSendVerbMsg` only when an appearance references a verb id
            // this connection has not seen yet (never eagerly before `C2S_PRODUCED`).
            // Flush only verbs explicitly queued by a door-mode constructor.
            c.sent_verb_defs.clear();
            for verb in std::mem::take(&mut c.constructor_verbs) {
                if let Some(frame) = self.config.verb_definitions.get(&verb)
                    && c.sent_verb_defs.insert(verb)
                {
                    c.send(0x0011, frame);
                }
            }
            c.last_keepalive = Instant::now();
        }
        if res_entries.is_empty() {
            self.send_world_burst(idx);
        }
    }

    pub fn default_show_popup_menus(&self) -> bool {
        self.config.world_flags & NO_POPUP_MENUS == 0
    }

    fn client_config(config: &ServerConfig, profile_running: bool, c: &Client) -> Vec<u8> {
        let mut body = config.config_body.clone();
        set_config_flag(&mut body, PROFILE_RUNNING, profile_running);
        // Stock DD sends local=0/0 for ordinary guest links even on loopback.
        set_link_local(&mut body, false);
        set_config_flag(&mut body, NO_POPUP_MENUS, !c.show_popup_menus);
        set_config_flag(&mut body, NO_VERB_PANEL, !c.show_verb_panel);
        if let Some(byte) = body.get_mut(5) { *byte = u8::from(c.show_verb_panel); }
        body
    }

    pub fn set_profile_running(&mut self, running: bool) {
        self.profile_running = running;
    }

    pub fn set_perspective(&mut self, client: u32, eye: bool) {
        let Some(idx) = self.clients.iter().position(|c| c.vm_client == Some(client)) else {
            return;
        };
        self.sync_perspective(idx, eye);
    }

    pub fn set_control_freak(&mut self, client: u32, value: u16) {
        let Some(c) = self.clients.iter_mut().find(|c| c.vm_client == Some(client)) else { return };
        if c.control_freak == value { return; }
        c.control_freak = value;
        c.send(S2C_CONTROL_FREAK, &value.to_le_bytes());
    }

    pub fn set_client_dir(&mut self, client: u32, dir: u8) {
        let Some(c) = self.clients.iter_mut().find(|c| c.vm_client == Some(client)) else { return };
        if c.sent_client_dir == Some(dir) { return; }
        c.sent_client_dir = Some(dir);
        c.send(S2C_CLIENT_DIR, &[dir]);
    }

    pub fn set_popup_menus(&mut self, client: u32, enabled: bool) {
        let Some(c) = self.clients.iter_mut().find(|c| c.vm_client == Some(client)) else { return };
        if c.show_popup_menus == enabled { return; }
        c.show_popup_menus = enabled;
        Self::resend_client_config(&self.config, self.profile_running, c);
    }

    pub fn set_verb_panel(&mut self, client: u32, enabled: bool) {
        let Some(c) = self.clients.iter_mut().find(|c| c.vm_client == Some(client)) else { return };
        if c.show_verb_panel == enabled { return; }
        c.show_verb_panel = enabled;
        Self::resend_client_config(&self.config, self.profile_running, c);
    }

    fn resend_client_config(config: &ServerConfig, profile_running: bool, c: &mut Client) {
        // Before the resource manifest the initial config will carry the value.
        if c.res_listed {
            let mut body = Self::client_config(config, profile_running, c);
            set_eye_perspective(&mut body, c.perspective_sent);
            c.send(S2C_CONFIG, &body);
        }
    }

    /// Keep the link's `0x003b` FormatFlags in step with `client.perspective`.
    ///
    /// BYOND writes the `EYE_PERSPECTIVE` bit on the link and resends the
    /// client flags as soon as it changes (101cb540/101e1840), so a live VM
    /// write must reach DreamSeeker without waiting for the next map refresh.
    fn sync_perspective(&mut self, idx: usize, eye_perspective: bool) {
        if self.clients[idx].phase == Phase::StartingClient && !self.clients[idx].res_listed {
            self.clients[idx].constructor_perspective = Some(eye_perspective);
            return;
        }
        if self.clients[idx].perspective_sent == eye_perspective {
            return;
        }
        let mut body = Self::client_config(&self.config, self.profile_running, &self.clients[idx]);
        set_eye_perspective(&mut body, eye_perspective);
        self.clients[idx].send(S2C_CONFIG, &body);
        self.clients[idx].perspective_sent = eye_perspective;
        if self.clients[idx].plan.is_some() {
            self.clients[idx].publish(move |link| link.perspective_sent = eye_perspective);
        }
        if wire_log_enabled() {
            self.clients[idx].log(format!(
                "perspective {} -> 0x003b",
                if eye_perspective { "eye" } else { "mob" }
            ));
        }
    }

    /// Send the world's initial timing frame when a login is admitted.
    ///
    /// DD puts `[tick][tick]` at the head of the login data. Waiting for the
    /// mob-bound world burst to release it let a `client.fps` write from a
    /// sleeping TG `/client/New` overtake it, which left the client applying a
    /// 10 ms repaint interval before it knew the world's 50 ms tick.
    pub fn send_initial_timing(&mut self, connection: u64) -> bool {
        let Some(idx) = self.clients.iter().position(|c| c.conn_id == connection) else {
            return false;
        };
        if self.clients[idx].timing_sent {
            self.clients[idx].release_pending_frames();
            return true;
        }
        let Some(tick_ms) = self.world.as_ref().map(|world| world.tick_ms) else {
            return false;
        };
        let c = &mut self.clients[idx];
        c.timing_sent = true;
        c.send(S2C_TIMING, &init_timing(tick_ms));
        c.release_pending_frames();
        true
    }

    /// Stock's pre-`/client/New` world header: timing, tile size, default
    /// bounds, client script, skin text (installing the interface so `/client/New`
    /// frames emit immediately in DM order), and world info.
    fn send_world_header(&mut self, idx: usize) {
        if self.clients[idx].header_sent {
            return;
        }
        let config = Arc::clone(&self.config);
        let hub = self.hub.clone();
        let Some(snapshot) = self.world.as_ref() else { return };
        let c = &mut self.clients[idx];
        if !c.timing_sent {
            c.timing_sent = true;
            c.send(S2C_TIMING, &init_timing(snapshot.tick_ms));
        }
        c.send(0x00c8, &tile_size(snapshot.tile_w, snapshot.tile_h, snapshot.map_format));
        c.send(0x003e, &snapshot.bounds_body_with(false, snapshot.viewport()));
        if config.client_script.is_empty() {
            c.send(0x008d, world::INIT_EMPTY_8D);
        } else {
            c.send(0x008d, &config.client_script);
        }
        c.send_skin(&config, &hub);
        c.send(0x0072, &world_info(&snapshot.world_name));
        c.header_sent = true;
        c.skin_installed();
    }

    /// Second half of world init, sent after the client has declared/preloaded
    /// resources (its 0x00b7). Every body is derived from the VM snapshot and
    /// the DMB/RSC data: viewport grids, appearances, the player binding and
    /// the full world state.
    fn send_world_burst(&mut self, idx: usize) {
        if self.clients[idx].sent_refresh {
            return;
        }
        if self.clients[idx].phase == Phase::StartingClient {
            let c = &mut self.clients[idx];
            if !c.pending_world {
                c.pending_world = true;
                c.trace_world("world_placeholder");
                // DreamSeeker services its named controls after entering the
                // world window. Give it a blank viewport until the game accepts
                // this client. It must not see the live map, HUD or player yet.
                if let Some(world) = &self.world {
                    let view = world.viewport();
                    c.send(0x00c8, &tile_size(world.tile_w, world.tile_h, world.map_format));
                    c.send(0x003e, &world.bounds_body_with(false, view));
                    c.send(0x008d, &self.config.client_script);
                    c.send_skin(&self.config, &self.hub);
                    c.send(0x0072, &world_info(&world.world_name));
                    c.send(S2C_SELFREF, &WireWorld::self_ref_body(0));
                    let id = c.desktop_appid.unwrap_or(world.client_appid);
                    c.ensure_appid(world, id);
                    c.send(S2C_CLIENTBIND, &WireWorld::clientbind_body(id));
                    c.send(0x003e, &world.bounds_body_with(true, view));
                    let (turfs, areas) = world.empty_view_grids(view);
                    c.send(S2C_MAPGRID, &turfs);
                    c.send(S2C_TURFGRID, &areas);
                    c.send(S2C_INVIEW, &EMPTY_TABLE_BODY);
                    let eye = world.eye_state();
                    let delta = VisionDelta { bounds: true, ..VisionSent::fresh().delta(&eye) };
                    c.send(S2C_WORLDSTATE, &world.worldstate_for_live_eye_mode(
                        0, 0, 0, 2, true, view, &eye, SelfRec { reference: 0, key: 0 },
                        &delta, 0xffff, SelfRecordMode::Empty, 0, 0,
                    ));
                } else {
                    c.send_skin(&self.config, &self.hub);
                }
                c.skin_installed();
            }
            return;
        }
        // A production snapshot is centred on each client's own login mob. If
        // the VM has not created that mob yet, wait instead of sending a burst
        // that would park the viewport at the snapshot's fallback position.
        if self.world.is_some() && !self.clients[idx].player_ready {
            let c = &mut self.clients[idx];
            c.pending_world = true;
            c.world_requested.get_or_insert_with(Instant::now);
            return;
        }
        if self.world.is_none() {
            // Regression-fixture path used by the protocol tests, which do not
            // boot a VM. Production listen mode always installs a snapshot.
            let c = &mut self.clients[idx];
            c.sent_refresh = true;
            c.player_x = world::START_X;
            c.player_y = world::START_Y;
            c.player_dir = world::DIR_SOUTH;
            c.player_ready = true;
            c.pending_world = false;
            c.trace_world("world_burst_begin");
            c.send(0x0037, world::INIT_CONFIG_EXT);
            c.send(0x00c8, world::INIT_TILE_SIZE);
            c.send(0x003e, world::INIT_BOUNDS_1);
            c.send(0x008d, world::INIT_EMPTY_8D);
            c.send_skin(&self.config, &self.hub);
            c.send(0x0072, &world_info("Rustyond Test"));
            c.send(S2C_SELFREF, world::INIT_SELF_REF);
            c.send(S2C_APPEARANCE, world::APP_MOB);
            c.send(S2C_REFBIND, world::BIND_MOB);
            c.send(S2C_APPEARANCE, world::APP_CLIENT);
            c.send(S2C_CLIENTBIND, world::BIND_CLIENT);
            c.skin_installed();
            c.send(0x003e, world::INIT_BOUNDS_2);
            c.send(S2C_APPEARANCE, world::APP_FLOOR);
            c.send(S2C_MAPGRID, world::MAP_GRID);
            c.send(S2C_APPEARANCE, world::APP_AREA);
            c.send(S2C_TURFGRID, world::TURF_GRID);
            c.send(S2C_APPEARANCE, world::APP_OBSTACLE);
            c.send(S2C_INVIEW, world::INVIEW_OBSTACLE);
            c.send(S2C_WORLDSTATE, world::WORLDSTATE_INIT);
            c.send(S2C_STAT_PANEL, world::STAT_INITIAL);
            c.trace_world("world_burst_end");
            c.last_keepalive = Instant::now();
            return;
        }

        let (x, y, z, dir) = {
            let c = &self.clients[idx];
            (c.player_x, c.player_y, c.player_z, c.player_dir)
        };
        let viewport = self.viewport_for(idx, self.world.as_ref(), (0, 0));
        let config = Arc::clone(&self.config);
        let hub = self.hub.clone();
        let Some(snapshot) = self.world.as_ref() else { return };
        let c = &mut self.clients[idx];
        let player_appid = snapshot.player.appid;
        let client_appid = c.desktop_appid.unwrap_or(snapshot.client_appid);
        let special = |id: &u32| *id != player_appid && *id != client_appid;
        // Stock publishes the screen atoms with the rest of the boot burst:
        // their appearances and 0x0076 records come before the map grids, and
        // their sentinel-position inview records share the first 0x0008 frame.
        let hud_objects: Vec<WireObject> = c.hud.as_ref()
            .map(|hud| hud.placements.iter().map(|p| WireObject {
                pixel: [0; 4],
                object_id: p.object_id,
                reference: p.ref_id,
                key: p.key,
                appid: p.appid,
                x: u16::MAX,
                y: u16::MAX,
                z: u16::MAX,
                dir: 2,
                kind: if p.kind == 3 { 0x08 } else { 0x09 },
            }).collect())
            .unwrap_or_default();
        let me = c.self_mob;
        let (ox, oy, w, h) = snapshot.cache_rect(x, y, viewport);
        let eye_rect = c.draw_view(snapshot, viewport);
        let map_items: Vec<&WireObject> = snapshot.objects.drawn_in_rect(ox, oy, w, h, z, eye_rect)
            .into_iter()
            .filter(|o| Some(o.object_id) != me)
            .collect();
        let (turf_ids, area_ids, obj_ids) = snapshot.view_appid_groups(x, y, z, viewport, &map_items);
        let mut inview_items = map_items.clone();
        inview_items.extend(hud_objects.iter());
        let display_key = c.display_key.clone();
        // A live identity has its own interned appid and body. The boot player's
        // id is only a placeholder for connections whose VM mob is not bound.
        let identity_appid = c.identity_appid.unwrap_or(player_appid);
        let identity_body = c.identity_body.clone();

        c.sent_refresh = true;
        c.pending_world = false;
        c.world_requested = None;
        c.trace_world("world_burst_begin");
        c.vm_bound = true;
        c.player_x = x;
        c.player_y = y;
        c.player_z = z;
        c.player_dir = dir;
        let me = c.self_rec;
        if !c.header_sent {
            // Timing went out at login admission; tile size must still precede the
            // viewport grids or DreamSeeker never starts its repaint timer.
            c.send(0x00c8, &tile_size(snapshot.tile_w, snapshot.tile_h, snapshot.map_format));
            c.send(0x003e, &snapshot.bounds_body_with(false, viewport));
            if config.client_script.is_empty() {
                c.send(0x008d, world::INIT_EMPTY_8D);
            } else {
                c.send(0x008d, &config.client_script);
            }
            // Stock always declares the skin before world info. An empty body tells
            // DreamSeeker to load its default interface; without it the client
            // creates its windows hidden and never shows the map.
            c.send_skin(&config, &hub);
            c.send(0x0072, &world_info(&snapshot.world_name));
            c.header_sent = true;
        }
        if !c.selfref_sent {
            c.send(S2C_SELFREF, &WireWorld::self_ref_body(me.reference));
            c.selfref_sent = true;
        }
        if !c.identity_bound_sent {
            let named_boot_body = if identity_body.is_none() {
                snapshot.appearance_body(player_appid)
                    .map(|body| WireWorld::appearance_with_name(body, &display_key))
            } else {
                None
            };
            let player_body = identity_body.as_deref().or(named_boot_body.as_deref());
            if let Some(body) = player_body {
                c.send_appearance(snapshot, body);
                c.sent_appids.insert(identity_appid);
            }
            c.send(S2C_REFBIND, &WireWorld::refbind_body(me.reference, identity_appid));
            c.ensure_appid(snapshot, client_appid);
            c.send(S2C_CLIENTBIND, &WireWorld::clientbind_body(client_appid));
            c.identity_bound_sent = true;
        }
        // On a warm reconnect DreamSeeker can finish preload immediately.
        // Release queued control queries once its player and client are bound.
        if !c.skin_sent || !c.pending_ui.is_empty() {
            c.skin_installed();
        }
        if let Some(hud) = c.hud.clone() {
            for (id, body) in &hud.appearances {
                c.send_appearance(snapshot, body);
                c.sent_appids.insert(*id);
            }
            for body in hud.placement_bodies(2) {
                c.send(S2C_HUD, &body);
                c.hud_sent = true;
            }
            // Stock emits HUD vis_contents (0x00d8) right after 0x0076 and
            // before 0x003e/0x0061/0x0020/0x0008/0x0007. Publish any HUD holder
            // whose vis_contents children are already known (e.g. HUD screen
            // atoms); holders naming map/off-cache atoms wait for flush_vis_contents.
            let mut hud_vis = Vec::new();
            for p in &hud.placements {
                let Some(holder) = self.vis.holders.get(&p.object_id) else { continue };
                if holder.items.is_empty() { continue; }
                let mut items = Vec::with_capacity(holder.items.len());
                let mut complete = true;
                for item in &holder.items {
                    match *item {
                        VisEntry::Movable(child) => {
                            if let Some((table, reference)) = c.known_vis_ref(child) {
                                let kind = if table == Table::Mob { super::vis::VIS_MOB } else { super::vis::VIS_OBJ };
                                items.push(super::vis::VisItem { kind, value: reference });
                            } else {
                                complete = false;
                                break;
                            }
                        }
                        _ => {
                            complete = false;
                            break;
                        }
                    }
                }
                if complete {
                    let kind = if Table::for_wire_kind(p.kind) == Table::Mob {
                        super::vis::VIS_MOB
                    } else {
                        super::vis::VIS_OBJ
                    };
                    let rec = super::vis::VisRecord::Atom { kind, reference: p.ref_id, items };
                    c.vis_sent.insert(p.object_id, rec.clone());
                    hud_vis.push(rec);
                }
            }
            if !hud_vis.is_empty() {
                for body in super::vis::cell_refresh_bodies(&hud_vis) {
                    c.send(S2C_VIS_REFRESH, &body);
                }
            }
        }
        c.send(0x003e, &snapshot.bounds_body_with(true, viewport));
        // Stock publishes appearances at the point the matching grid is built:
        // turfs before 0x0061, areas before 0x0020, and loose movables after it.
        for id in turf_ids.iter().filter(|id| special(id) && !area_ids.contains(id)) {
            c.ensure_appid(snapshot, *id);
        }
        c.send(S2C_MAPGRID, &snapshot.map_grid_body_with(x, y, z, viewport));
        for id in area_ids.iter().filter(|id| special(id)) {
            c.ensure_appid(snapshot, *id);
        }
        c.areas_bound.clear();
        let mut bound = std::mem::take(&mut c.areas_bound);
        let area_grid = snapshot.turf_grid_body_bound(x, y, z, viewport, &mut bound);
        c.areas_bound = bound;
        c.cache = Some((ox, oy, z, w, h));
        c.cache_centre = Some((x, y, z));
        c.remote_anchors.clear();
        c.sync_remote_anchors(snapshot, Some(&area_grid));
        for id in obj_ids.iter().filter(|id| special(id)) {
            c.ensure_appid(snapshot, *id);
        }
        let frames = snapshot.initial_inview_frames(x, y, &inview_items, viewport);
        let (mob_frames, obj_frames): (Vec<_>, Vec<_>) =
            frames.into_iter().partition(|(typ, _)| *typ == S2C_WORLDSTATE);
        c.send_frames(obj_frames);
        let (mob, eye_atom) = c.view.as_ref().map_or((0, 0), |view| (view.mob, view.eye));
        let mut eye = c.view.as_ref().map(|view| view.eye_state)
            .unwrap_or_else(|| snapshot.eye_state());
        eye.eye_ref = wire_eye_ref(snapshot, eye_atom, mob);
        // A world burst is a fresh link's first frame: every vision field
        // goes out, with the pixel offset and the eye bounds.
        c.vision_sent = VisionSent::fresh();
        let delta = VisionDelta { bounds: true, ..c.take_vision(&eye, None) };
        let (record, mode) = c.take_self_record(Some(snapshot), mob, eye_atom);
        let self_appid = if eye.turf_eye.is_some() {
            c.self_appearance_appid(Some(snapshot), mob, dir)
        } else {
            identity_appid
        };
        c.send(
            S2C_WORLDSTATE,
            &snapshot.worldstate_for_live_eye_mode(
                x, y, z, dir, true, viewport, &eye, record, &delta, self_appid,
                mode, mob, eye_atom,
            ),
        );
        // The boot `0x0008` header and this frame both carry the origin.
        c.view_origin_sent = (0, 0);
        c.note_view_origin(snapshot, x, y, viewport);
        c.area_sent = Some(snapshot.eye_area_ref(x, y, z));
        // Other mobs live in the mob table, which only `0x0007` addresses; send
        // them once the client's own eye frame has gone out.
        c.send_frames(mob_frames);
        c.send(S2C_STAT_PANEL, &WireWorld::stat_panel_body(me, identity_appid, snapshot.turf_stat_ref(x, y, z)));
        // One line per connection: the point from which the client has the map,
        // which tests wait for before sending input (tests/live).
        let addr = c.addr;
        c.trace_world("world_burst_end");
        for line in self.conn_log.event(addr, "world_burst", Instant::now(), || format!("[net] world burst sent to {addr}")) {
            eprintln!("{line}");
        }
        c.last_keepalive = Instant::now();
        let saved_image_children = std::mem::take(&mut c.image_children);
        let saved_image_held: Vec<((Table, u32), Held)> = saved_image_children
            .values()
            .filter_map(|key| c.held.get(key).map(|&h| (*key, h)))
            .collect();
        c.reset_records();
        let c = &mut c.map;
        c.anim_pending.clear();
        c.anim_delivered.clear();
        c.terrain_animations_seen.clear();
        for (key, held) in saved_image_held {
            c.held.insert(key, held);
            c.held_by_object.insert(held.object, key);
        }
        c.image_children = saved_image_children;
        if let Some(client) = c.vm_client { c.anim_pending.push(client); }
        if let Some(mob) = c.self_mob { c.anim_pending.push(mob); }
        if let Some(hud) = &c.hud {
            c.anim_pending.extend(hud.placements.iter().map(|p| p.object_id));
        }
        for o in &map_items {
            c.hold(super::ids::Table::for_kind(o.kind), o);
        }
        for (object, kind, effect) in std::mem::take(&mut c.pending_flicks) {
            c.flick(Some(snapshot), object, kind, &effect);
        }
        let sent = c.view.get_or_insert_with(|| ClientView::from_viewport(0, x, y, z, dir, viewport));
        if sent.mob == 0 {
            sent.focus_mob(c.self_mob.unwrap_or(snapshot.player.object_id));
        }
        sent.set_viewport(viewport);
        c.view_sent = Some(sent.clone());
        if wire_log_enabled() {
            c.log(format!(
                "world burst: {}x{} spawn=({x},{y}) self ref={} {} objects, {} verbs",
                snapshot.width,
                snapshot.height,
                me.reference,
                map_items.len(),
                config.verb_frames.len()
            ));
        }
    }

    /// Queue one arrow-key step for the VM. The server no longer invents a
    /// position: `Vm::walk_client_mob` runs the real `Move()` chain and
    /// `apply_moved_mob` serializes whatever the DM world actually did.
    fn move_player(&mut self, idx: usize, dir: u8) {
        let connection = self.clients[idx].conn_id;
        self.commands.push(ClientCommand::Move(MoveIntent {
            connection,
            dir,
            received_at: Some(self.clients[idx].last_input_at),
            trace: crate::input_trace::received(connection, "move", u32::from(dir), self.clients[idx].last_input_at),
        }));
    }

    /// Serialize a VM-confirmed mob move to the owning connection. `turf` is the
    /// mob's new turf; wire coordinates are zero-based while the VM's are
    /// 1-based. Other connections see the move through the journal.
    pub fn apply_moved_mob(&mut self, vm: &Vm<'_>, connection: u64, mob: u32, turf: u32, dir: u8) -> bool {
        let Some((x, y, z)) = vm_turf_wire_coords(vm, turf) else {
            if let Some(idx) = self.client_index_by_conn(connection) {
                self.clients[idx].log(format!("move mob={mob} to unknown turf={turf}"));
            }
            return false;
        };
        if let Some(idx) = self.client_index_by_conn(connection) && let Some(world) = self.world.as_ref() {
            let view = self.clients[idx].viewport_in(world);
            let pixel = self.clients[idx]
                .view
                .as_ref()
                .map_or([0; 4], |v| v.eye_state.pixel);
            self.resolve_tiles(vm, (x, y, z), view, pixel);
        }
        self.apply_moved_to(connection, mob, (x, y, z), dir)
    }

    /// Refresh the wire state a successful step is about to serialize.
    ///
    /// TG recomputes `glide_size` inside `/client/Move()`, after the VM's
    /// movement call starts and before it returns. The view resync at the end
    /// of the tick is too late for the movement frame, so publish the live eye
    /// state and own-mob appearance here. `apply_moved_mob` then sends the step
    /// with the value that actually drove it, as dd.exe does.
    ///
    /// `Atom_SetDir` (101f9510) only interns a new appearance for a nonzero dir
    /// that differs from the atom's current dir. This client's last own-mob
    /// body tells us the current dir: only a turn to a different nonzero dir
    /// gets the raw dir byte and `0x200`. Repeated steps in the same direction,
    /// including the first step in the boot direction, reuse the earlier look.
    ///
    /// Eye values come from `client.eye` when the client is looking through a
    /// different atom (FUN_101e4d00); only the pixel offsets come from the
    /// client itself (Client_WriteVar 10174a70).
    pub fn prepare_moved_mob(
        &mut self,
        vm: &Vm<'_>,
        resources: &[ResourceFile],
        connection: u64,
        mob: u32,
        dir: u8,
    ) {
        let Some(idx) = self.client_index_by_conn(connection) else {
            return;
        };
        let client_id = self.clients[idx].vm_client;
        let identity_appid = self.clients[idx].identity_appid;
        let cached_meta = self.clients[idx].identity_meta;
        let (view_mode, current_dir) = {
            let Some(world) = self.world.as_ref() else { return };
            // Start from this client's own last appearance, not the shared boot
            // map: the latter would forget a turn back to the boot direction.
            let appid = identity_appid.unwrap_or_else(|| world.player_appid(dir));
            let current_dir = if let Some((meta_appid, meta_dir, _)) = cached_meta
                && meta_appid == appid
            {
                meta_dir
            } else {
                world.appearance_body(appid)
                    .and_then(|body| AppearanceRecord::decode(body, wide_verb_ids()))
                    .map_or(0, |record| record.dir)
            };
            (world.view_mode, current_dir)
        };
        let moved = step_changes_appearance(current_dir, dir);
        let mob_mapped = crate::net::wire::mob_has_map_appearance(vm, mob);
        let eye_atom = client_id
            .and_then(|client| vm.field_by_name(Val::object(client), "eye"))
            .filter(|value| value.tag == 0x29)
            .map_or(mob, |value| value.data);
        self.resolve_pending_object(vm, eye_atom);
        let eye = eye_state_for_vm(vm, eye_atom, view_mode).map(|mut eye| {
            eye.turf_eye = explicit_turf_eye(vm, mob, eye_atom);
            if let Some(client) = client_id {
                eye.pixel = super::wire::pixel_offsets(vm, client);
            }
            if let Some(world) = self.world.as_ref() {
                eye.eye_ref = wire_eye_ref(world, eye_atom, mob);
            }
            eye
        });
        let c = &mut self.clients[idx];
        if c.plan.is_some() { c.step_eye(mob, eye_atom, mob_mapped, dir, eye); }
        c.publish(move |link| link.step_eye(mob,eye_atom,mob_mapped,dir,eye));
        let missed = vm.icon_store.missed_ordinals();
        let Some(probe) = self.own_mob_body(vm, resources, mob, 0, dir, moved) else {
            return;
        };
        // `Atom_SetDir` does not intern when the appearance is unchanged (the
        // first step in the boot direction). `intern_identity_body` keeps that
        // appid rather than allocating a second, identical look under a new id,
        // and drops the replaced body's user count on a real turn.
        let Some((appid, body)) = self.intern_identity_body(idx, probe) else {
            return;
        };
        let digest = (vm.icon_store.missed_ordinals() == missed)
            .then(|| super::wire::atom_appearance_digest(vm, mob));
        let c = &mut self.clients[idx];
        c.identity_meta = Some((appid, dir, moved));
        c.identity_digest = digest.map(|d| (mob, dir, moved, d));
        if let Some(world) = &mut self.world { c.retain_identity_members(world, appid, &body); }
        if c.plan.is_some() {
            c.identity_mob = Some(mob);
            c.identity_appid = Some(appid);
            c.identity_body = Some(body.clone().into());
        }
        c.publish(move |link| {
            link.identity_mob = Some(mob);
            link.identity_appid = Some(appid);
            link.identity_body = Some(body.into());
        });
    }

    /// As `apply_moved_mob`, with wire coordinates already resolved.
    pub fn apply_moved_to(&mut self, connection: u64, mob: u32, (x, y, z): (u16, u16, u16), dir: u8) -> bool {
        let Some(idx) = self.client_index_by_conn(connection) else {
            return false;
        };
        let c = &mut self.clients[idx];
        c.pending_vis_checked_epoch = 0;
        if self.world.is_some() && c.sent_refresh { self.key_moved_mobs.insert(mob); }
        if let Some(world) = self.world.as_ref() {
            if c.plan.is_some() {
                let view = c.view.get_or_insert_with(|| ClientView::new(world));
                view.mob = mob;
                view.dir = dir;
                c.project_position(x,y,z);
                c.player_dir = dir;
                if c.sent_refresh {
                    let viewport = c.viewport_in(world);
                    c.project_follow(world,x,y,z,viewport);
                    c.project_objects(world,None);
                }
            }
            let eye = c.view.as_ref().map(|v| v.eye);
            c.publish_eye_scene(world, eye, move |link,scene| { link.moved(Some(scene),mob,(x,y,z),dir); });
        } else {
            c.publish(move |link| { link.moved(None,mob,(x,y,z),dir); });
        }
        true
    }

    /// Answer the client's atom-table poll (c2s `0x000b` for mob ids, `0x003d`
    /// for obj ids; Fugue `model/resync.h`): each id still in the scene gets
    /// its binding (`0x0009` / `0x0024`), the rest one "gone" frame
    /// (`0x006e` / `0x006f`) so the client frees them.
    fn answer_poll(&mut self, idx: usize, table: Table, body: &[u8]) {
        let Some(world) = self.world.as_ref() else { return };
        let c = &mut self.clients[idx];
        let mut gone = Vec::new();
        for id in body.chunks_exact(4).filter_map(le32) {
            let appid = if table == Table::Mob && id == c.self_rec.reference && c.self_mob.is_some() {
                Some(c.identity_appid.unwrap_or(world.player.appid))
            } else if let Some(held) = c.held.get(&(table, id)) {
                Some(held.appid)
            } else if let Some(p) = c.hud_by_ref.get(&(table, id)) {
                Some(p.appid)
            } else if let Some(&(_, appid, _)) = c.sent_contents.get(&(table, id)) {
                Some(appid)
            } else if let Some(object) = world.refs.owner(table, id) {
                world.objects.get(object).map(|o| o.appid)
            } else if table == Table::Mob && world.refs.is_reserved(Table::Mob, id) {
                Some(world.player.appid)
            } else {
                None
            };
            match appid {
                Some(appid) => {
                    c.ensure_appid(world, appid);
                    let typ = if table == Table::Mob { S2C_REFBIND } else { S2C_OBJBIND };
                    c.send(typ, &WireWorld::refbind_body(id, appid));
                    if c.out_overflow {
                        break;
                    }
                }
                None => gone.extend_from_slice(&id.to_le_bytes()),
            }
        }
        if !gone.is_empty() && !c.out_overflow {
            let typ = if table == Table::Mob { S2C_MOB_GONE } else { S2C_OBJ_GONE };
            c.send(typ, &gone);
        }
    }

    /// Answer c2s `0x0085`: bare u32 area ids. A known area gets its
    /// appearance (when not yet sent) and `0x0086 [area][appid]`; an unknown
    /// one `0x0087 [area]`.
    fn answer_area_query(&mut self, idx: usize, body: &[u8]) {
        let world = self.world.as_ref();
        let c = &mut self.clients[idx];
        for id in body.chunks_exact(4).filter_map(le32) {
            let appid = world.and_then(|w| w.area_appids.get(id));
            match (world, appid) {
                (Some(world), Some(appid)) => {
                    c.ensure_appid(world, appid);
                    let mut reply = id.to_le_bytes().to_vec();
                    reply.extend_from_slice(&appid.to_le_bytes());
                    c.send(S2C_AREA_APPEARANCE, &reply);
                }
                _ => c.send(S2C_AREA_GONE, &id.to_le_bytes()),
            }
            if c.out_overflow {
                break;
            }
        }
    }

    /// c2s `0x000c` / `0x0023`: the client lacks these appearances; DD resends
    /// each one even if it was sent before. Deduplicated per frame and rate-
    /// limited per link because DreamSeeker evicts cached appearances (`0x0073`)
    /// and appids are recycled across a round.
    fn resend_appearances(&mut self, idx: usize, body: &[u8]) {
        let Some(world) = self.world.as_ref() else { return };
        let c = &mut self.clients[idx];
        for appid in body.chunks_exact(4).filter_map(le32) {
            if c.identity_appid == Some(appid) {
                if let Some(identity) = c.identity_body.clone() {
                    c.send_appearance(world, &identity);
                    if c.out_overflow {
                        break;
                    }
                    continue;
                }
            }
            c.sent_appids.remove(&appid);
            c.ensure_appid(world, appid);
            if c.out_overflow {
                break;
            }
        }
    }

    fn on_command(&mut self, idx: usize, typ: u16, body: &[u8]) -> Result<(), String> {
        self.note_input(idx, typ);
        if matches!(typ, C2S_RESDECLARE | C2S_RESOURCE | C2S_PRODUCED | S2C_WINGET | C2S_TOPIC) {
            self.clients[idx].ui_event("received", typ, body.len());
        }
        match typ {
            C2S_QUIT => {
                // Stock acknowledges a voluntary quit with a zero reason. The
                // client can already be opening another socket for .reconnect.
                let deadline = self.now_instant() + Duration::from_secs(10);
                let client = &mut self.clients[idx];
                client.ui_event("quit_ack", typ, 2);
                client.send(S2C_QUIT, &0u16.to_le_bytes());
                client.phase = Phase::Quitting { deadline };
                let conn = client.conn_id;
                let object = client.vm_client.take();
                self.purge_link_queues(conn, object);
                self.closed_clients.extend(object);
            }
            C2S_RESDECLARE => {
                if body.len() < 4 {
                    if self.clients[idx].res_sent > 0 && !self.clients[idx].load_rsc_sent {
                        self.send_empty_load_rsc(idx);
                    }
                    return Ok(());
                }
                if self.clients[idx].res_decl_credits == 0 {
                    let c = &mut self.clients[idx];
                    c.drops.res_declare_refused += 1;
                    c.log_limit("res_declare_repeat", || {
                        "refused resource declaration (already declared current resource list)".to_owned()
                    });
                    return Ok(());
                }
                let total_resources = self.config.resources.len() + self.dynamic_resources.len();
                let raw_count = body.len() / 4;
                if raw_count > total_resources {
                    let c = &mut self.clients[idx];
                    c.drops.ids_truncated += (raw_count - total_resources) as u64;
                    c.log_limit("res_declare_cap", || {
                        format!(
                            "capped resource declaration from {raw_count} to {total_resources} entries"
                        )
                    });
                }
                let ords = parse_res_declare_bounded(body, total_resources);
                self.answer_declaration(idx, &ords);
            }
            C2S_FILE_RESULT => {
                if let Some(reply) = parse_file_result(body) {
                    let key = (self.clients[idx].conn_id, reply.id);
                    if let Some((_, id, _)) = self.file_requests.remove(&key) {
                        self.prompt_replies.push(PromptReply { id, answer: reply.answer });
                    }
                }
            }
            C2S_RESOURCE => {
                if let Some(pull) = parse_resource_pull(body) {
                    self.answer_pull(idx, &pull);
                } else if body.len() == 9 && matches!(body[8], 1 | 2) {
                    let c = &mut self.clients[idx];
                    let rid = le32(body).unwrap();
                    let request = le32(&body[4..]).unwrap();
                    if c.transfers.get(&rid).is_some_and(|t| t.request == request) {
                        let transfer = c.transfers.remove(&rid).unwrap();
                        let retained = c.pushed_transfer_bytes - transfer.held_file_bytes;
                        c.set_pushed_transfer_bytes(retained);
                        c.resume_offers(self.config.client_limits.max_active_transfers);
                    }
                    let key = (c.conn_id, request);
                    if body[8] == 2 && self.file_requests.get(&key).is_some_and(|&(expected, _, _)| expected == rid) {
                        let (_, id, _) = self.file_requests.remove(&key).unwrap();
                        self.prompt_replies.push(PromptReply { id, answer: PromptAnswer::Num(0.) });
                    }
                }
            }
            C2S_VERB_REQUEST => {
                let mut requested_count = 0usize;
                let mut answered_count = 0usize;
                let config = Arc::clone(&self.config);
                let c = &mut self.clients[idx];
                for id in body
                    .chunks_exact(4)
                    .filter_map(le32)
                {
                    requested_count += 1;
                    if let Some(frame) = config.verb_definitions.get(&id) {
                        c.send(0x0011, frame);
                        c.sent_verb_defs.insert(id);
                        answered_count += 1;
                        if c.out_overflow {
                            break;
                        }
                    }
                }
                if wire_log_enabled() {
                    c.log(format!(
                        "verb request ids={} answered={}",
                        requested_count, answered_count
                    ));
                }
            }
            // DD echoes an empty 0x0016, which clears the client's
            // ping-outstanding flag.
            C2S_KEEPALIVE => self.clients[idx].send(S2C_KEEPALIVE, &[]),
            // The prompt sync marker: DD sends the body back unchanged as 0x0090.
            C2S_SYNC_MARKER => self.clients[idx].send(S2C_SYNC_MARKER, body),
            C2S_IDLE_REPLY => { /* 0x90 answers our 0x8f */ }
            C2S_APPEARANCE_REQUEST | C2S_APPEARANCE_REQUEST_ONE => {
                let ids = if typ == C2S_APPEARANCE_REQUEST_ONE { body.get(..4).unwrap_or(&[]) } else { body };
                if let Some(trace) = &mut self.clients[idx].trace { trace.appearances_requested(ids); }
                self.resend_appearances(idx, ids);
            }
            C2S_APPEARANCE_DROPPED => {
                // The client freed these; resend each the next time it is named. DD forgets
                // every id listed, and so must this: an id left marked as sent is never sent
                // again, so a turf whose appearance was forgotten would go out naming an
                // overlay the client no longer holds, and the client draws the turf without
                // it. The frame size bounds the list, and forgetting sends nothing, so
                // `max_ids_per_message` (a cap on answers) does not apply.
                let c = &mut self.clients[idx];
                if let Some(trace) = &mut c.trace { trace.appearances_dropped(body); }
                if let Some(delay) = debug_drop_delay() {
                    c.held_drops.push_back((Instant::now() + delay, body.to_vec()));
                } else {
                    c.client_dropped(body);
                }
            }
            C2S_RESYNC_MOB => self.answer_poll(idx, Table::Mob, body.get(..4).unwrap_or(&[])),
            C2S_RESYNC_OBJ => self.answer_poll(idx, Table::Obj, body.get(..4).unwrap_or(&[])),
            C2S_GROUP_REQUEST => {
                // DD answers with one u32 per member of the client mob's group
                // list. rustyond does not model `mob.group` on the wire yet, so
                // the list is always empty. DD sends nothing without a mob.
                let has_world = self.world.is_some();
                let c = &mut self.clients[idx];
                if c.self_mob.is_some() || !has_world {
                    c.send(S2C_GROUP, &[]);
                }
            }
            C2S_CLIENT_RATE => {
                let rate = body.get(..2).map_or(0, |b| u16::from_le_bytes([b[0], b[1]]));
                let c = &mut self.clients[idx];
                c.client_rate = rate.clamp(1, 255) as u8;
                c.log(format!("client rate {}", c.client_rate));
            }
            C2S_AREA_QUERY => self.answer_area_query(idx, body),
            C2S_PRODUCED => {
                // Stock DD waits for this before continuing world init, and
                // always emits an empty `##action=load_rsc` bundle when the
                // client declared zero resources (warm cache / reconnect).
                if self.clients[idx].res_sent > 0 && !self.clients[idx].load_rsc_sent {
                    self.send_empty_load_rsc(idx);
                }
                self.clients[idx].preload_done = true;
                if let Some(login) = self.clients[idx].admitted_login.take() {
                    self.send_world_header(idx);
                    let c = &mut self.clients[idx];
                    c.pending_world = true;
                    c.world_requested.get_or_insert_with(Instant::now);
                    self.ready_logins.push(login);
                    return Ok(());
                }
                let c = &self.clients[idx];
                if self.config.door.is_some() && super::door::events_enabled()
                    && !c.sent_refresh && !c.pending_world {
                    eprintln!("[door] client finished initial preload; requested resources={}", c.declared_ordinals.len());
                }
                self.send_world_burst(idx);
            }
            0x000d => {
                // DD stores this u16 on the link and sends nothing. (The 0x0009
                // and 0x0018 that follow it in captures answer the client's
                // 0x000b poll and 0x0019 group request.)
                if wire_log_enabled() {
                    let value = body.get(..2).map(|b| u16::from_le_bytes([b[0], b[1]]));
                    self.clients[idx].log(format!("0x000d value={value:?}"));
                }
            }
            C2S_TOPIC => {
                let max_topic = self.config.client_limits.max_topic_bytes;
                let Some(href) = parse_topic_href(body, max_topic) else {
                    let c = &mut self.clients[idx];
                    c.drops.topic_oversize += 1;
                    c.log_limit("topic_size", || {
                        format!("dropped oversize topic href (limit {max_topic} bytes)")
                    });
                    return Ok(());
                };
                if let Some(trace) = &mut self.clients[idx].trace { trace.topic(&href, false); }
                if ui_events() {
                    // Stock tgui uses a client Topic for window readiness. Match only
                    // these two public markers and never emit the URL or its values.
                    let mut fields = href.trim_start_matches('?').split([';', '&']);
                    if fields.clone().any(|s| s == "tgui=1") && fields.clone().any(|s| s == "type=ready")
                        && fields.any(|s| s == "window_id=browseroutput") {
                        self.clients[idx].ui_event("chat_ready", typ, body.len());
                    }
                }
                let connection = self.clients[idx].conn_id;
                self.topics.push(TopicInvocation { connection, href: href.clone() });
                self.clients[idx].log(super::format_wire_topic_log(
                    "topic",
                    &href,
                    None,
                    super::wire_log_secrets(),
                ));
            }
            0x00a9 => {
                // Reply to our winget query: [value\0][reqid u32], backslashes
                // doubled. The stock client must answer or the DM proc parks.
                if wire_log_enabled() {
                    eprintln!(
                        "[net] winget answer body len={} {}",
                        body.len(),
                        hex_dump(body)
                    );
                }
                if let Some((req_id, value)) = parse_winget_reply(body) {
                    if wire_log_enabled() {
                        eprintln!(
                            "[net] winget answer req={req_id} value={}",
                            super::escape_log_text(&value)
                        );
                    }
                    if self.winget_sent.get(&req_id).is_some_and(|(owner, _, _)| *owner == self.clients[idx].conn_id) {
                        let (_, _, names) = self.winget_sent.remove(&req_id).unwrap();
                        if let (Some(trace), Some(names)) = (&mut self.clients[idx].trace, names) {
                            let bytes = body.iter().position(|&b| b == 0).unwrap_or(body.len());
                            trace.line("winget_reply", &format!("control={names} request={req_id} bytes={bytes}"));
                        }
                        self.winget_replies.push((req_id, value));
                    }
                } else if wire_log_enabled() && body.contains(&0) {
                    eprintln!("[net] winget answer with unreadable req id");
                }
            }
            C2S_INPUT_EXPAND => {
                // [00][id u32][u32 0]: stock asks an in-list prompt for its choices.
                if let Some(id) = parse_input_expand(body) {
                    let owner = self.clients[idx].vm_client;
                    let body = self.prompts.get(&id)
                        .filter(|p| owner.is_some_and(|client| client == p.client))
                        .map(|p| input_choices(&p.choices.iter().map(|c| c.0.clone()).collect::<Vec<_>>()))
                        .unwrap_or_else(|| input_choices(&[]));
                    self.clients[idx].log(format!("prompt choices id={id}"));
                    self.clients[idx].send(S2C_INPUT_CHOICES, &body);
                }
            }
            C2S_ATOM_ARG_RESOLVE => {
                // A right-click verb's `in world` atom argument: DS cannot
                // encode a turf's ref directly, so it sends the name and DM
                // ref from the popup row and waits for a ResolveReply before
                // it sends the verb frame. dd.exe's reply is [kind][cell][0].
                let max_text = self.config.client_limits.max_text_arg_bytes;
                if let Some((mask, text)) = parse_atom_arg_resolve_bounded(body, max_text) {
                    if let Some((kind, value)) = atom_arg_ref_from_text(&text) {
                        let reply = input_resolved(kind, value);
                        self.clients[idx].log(format!("atom arg resolve {text:?} -> {kind}:{value}"));
                        self.clients[idx].send(S2C_INPUT_RESOLVED, &reply);
                    } else {
                        // The world-atom popup DD builds for 0x007c sends a
                        // plain name, without a `.0x` suffix. Find that atom
                        // among the world atoms on the next VM tick.
                        self.world_args.push(WorldArgInvocation {
                            resolving: true,
                            connection: self.clients[idx].conn_id,
                            type_mask: mask,
                            text,
                        });
                    }
                }
            }
            C2S_WORLD_ARG_EXPAND => {
                // DD builds the `in world` popup from every atom in world,
                // filtered by this mask and the typed text.
                let max_text = self.config.client_limits.max_text_arg_bytes;
                if let Some((type_mask, text)) = parse_world_arg_expand_bounded(body, max_text) {
                    self.clients[idx].log(format!(
                        "world arg expand mask={type_mask:#x} text={text:?}"
                    ));
                    self.world_args.push(WorldArgInvocation {
                        resolving: false,
                        connection: self.clients[idx].conn_id,
                        type_mask,
                        text,
                    });
                }
            }
            C2S_INPUT_RESOLVE => {
                // [choice\0][id u32][u32 0]: answer with the registered DMValue.
                let max_text = self.config.client_limits.max_text_arg_bytes;
                if let Some(req) = parse_input_resolve_bounded(body, max_text) {
                    // DreamSeeker sends the choice already escaped by listPickText:
                    // DM-escaped, spaces as '-', one trailing space. Compare that
                    // directly with the same transformation of each shown choice.
                    let wanted = req.choice.as_str();
                    let owner = self.clients[idx].vm_client;
                    let body = self.prompts.get(&req.id)
                        .filter(|p| owner.is_some_and(|client| client == p.client))
                        .and_then(|p| p.choices.iter().find(|(shown, _, _)| input_choice_text(shown) == wanted))
                        .map(|(_, kind, value)| input_resolved(*kind, *value))
                        .unwrap_or_else(|| input_resolved(0, 0x0000_ffff));
                    self.clients[idx].log(format!("prompt resolve id={} choice={:?}", req.id, req.choice));
                    self.clients[idx].send(S2C_INPUT_RESOLVED, &body);
                }
            }
            0x0092 => {
                // Alert answer: [id u32][answer\0].
                let max_text = self.config.client_limits.max_text_arg_bytes;
                if let Some(reply) = parse_alert_reply_bounded(body, max_text) {
                    let owner = self.clients[idx].vm_client;
                    if self.prompts.get(&reply.id)
                        .is_some_and(|p| owner.is_some_and(|client| client == p.client))
                    {
                        self.clients[idx].log(format!("alert answer id={} {:?}", reply.id, reply.answer));
                        self.prompts.remove(&reply.id);
                        self.prompt_replies.push(reply);
                    }
                }
            }
            S2C_INPUT_PROMPT => {
                // Input answer: [kind u8][value][id u32]. Map an in-list value
                // back to its registered index before handing it to the VM.
                let max_text = self.config.client_limits.max_text_arg_bytes;
                if let Some(mut reply) = parse_input_reply_bounded(body, max_text) {
                    let owner = self.clients[idx].vm_client;
                    if self.prompts.get(&reply.id)
                        .is_some_and(|p| owner.is_some_and(|client| client == p.client))
                    {
                        if let PromptAnswer::Choice { kind, value } = &reply.answer {
                            let (kind, value) = (*kind, *value);
                            let index = self.prompts.get(&reply.id).and_then(|p| {
                                p.choices.iter().position(|(_, k, v)| *k == kind && *v == value)
                            });
                            reply.answer = index.map(PromptAnswer::Index).unwrap_or(PromptAnswer::Null);
                        }
                        self.clients[idx].log(format!("input answer id={} {:?}", reply.id, reply.answer));
                        self.prompts.remove(&reply.id);
                        self.prompt_replies.push(reply);
                    }
                }
            }
            C2S_SOUND_QUERY => {
                if let Some(id) = le32(body)
                    && self.clients[idx].vm_client.is_some_and(|owner| self.sound_queries.get(&id) == Some(&owner))
                    && let Some(reply) = parse_sound_query_reply(body)
                {
                    self.sound_queries.remove(&id);
                    self.prompt_replies.push(reply);
                }
            }
            C2S_MEASURE_TEXT => {
                // [w u16][h u16][id u32]. DD resumes the parked proc with
                // "<w>x<h>", or null for ffff/ffff, and ends the link for an id
                // it never asked about.
                if let Some(reply) = parse_measure_reply(body) {
                    let owner = self.clients[idx].vm_client;
                    if self.prompts.get(&reply.id)
                        .is_some_and(|p| owner.is_some_and(|client| client == p.client))
                    {
                        self.clients[idx].log(format!("measure answer id={} {:?}", reply.id, reply.answer));
                        self.prompts.remove(&reply.id);
                        self.prompt_replies.push(reply);
                    } else {
                        return Err(self.clients[idx].send_quit(QuitReason::Unexpected, 0));
                    }
                }
            }
            C2S_POLL_MOBS => self.answer_poll(idx, Table::Mob, body),
            C2S_POLL_OBJS => self.answer_poll(idx, Table::Obj, body),
            C2S_INPUT => {
                let str_limits = ParseStringLimits {
                    max_control: self.config.client_limits.max_control_bytes,
                    max_params: self.config.client_limits.max_params_bytes,
                    max_text: self.config.client_limits.max_text_arg_bytes,
                };
                if let Some(cmd) = parse_input_bounded(body, super::appearance::wide_verb_ids(), str_limits) {
                    self.clients[idx].log(format!("input {cmd:?}"));
                    let mut wanted: Vec<(u8, u32)> = Vec::new();
                    match &cmd {
                        InputCommand::Mouse(command) => {
                            for value in [&command.over, &command.location] {
                                if let MouseValue::Atom { kind, ref_id, .. } = value {
                                    wanted.push((*kind, *ref_id));
                                }
                            }
                        }
                        InputCommand::MouseExt(command) => {
                            for value in &command.args {
                                if let MouseValue::Atom { kind, ref_id, .. } = value {
                                    wanted.push((*kind, *ref_id));
                                }
                            }
                        }
                        InputCommand::Verb { src_kind, src_ref, args, .. } => {
                            wanted.push((*src_kind, *src_ref));
                            for arg in args {
                                if let VerbArg::Atom { kind, ref_id, .. } = arg {
                                    wanted.push((*kind, *ref_id));
                                }
                            }
                        }
                        _ => {}
                    }
                    let refs = self.client_ref_map(idx, &wanted);
                    match cmd {
                        InputCommand::Move { dir } => {
                            self.move_player(idx, dir);
                        }
                        InputCommand::Mouse(command) => {
                            self.mouse.push(MouseInvocation {
                                connection: self.clients[idx].conn_id,
                                self_ref: self.clients[idx].self_rec.reference,
                                command,
                                refs,
                            });
                        }
                        InputCommand::MouseExt(command) => {
                            self.mouse_ext.push(MouseExtInvocation {
                                connection: self.clients[idx].conn_id,
                                self_ref: self.clients[idx].self_rec.reference,
                                command,
                                refs,
                            });
                        }
                        InputCommand::Verb { id, src_kind, src_ref, args } => {
                            let self_ref = self.clients[idx].self_rec.reference;
                            self.clients[idx].log(format!(
                                "verb id={id} src_kind={src_kind} src_ref={src_ref} self={}",
                                src_ref == self_ref
                            ));
                            self.commands.push(ClientCommand::Verb(VerbInvocation {
                                client: idx,
                                connection: self.clients[idx].conn_id,
                                received_at: Some(self.clients[idx].last_input_at),
                                trace: crate::input_trace::received(self.clients[idx].conn_id, "verb", id, self.clients[idx].last_input_at),
                                id,
                                src_kind,
                                src_ref,
                                self_ref,
                                args,
                                refs,
                            }));
                        }
                        _ => {}
                    }
                }
            }
            C2S_VERB_EXPAND | C2S_LIST_RESOLVE => {
                let max_text = self.config.client_limits.max_text_arg_bytes;
                if let Some(request) = parse_verb_list_request_bounded(body, max_text) {
                    let mut wanted: Vec<(u8, u32)> = Vec::new();
                    if Table::for_input_kind(request.src_kind).is_some() {
                        wanted.push((request.src_kind, request.src_ref));
                    }
                    for arg in &request.args {
                        if let VerbArg::Atom { kind, ref_id, .. } = arg
                            && Table::for_input_kind(*kind).is_some()
                        {
                            wanted.push((*kind, *ref_id));
                        }
                    }
                    let refs = self.client_ref_map(idx, &wanted);
                    if wire_log_enabled() {
                        self.clients[idx].log(format!(
                            "verb list type=0x{typ:04x} filter={} mask={:#x} src_kind={:#x} src_ref={:#x} text={:?}",
                            request.filter, request.type_mask, request.src_kind, request.src_ref, request.text
                        ));
                    }
                    let invocation = VerbListInvocation {
                        connection: self.clients[idx].conn_id,
                        request,
                        refs,
                    };
                    if typ == C2S_VERB_EXPAND {
                        self.verb_expands.push(invocation);
                    } else {
                        self.verb_resolves.push(invocation);
                    }
                }
            }
            C2S_CERT_ANSWER => { /* guest server: ignore hub certificates */ }
            C2S_STAT_TAB => {
                // [u16 index][u8 token][name\0]: the player picked a stat tab.
                let max_control = self.config.client_limits.max_control_bytes;
                if let (Some(client), Some((index, token, name))) =
                    (self.clients[idx].vm_client, parse_stat_tab_bounded(body, max_control))
                {
                    if wire_log_enabled() {
                        self.clients[idx].log(format!("stat tab index={index} token={token} name={name:?}"));
                    }
                    self.stat_tabs.push((client, index, token, name));
                }
            }
            _ if dd_handles_c2s(typ) => {
                // DD has a handler for this id that rustyond does not implement
                // yet; keep the link.
                // Observe only the kind of an ordinary, admitted game request.
                // A stock client's local commands can otherwise appear inert.
                if ui_events() && self.lifecycle.admitted(&self.clients[idx])
                    && dd_handles_game_c2s(typ)
                {
                    self.clients[idx].ui_event("unhandled_game", typ, body.len());
                }
                if wire_log_enabled() {
                    self.clients[idx].log(format!("unhandled c2s type=0x{typ:04x} len={}", body.len()));
                }
            }
            _ => {
                // DD's in-game dispatcher logs "Unexpected message", sends
                // reason 2 and drops the link for any other id.
                let conn_id = self.clients[idx].conn_id;
                self.log_link_diag(conn_id, super::DiagKind::UnexpectedC2s, || {
                    format!("unexpected c2s type=0x{typ:04x}; ending the link")
                });
                return Err(self.clients[idx].send_quit(QuitReason::Unexpected, 0));
            }
        }
        Ok(())
    }

    fn send_empty_load_rsc(&mut self, idx: usize) {
        let max_active_transfers = self.config.client_limits.max_active_transfers;
        let payload = TransferPayload::File {
            packets: vec![Some(Arc::from(EMPTY_LOAD_RSC_GZIP.as_slice()))],
            len: EMPTY_LOAD_RSC_GZIP.len(),
        };
        let mut transfer = Transfer::new(2, payload, RES_CHUNK, false, Instant::now());
        transfer.is_load_rsc = true;
        let c = &mut self.clients[idx];
        c.load_rsc_sent = true;
        c.offer_transfer(u32::MAX, transfer, make_empty_bundle_offer(), max_active_transfers);
    }

    fn answer_declaration(&mut self, idx: usize, ords: &[u32]) {
        if ords.is_empty() {
            return;
        }
        let total_resources = self.config.resources.len() + self.dynamic_resources.len();
        let max_active_transfers = self.config.client_limits.max_active_transfers;
        let static_count = self.config.resources.len();
        let announced = self.clients[idx].res_sent.min(total_resources);
        if self.clients[idx].res_decl_credits == 0 {
            let c = &mut self.clients[idx];
            c.drops.res_declare_refused += 1;
            c.log_limit("res_declare_repeat", || {
                "refused resource declaration (already declared current resource list)".to_owned()
            });
            return;
        }
        self.clients[idx].res_decl_credits -= 1;
        if ords.len() > total_resources {
            let excess = ords.len() - total_resources;
            let c = &mut self.clients[idx];
            c.drops.ids_truncated += excess as u64;
            c.log_limit("res_declare_cap", || {
                format!("capped resource declaration from {} to {} entries", ords.len(), total_resources)
            });
        }
        let mut files: Vec<SharedBundleFile> = Vec::new();
        let mut accepted = Vec::new();
        for &ord in ords.iter().take(total_resources) {
            if (ord as usize) >= announced {
                continue;
            }
            if !self.clients[idx].declared_ordinals.insert(ord) {
                continue;
            }
            let resource = self
                .config
                .resources
                .get(ord as usize)
                .or_else(|| self.dynamic_resources.get(ord as usize - static_count));
            if let Some(r) = resource {
                accepted.push(ord);
                if ui_events() { ui_trace::resource(self.clients[idx].conn_id, accepted[0], ord, r); }
                files.push(SharedBundleFile {
                    id: r.id,
                    kind: r.kind,
                    name: r.name.clone(),
                    data: Arc::clone(&r.data),
                    data_crc: r.data_crc,
                });
            }
        }
        if files.is_empty() {
            return;
        }
        let rid = files[0].id;
        let bundle = BundleStream::new(files);
        let plain_size = bundle.plain_len();
        let compressed_size = bundle.compressed_len();
        let total = 1 + compressed_size.div_ceil(RES_CHUNK) as u32;
        let mut transfer = Transfer::new(
            total,
            TransferPayload::Bundle(bundle),
            RES_CHUNK,
            false,
            Instant::now(),
        );
        transfer.ordinals = accepted;
        transfer.is_load_rsc = true;
        let c = &mut self.clients[idx];
        c.load_rsc_sent = true;
        c.offer_transfer(rid, transfer, make_bundle_offer(rid, total, plain_size as u32, compressed_size as u32), max_active_transfers);
    }

    fn answer_pull(&mut self, idx: usize, pull: &ResourcePull) {
        let c = &mut self.clients[idx];
        let now = Instant::now();
        let link_id = c.conn_id;
        let (pkt, total, off, body_payload, complete, freed) = {
            let Some(t) = c.transfers.get_mut(&pull.rid) else {
                c.ui_event("unknown_transfer", C2S_RESOURCE, 0);
                return;
            };
            let total = t.total;
            let payload_len = t.payload.len();
            if t.request != pull.request || pull.next_pkt == 0 || pull.next_pkt >= total {
                return;
            }
            let pkt = pull.next_pkt;
            let off = ((pkt - 1) as usize) * t.chunk;
            let end = (off + t.chunk).min(payload_len);
            if off >= payload_len {
                return;
            }
            if !t.mark_sent(pkt, now) {
                c.drops.res_pull_repeat += 1;
                c.log_limit("res_pull_repeat", || {
                    format!("refused repeated resource pull rid={:#x} pkt={pkt}", pull.rid)
                });
                return;
            }
            let slice = t.payload.take_packet((pkt - 1) as usize, off, end);
            let freed = t.held_file_bytes.min(slice.len());
            t.held_file_bytes -= freed;
            t.last_packet_len = slice.len();
            let complete = t.is_complete();
            if ui_events() {
                eprintln!("[ui-pull] link={} group={} packet={pkt} size={} complete={complete}",
                    link_id, t.ordinals.first().map_or(-1, |&v| i64::from(v)), slice.len());
            }
            (pkt, total, off, slice, complete, freed)
        };
        if complete {
            c.transfers.remove(&pull.rid);
        }
        if freed > 0 {
            let next = c.pushed_transfer_bytes - freed;
            c.set_pushed_transfer_bytes(next);
        }
        // A stock client can drain offers serially. Genuine pull progress
        // also keeps its other, as-yet-unstarted offers available.
        for t in c.transfers.values_mut().filter(|t| t.sent_count == 0) {
            t.last_activity = now;
            t.last_packet_len = body_payload.len();
        }
        if let Some((_, _, last)) = self.file_requests.get_mut(&(c.conn_id, pull.request)) {
            *last = now;
        }
        let body = make_data(pull.rid, pull.request, pkt, total, off as u32, &body_payload);
        c.send(S2C_RESOURCE, &body);
        if complete {
            c.resume_offers(self.config.client_limits.max_active_transfers);
        }
        let write_end = c.queued_write_end();
        if let Some(t) = c.transfers.get_mut(&pull.rid) { t.write_end = write_end; }
    }

    // ---- broadcast helpers -------------------------------------------------

}

#[cfg(test)]
mod tests {
    use super::*;
    mod map_fixture;
    mod scaling;
    mod view_bounds;
    use super::super::cipher::decrypt_body;
    use super::super::frame::{encode_c2s, encode_frame, FrameReader};
    use super::super::view::ViewTarget;
    use super::super::handshake::login_key;
    use super::super::resource::{build_bundle, make_pull, BundleFile};

    fn recv_frame(stream: &mut TcpStream, reader: &mut FrameReader) -> Frame {
        loop {
            if let Some(f) = reader.next().unwrap() {
                return f;
            }
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap();
            assert_ne!(n, 0, "server closed the connection");
            reader.feed(&buf[..n]);
        }
    }

    fn recv_handshake(server: &mut Server, stream: &mut TcpStream, reader: &mut FrameReader) -> Frame {
        stream.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(frame) = reader.next().unwrap() {
                stream.set_nonblocking(false).unwrap();
                return frame;
            }
            assert!(Instant::now() < deadline, "handshake reply deadline expired");
            server.poll(Duration::from_millis(1)).unwrap();
            let mut buf = [0u8; 4096];
            match stream.read(&mut buf) {
                Ok(0) => panic!("server closed during handshake"),
                Ok(n) => reader.feed(&buf[..n]),
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
                Err(e) => panic!("handshake read failed: {e}"),
            }
        }
    }

    #[test]
    fn published_dir_prefers_the_vm_result_over_a_step_fallback() {
        // TG's diagonal Move() splits into cardinal steps; the journal's
        // diagonal delta must not become the sprite facing in a worldstate.
        assert_eq!(choose_published_dir(Some(8), 10), 8);
        assert_eq!(choose_published_dir(Some(4), 6), 4);
        // Worlds that leave `dir` unset still get the coordinate-derived step.
        assert_eq!(choose_published_dir(None, 10), 10);
        assert_eq!(choose_published_dir(Some(0), 10), 10);
    }

    #[test]
    fn only_dir_changed_requires_everything_else_to_match() {
        let viewport = Viewport::from_view(15, 15);
        let sent = ClientView::from_viewport(900, 5, 6, 0, 1, viewport);
        assert!(!only_dir_changed(&sent, &sent), "an unchanged view is not a turn");

        let mut turned = sent.clone();
        turned.dir = 4;
        assert!(only_dir_changed(&sent, &turned));

        let mut moved = turned.clone();
        moved.x = 6;
        assert!(!only_dir_changed(&sent, &moved));

        let mut rebind = turned.clone();
        rebind.mob = 901;
        assert!(!only_dir_changed(&sent, &rebind));

        let mut vision = turned.clone();
        vision.eye_state.glide_size = 2.0;
        assert!(!only_dir_changed(&sent, &vision));

        let mut zoomed = turned;
        zoomed.set_viewport(Viewport::from_view(11, 11));
        assert!(!only_dir_changed(&sent, &zoomed));
    }

    #[test]
    fn adjacent_step_dir_covers_every_byond_direction() {
        let origin = (5, 5, 2);
        for (to, dir) in [
            ((5, 6, 2), 1),
            ((5, 4, 2), 2),
            ((6, 5, 2), 4),
            ((4, 5, 2), 8),
            ((6, 6, 2), 5),
            ((4, 6, 2), 9),
            ((6, 4, 2), 6),
            ((4, 4, 2), 10),
        ] {
            assert_eq!(adjacent_step_dir(origin, to), Some(dir), "{to:?}");
        }
        assert_eq!(adjacent_step_dir(origin, (5, 7, 2)), None);
        assert_eq!(adjacent_step_dir(origin, (5, 5, 3)), None);
        assert_eq!(adjacent_step_dir(origin, origin), None);
    }

    #[test]
    fn only_a_changed_nonzero_dir_creates_a_stepped_appearance() {
        assert!(step_changes_appearance(2, 4));
        assert!(step_changes_appearance(4, 2));
        assert!(!step_changes_appearance(4, 4));
        assert!(!step_changes_appearance(2, 0));
    }

    #[test]
    fn live_identity_keeps_the_stepped_appid_and_flag() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let addr = server.local_addr().unwrap();
        let _a = MockClient::login(&mut server, addr);
        let conn = server.clients[0].conn_id;
        let mut record = AppearanceRecord::template(world::APP_MOB).unwrap();
        record.id = 123;
        record.dir = 4;
        record.word = 0x286;
        let body = record.encode([32, 32]);
        let c = &mut server.clients[0];
        c.identity_mob = Some(77);
        c.identity_appid = Some(123);
        c.identity_body = Some(body.into());
        assert_eq!(server.client_identity_for(conn, 77), Some((123, 4, true)));
        assert_eq!(server.client_identity_for(conn, 78), None);
    }

    #[test]
    fn live_identity_is_interned_and_bound() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let mut world = crate::net::wire::capture_world_for_tests();
        world.refs.assign(Table::Obj, 1, 0, 1);
        world.refs.reserve(Table::Mob, 0, 2);
        let boot_appid = world.player.appid;
        server.set_world(world);
        let addr = server.local_addr().unwrap();
        let mut a = MockClient::login(&mut server, addr);
        let conn = server.clients[0].conn_id;

        // MockClient may release its burst during login or defer it until a mob
        // is bound. Either way the live identity must be published under a new
        // appid and every self binding must name that id.
        let need_burst = !server.clients[0].sent_refresh;
        if !need_burst {
            let _ = a.read_until(S2C_STAT_PANEL);
        }
        let body = layered_body(0, "live character", vec![], vec![]);
        let appid = server.set_live_player_identity(conn, 900, body).unwrap();
        assert_ne!(appid, boot_appid, "a live look must not overwrite the boot id");
        if need_burst {
            assert!(server.bind_target(conn,
                ViewTarget { mob: 900, eye: 900, pos: Some((5, 5, 0)), dir: 2, view: (0, 0), eye_perspective: false, mob_mapped: true },
                None));
        }
        server.poll(Duration::ZERO).unwrap();
        let frames = a.read_until(S2C_REFBIND);
        let ids: Vec<u32> = appearances(&frames).into_iter().map(|(id, _)| id).collect();
        assert!(ids.contains(&appid));
        assert!(!ids.contains(&boot_appid), "the boot body must not be republished as the player");
        let binds: Vec<u32> = frames.iter()
            .filter(|(t, _)| *t == S2C_REFBIND)
            .map(|(_, b)| le32(&b[4..]).unwrap())
            .collect();
        assert!(!binds.is_empty());
        assert!(binds.iter().all(|id| *id == appid), "every self binding must use the live id");
        assert_eq!(server.clients[0].identity_appid, Some(appid));
    }

    #[test]
    fn live_identity_change_releases_old_appid_and_rebinds() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let mut world = crate::net::wire::capture_world_for_tests();
        world.refs.assign(Table::Obj, 1, 0, 1);
        world.refs.reserve(Table::Mob, 0, 2);
        server.set_world(world);
        let addr = server.local_addr().unwrap();
        let mut a = MockClient::login(&mut server, addr);
        let conn = server.clients[0].conn_id;
        let target = ViewTarget { mob: 900, eye: 900, pos: Some((5, 5, 0)), dir: 2, view: (0, 0), eye_perspective: false, mob_mapped: true };
        assert!(server.bind_target(conn, target, None));
        server.poll(Duration::ZERO).unwrap();
        a.read_until(S2C_STAT_PANEL);

        let first = server.set_live_player_identity(conn, 900,
            layered_body(0, "first look", vec![], vec![])).unwrap();
        server.poll(Duration::ZERO).unwrap();
        let frames = a.read_until(S2C_REFBIND);
        assert!(appearances(&frames).iter().any(|(id, _)| *id == first));
        assert!(frames.iter()
            .filter(|(t, _)| *t == S2C_REFBIND)
            .all(|(_, b)| le32(&b[4..]) == Some(first)));
        assert!(server.clients[0].sent_appids.contains(&first));

        let second = server.set_live_player_identity(conn, 900,
            layered_body(0, "second look", vec![], vec![])).unwrap();
        assert_ne!(second, first);
        server.poll(Duration::ZERO).unwrap();
        let frames = a.read_until(S2C_REFBIND);
        assert!(appearances(&frames).iter().any(|(id, _)| *id == second));
        assert!(frames.iter()
            .filter(|(t, _)| *t == S2C_REFBIND)
            .all(|(_, b)| le32(&b[4..]) == Some(second)));
        assert!(!server.clients[0].sent_appids.contains(&first));
        assert!(server.clients[0].sent_appids.contains(&second));
        assert!(server.world.as_ref().unwrap().appearance_body(first).is_none());
    }

    #[test]
    fn worldstate_appid_follows_the_eye_when_it_leaves_the_mob() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        server.set_world(crate::net::wire::capture_world_for_tests());
        let addr = server.local_addr().unwrap();
        let _a = MockClient::login(&mut server, addr);
        let viewport = server.world.as_ref().unwrap().viewport();
        let view = ClientView::from_viewport(900, 5, 5, 0, 2, viewport);
        {
            let c = &mut server.clients[0];
            c.view = Some(view);
            c.identity_mob = Some(900);
            c.identity_appid = Some(4242);
        }
        let own = server.clients[0].self_appearance_appid(server.world.as_ref(), 900, 2);
        assert_eq!(own, 4242, "mob perspective keeps the live own-mob appid");

        // The capture scene has obj 1 at appid 3: a transit pod the client eye
        // can rent while the mob stays nested inside it.
        server.clients[0].view.as_mut().unwrap().eye = 1;
        let eye = server.clients[0].self_appearance_appid(server.world.as_ref(), 900, 2);
        assert_eq!(eye, 3, "eye perspective names the eye atom's appearance");

        // A fixed turf eye is absent from the movable table. Its self-record
        // appearance still follows the eye as it does for a remote movable.
        let c = &mut server.clients[0];
        let self_ref = c.self_rec.reference;
        let view = c.view.as_mut().unwrap();
        view.eye = 123;
        view.eye_state.turf_eye = Some((5, 5, 0));
        assert!(c.cache_state().contains("turf_eye: (5, 5, 0)"));
        let eye = c.self_appearance_appid(server.world.as_ref(), 900, 2);
        assert_eq!(eye, 2, "the chart cell supplies the look when the player is elsewhere");
        let (record, mode) = c.take_self_record(server.world.as_ref(), 900, 123);
        assert_eq!((record.reference, mode), (self_ref, SelfRecordMode::Full));
        let view = c.view.as_mut().unwrap();
        view.eye = 900;
        view.eye_state.turf_eye = None;
        assert_eq!(c.self_appearance_appid(server.world.as_ref(), 900, 2), 4242);
    }

    #[test]
    fn wire_eye_ref_tags_the_eye_atoms_table() {
        let mut world = crate::net::wire::capture_world_for_tests();
        world.refs.assign(Table::Obj, 1, 7, 1);
        world.objects.insert(WireObject {
            pixel: [0; 4], object_id: 2, reference: 0, key: 2, appid: 3,
            x: 5, y: 5, z: 0, dir: 2, kind: 0x08,
        });
        world.refs.assign(Table::Mob, 2, 8, 2);
        assert_eq!(wire_eye_ref(&world, 1, 900), Some(EyeRef { tag: 2, reference: 7 }));
        assert_eq!(wire_eye_ref(&world, 2, 900), Some(EyeRef { tag: 3, reference: 8 }));
        assert_eq!(wire_eye_ref(&world, 900, 900), None, "the mob is not an explicit eye");
        assert_eq!(wire_eye_ref(&world, 999, 900), None, "an unpublished eye has no ref");
    }

    #[test]
    fn vm_kick_releases_the_live_identity() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let mut world = crate::net::wire::capture_world_for_tests();
        world.refs.assign(Table::Obj, 1, 0, 1);
        world.refs.reserve(Table::Mob, 0, 2);
        server.set_world(world);
        let addr = server.local_addr().unwrap();
        let _a = MockClient::login(&mut server, addr);
        let conn = server.clients[0].conn_id;
        assert!(server.bind_vm_client(conn, 77));
        let appid = server.set_live_player_identity(conn, 900,
            layered_body(0, "kicked look", vec![], vec![])).unwrap();
        assert!(server.world.as_ref().unwrap().appearance_body(appid).is_some());
        assert!(server.disconnect_vm_client(77));
        assert!(server.take_logins().is_empty(), "a kicked link cannot start a VM login");
        assert!(!server.lifecycle.last_input.contains_key(&conn));
        assert!(server.world.as_ref().unwrap().appearance_body(appid).is_none());
    }

    #[test]
    fn disconnect_removal_is_descending_and_unique() {
        // Phase 1 can close 3, phase 2 can add 1 and repeat 3: removing in the
        // pushed order would shift indices and remove the wrong client.
        assert_eq!(removal_order(vec![3, 1, 3, 0]), vec![3, 1, 0]);
        let mut clients = vec!['a', 'b', 'c', 'd', 'e'];
        for i in removal_order(vec![4, 1, 4, 2]) {
            clients.remove(i);
        }
        assert_eq!(clients, vec!['a', 'd']);
    }

    #[test]
    fn guest_credential_carries_the_computer_id() {
        use crate::net::resource::res_id;
        // Fugue's 47-byte guest body: [query\0][mode][13-byte record], then a
        // 32-byte tail coded by 0x1a six bytes from the end: [u8][window u32]
        // [0x7f][digest 16][check u32][0x1a][5 x 00].
        let digest: [u8; 16] = *b"\x12\x34\x56\x78\x9a\xbc\xde\xf0\x01\x23\x45\x67\x89\xab\xcd\xef";
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        let cid = res_id(hex.as_bytes());
        // Fugue mints the check word as computer_id ^ 0x3C201960; with a full
        // 32-character hex that equals DD's CRC("Guest" + hex).
        assert_eq!(res_id(format!("Guest{hex}").as_bytes()), cid ^ 0x3C20_1960);
        let mut body = vec![0u8; 47];
        body[20] = 0x7f;
        body[21..37].copy_from_slice(&digest);
        body[37..41].copy_from_slice(&(cid ^ 0x3C20_1960).to_le_bytes());
        body[41] = 0x1a;
        let login = parse_login(&body, &[]);
        assert_eq!(login, LoginCredential {
            topic: String::new(), computer_id: cid, guest_check: true, guest_record: false,
            account_key: None, account_gender: "neuter".to_owned(),
        });

        // The leading cstring is TopicData with one `?`/`#` dropped, never a key.
        let mut with_topic = b"?SomeAdmin\0".to_vec();
        with_topic.extend_from_slice(&body[1..]);
        let login = parse_login(&with_topic, &[]);
        assert_eq!(login.topic, "SomeAdmin");
        assert_eq!(login.computer_id, cid);

        // The hex stops at the digest's last nonzero byte.
        let mut short = body.clone();
        short[29..37].fill(0);
        let trimmed: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
        let login = parse_login(&short, &[]);
        assert_eq!(login.computer_id, res_id(trimmed.as_bytes()));
        assert!(!login.guest_check);

        // No digest: the CRC of an empty hex, and no guest check.
        let login = parse_login(b"guest", &[]);
        assert_eq!(login.computer_id, res_id(b""));
        assert!(!login.guest_check);
    }

    #[test]
    fn front_door_uses_the_issued_identity_and_revokes_every_link_on_reuse() {
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            door: Some(super::super::door::fixture_settings()),
            ..ServerConfig::default()
        }).unwrap();
        server.open_door();
        server.set_login_gate(true);
        let addr = server.listener.local_addr().unwrap();
        let peer: SocketAddr = "192.0.2.15:12345".parse().unwrap();
        let issue = |s: &Server| {
            let pass = s.door_passes.as_ref().unwrap().lock().unwrap()
                .issue("Door Fixture", peer.ip(), Instant::now()).unwrap();
            format!("rd={pass}")
        };
        let credential = |topic| LoginCredential {
            topic, computer_id: 5, guest_check: false, guest_record: false,
            account_key: Some("Untrusted Fixture".into()),
            account_gender: "neuter".to_owned(),
        };

        let _direct = MockClient::handshake(&mut server, addr);
        server.on_door_login(0, credential(String::new()));
        assert!(matches!(server.clients[0].phase, Phase::Redirecting { .. }));
        assert!(server.take_logins().is_empty());

        let pass = issue(&server);
        let _owner = MockClient::handshake(&mut server, addr);
        server.clients[1].map.addr = peer;
        server.on_door_login(1, credential(pass.clone()));
        assert!(matches!(server.clients[1].phase, Phase::DoorHold { .. }));
        assert!(server.take_logins().is_empty());
        server.clients[1].phase = Phase::DoorHold { ready: Instant::now() };
        server.poll(Duration::ZERO).unwrap();
        let login = server.take_logins().pop().unwrap();
        assert_eq!(login.key, "Door Fixture");
        assert!(login.topic.is_empty());
        assert!(server.admit_login(login.connection));
        assert!(server.bind_vm_client(login.connection, 17));

        // The same pass again from another address can never have been redeemed there. It
        // is refused and the admitted link is not touched: a spent pass read off the wire
        // must not let a stranger end the session from somewhere else.
        let _stranger = MockClient::handshake(&mut server, addr);
        server.on_door_login(2, credential(pass.clone()));
        assert!(matches!(server.clients[2].phase, Phase::Redirecting { .. }));
        assert_eq!(server.clients[1].phase, Phase::Active);
        assert_eq!(server.clients[1].vm_client, Some(17));
        assert!(server.take_closed_clients().is_empty());
        assert!(server.take_logins().is_empty());

        // From the address the pass was issued to, the two links cannot be told apart:
        // neither is kept.
        let _reused = MockClient::handshake(&mut server, addr);
        server.clients[3].map.addr = peer;
        server.on_door_login(3, credential(pass));
        assert!(matches!(server.clients[1].phase, Phase::Redirecting { .. }));
        assert!(matches!(server.clients[3].phase, Phase::Redirecting { .. }));
        assert!(!server.login_ready_for_vm(login.connection));
        server.poll(Duration::ZERO).unwrap();
        assert_eq!(server.take_closed_clients(), vec![17]);
        assert!(server.take_logins().is_empty());
    }

    /// A stock client that reconnects returns to the address it was last sent to: the game
    /// port, with the pass that admitted it (and the retry bit, once it has been sent round
    /// the door). It must be sent to the door every time, never refused and never counted
    /// as a failed proof. Nothing but a fresh pass admits it.
    #[test]
    fn a_spent_door_pass_from_its_own_address_goes_back_to_the_door_every_time() {
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            door: Some(super::super::door::fixture_settings()),
            // One counted failure bans the address, so any strike below would show.
            limits: super::super::limits::NetLimits { max_proof_failures_per_ip: 1, ..Default::default() },
            ..ServerConfig::default()
        }).unwrap();
        server.open_door();
        server.set_login_gate(true);
        let addr = server.listener.local_addr().unwrap();
        let home: SocketAddr = "192.0.2.17:12345".parse().unwrap();
        let elsewhere: SocketAddr = "192.0.2.18:12345".parse().unwrap();
        let issue = |s: &Server| s.door_passes.as_ref().unwrap().lock().unwrap()
            .issue("Door Fixture", home.ip(), Instant::now()).unwrap();
        // A link from `from` that has finished its handshake, and its place in the list.
        let connect = |server: &mut Server, from: SocketAddr| {
            let client = MockClient::handshake(server, addr);
            let idx = server.clients.len() - 1;
            server.clients[idx].map.addr = from;
            (client, idx)
        };
        let login = |server: &mut Server, idx: usize, topic: String| {
            server.on_door_login(idx, LoginCredential {
                topic, computer_id: 5, guest_check: false, guest_record: false,
                account_key: None, account_gender: "neuter".to_owned(),
            });
        };
        // One login as the stock client sends it, from `from`, with `topic` as its query.
        let arrive = |server: &mut Server, from: SocketAddr, topic: String| {
            let (client, idx) = connect(server, from);
            login(server, idx, topic);
            (client, idx)
        };
        // A fresh pass carried through the door hold into the game as VM client `object`.
        let admit = |server: &mut Server, topic: String, object: u32| {
            let (client, idx) = arrive(server, home, topic);
            assert!(matches!(server.clients[idx].phase, Phase::DoorHold { .. }));
            server.clients[idx].phase = Phase::DoorHold { ready: Instant::now() };
            server.poll(Duration::ZERO).unwrap();
            let admitted = server.take_logins().pop().unwrap();
            assert_eq!(admitted.key, "Door Fixture");
            assert!(admitted.topic.is_empty());
            assert!(server.admit_login(admitted.connection));
            assert!(server.bind_vm_client(admitted.connection, object));
            client
        };
        // The player's own quit, as Reconnect sends it, and the link gone afterwards.
        let leave = |server: &mut Server, mut client: MockClient, object: u32| {
            client.send(server, C2S_QUIT, &[]);
            assert_eq!(client.read_until(S2C_QUIT).last().unwrap().1, [0, 0]);
            drop(client);
            for _ in 0..400 {
                if server.clients.iter().all(|c| c.vm_client != Some(object)) { break; }
                server.poll(Duration::from_millis(5)).unwrap();
            }
            assert!(server.clients.iter().all(|c| c.vm_client != Some(object)));
        };
        // What a login that was not admitted is sent, up to the link or the quit.
        let answer = |server: &mut Server, client: &mut MockClient| {
            server.poll(Duration::ZERO).unwrap();
            loop {
                let frame = recv_frame(&mut client.stream, &mut client.reader);
                if frame.typ == S2C_LINK || frame.typ == S2C_QUIT {
                    return (frame.typ, decrypt_body(&frame.payload, client.key).unwrap());
                }
            }
        };
        let to_the_door = (S2C_LINK, link("byond://fixture.invalid:1234?retry=1"));

        let first = issue(&server);
        let owner = admit(&mut server, format!("rd={first}"), 17);
        leave(&mut server, owner, 17);

        // First return: the spent pass, no retry bit yet.
        let (mut back, idx) = arrive(&mut server, home, format!("rd={first}"));
        assert!(matches!(server.clients[idx].phase, Phase::Redirecting { .. }));
        assert_eq!(answer(&mut server, &mut back), to_the_door);
        assert!(server.take_logins().is_empty());
        assert!(!server.is_proof_banned(home.ip()));

        // The door forwards it with a fresh pass and the retry bit. That admits it, and is
        // the address the client keeps for its next reconnect.
        let second = issue(&server);
        let owner = admit(&mut server, format!("rd={second}&retry=1"), 18);
        leave(&mut server, owner, 18);

        // Second return: a spent pass with the retry bit. It used to end here with "Sign-in
        // could not be completed" and a strike against the address.
        let (mut back, idx) = arrive(&mut server, home, format!("rd={second}&retry=1"));
        assert!(matches!(server.clients[idx].phase, Phase::Redirecting { .. }));
        assert_eq!(answer(&mut server, &mut back), to_the_door);
        assert!(back.nothing_pending());
        assert!(server.take_logins().is_empty());
        assert!(!server.is_proof_banned(home.ip()));

        // A link still closing after its own quit is not a second presenter: the returning
        // client is sent to the door and the closing link is left to finish.
        let third = issue(&server);
        let owner = admit(&mut server, format!("rd={third}&retry=1"), 19);
        let (mut back, idx) = connect(&mut server, home);
        let closing = server.clients.iter().position(|c| c.vm_client == Some(19)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        server.clients[closing].phase = Phase::Quitting { deadline };
        login(&mut server, idx, format!("rd={third}&retry=1"));
        assert!(matches!(server.clients[idx].phase, Phase::Redirecting { .. }));
        assert_eq!(server.clients[closing].phase, Phase::Quitting { deadline });
        assert_eq!(answer(&mut server, &mut back), to_the_door);
        assert!(!server.is_proof_banned(home.ip()));
        drop(owner);

        // The same pass over a link that is still live cannot be told from the player:
        // neither is kept, and both are sent to the door, retry bit or not.
        let fourth = issue(&server);
        let _live = admit(&mut server, format!("rd={fourth}&retry=1"), 20);
        let (mut again, idx) = arrive(&mut server, home, format!("rd={fourth}&retry=1"));
        let live = server.clients.iter().position(|c| c.vm_client == Some(20)).unwrap();
        assert!(matches!(server.clients[live].phase, Phase::Redirecting { .. }));
        assert!(matches!(server.clients[idx].phase, Phase::Redirecting { .. }));
        assert_eq!(answer(&mut server, &mut again), to_the_door);
        assert!(!server.is_proof_banned(home.ip()));

        // A round restart asks every client to log in again on the socket it has. Each offers
        // the pass that admitted it once more, and goes round the door like any other return:
        // one link, no refusal, and not as a second presenter of its own pass.
        let fifth = issue(&server);
        let mut carried = admit(&mut server, format!("rd={fifth}&retry=1"), 21);
        let config = (*server.config).clone();
        let links = server.recycle_links();
        carried.read_until(WORLD_REBOOT);
        let mut server = Server::bind_round(config, Some(links), None).unwrap();
        carried.reopen(&mut server);
        assert_eq!(server.clients.len(), 1);
        login(&mut server, 0, format!("rd={fifth}&retry=1"));
        assert!(matches!(server.clients[0].phase, Phase::Redirecting { .. }));
        assert_eq!(answer(&mut server, &mut carried), to_the_door);
        assert!(carried.nothing_pending());
        assert!(server.take_logins().is_empty());
        assert!(!server.is_proof_banned(home.ip()));

        // A spent pass admits nobody, wherever it comes from, and from another address it is
        // still a failed proof.
        assert!(server.take_logins().is_empty());
        let (mut stranger, idx) = arrive(&mut server, elsewhere, format!("rd={first}"));
        assert!(matches!(server.clients[idx].phase, Phase::Redirecting { .. }));
        assert_eq!(answer(&mut server, &mut stranger), to_the_door);
        assert!(server.is_proof_banned(elsewhere.ip()));
        assert!(!server.is_proof_banned(home.ip()));

        // A pass nobody was issued is refused outright behind the retry bit, and counts.
        let made_up = "ab".repeat(32);
        let (mut guess, _) = arrive(&mut server, home, format!("rd={made_up}&retry=1"));
        assert_eq!(answer(&mut server, &mut guess).0, S2C_QUIT);
        assert!(server.is_proof_banned(home.ip()));
        assert!(server.take_logins().is_empty());
    }

    #[test]
    fn a_fresh_door_pass_for_a_connected_key_replaces_the_older_link() {
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            door: Some(super::super::door::fixture_settings()),
            ..ServerConfig::default()
        }).unwrap();
        server.open_door();
        server.set_login_gate(true);
        let addr = server.listener.local_addr().unwrap();
        let peer: SocketAddr = "192.0.2.16:12345".parse().unwrap();
        // One stock sign-in carried through the door hold, up to the VM's login queue.
        let arrive = |server: &mut Server, key: &str| {
            let pass = server.door_passes.as_ref().unwrap().lock().unwrap()
                .issue(key, peer.ip(), Instant::now()).unwrap();
            let client = MockClient::handshake(server, addr);
            let idx = server.clients.len() - 1;
            server.clients[idx].map.addr = peer;
            server.on_door_login(idx, LoginCredential {
                topic: format!("rd={pass}"), computer_id: 5, guest_check: false, guest_record: false,
                account_key: None, account_gender: "neuter".to_owned(),
            });
            server.clients[idx].phase = Phase::DoorHold { ready: Instant::now() };
            server.poll(Duration::ZERO).unwrap();
            (client, server.take_logins().pop().unwrap())
        };
        let (mut old, first) = arrive(&mut server, "Door Fixture");
        assert!(server.resolve_duplicate_key(first.connection).keep_new);
        assert!(server.admit_login(first.connection));
        assert!(server.bind_vm_client(first.connection, 17));

        // The same account passes the stock door again: a dropped link the engine has not
        // noticed yet, or a second client. Another spelling, the same ckey.
        let (mut returning, second) = arrive(&mut server, "door fixture");
        let outcome = server.resolve_duplicate_key(second.connection);
        assert!(outcome.keep_new);
        // The caller deletes the old VM client itself, before the new client/New runs.
        assert_eq!(outcome.ended_clients, vec![17]);
        assert!(server.take_closed_clients().is_empty());
        assert_eq!(old.read_until(S2C_QUIT).last(), Some(&(S2C_QUIT, vec![3, 0])));
        // Drive the replacement through the same constructor and publication
        // path as a fresh join. A lingering hold would consume the preload
        // while withholding the browser document and the live map.
        server.set_world(crate::net::wire::capture_world_for_tests());
        assert!(server.begin_client_new(second.connection));
        assert!(server.bind_vm_client(second.connection, 18));
        server.clients[0].player_ready = true;
        server.send_to_clients(&[18], S2C_BROWSE, b"returning document");
        server.send_winget_query(18, "mapwindow", "size", 24, 0);
        returning.send(&mut server, C2S_PRODUCED, &[]);
        let before = returning.read_until(S2C_WINGET);
        assert!(before.iter().any(|(kind, _)| *kind == S2C_SKIN_TEXT));
        returning.send(&mut server, S2C_WINGET, &winget_reply("320x240", 24));
        assert_eq!(server.take_winget_replies(), [(24, "320x240".to_owned())]);
        server.finish_client_new(second.connection);
        server.poll(Duration::ZERO).unwrap();
        let scene = returning.read_until(S2C_WORLDSTATE);
        assert!(scene.contains(&(S2C_BROWSE, b"returning document".to_vec())));
        assert!(scene.iter().any(|(kind, _)| *kind == S2C_MAPGRID));
        assert!(server.lifecycle.admitted(&server.clients[0]));
        assert_eq!(server.clients.len(), 1);
        assert_eq!(server.clients[0].conn_id, second.connection);
        assert_eq!(server.clients[0].display_key, "door fixture");

        // A fresh world runs the ordinary door check on the carried socket.
        // Its old, already-consumed pass cannot admit a new DM client.
        let config = (*server.config).clone();
        let links = server.recycle_links();
        returning.read_until(WORLD_REBOOT);
        let mut restarted = Server::bind_round(config, Some(links), None).unwrap();
        returning.reopen(&mut restarted);
        returning.send(&mut restarted, C2S_LOGIN, b"guest");
        assert!(returning.read_until(S2C_LINK).iter().any(|(kind, _)| *kind == S2C_LINK));
        assert!(restarted.take_logins().is_empty());
    }

    #[test]
    fn three_windows_on_one_link_keep_their_documents_queries_and_topics() {
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            ..ServerConfig::default()
        }).unwrap();
        let addr = server.local_addr().unwrap();
        let mut peer = MockClient::login(&mut server, addr);
        peer.read_until(S2C_CLIENT_READY);
        let link = server.clients[0].conn_id;
        assert!(server.bind_vm_client(link, 17));

        for req in 1..=3 {
            let window = format!("tgui-window-{req}");
            let document = browse(&format!("document {req}"), &format!("window={window}"), false);
            server.send_to_clients(&[17], S2C_BROWSE, &document);
            server.send_winget_query(17, &window, "", req, 1);
            server.poll(Duration::ZERO).unwrap();
            let frames = peer.read_until(S2C_WINGET);
            assert!(frames.contains(&(S2C_BROWSE, document)));
            assert_eq!(frames.last(), Some(&(S2C_WINGET, winget_query(&window, "", req, 1))));
        }
        assert!(server.take_winget_replies().is_empty());

        for req in [2, 3, 1] {
            let href = format!("?tgui=1&type=ready&window_id=tgui-window-{req}");
            peer.send(&mut server, C2S_TOPIC, &Writer::new().cstr(&href).finish());
            peer.send(&mut server, S2C_WINGET, &winget_reply("MAIN", req));
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while !server.winget_sent.is_empty() && Instant::now() < deadline {
            server.poll(Duration::from_millis(2)).unwrap();
        }
        assert_eq!(server.take_winget_replies(), [2, 3, 1].map(|req| (req, "MAIN".into())));
        let topics = server.take_topics().into_iter().map(|topic| (topic.connection, topic.href)).collect::<Vec<_>>();
        assert_eq!(topics, [2, 3, 1].map(|req| (link, format!("tgui=1&type=ready&window_id=tgui-window-{req}"))));
    }

    #[test]
    fn door_constructor_gets_its_skin_reply_before_releasing_browser_output() {
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            door: Some(super::super::door::fixture_settings()),
            resources: vec![ResourceFile::new("fixture.css", vec![1, 2, 3])],
            ..ServerConfig::default()
        }).unwrap();
        let addr = server.local_addr().unwrap();
        let mut peer = MockClient::handshake(&mut server, addr);
        server.set_world(crate::net::wire::capture_world_for_tests());
        let conn = server.clients[0].conn_id;
        server.clients[0].phase = Phase::AwaitingAdmission;
        server.clients[0].player_ready = true;
        server.lifecycle.held.insert(conn);
        assert!(server.begin_client_new(conn));
        assert!(server.bind_vm_client(conn, 17));

        crate::runtime::with_test_vm(|vm| {
            server.begin_map_tick(vm);
            server.send_browse_rsc(&[17], 0, "fixture.css");
            server.send_to_clients(&[17], S2C_BROWSE, b"document");
            vm.outbound.borrow_mut().push(crate::Outbound::WinGet {
                client: 17, control: "mapwindow".into(), prop: "size".into(), req: 23, flag: 0,
            });
            crate::publish_outbound(&mut server, vm, true);
        });
        assert!(server.clients[0].res_listed);
        assert_eq!(server.clients[0].res_decl_credits, 1);
        assert!(server.take_winget_replies().is_empty());
        peer.send(&mut server, C2S_PRODUCED, &[]);
        let initial = peer.read_until(S2C_WINGET);
        assert!(initial.iter().any(|(kind, _)| *kind == S2C_SKIN_TEXT));
        let world = server.world.as_ref().unwrap();
        let grids = world.empty_view_grids(world.viewport());
        assert!(initial.contains(&(S2C_MAPGRID, grids.0)));
        assert!(initial.contains(&(S2C_TURFGRID, grids.1)));
        assert!(initial.iter().any(|(kind, body)| *kind == S2C_WORLDSTATE && body.ends_with(&[0; 11])));
        assert!(!initial.iter().any(|(kind, _)| matches!(*kind, S2C_BROWSE | S2C_BROWSE_RSC | S2C_HUD | S2C_REFBIND)));
        assert!(!server.clients[0].sent_refresh);
        peer.send(&mut server, S2C_WINGET, &winget_reply("320x240", 23));
        assert_eq!(server.take_winget_replies(), [(23, "320x240".to_owned())]);
        assert!(server.lifecycle.held.contains(&conn));

        server.finish_client_new(conn);
        server.poll(Duration::ZERO).unwrap();
        let scene = peer.read_until(S2C_WORLDSTATE);
        let kinds: Vec<_> = scene.iter().map(|(kind, _)| *kind).collect();
        assert!(kinds.windows(2).any(|p| p == [S2C_BROWSE_RSC, S2C_BROWSE]));
        assert!(!kinds.contains(&S2C_SKIN_TEXT));
        assert!(!kinds.contains(&S2C_RESLIST));
        assert_eq!(server.clients[0].pending_ui_bytes, 0);
        assert!(server.lifecycle.admitted(&server.clients[0]));
    }

    /// A door login runs TG's whole `/client/New` before admission, and that
    /// constructor sets `client.fps` from the player's preference. The
    /// client's own frame rate must reach it after the world's timing, not be
    /// dropped and replaced by the world tick (the owner's 20 fps playtest).
    #[test]
    fn door_client_fps_written_during_client_new_follows_the_world_timing() {
        for asks_skin_first in [false, true] {
            let mut server = Server::bind(ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                door: Some(super::super::door::fixture_settings()),
                ..ServerConfig::default()
            }).unwrap();
            let addr = server.local_addr().unwrap();
            let mut peer = MockClient::handshake(&mut server, addr);
            server.set_world(crate::net::wire::capture_world_for_tests());
            let tick = server.world.as_ref().unwrap().tick_ms;
            let conn = server.clients[0].conn_id;
            server.clients[0].phase = Phase::AwaitingAdmission;
            server.clients[0].player_ready = true;
            server.lifecycle.held.insert(conn);
            assert!(server.begin_client_new(conn));
            assert!(server.bind_vm_client(conn, 17));
            let fps_100 = [tick.to_le_bytes(), 10u32.to_le_bytes()].concat();
            if asks_skin_first {
                // A constructor that queries the skin starts the interface and
                // the world timing early; the fps write then goes straight out.
                server.send_winget_query(17, "mapwindow", "size", 31, 0);
                server.send_to_clients(&[17], S2C_TIMING, &fps_100);
                server.poll(Duration::ZERO).unwrap();
                let first = peer.read_until(S2C_TIMING);
                assert_eq!(first.last().unwrap().1, init_timing(tick));
                let second = peer.read_until(S2C_TIMING);
                assert_eq!(second.last().unwrap().1, fps_100);
                peer.send(&mut server, S2C_WINGET, &winget_reply("320x240", 31));
            } else {
                server.send_to_clients(&[17], S2C_TIMING, &fps_100);
                server.poll(Duration::ZERO).unwrap();
                assert!(peer.nothing_pending(), "nothing may reach a link before admission");
            }
            server.finish_client_new(conn);
            server.poll(Duration::ZERO).unwrap();
            if !asks_skin_first {
                let first = peer.read_until(S2C_TIMING);
                assert_eq!(first.last().unwrap().1, init_timing(tick));
                let second = peer.read_until(S2C_TIMING);
                assert_eq!(second, vec![(S2C_TIMING, fps_100.clone())], "the fps frame follows at once");
            }
            assert!(server.lifecycle.admitted(&server.clients[0]));
            assert!(server.clients[0].pending_ui.is_empty());
        }
    }

    #[test]
    fn parked_door_logins_keep_the_pending_cap_and_expire_through_link_cleanup() {
        for starting_new in [false, true] {
            let mut cfg = ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                door: Some(super::super::door::fixture_settings()),
                ..ServerConfig::default()
            };
            cfg.limits.max_preadmit_total = 1;
            let cap = Some(cfg.limits.max_preadmit_frame_bytes);
            let mut server = Server::bind(cfg).unwrap();
            server.set_login_gate(true);
            let addr = server.local_addr().unwrap();
            let _parked = MockClient::handshake(&mut server, addr);
            let conn = server.clients[0].conn_id;
            server.clients[0].phase = Phase::AwaitingAdmission;
            server.clients[0].door_check_deadline = Some(server.now_instant() + DOOR_GAME_CHECK_LIMIT);
            server.lifecycle.held.insert(conn);
            if starting_new {
                assert!(server.begin_client_new(conn));
                assert!(server.bind_vm_client(conn, 19));
            }
            let _other = TcpStream::connect(addr).unwrap();
            server.poll(Duration::ZERO).unwrap();
            assert_eq!(server.clients.len(), 1);
            assert_eq!(server.clients[0].reader.max_payload(), cap);
            server.advance_clock(DOOR_GAME_CHECK_LIMIT);
            server.poll(Duration::ZERO).unwrap();
            assert!(server.clients.is_empty());
            assert!(server.lifecycle.held.is_empty());
            assert_eq!(server.take_closed_clients(), if starting_new { vec![19] } else { vec![] });
            server.finish_client_new(conn);
            let _replacement = MockClient::handshake(&mut server, addr);
            assert_eq!(server.clients.len(), 1);
        }
    }

    #[test]
    fn only_rejected_door_proofs_charge_the_limiter_and_bans_preserve_unspent_grants() {
        let mut cfg = ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            door: Some(super::super::door::fixture_settings()),
            ..ServerConfig::default()
        };
        cfg.limits.max_proof_failures_per_ip = 1;
        let mut server = Server::bind(cfg).unwrap();
        server.open_door();
        let addr = server.local_addr().unwrap();
        let _client = MockClient::handshake(&mut server, addr);
        let peer: SocketAddr = "192.0.2.2:12345".parse().unwrap();
        server.clients[0].map.addr = peer;
        let credential = |topic| LoginCredential {
            topic, computer_id: 1, guest_check: false, guest_record: false, account_key: None,
            account_gender: "neuter".to_owned(),
        };
        server.on_door_login(0, credential(String::new()));
        assert!(!server.is_proof_banned(peer.ip()));
        server.on_door_login(0, credential(format!("rd={}", "00".repeat(32))));
        assert!(server.is_proof_banned(peer.ip()));
        let token = server.door_passes.as_ref().unwrap().lock().unwrap()
            .issue("Fixture", peer.ip(), server.now_instant()).unwrap();
        server.on_door_login(0, credential(format!("rd={token}")));
        assert!(server.clients[0].door_pass.is_none());
        assert!(server.door_passes.as_ref().unwrap().lock().unwrap()
            .redeem(&super::super::door::login_pass(&format!("rd={token}")).unwrap(), peer.ip(), server.now_instant())
            .is_some());
    }

    #[test]
    fn a_link_that_never_logs_in_is_dropped_behind_the_door_only() {
        for door in [false, true] {
            let mut server = Server::bind(ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                door: door.then(super::super::door::fixture_settings),
                ..ServerConfig::default()
            }).unwrap();
            let addr = server.listener.local_addr().unwrap();
            // One link that never sends its version message, one that stops after it.
            let _silent = TcpStream::connect(addr).unwrap();
            let _stalled = MockClient::handshake(&mut server, addr);
            server.poll(Duration::ZERO).unwrap();
            let phases: Vec<Phase> = server.clients.iter().map(|c| c.phase).collect();
            assert!(
                phases.len() == 2 && phases.contains(&Phase::Handshake) && phases.contains(&Phase::AwaitingLogin),
                "{phases:?}"
            );
            // Inside the limit both stay.
            server.poll(Duration::ZERO).unwrap();
            assert_eq!(server.clients.len(), 2);
            for client in &mut server.clients {
                client.map.connected -= DOOR_LOGIN_LIMIT;
            }
            server.poll(Duration::ZERO).unwrap();
            // A launch without the door keeps its old behaviour.
            assert_eq!(server.clients.len(), if door { 0 } else { 2 });
        }
    }

    #[test]
    fn duplicate_during_door_hold_never_reaches_the_vm_and_a_failed_retry_stops() {
        let settings = super::super::door::fixture_settings();
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(), door: Some(settings),
            ..ServerConfig::default()
        }).unwrap();
        server.open_door();
        server.set_login_gate(true);
        let addr = server.listener.local_addr().unwrap();
        let peer: SocketAddr = "192.0.2.20:1234".parse().unwrap();
        let token = server.door_passes.as_ref().unwrap().lock().unwrap()
            .issue("Hold Fixture", peer.ip(), Instant::now()).unwrap();
        let mut first = MockClient::handshake(&mut server, addr);
        server.clients[0].map.addr = peer;
        let mut second = MockClient::handshake(&mut server, addr);
        server.clients[1].map.addr = peer;
        let topic = format!("rd={token}&retry=1");
        // The socket reader, login parser, admission hold, and refusal all run normally.
        let mut frame = topic.into_bytes();
        frame.push(0);
        first.send(&mut server, C2S_LOGIN, &frame);
        assert!(matches!(server.clients[0].phase, Phase::DoorHold { .. }));
        second.send(&mut server, C2S_LOGIN, &frame);
        assert!(server.take_logins().is_empty());
        assert!(server.clients.is_empty());
        assert!(second.read_until(S2C_QUIT).iter().all(|(typ,_)| *typ != S2C_LINK));
    }

    #[test]
    fn strict_guests_need_a_valid_record_and_cannot_evict_an_incumbent() {
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(), require_hub_cert: true,
            ..ServerConfig::default()
        }).unwrap();
        server.set_login_gate(true);
        let addr = server.local_addr().unwrap();
        let mut guest = vec![0u8; 34];
        guest[1] = 0xff;
        guest[24..28].copy_from_slice(&super::super::resource::res_id(b"Guest").to_le_bytes());
        guest[28] = 26;

        for invalid in [0x21, 0] {
            // Neither an unknown mode nor a malformed member is a guest,
            // even with the correct guest check word.
            let mut bad_mode = guest.clone();
            bad_mode[1] = invalid;
            let mut peer = MockClient::handshake(&mut server, addr);
            peer.send(&mut server, C2S_LOGIN, &bad_mode);
            assert_eq!(peer.read_until(S2C_QUIT), vec![(S2C_QUIT, vec![6, 0])]);
        }
        let mut bad_check = guest.clone();
        bad_check[24] ^= 1;
        let mut peer = MockClient::handshake(&mut server, addr);
        peer.send(&mut server, C2S_LOGIN, &bad_check);
        assert_eq!(peer.read_until(S2C_QUIT), vec![(S2C_QUIT, vec![6, 0])]);
        assert!(server.take_logins().is_empty());

        let mut incumbent = MockClient::handshake(&mut server, addr);
        incumbent.send(&mut server, C2S_LOGIN, &guest);
        let conn = server.take_logins().pop().unwrap().connection;
        assert!(server.login_ready_for_vm(conn));
        assert!(incumbent.nothing_pending());
        for admitted in [false, true] {
            if admitted {
                assert!(server.resolve_duplicate_key(conn).keep_new);
                assert!(server.admit_login(conn));
                assert!(server.bind_vm_client(conn, 77));
            }
            server.set_tick(100);
            let mut newer = MockClient::handshake(&mut server, addr);
            newer.send(&mut server, C2S_LOGIN, &guest);
            assert_eq!(newer.read_until(S2C_QUIT), vec![(S2C_QUIT, vec![3, 0])]);
            assert_eq!(server.clients.len(), 1);
            assert_eq!(server.clients[0].conn_id, conn);
            assert!(server.take_closed_clients().is_empty());
            assert!(server.take_logins().is_empty());
        }
    }

    #[test]
    fn member_credential_decodes_the_account_key() {
        // Decrypted 0x001a body from the recorded signed-in client login
        // (logs/tg-movement.cap.txt, decrypted under K_login 0x1A7318CD).
        let body = b"\x00\x00\x4d\xa1\xf9\xda\x3b\x1f\x73\x19\x57\x53\x70\x5e\xce\xaa\
                    \x09\xbc\x09\x6d\x40\x46\x1b\x64\x5c\x00\x66\x79\x7b\x7e\x7f\xbb\
                    \x8c\x71\xba\x1d\x07\xf9\xd4\xf0\xb1\x10\x0b\x96\x7e\x8a\x40\x16\
                    \x00\x00\x00\x00\x00";
        let login = parse_login(body, &[]);
        assert_eq!(login.account_key.as_deref(), Some("Astelyth"));
        assert_eq!(login.account_gender, "female");
        let mut broken = *body;
        broken[2] ^= 1;
        let bad = parse_login(&broken, &[]);
        assert_eq!(bad.account_key, None);
        assert_eq!(bad.account_gender, "neuter");
    }

    fn example_member_record_named(name: &[u8]) -> Vec<u8> {
        // Inverse of tfm_decode, for building a client-side record in the test.
        fn tfm_encode(data: &mut [u8], key: &[u8]) {
            if key.is_empty() {
                return;
            }
            let mut sum = 0u8;
            let mut key_idx = 0usize;
            for i in (0..data.len()).rev() {
                let plain = data[i];
                let next_sum = sum.wrapping_add(plain);
                data[i] = plain.wrapping_add(key[key_idx]).wrapping_add(sum);
                sum = next_sum;
                key_idx = if key_idx + 1 < key.len() { key_idx + 1 } else { 0 };
            }
        }
        let mut record = vec![0u8; name.len() + 1 + 7];
        record[0] = (name.len() + 1) as u8;
        record[1..1 + name.len()].copy_from_slice(name);
        let n = record.len();
        record[n - 2] = record[..n - 2].iter().fold(0u8, |a, &b| a ^ b);
        record[n - 1] = record[..n - 1].iter().fold(0u8, |a, &b| a.wrapping_add(b));
        tfm_encode(&mut record, &login_domain_key(b"tg.example"));
        tfm_encode(&mut record, LOGIN_TFM_KEY);
        let mut body = vec![0, 0]; // empty TopicData, mode 0
        body.extend_from_slice(&record);
        body.extend_from_slice(&[0; 6]); // six-byte tail with discriminator 0
        body
    }

    fn example_member_record() -> Vec<u8> {
        example_member_record_named(b"Bob")
    }

    #[test]
    fn member_credential_preserves_and_normalizes_gender_suffix() {
        let key = login_domain_key(b"tg.example");
        for (raw, expected) in [
            (&b"Bob|male"[..], "male"),
            (&b"Bob|FEMALE"[..], "female"),
            (&b"Bob|plural"[..], "plural"),
            (&b"Bob|neuter"[..], "neuter"),
            (&b"Bob"[..], "neuter"),
            (&b"Bob|unknown"[..], "neuter"),
        ] {
            let body = example_member_record_named(raw);
            let login = parse_login(&body, &key);
            assert_eq!(login.account_key.as_deref(), Some("Bob"));
            assert_eq!(login.account_gender, expected);
        }
    }

    #[test]
    fn member_credential_uses_the_world_domain_cipher() {
        assert_eq!(login_domain_key(b"abc"), b"ace");
        let body = example_member_record();
        let key = login_domain_key(b"tg.example");
        assert_eq!(parse_login(&body, &key).account_key.as_deref(), Some("Bob"));
        assert_eq!(parse_login(&body, b"wrong").account_key, None);
        assert_eq!(parse_login(&body, &[]).account_key, None);
    }

    #[test]
    fn strict_member_requires_a_trusted_verdict() {
        let body = example_member_record();
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(), require_hub_cert: true,
            login_domain_key: login_domain_key(b"tg.example"), ..ServerConfig::default()
        }).unwrap();
        server.set_login_gate(true);
        let addr = server.local_addr().unwrap();
        let mut peer = MockClient::handshake(&mut server, addr);
        peer.send(&mut server, C2S_LOGIN, &body);
        let conn = server.clients[0].conn_id;
        assert!(!server.login_ready_for_vm(conn));
        assert!(server.take_logins().is_empty());
        assert!(server.lifecycle.held.contains(&conn));
        assert!(!server.resolve_duplicate_key(conn).keep_new);
        assert!(!server.admit_login(conn));
        assert!(!server.bind_vm_client(conn, 77));
        assert!(peer.nothing_pending());
        peer.send(&mut server, C2S_CERT_ANSWER, &[0; 5]);
        assert_eq!(peer.read_until(S2C_QUIT), vec![(S2C_QUIT, vec![9, 0])]);
        assert!(!server.refuse_certification(conn, QuitReason::ClockSkew));
        assert!(server.lifecycle.held.is_empty());
        assert!(server.take_logins().is_empty());

        let mut clock_peer = MockClient::handshake(&mut server, addr);
        clock_peer.send(&mut server, C2S_LOGIN, &body);
        let conn = server.clients[0].conn_id;
        assert!(server.refuse_certification(conn, QuitReason::ClockSkew));
        assert_eq!(clock_peer.read_until(S2C_QUIT), vec![(S2C_QUIT, vec![7, 0])]);

        let mut idle = MockClient::handshake(&mut server, addr);
        idle.send(&mut server, C2S_LOGIN, &body);
        server.clients[0].phase = Phase::AwaitingCertificate { deadline: Instant::now() };
        server.poll(Duration::ZERO).unwrap();
        assert_eq!(idle.read_until(S2C_QUIT), vec![(S2C_QUIT, vec![9, 0])]);
        assert!(server.clients.is_empty());
        assert!(server.lifecycle.held.is_empty());
    }

    #[test]
    fn topic_href_drops_one_leading_marker() {
        assert_eq!(topic_href(b"?src=1;a=b\0"), "src=1;a=b");
        assert_eq!(topic_href(b"#x\0"), "x");
        assert_eq!(topic_href(b"??x\0"), "?x");
        assert_eq!(topic_href(b"x=1\0"), "x=1");
    }

    pub(super) fn loopback_client() -> (Client, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (stream, addr) = listener.accept().unwrap();
        (Client::new(stream, addr, 1, &ServerConfig::default()), peer)
    }

    #[test]
    fn sound_query_matches_client_and_returns_playing_datums() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let first = server.test_add_active_link(Some(10));
        server.test_add_active_link(Some(20));
        server.send_sound_query(10, 51);
        assert!(server.clients[1].out.is_empty());
        let mut reader = FrameReader::new();
        reader.feed(&server.clients[0].out.to_vec());
        let query = reader.next().unwrap().unwrap();
        assert_eq!(query.typ, S2C_SOUND_QUERY);
        assert_eq!(decrypt_body(&query.payload, 0x1357_2468).unwrap(), 51u32.to_le_bytes());

        let mut reply = Writer::new();
        reply.u32le(51).u16le(1).u16le((-3i16) as u16).u32le(0).u8(2)
            .f32le(0.25).f32le(11.5).f32le(2.5).u8(16).u8(7);
        server.on_command(1, C2S_SOUND_QUERY, &reply.buf).unwrap();
        server.on_command(0, C2S_SOUND_QUERY, &reply.buf[..reply.len() - 1]).unwrap();
        assert!(server.take_prompt_replies().is_empty());
        server.on_command(0, C2S_SOUND_QUERY, &reply.buf).unwrap();
        server.on_command(0, C2S_SOUND_QUERY, &reply.buf).unwrap();
        let replies = server.take_prompt_replies();
        assert_eq!(replies.len(), 1);
        let PromptAnswer::Sounds(channels) = &replies[0].answer else { panic!("expected playing sounds") };
        crate::runtime::with_test_vm(|vm| {
            let handle = vm.icon_store.cache_resource("tone.ogg".to_string(), vec![7, 8]);
            server.remember_sound_file(0, handle.data);
            let list = vm.playing_sounds(channels, |id| server.sound_query_file(vm, id));
            assert_eq!(list.tag, 0x28);
            let sounds = vm.lists().items(list.data);
            assert_eq!(sounds.len(), 1);
            let sound = sounds[0];
            assert_eq!(vm.builtin_types.borrow()[&sound.data].path, "/sound");
            assert_eq!(vm.field_by_name(sound, "file"), Some(handle));
            for (name, value) in [("channel", -3.0), ("repeat", 2.0), ("offset", 0.25),
                                  ("len", 11.5), ("wait", 2.5), ("status", 16.0)] {
                assert_eq!(vm.field_by_name(sound, name), Some(Val::num(value)));
            }
            assert_eq!(server.sound_query_file(vm, SOUND_NO_FILE), Val::null());
            assert_eq!(server.sound_query_file(vm, u32::MAX), Val::null());
        });

        server.send_sound_query(20, 52);
        server.on_command(1, C2S_SOUND_QUERY, &Writer::new().u32le(52).u16le(0).finish()).unwrap();
        assert_eq!(server.take_prompt_replies()[0].answer, PromptAnswer::Sounds(Vec::new()));
        server.send_sound_query(10, 53);
        server.purge_link_queues(first, Some(10));
        let replies = server.take_prompt_replies();
        assert_eq!((replies[0].id, &replies[0].answer), (53, &PromptAnswer::Null));
    }

    #[test]
    fn dynamic_sound_declares_resource_before_play_and_reuses_it() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let (mut client, _peer) = loopback_client();
        client.phase = Phase::Active;
        client.key = Some(123);
        server.clients.push(client);
        let mut file = ResourceFile::new("tone.wav", vec![1, 2, 3]);
        file.kind = 2;
        let ordinal = server.add_dynamic_resource(&file);
        let sound = SoundFields::plain(ordinal);
        server.send_sound(&[], &sound);
        let mut reader = FrameReader::new();
        reader.feed(&server.clients[0].out.to_vec());
        let declaration = reader.next().unwrap().unwrap();
        assert_eq!(declaration.typ, S2C_RESLIST);
        assert_eq!(decrypt_body(&declaration.payload, 123).unwrap(), res_list(&[(file.id, 2)]));
        let play = reader.next().unwrap().unwrap();
        assert_eq!(play.typ, S2C_SOUND);
        assert_eq!(decrypt_body(&play.payload, 123).unwrap(), sound_play(&sound, None));
        assert!(reader.next().unwrap().is_none());
        server.clients[0].out.clear();
        server.send_sound(&[], &sound);
        let mut reader = FrameReader::new();
        reader.feed(&server.clients[0].out.to_vec());
        assert_eq!(reader.next().unwrap().unwrap().typ, S2C_SOUND);
        assert!(reader.next().unwrap().is_none());
    }

    #[test]
    fn screen_visual_graph_uses_self_identity_and_retains_shared_children() {
        let (mut c, _peer) = loopback_client();
        let world = crate::net::wire::capture_world_for_tests();
        c.self_mob = Some(900);
        c.self_rec = SelfRec { reference: 80, key: 7 };
        c.set_hud(Arc::new(WireHud {
            appearances: Vec::new(),
            placements: vec![
                super::super::wire::WireHudPlacement { object_id: 777, ref_id: 40, key: 1, ver: 1, appid: 3, kind: 2, icon: 0xffff },
                super::super::wire::WireHudPlacement { object_id: 778, ref_id: 41, key: 1, ver: 1, appid: 3, kind: 2, icon: 0xffff },
            ],
            ..Default::default()
        }));
        let mut state = VisState::default();
        state.set(777, Some(vis_movable_holder(777, &[900, 42])));
        state.set(778, Some(vis_movable_holder(778, &[42])));
        state.set(42, Some(vis_movable_holder(42, &[43])));
        assert_eq!(c.known_vis_ref(777), Some((Table::Obj, 40)));
        assert_eq!(c.known_vis_ref(900), Some((Table::Mob, 80)));
        assert_eq!(c.reachable_vis(&world, &state).movables, HashSet::from([900, 42, 43]));
        state.set(777, None);
        assert_eq!(c.reachable_vis(&world, &state).movables, HashSet::from([42, 43]));
        c.hold(Table::Obj, &vis_obj(42, 42, 1));
        state.set(778, None);
        assert!(c.reachable_vis(&world, &state).movables.is_empty());
    }

    #[test]
    fn map_sync_keeps_a_visual_child_until_visual_ownership_ends() {
        let (mut c, _peer) = loopback_client();
        c.sent_refresh = true;
        let world = crate::net::wire::capture_world_for_tests();
        c.cache = Some((0, 0, 0, 10, 10));
        c.hold(Table::Obj, &vis_obj(42, 42, 1));
        c.vis_required.insert(42);
        c.sync_objects(&world, Some(&[42]));
        assert!(c.held_by_object.contains_key(&42));
        c.vis_required.clear();
        c.sync_objects(&world, Some(&[42]));
        assert!(!c.held_by_object.contains_key(&42));
    }

    /// The obj-table `pos` records a client was told to place or take OffView.
    fn inview_positions(client: &Client) -> (Vec<u32>, Vec<u32>) {
        let key = client.key.unwrap();
        let mut reader = FrameReader::new();
        reader.feed(&client.out.to_vec());
        let mut placed = Vec::new();
        let mut offview = Vec::new();
        while let Some(frame) = reader.next().unwrap() {
            if frame.typ != S2C_INVIEW {
                continue;
            }
            let body = decrypt_body(&frame.payload, key).unwrap();
            if body.len() < 3 || body[0] != 1 || body[1] != 0 {
                continue;
            }
            for i in 0..body[2] as usize {
                let at = 3 + i * 10;
                let reference = u32::from_le_bytes(body[at..at + 4].try_into().unwrap());
                let x = u16::from_le_bytes(body[at + 6..at + 8].try_into().unwrap());
                if x == u16::MAX {
                    offview.push(reference);
                } else {
                    placed.push(reference);
                }
            }
        }
        (placed, offview)
    }

    #[test]
    fn fresh_contained_link_has_no_positioned_self_to_retract() {
        let (mut c, _peer) = loopback_client();
        c.view = Some(ClientView::from_viewport(
            900, 5, 5, 0, 2, Viewport::from_view(15, 15),
        ));
        c.view.as_mut().unwrap().mob_mapped = false;

        // A fresh link that is already inside a container must not get the bare
        // `new` used to retract a record it was never sent.
        c.note_self_change(900, 900, false);
        assert!(!c.self_bare_pending);
        assert_eq!(c.take_self_record(None, 900, 900).1, SelfRecordMode::Empty);
        assert!(!c.self_record_sent);

        // A mob that was mapped, then enters the container, still gets exactly
        // one bare record before the empty tails.
        c.note_self_change(900, 900, true);
        c.view.as_mut().unwrap().mob_mapped = true;
        assert_eq!(c.take_self_record(None, 900, 900).1, SelfRecordMode::Full);
        assert!(c.self_record_sent);
        c.note_self_change(900, 900, false);
        c.view.as_mut().unwrap().mob_mapped = false;
        assert!(c.self_bare_pending);
        assert_eq!(c.take_self_record(None, 900, 900).1, SelfRecordMode::BareNew);
        assert!(!c.self_record_sent);
        assert_eq!(c.take_self_record(None, 900, 900).1, SelfRecordMode::Empty);
    }

    #[test]
    fn contained_mob_replaces_self_once_and_keeps_the_eye_record() {
        let (mut c, _peer) = loopback_client();
        c.key = Some(123);
        c.sent_refresh = true;
        let world = crate::net::wire::capture_world_for_tests();
        c.player_x = world.player.x;
        c.player_y = world.player.y;
        c.player_z = world.player.z;
        c.view = Some(ClientView::from_viewport(
            900, c.player_x, c.player_y, c.player_z, 2, world.viewport(),
        ));
        c.self_mob = Some(900);

        c.sync_objects(&world, None);
        assert!(c.held_by_object.contains_key(&1));
        let (placed, offview) = inview_positions(&c);
        assert!(placed.contains(&0), "the pod starts as an ordinary map record");
        assert!(offview.is_empty());
        c.out.clear();
        // The burst already gave this link a positioned mob record.
        assert_eq!(c.take_self_record(Some(&world), 900, 900).1, SelfRecordMode::Full);

        // TG moves the mob into the pod's `.contents` and points the eye at the
        // pod. BYOND keeps the pod's map record; only the mob's positioned self
        // record is replaced once by a bare `new`.
        c.note_self_change(900, 1, false);
        c.view.as_mut().unwrap().eye = 1;
        c.view.as_mut().unwrap().mob_mapped = false;
        c.sync_objects(&world, None);
        assert!(c.held_by_object.contains_key(&1), "the eye is still a map record");
        let (placed, offview) = inview_positions(&c);
        assert!(placed.is_empty(), "an unchanged pod is not resent: {placed:?}");
        assert!(offview.is_empty(), "the pod is not taken OffView: {offview:?}");
        let (record, mode) = c.take_self_record(Some(&world), 900, 1);
        assert_eq!(record, c.self_rec);
        assert_eq!(mode, SelfRecordMode::BareNew);
        assert_eq!(c.take_self_record(Some(&world), 900, 1).1, SelfRecordMode::Empty);
        c.out.clear();

        // A refreshed obj eye does not re-arm the mob's bare record: the obj's
        // own update carries its appearance in `0x0008`.
        assert!(c.unhold(1).is_some());
        c.sync_objects(&world, Some(&[1]));
        let (placed, offview) = inview_positions(&c);
        assert!(placed.contains(&0), "the refreshed eye record is sent: {placed:?}");
        assert!(offview.is_empty());
        assert_eq!(c.take_self_record(Some(&world), 900, 1).1, SelfRecordMode::Empty);
    }

    #[test]
    fn mapped_eye_mob_is_drawn_after_the_contained_mobs_bare_record() {
        let (mut c, _peer) = loopback_client();
        c.key = Some(123);
        c.sent_refresh = true;
        let mut world = crate::net::wire::capture_world_for_tests();
        world.objects.insert(WireObject {
            pixel: [0; 4], object_id: 6, reference: 6, key: 0x55, appid: 9,
            x: world.player.x, y: world.player.y, z: 0, dir: 2, kind: 0x08,
        });
        world.refs.assign(Table::Mob, 6, 6, 0x55);
        c.view = Some(ClientView::from_viewport(
            900, world.player.x, world.player.y, world.player.z, 2, world.viewport(),
        ));
        c.self_mob = Some(900);
        assert_eq!(c.take_self_record(Some(&world), 900, 900).1, SelfRecordMode::Full);

        // Entering the locker sets the eye to the AI's eye mob. DD first retracts
        // the old mob with a bare record; the eye mob then keeps a full record.
        c.note_self_change(900, 6, false);
        c.view.as_mut().unwrap().eye = 6;
        c.view.as_mut().unwrap().mob_mapped = false;
        let (record, mode) = c.take_self_record(Some(&world), 900, 6);
        assert_eq!(record, c.self_rec);
        assert_eq!(mode, SelfRecordMode::BareNew);
        let (record, mode) = c.take_self_record(Some(&world), 900, 6);
        assert_eq!(record, SelfRec { reference: 6, key: 0x55 });
        assert_eq!(mode, SelfRecordMode::Full);
        assert_eq!(c.take_self_record(Some(&world), 900, 6).1, SelfRecordMode::Full);

        // A mob still on a turf keeps its own record even with an obj eye.
        c.note_self_change(900, 1, true);
        c.view.as_mut().unwrap().mob_mapped = true;
        let (record, mode) = c.take_self_record(Some(&world), 900, 1);
        assert_eq!(record, c.self_rec);
        assert_eq!(mode, SelfRecordMode::Full);
    }

    fn vis_obj(object_id: u32, reference: u32, key: u16) -> WireObject {
        WireObject { pixel: [0; 4], object_id, appid: 3, x: 1, y: 1, z: 0, dir: 2, kind: 0x09, reference, key }
    }

    fn vis_movable_holder(holder: u32, items: &[u32]) -> VisHolder {
        VisHolder { place: VisPlace::Movable(holder), items: items.iter().map(|&i| VisEntry::Movable(i)).collect() }
    }

    #[test]
    fn indexed_vis_roots_match_holder_scan_across_moves_and_cycles() {
        let mut world = crate::net::wire::capture_world_for_tests();
        let mut c = MapLink::new("127.0.0.1:29680".parse().unwrap(), 1);
        let mob = 905;
        c.self_mob = Some(mob);
        let screen = super::super::wire::WireHudPlacement {
            object_id: 902, ref_id: 12, key: 1, ver: 1, appid: 3, kind: 2, icon: 0xffff,
        };
        c.set_hud(Arc::new(WireHud {
            placements: vec![screen, super::super::wire::WireHudPlacement { ref_id: 22, ..screen }],
            ..Default::default()
        }));
        assert_eq!(c.known_vis_ref(902), Some((Table::Obj, 12)));
        for id in [901, 903] {
            let object = WireObject { x: if id == 901 { 1 } else { 20 }, ..vis_obj(id, id, 1) };
            c.hold(Table::Obj, &object);
            world.objects.insert(object);
        }
        let mut state = VisState::default();
        for id in [901, 902, 903, mob] {
            state.set(id, Some(vis_movable_holder(id, &[904, id + 20])));
        }
        state.set(904, Some(vis_movable_holder(904, &[904, 901])));
        let turf = |x, z| VisHolder { place: VisPlace::Turf(x, 1, z), items: vec![VisEntry::Movable(931)] };
        state.set(940, Some(turf(0, 0)));
        state.set(941, Some(turf(7, 1)));
        let scan = |c: &MapLink, state: &VisState, roots: bool| -> HashSet<u32> {
            state.holders.iter().filter_map(|(&id, h)| match h.place {
                VisPlace::Turf(x, y, z) if c.caches_cell(x, y, z) => Some(id),
                VisPlace::Movable(object) if if roots { c.vis_root(&world, object) }
                    else { c.known_vis_ref(object).is_some() } => Some(id),
                _ => None,
            }).collect()
        };
        for cache in [None, Some((0, 0, 0, 10, 10)), Some((4, 0, 1, 10, 10)), Some((16, 0, 0, 10, 10))] {
            c.cache = cache;
            for root_world in [Some(&world), None] {
                assert_eq!(c.visible_holders(&state, root_world).into_iter().collect::<HashSet<_>>(),
                    scan(&c, &state, root_world.is_some()));
            }
            state.set(940, Some(turf(8, 1)));
            state.set(941, None);
        }
        c.cache = Some((0, 0, 0, 10, 10));
        state.set(901, None);
        c.begin_map();
        state.set(901, Some(vis_movable_holder(901, &[904, 977])));
        assert_eq!(c.reachable_vis(&world, &state).movables, HashSet::from([901, 904, 922, 925, 977]));
        // An off-map held atom remains nameable for its own vis record. It does
        // not independently root its children.
        assert!(c.visible_holders(&state, None).contains(&903));
        assert!(!c.reachable_vis(&world, &state).movables.contains(&923));
    }

    fn vis_items_of(record: &super::super::vis::VisRecord) -> Vec<u32> {
        use super::super::vis::VisRecord;
        match record {
            VisRecord::Turf { items, .. } | VisRecord::Atom { items, .. } => items.iter().map(|i| i.value).collect(),
        }
    }

    /// Drives `Client::vis_records` the way `flush_vis_contents` does, without a VM.
    #[test]
    fn vis_records_follow_holders_and_records() {
        use super::super::vis::{VisRecord, VIS_OBJ};
        let (mut c, _peer) = loopback_client();
        c.cache = Some((0, 0, 0, 10, 10));
        // Holder obj 100 (record 1) shows objs 101 and 102 (records 2 and 3).
        c.hold(Table::Obj, &vis_obj(100, 1, 1));
        c.hold(Table::Obj, &vis_obj(101, 2, 1));
        c.hold(Table::Obj, &vis_obj(102, 3, 1));
        let appid = |_: u16, _: u16, _: u16| 7u32;
        let mut state = VisState::default();
        let flush = |c: &mut Client, state: &mut VisState, set: Vec<(u32, Option<VisHolder>)>| {
            state.changed.clear();
            for (id, holder) in set {
                state.set(id, holder);
            }
            let out = c.vis_records(state, &appid).0;
            state.changed.clear();
            out
        };

        let out = flush(&mut c, &mut state, vec![(100, Some(vis_movable_holder(100, &[101, 102])))]);
        assert_eq!(out, vec![VisRecord::Atom { kind: VIS_OBJ, reference: 1, items: vec![
            super::super::vis::VisItem { kind: VIS_OBJ, value: 2 },
            super::super::vis::VisItem { kind: VIS_OBJ, value: 3 },
        ] }]);
        // Nothing changed: nothing is sent, and no holder is even looked at.
        assert!(flush(&mut c, &mut state, Vec::new()).is_empty());
        // A Swap changes the order on the wire.
        let out = flush(&mut c, &mut state, vec![(100, Some(vis_movable_holder(100, &[102, 101])))]);
        assert_eq!(out.iter().map(vis_items_of).collect::<Vec<_>>(), vec![vec![3, 2]]);
        // An item's record resent under the same key (it moved) changes nothing.
        let mut moved = vis_obj(101, 2, 1);
        moved.x = 4;
        c.hold(Table::Obj, &moved);
        assert!(flush(&mut c, &mut state, Vec::new()).is_empty());
        // The holder's record under a new key: the client tore the atom down, so its
        // vis_contents goes out again.
        c.hold(Table::Obj, &vis_obj(100, 1, 2));
        assert_eq!(flush(&mut c, &mut state, Vec::new()).iter().map(vis_items_of).collect::<Vec<_>>(), vec![vec![3, 2]]);
        // An item leaves the client's records: the holder is resent without it.
        c.unhold(102);
        assert_eq!(flush(&mut c, &mut state, Vec::new()).iter().map(vis_items_of).collect::<Vec<_>>(), vec![vec![2]]);
        // ... and comes back.
        c.hold(Table::Obj, &vis_obj(102, 3, 1));
        assert_eq!(flush(&mut c, &mut state, Vec::new()).iter().map(vis_items_of).collect::<Vec<_>>(), vec![vec![3, 2]]);
        // A world resend forgets every record; once they are back, so is the list.
        c.reset_records();
        for o in [vis_obj(100, 1, 2), vis_obj(101, 2, 1), vis_obj(102, 3, 1)] {
            c.hold(Table::Obj, &o);
        }
        assert_eq!(flush(&mut c, &mut state, Vec::new()).iter().map(vis_items_of).collect::<Vec<_>>(), vec![vec![3, 2]]);
        // Emptied: the client is told, and the holder leaves the state.
        let out = flush(&mut c, &mut state, vec![(100, Some(vis_movable_holder(100, &[])))]);
        assert_eq!(out, vec![VisRecord::Atom { kind: VIS_OBJ, reference: 1, items: Vec::new() }]);
        assert!(state.holders.is_empty() && state.by_item.is_empty());
        // Deleted while showing something: its record is deleted on the client, which
        // drops the vis_contents with it, so nothing more is sent, and nothing is kept.
        flush(&mut c, &mut state, vec![(100, Some(vis_movable_holder(100, &[101])))]);
        c.unhold(100);
        assert!(flush(&mut c, &mut state, vec![(100, None)]).is_empty());
        assert!(state.holders.is_empty() && state.by_item.is_empty() && c.vis_sent.is_empty());
    }

    /// Every plain frame a link has queued so far.
    fn plain_frames(link: &MapLink) -> Vec<(u16, Vec<u8>)> {
        let mut reader = FrameReader::new();
        reader.feed(&link.out.to_vec());
        let mut frames = Vec::new();
        while let Some(frame) = reader.next().unwrap() {
            frames.push((frame.typ, decrypt_body(&frame.payload, link.key.unwrap()).unwrap()));
        }
        frames
    }

    #[test]
    fn remote_anchor_is_shared_updated_and_withdrawn_after_last_object() {
        let (mut c, _peer) = loopback_client();
        c.key = Some(123);
        c.sent_refresh = true;
        c.player_x = 54;
        c.player_y = 8;
        let mut world = crate::net::wire::capture_world_for_tests();
        world.resize_grid(96, 32, 1);
        let rect = world.draw_view(c.player_x, c.player_y, world.viewport());
        for object_id in [901, 902] {
            world.objects.insert(WireObject { object_id, reference: object_id, key: 1, appid: 9,
                x: 13, y: 8, z: 0, dir: 2, kind: 0x09, pixel: [0; 4] });
            world.objects.set_draw_bounds(object_id, Some(rect));
        }
        let turf = world.turf_appid(13, 8, 0);
        let prefix = [0, 13, 0, 8, 0, 0, 0];
        c.sync_objects(&world, None);
        let frames = plain_frames(&c);
        let remote: Vec<_> = frames.iter().filter(|(op, _)| *op == S2C_REMOTE_TURFS).collect();
        assert_eq!(remote.len(), 1);
        assert_eq!(remote[0].1, [prefix.as_slice(), &turf.to_le_bytes()].concat());
        assert!(frames.iter().any(|(op, _)| *op == S2C_REMOTE_AREAS));
        assert!(c.held_by_object.contains_key(&901) && c.held_by_object.contains_key(&902));
        c.out.clear();
        c.sync_objects(&world, None);
        assert!(c.out.is_empty());
        world.objects.remove(901);
        c.object_deltas(&world, &[], &[901]);
        assert!(!plain_frames(&c).iter().any(|(op, _)| *op == S2C_REMOTE_REMOVE));
        c.out.clear();
        let new_look = 17;
        let area = world.turf_area_index_at_cell(8 * 96 + 13).unwrap();
        c.update_remote_cell(&world.appearances, (13,8,0), new_look, area, None);
        assert!(plain_frames(&c).contains(&(S2C_REMOTE_TURFS, [prefix.as_slice(), &new_look.to_le_bytes()].concat())));
        world.objects.remove(902);
        c.object_deltas(&world, &[], &[902]);
        assert!(plain_frames(&c).contains(&(S2C_REMOTE_REMOVE, [[0,1,0].as_slice(), &prefix].concat())));
    }

    #[test]
    fn remote_anchor_emits_offscreen_boot_area_look_and_binding_once() {
        use crate::runtime::{TestClassDefault, with_custom_classes_vm};
        with_custom_classes_vm(
            &[("/turf/floor", "/turf"), ("/area/remote", "/area")],
            &[
                ("/turf/floor", "name", TestClassDefault::Text("remote turf")),
                ("/area/remote", "name", TestClassDefault::Text("remote area")),
            ],
            |vm| {
                vm.view_size = (7, 7);
                let _default_area = vm.heap().alloc(vm.world.default_area, &[]);
                let turf_class = vm.class_paths.iter().position(|p| p == "/turf/floor").unwrap() as u32;
                let area_class = vm.class_paths.iter().position(|p| p == "/area/remote").unwrap() as u32;
                let remote_area = vm.heap().alloc(area_class, &[]);
                let remote_turf = vm.heap().alloc(
                    turf_class,
                    &[(vm.world.loc_id_spatial, crate::runtime::Val::object(remote_area))],
                );
                {
                    let mut grid = vm.world.grid.borrow_mut();
                    grid.dimensions = (96, 24, 1);
                    grid.turfs = vec![0; 96 * 24];
                    grid.turfs[11 * 96 + 29] = remote_turf;
                }
                let mut world = crate::net::wire::from_vm(vm, &[], None);
                let area_idx = *world.area_index.get(&remote_area).unwrap();
                let area_appid = world.area_appids.get(area_idx).unwrap();
                let (mut c, _peer) = loopback_client();
                c.key = Some(123);
                c.sent_refresh = true;
                c.player_x = 51;
                c.player_y = 11;
                c.player_z = 0;
                c.areas_bound.insert(0);
                let eye = world.draw_view(c.player_x, c.player_y, world.viewport());
                world.objects.insert(WireObject {
                    object_id: 950,
                    reference: 950,
                    key: 1,
                    appid: world.player.appid,
                    x: 29,
                    y: 11,
                    z: 0,
                    dir: 2,
                    kind: 0x09,
                    pixel: [0; 4],
                });
                world.objects.set_draw_bounds(950, Some(eye));
                c.sync_objects(&world, None);
                let frames = plain_frames(&c);
                assert!(frames.iter().any(|(op, body)| *op == S2C_APPEARANCE
                    && body.get(..4) == Some(&area_appid.to_le_bytes())));
                let mut expected_bind = Vec::new();
                expected_bind.extend_from_slice(&1u16.to_le_bytes());
                expected_bind.extend_from_slice(&area_idx.to_le_bytes());
                expected_bind.extend_from_slice(&area_appid.to_le_bytes());
                assert!(frames.contains(&(S2C_TURFGRID, expected_bind)));
                assert!(c.areas_bound.contains(&area_idx));
                // Once bound, moving the cache onto the anchor must not re-bind the area.
                c.out.clear();
                let mut bound = std::mem::take(&mut c.areas_bound);
                let grid = world.turf_grid_body_bound(29, 11, 0, world.viewport(), &mut bound);
                c.areas_bound = bound;
                assert!(grid.ends_with(&0u16.to_le_bytes()));
            },
        );
    }

    /// `winclone` and `winshow` from `client/New()` or `mob/Login()` reach a
    /// client the game is still constructing: after the interface, in the order
    /// the game sent them. The clear frame waits with the outputs.
    #[test]
    fn constructor_can_finish_measure_text_and_sound_queries() {
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            ..ServerConfig::default()
        }).unwrap();
        let addr = server.local_addr().unwrap();
        let mut peer = MockClient::handshake(&mut server, addr);
        server.clients[0].phase = Phase::StartingClient;
        server.clients[0].vm_client = Some(17);
        server.send_measure_text_query(17, "hello", "", 0, 30);
        server.send_sound_query(17, 31);
        server.poll(Duration::ZERO).unwrap();
        let frames = peer.read_until(S2C_SOUND_QUERY);
        assert!(frames.iter().any(|(typ, _)| *typ == S2C_MEASURE_TEXT));
        peer.send(&mut server, C2S_MEASURE_TEXT, &Writer::new().u16le(24).u16le(16).u32le(30).finish());
        peer.send(&mut server, C2S_SOUND_QUERY, &Writer::new().u32le(31).u16le(0).finish());
        let replies = server.take_prompt_replies();
        assert_eq!(replies.iter().map(|r| r.id).collect::<Vec<_>>(), [30, 31]);
        assert_eq!(server.clients[0].phase, Phase::StartingClient);
    }

    #[test]
    fn initial_config_and_verb_definitions_include_constructor_changes() {
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            verb_frames: vec![vec![11, 0]],
            verb_definitions: [(11, vec![11, 0]), (12, vec![12, 0])].into_iter().collect(),
            resources: vec![ResourceFile::new("fixture.css", vec![1])],
            ..ServerConfig::default()
        }).unwrap();
        server.test_add_active_link(Some(10));
        let c = &mut server.clients[0];
        c.phase = Phase::StartingClient;
        c.res_listed = false;
        c.out.clear();
        server.sync_perspective(0, true);
        server.set_popup_menus(10, false);
        server.send_client_verb_definitions(10, &[11, 12]);
        assert!(server.clients[0].out.is_empty());
        server.send_init_burst(0);
        let frames = plain_frames(&server.clients[0]);
        assert_eq!(frames[0].0, S2C_CONFIG);
        let flags = le32(&frames[0].1[12..]).unwrap();
        assert_eq!(flags & (0x0800_0000 | NO_POPUP_MENUS), 0x0800_0000 | NO_POPUP_MENUS);
        let verbs: Vec<_> = frames.iter().filter(|(typ, _)| *typ == 0x0011)
            .map(|(_, body)| body.clone()).collect();
        assert_eq!(verbs, [vec![11, 0], vec![12, 0]]);
        assert_eq!(server.send_client_verb_definitions(10, &[11, 12]), 0);
    }

    #[test]
    fn constructor_output_keeps_all_writes_and_skips_broadcasts() {
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            ..ServerConfig::default()
        }).unwrap();
        server.test_add_active_link(Some(10));
        server.set_world(crate::net::wire::capture_world_for_tests());
        let c = &mut server.clients[0];
        let conn = c.conn_id;
        c.phase = Phase::StartingClient;
        c.out.clear();
        c.timing_sent = false;
        let first = [50u32.to_le_bytes(), 16u32.to_le_bytes()].concat();
        let last = [50u32.to_le_bytes(), 10u32.to_le_bytes()].concat();
        server.send_to_clients(&[10], S2C_TIMING, &first);
        server.send_to_clients(&[10], S2C_TIMING, &last);
        server.send_to_clients(&[10], S2C_TEXT_OUTPUT, b"first");
        server.send_sound(&[10], &SoundFields::plain(SOUND_NO_FILE));
        server.send_to_clients(&[], S2C_TEXT_OUTPUT, b"broadcast");
        server.send_to_clients(&[10], S2C_CLIENT_DIR, &[4]);
        assert!(server.clients[0].out.is_empty());
        server.clients[0].phase = Phase::Active;
        assert!(server.send_initial_timing(conn));
        let frames = plain_frames(&server.clients[0]);
        assert_eq!(frames.iter().map(|frame| frame.0).collect::<Vec<_>>(),
            [S2C_TIMING, S2C_TIMING, S2C_TIMING, S2C_TEXT_OUTPUT, S2C_SOUND, S2C_CLIENT_DIR]);
        assert_eq!(frames[1].1, first);
        assert_eq!(frames[2].1, last);
        assert_eq!(frames[3].1, b"first");
        assert_eq!(server.clients[0].pending_ui_bytes, 0);
    }

    #[test]
    fn constructor_browser_files_wait_in_order_with_their_bytes() {
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default()
        }).unwrap();
        server.test_add_active_link(Some(10));
        server.clients[0].phase = Phase::StartingClient;
        server.clients[0].skin_sent = false;
        let output = "##action=output_file;window=commandbar_spy";
        let browse = "##action=browse_file;options=window%3dexample";
        server.send_to_clients(&[10], S2C_TEXT_OUTPUT, b"before");
        server.send_file(&[10], 7, 0, "typing.html", output, vec![1; 128], None);
        server.send_file(&[10], 8, 0, "empty.html", browse, Vec::new(), None);
        server.send_file(&[], 9, 0, "broadcast.html", output, vec![2], None);
        server.send_file(&[10], 10, 0, "offer.txt", "##action=ftp", vec![2], None);
        server.send_to_clients(&[10], S2C_TEXT_OUTPUT, b"after");
        let c = &mut server.clients[0];
        assert_eq!(c.pending_ui.len(), 4);
        assert!(c.pending_ui_bytes > 128);
        c.skin_installed();
        assert!(c.out.is_empty() && c.transfers.is_empty());
        c.phase = Phase::Active;
        c.release_pending_frames();
        let frames = plain_frames(c);
        assert_eq!(frames.iter().map(|f| f.0).collect::<Vec<_>>(),
            [S2C_TEXT_OUTPUT, S2C_RESOURCE, S2C_RESOURCE, S2C_TEXT_OUTPUT]);
        assert_eq!(frames[1].1, file_offer(7, u32::MAX, 128, 0, "typing.html", output));
        assert_eq!(frames[2].1, file_offer(8, u32::MAX, 0, 0, "empty.html", browse));
        assert_eq!(c.transfers[&7].payload.len(), 128);
        assert_eq!(c.pending_ui_bytes, 0);
        c.phase = Phase::StartingClient;
        c.out_queue_cap = c.total_queued_bytes() + 32;
        server.send_file(&[10], 11, 0, "large.html", output, vec![0; 256], None);
        assert!(server.clients[0].out_overflow);
        assert!(server.clients[0].pending_ui.is_empty());
    }

    #[test]
    fn early_login_winclone_and_winshow_wait_for_the_skin_in_order() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        server.test_add_active_link(Some(10));
        let c = &mut server.clients[0];
        c.phase = Phase::StartingClient;
        c.skin_sent = false;
        c.out.clear();
        let clone = winclone("popupwindow", "popup1");
        let set = winset("popup1", "title=x");
        let show = winshow("popup1", true);
        let clear = window_clear("output1");
        server.send_to_clients(&[10], S2C_WINCLONE, &clone);
        server.send_to_clients(&[10], S2C_WINSET, &set);
        server.send_to_clients(&[10], S2C_WINDOW_CLEAR, &clear);
        server.send_to_clients(&[10], S2C_WINSHOW, &show);
        // Nothing goes out before the interface.
        assert!(server.clients[0].out.is_empty());
        assert_eq!(server.clients[0].pending_ui.len(), 4);
        // The interface is in: the three window frames follow in order. The
        // clear stays with the outputs until the game accepts the client.
        server.clients[0].skin_installed();
        assert_eq!(plain_frames(&server.clients[0]), vec![
            (S2C_WINCLONE, clone.clone()), (S2C_WINSET, set.clone()), (S2C_WINSHOW, show.clone()),
        ]);
        assert_eq!(server.clients[0].pending_ui.len(), 1);
        // With the interface there, they are not held at all.
        server.send_to_clients(&[10], S2C_WINSHOW, &show);
        assert_eq!(plain_frames(&server.clients[0]).len(), 4);
        // A broadcast still skips a client the game has not accepted.
        server.send_to_clients(&[], S2C_WINSHOW, &show);
        assert_eq!(plain_frames(&server.clients[0]).len(), 4);
    }

    /// Drives `MapLink::publish_particles` the way `flush_particles` does, without a VM.
    #[test]
    fn particle_records_follow_definitions_and_held_records() {
        use super::super::wire::particles::{frames, Definition, Fixed, Record, Value};
        let mut c = MapLink::new("127.0.0.1:29680".parse().unwrap(), 1);
        c.key = Some(1234);
        c.sent_refresh = true;
        let define = |id: u32, spawning: f32, fade: Option<f32>| {
            let mut values = vec![(0x145u16, Value::Num(11.0))];
            values.extend(fade.map(|n| (0x146u16, Value::Num(n))));
            Arc::new(Definition::new(id, &Fixed { spawning, ..Fixed::default() }, &values).unwrap())
        };
        let mut seen = 0;
        let mut publish = |c: &mut MapLink, defs: &[(u32, &Arc<Definition>)]| {
            let defs: ParticleDefs = defs.iter().map(|&(object, d)| (object, d.clone())).collect();
            c.publish_particles(&defs);
            let all = plain_frames(c);
            let fresh = all[seen..].to_vec();
            seen = all.len();
            fresh
        };
        let set = |reference: u32, key: u16, new: &Arc<Definition>| {
            frames(Table::Obj, &[Record { reference, key, definition: Some(new.clone()) }])
        };

        let a = define(12, 2.0, None);
        // The link holds no record for the atom: nothing is said about it.
        assert!(publish(&mut c, &[(100, &a)]).is_empty());
        // Its record arrives: the whole definition, in the obj table's frame.
        c.hold(Table::Obj, &vis_obj(100, 5, 1));
        let first = publish(&mut c, &[(100, &a)]);
        assert_eq!(first, set(5, 1, &a));
        assert_eq!(first[0].0, S2C_INVIEW);
        // Unchanged, as the same allocation or as an equal one: nothing.
        assert!(publish(&mut c, &[(100, &a)]).is_empty());
        assert!(publish(&mut c, &[(100, &define(12, 2.0, None))]).is_empty());
        // A changed var: the whole definition again.
        let b = define(12, 4.0, Some(6.0));
        assert_eq!(publish(&mut c, &[(100, &b)]), set(5, 1, &b));
        // Stock omits a null value when resending the definition.
        let back = publish(&mut c, &[(100, &a)]);
        assert_eq!(back, set(5, 1, &a));
        assert_eq!(back, first);
        // The record under a new key is a new atom on the client: everything
        // again, and nothing to set back.
        c.hold(Table::Obj, &vis_obj(100, 5, 2));
        assert_eq!(publish(&mut c, &[(100, &a)]), set(5, 2, &a));
        // The own mob is named by its 0x0007 record.
        c.self_mob = Some(200);
        c.self_rec = SelfRec { reference: 9, key: 3 };
        let m = define(13, 1.0, None);
        assert_eq!(publish(&mut c, &[(100, &a), (200, &m)]), frames(Table::Mob, &[
            Record { reference: 9, key: 3, definition: Some(m.clone()) },
        ]));
        // `particles = null`: particle id 0xffff for that record only.
        let mut clear = Writer::new();
        clear.u8(1).raw(&[0; 9]).u8(1).u32le(5).u16le(2).u32le(0xffff).u8(0);
        assert_eq!(publish(&mut c, &[(200, &m)]), vec![(S2C_INVIEW, clear.into_vec())]);
        // A record the client dropped took its particles with it: nothing to clear.
        assert_eq!(publish(&mut c, &[(100, &a), (200, &m)]), set(5, 2, &a));
        c.unhold(100);
        assert!(publish(&mut c, &[(200, &m)]).is_empty());
        // A world resend forgets what was sent; the records that come back get
        // their particles again, objs before mobs.
        c.reset_records();
        c.hold(Table::Obj, &vis_obj(100, 5, 2));
        let again = publish(&mut c, &[(100, &a), (200, &m)]);
        assert_eq!(again.len(), 2);
        assert_eq!(again[0], set(5, 2, &a)[0]);
        assert_eq!(again[1].0, S2C_WORLDSTATE);
        // Nothing is sent before the world burst.
        let mut early = MapLink::new("127.0.0.1:29680".parse().unwrap(), 2);
        early.key = Some(1234);
        early.hold(Table::Obj, &vis_obj(100, 5, 1));
        early.publish_particles(&[(100, a.clone())].into_iter().collect());
        assert!(early.out.is_empty());
    }

    #[test]
    fn vis_records_for_turfs_stay_inside_the_cache() {
        use super::super::vis::{VisItem, VisRecord, VIS_OBJ, VIS_TURF};
        let (mut c, _peer) = loopback_client();
        c.cache = Some((0, 0, 0, 5, 5));
        c.hold(Table::Obj, &vis_obj(101, 2, 1));
        let appid = |_: u16, _: u16, _: u16| 7u32;
        let mut state = VisState::default();
        state.set(50, Some(VisHolder { place: VisPlace::Turf(1, 1, 0), items: vec![
            VisEntry::Movable(101),
            VisEntry::Turf { cell: 2, x: 2, y: 0, z: 0 },
            // A remote turf this client has never been sent.
            VisEntry::Turf { cell: 99, x: 9, y: 9, z: 0 },
        ] }));
        state.set(51, Some(VisHolder { place: VisPlace::Turf(8, 8, 0), items: vec![VisEntry::Movable(101)] }));
        let (out, unsent) = c.vis_records(&state, &appid);
        assert_eq!(out, vec![VisRecord::Turf { x: 1, y: 1, z: 0, appid: 7, items: vec![
            VisItem { kind: VIS_OBJ, value: 2 },
            VisItem { kind: VIS_TURF, value: 2 },
        ] }]);
        assert_eq!(unsent, 1);
        // The cache moves over the second turf: it is sent then.
        c.cache = Some((5, 5, 0, 5, 5));
        state.changed.clear();
        let (out, _) = c.vis_records(&state, &appid);
        assert_eq!(out, vec![VisRecord::Turf { x: 8, y: 8, z: 0, appid: 7, items: vec![VisItem { kind: VIS_OBJ, value: 2 }] }]);
        // Emptying a cached turf holder sends the empty record (appid 0xffff).
        state.set(51, None);
        let (out, _) = c.vis_records(&state, &appid);
        assert_eq!(out, vec![VisRecord::Turf { x: 8, y: 8, z: 0, appid: 0xffff, items: Vec::new() }]);
    }

    #[test]
    fn stat_frame_follows_the_stock_grammar() {
        use crate::runtime::statpanel::{StatFrame, StatValue};
        let (mut c, _peer) = loopback_client();
        c.self_mob = Some(900);
        c.self_rec = SelfRec { reference: 4, key: 7 };
        c.identity_appid = Some(0x20);
        let obj = WireObject { pixel: [0; 4], object_id: 501, appid: 0xffff, x: 1, y: 1, z: 0, dir: 2, kind: 0x09, reference: 9, key: 1 };
        c.hold(Table::Obj, &obj);
        let frame = StatFrame {
            flags: 2 | 4 | 8,
            token: 3,
            statobj: None,
            tabs: Some(vec!["Status".into(), "Inventory".into()]),
            selected: Some(1),
            loc: Some(StatValue::Turf { cell: 0x188 }),
            rows: vec![
                ("Health".into(), StatValue::Num(1.0), 0),
                ("".into(), StatValue::Movable { object: 501, kind: 2 }, 1),
                ("Me".into(), StatValue::Movable { object: 900, kind: 3 }, 2),
                ("Unheld".into(), StatValue::Movable { object: 777, kind: 2 }, 3),
                ("L".into(), StatValue::List(vec![StatValue::Text("a".into())]), 4),
            ],
            clears: vec![6, 5],
            clears_uncounted: false,
        };
        let body = stat_frame_body(&mut c, None, &frame);
        let mut want = vec![0x0e, 3, 2, 0];
        want.extend_from_slice(b"Status\0Inventory\0");
        // Selected index, then the section-8 loc (a turf; appid 0 with no world),
        // laid out like the frame stock sends after a teleport.
        want.extend_from_slice(&[1, 0]);
        want.extend_from_slice(&[1, 0x88, 1, 0, 0, 0, 0, 0, 0]);
        want.extend_from_slice(&[5, 0]);
        want.extend_from_slice(b"Health\0");
        want.extend_from_slice(&[0x2a, 0, 0, 0x80, 0x3f, 0, 0]);
        want.extend_from_slice(b"\0");
        want.extend_from_slice(&[2, 9, 0, 0, 0, 1, 0, 0xff, 0xff, 0, 0, 1, 0]);
        want.extend_from_slice(b"Me\0");
        want.extend_from_slice(&[3, 4, 0, 0, 0, 7, 0, 0x20, 0, 0, 0, 2, 0]);
        want.extend_from_slice(b"Unheld\0");
        want.extend_from_slice(&[0, 3, 0]);
        want.extend_from_slice(b"L\0");
        want.extend_from_slice(&[0x0f, 1, 0, 6, b'a', 0, 4, 0]);
        want.extend_from_slice(&[2, 0, 6, 0, 5, 0]);
        assert_eq!(body, want);
        assert_eq!(parse_stat_tab(&[1, 0, 7, b'v', b'e', b'r', b'b', b's', 0]), Some((1, 7, Some("verbs".into()))));
        assert_eq!(parse_stat_tab(&[2, 0]), Some((2, 0, None)));
        assert_eq!(parse_stat_tab(&[2]), None);
    }

    #[test]
    fn stat_frame_keeps_text_macro_bytes() {
        use crate::runtime::statpanel::{StatFrame, StatValue};
        let (mut c, _peer) = loopback_client();
        let frame = StatFrame {
            flags: 0,
            token: 1,
            statobj: Some(StatValue::Text("\u{fffd}\u{16}Status".into())),
            tabs: Some(vec!["\u{fffd}\u{15}Tab".into()]),
            selected: None,
            loc: None,
            rows: vec![(
                "\u{fffd}\u{16}Area".into(),
                StatValue::Text("\u{fffd}\u{15}Value".into()),
                0,
            )],
            clears: Vec::new(),
            clears_uncounted: true,
        };
        let body = stat_frame_body(&mut c, None, &frame);
        const NEEDLES: [&[u8]; 4] = [
            b"\xff\x16Status\0",
            b"\xff\x15Tab\0",
            b"\xff\x16Area\0",
            b"\xff\x15Value\0",
        ];
        for needle in NEEDLES {
            assert!(body.windows(needle.len()).any(|w| w == needle),
                "missing raw marker bytes {needle:?}");
        }
    }

    #[test]
    fn input_refs_resolve_only_what_the_client_holds() {
        let (mut c, _peer) = loopback_client();
        c.self_mob = Some(900);
        c.self_rec = SelfRec { reference: 4, key: 7 };
        let obj = WireObject { pixel: [0; 4], object_id: 501, appid: 3, x: 1, y: 1, z: 0, dir: 2, kind: 0x09, reference: 4, key: 1 };
        let mob = WireObject { pixel: [0; 4], object_id: 502, appid: 3, x: 1, y: 1, z: 0, dir: 2, kind: 0x08, reference: 2, key: 2 };
        c.hold(Table::Obj, &obj);
        c.hold(Table::Mob, &mob);
        // Obj ref 4 and the self mob ref 4 are different atoms: lookups carry
        // the table.
        assert_eq!(c.resolve_ref(Table::Obj, 4), Some(501));
        assert_eq!(c.resolve_ref(Table::Mob, 4), Some(900));
        assert_eq!(c.resolve_ref(Table::Mob, 2), Some(502));
        // Neither a ref it was never sent nor a raw VM object id resolves.
        assert_eq!(c.resolve_ref(Table::Obj, 2), None);
        assert_eq!(c.resolve_ref(Table::Obj, 501), None);
        // A retracted record can no longer be named.
        assert_eq!(c.unhold(501), Some((Table::Obj, 4, 1)));
        assert_eq!(c.resolve_ref(Table::Obj, 4), None);
    }

    #[test]
    fn poll_bound_refs_resolve_for_verbs() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let mut world = crate::net::wire::capture_world_for_tests();
        world.refs.assign(Table::Obj, 1, 0, 1);
        world.refs.reserve(Table::Mob, 0, 2);
        let (reference, _) = world.refs.ensure(Table::Obj, 903);
        server.set_world(world);
        let (c, _peer) = loopback_client();
        server.clients.push(c);

        // The client does not hold a map record for 903, but an atom-table poll
        // re-bound its ref. A verb that names it still needs the VM object.
        let map = server.client_ref_map(0, &[(1, reference)]);
        assert_eq!(map.get(&(Table::Obj, reference)), Some(&903));
        assert!(server.client_ref_map(0, &[(1, reference.wrapping_add(1000))]).is_empty());
    }

    #[test]
    fn verb_held_refs_include_the_clients_own_mob() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let (c, _peer) = loopback_client();
        let connection = c.conn_id;
        server.clients.push(c);
        server.clients[0].self_mob = Some(900);
        server.clients[0].self_rec = SelfRec { reference: 4, key: 7 };

        let refs = server.client_held_refs(connection);
        assert_eq!(refs.get(&(Table::Mob, 4)), Some(&900));
    }

    pub(super) struct MockClient {
        stream: TcpStream,
        reader: FrameReader,
        key: u32,
        seq: u16,
    }

    impl MockClient {
        fn opening() -> Handshake {
            Handshake {
                proto: 516,
                field2: 276,
                field3: 0x1122_3344,
                extra1: (0x0694 << 16) | 7,
            }
        }

        fn handshake(server: &mut Server, addr: SocketAddr) -> Self {
            Self::open_stream(server, TcpStream::connect(addr).unwrap())
        }

        fn open_stream(server: &mut Server, mut stream: TcpStream) -> Self {
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let hs = Self::opening();
            let base = session_key(&hs);
            stream.write_all(&encode_frame(C2S_HANDSHAKE, &hs.encode()).unwrap()).unwrap();
            server.poll(Duration::ZERO).unwrap();
            let mut reader = FrameReader::new();
            let reply = recv_handshake(server, &mut stream, &mut reader);
            let plain = decrypt_body(&reply.payload, base).unwrap();
            let key = login_key(base, &plain[11..]);
            Self { stream, reader, key, seq: 7 }
        }

        fn reopen(&mut self, server: &mut Server) {
            let opening = Self::opening();
            // The recycled desktop opening omits the initial frame's tail.
            self.send(server, C2S_HANDSHAKE, &opening.encode()[..20]);
            assert!(server.take_logins().is_empty());
            let reply = recv_handshake(server, &mut self.stream, &mut self.reader);
            assert_eq!(reply.typ, S2C_HANDSHAKE);
            let base = session_key(&opening);
            let plain = decrypt_body(&reply.payload, base).unwrap();
            self.key = login_key(base, &plain[11..]);
        }

        pub(super) fn login(server: &mut Server, addr: SocketAddr) -> Self {
            let mut client = Self::handshake(server, addr);
            client.send(server, C2S_LOGIN, b"guest");
            client
        }

        fn send(&mut self, server: &mut Server, typ: u16, body: &[u8]) {
            self.stream.write_all(&encode_c2s(self.seq, typ, body, self.key).unwrap()).unwrap();
            self.seq += 1;
            server.poll(Duration::ZERO).unwrap();
        }

        pub(super) fn read_until(&mut self, last: u16) -> Vec<(u16, Vec<u8>)> {
            let mut out = Vec::new();
            loop {
                let f = recv_frame(&mut self.stream, &mut self.reader);
                let body = decrypt_body(&f.payload, self.key).unwrap();
                let done = f.typ == last;
                out.push((f.typ, body));
                if done {
                    return out;
                }
            }
        }

        fn nothing_pending(&mut self) -> bool {
            if self.reader.next().unwrap().is_some() {
                return false;
            }
            self.stream.set_read_timeout(Some(Duration::from_millis(150))).unwrap();
            let mut buf = [0u8; 64];
            let quiet = self.stream.read(&mut buf).is_err();
            self.stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            quiet
        }
    }

    #[test]
    fn connections_can_arrive_and_leave_during_reboot() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..Default::default() };
        let mut server = Server::bind(config.clone()).unwrap();
        let addr = server.local_addr().unwrap();
        let mut quitting = MockClient::login(&mut server, addr);
        let first = server.take_logins().pop().unwrap().connection;
        assert!(server.bind_vm_client(first, 11));
        let leaving = MockClient::login(&mut server, addr);
        let second = server.take_logins().pop().unwrap().connection;
        assert!(server.bind_vm_client(second, 12));

        let links = server.recycle_links();
        quitting.read_until(WORLD_REBOOT);
        drop(leaving);
        let incoming = TcpStream::connect(addr).unwrap();
        let mut server = Server::bind_round(config, Some(links), None).unwrap();
        quitting.send(&mut server, C2S_QUIT, &[]);
        assert_eq!(quitting.read_until(S2C_QUIT).last().unwrap().1, [0, 0]);
        let mut arriving = MockClient::open_stream(&mut server, incoming);
        arriving.send(&mut server, C2S_LOGIN, b"guest");
        let logins = server.take_logins();
        assert_eq!(logins.len(), 1);
        assert!(logins[0].connection > second);
        assert!(server.clients.iter().all(|c| c.conn_id != second));
        assert!(server.take_closed_clients().is_empty());
    }

    #[derive(Clone, Copy)]
    enum ReturnPath { Quit, Duplicate, Reboot }

    fn assert_returned_map(path: ReturnPath) {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..Default::default() };
        let mut server = Server::bind(config.clone()).unwrap();
        let scene = || {
            let mut map = crate::net::wire::capture_world_for_tests();
            map.appearances.insert(3, world::APP_OBSTACLE.to_vec().into());
            map
        };
        server.set_world(scene());
        let addr = server.local_addr().unwrap();
        server.set_tick(1);
        let mut peer = MockClient::login(&mut server, addr);
        let old = server.take_logins().pop().unwrap().connection;
        let target = ViewTarget { mob: 900, eye: 900, pos: Some((8, 5, 0)), dir: 2,
            view: (3, 3), eye_perspective: false, mob_mapped: true };
        assert!(server.bind_vm_client(old, 11));
        assert!(server.bind_target(old, target, None));
        server.poll(Duration::ZERO).unwrap();
        let first = peer.read_until(S2C_STAT_PANEL);
        match path {
            ReturnPath::Quit => {
                peer.send(&mut server, C2S_QUIT, &[]);
                assert_eq!(peer.read_until(S2C_QUIT).last().unwrap().1, [0, 0]);
                peer = MockClient::login(&mut server, addr);
            }
            ReturnPath::Duplicate => {
                server.set_tick(10);
                let new = MockClient::login(&mut server, addr);
                let conn = server.clients.last().unwrap().conn_id;
                assert_eq!(server.resolve_duplicate_key(conn).ended_clients, [11]);
                peer = new;
            }
            ReturnPath::Reboot => {
                let links = server.recycle_links();
                peer.read_until(WORLD_REBOOT);
                server = Server::bind_round(config, Some(links), None).unwrap();
                server.set_world(scene());
                peer.reopen(&mut server);
                peer.send(&mut server, C2S_LOGIN, b"guest");
            }
        }
        let login = server.take_logins().pop().unwrap();
        assert_eq!((login.version, login.build), (516, MockClient::opening().build()));
        let conn = login.connection;
        assert!(server.bind_vm_client(conn, 12));
        assert!(server.clients[0].pending_world && !server.clients[0].sent_refresh);
        // The constructor yielded before binding. Its first valid target now
        // arrives through the ordinary map tick, without a move or a timeout.
        crate::runtime::with_test_vm(|vm| {
            server.begin_map_tick(vm);
            server.resync_view(vm, conn, target);
            server.finish_map_tick(vm);
        });
        server.poll(Duration::ZERO).unwrap();
        assert!(server.clients[0].sent_refresh, "late mob binding must release the first grid");
        let second = peer.read_until(S2C_STAT_PANEL);
        for kind in [S2C_APPEARANCE, S2C_SELFREF, S2C_MAPGRID, S2C_TURFGRID, S2C_INVIEW, S2C_WORLDSTATE] {
            let bodies = |frames: &[(u16, Vec<u8>)]| frames.iter().filter(|f| f.0 == kind)
                .map(|f| f.1.clone()).collect::<Vec<_>>();
            assert!(!bodies(&first).is_empty(), "first login must publish {kind:#06x}");
            assert_eq!(bodies(&first), bodies(&second), "cold publication of {kind:#06x}");
        }
    }

    #[test]
    fn quit_return_publishes_the_stationary_mobs_map() { assert_returned_map(ReturnPath::Quit); }

    #[test]
    fn duplicate_login_publishes_the_stationary_mobs_map() { assert_returned_map(ReturnPath::Duplicate); }

    #[test]
    fn recycled_link_publishes_the_new_worlds_map() { assert_returned_map(ReturnPath::Reboot); }

    #[test]
    fn two_clients_get_their_own_self_records_and_see_each_other() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let mut world = crate::net::wire::capture_world_for_tests();
        // As `from_vm` registers them: the boot obj and the preview's mob slot.
        world.refs.assign(Table::Obj, 1, 0, 1);
        world.refs.reserve(Table::Mob, 0, 2);
        server.set_world(world);
        let addr = server.local_addr().unwrap();
        let mut a = MockClient::login(&mut server, addr);
        let mut b = MockClient::login(&mut server, addr);
        // Without resources the client asks for the world straight away; the
        // burst waits until the VM has placed each client's mob.
        assert!(server.clients.iter().all(|c| c.pending_world && !c.sent_refresh));
        let (conn_a, conn_b) = (server.clients[0].conn_id, server.clients[1].conn_id);
        let target = |mob: u32, x: u16| ViewTarget { mob, eye: mob, pos: Some((x, 5, 0)), dir: 2, view: (0, 0), eye_perspective: false, mob_mapped: true };
        assert!(server.bind_target(conn_a, target(900, 4), None));
        assert!(server.bind_target(conn_b, target(901, 6), None));
        server.poll(Duration::ZERO).unwrap();
        let burst_a = a.read_until(S2C_STAT_PANEL);
        let burst_b = b.read_until(S2C_STAT_PANEL);
        let self_ref = |frames: &[(u16, Vec<u8>)]| {
            frames.iter().find(|(t, _)| *t == S2C_SELFREF).and_then(|(_, b)| le32(b)).unwrap()
        };
        let (ref_a, ref_b) = (self_ref(&burst_a), self_ref(&burst_b));
        assert_ne!(ref_a, ref_b, "every client needs its own self record");
        assert_ne!(ref_a, 0, "mob ref 0 belongs to the boot preview");
        // Each client's 0x0009 binds its own ref, not ref 0.
        let bind = |frames: &[(u16, Vec<u8>)]| {
            frames.iter().find(|(t, _)| *t == S2C_REFBIND).and_then(|(_, b)| le32(b)).unwrap()
        };
        assert_eq!(bind(&burst_a), ref_a);
        assert_eq!(bind(&burst_b), ref_b);

        // A's mob walks onto the map next to B: B gets a mob-table record for
        // it (a header-less 0x0007), A gets nothing for its own mob.
        let (reference, key) = server.world.as_mut().unwrap().refs.ensure(Table::Mob, 900);
        assert_eq!(reference, ref_a);
        server.world.as_mut().unwrap().objects.insert(WireObject { pixel: [0; 4],
            object_id: 900, appid: 3, x: 5, y: 5, z: 0, dir: 2, kind: 0x08, reference, key,
        });
        server.changed_objects.push(900);
        server.flush_object_deltas();
        server.poll(Duration::ZERO).unwrap();
        let seen = b.read_until(S2C_WORLDSTATE);
        let (_, body) = seen.last().unwrap();
        assert_eq!(body[0], 1, "a mob update carries no eye prologue (flags 1, as dd.exe sends)");
        // [flags 1][new 0][pos 1][ref u32][key u16][x y z]
        assert_eq!(&body[1..3], &[0, 1]);
        assert_eq!(&body[3..7], &ref_a.to_le_bytes());
        assert_eq!(&body[7..9], &key.to_le_bytes());
        assert!(a.nothing_pending(), "a client's own mob is not sent back as another mob");
        // B may now name A's mob; A cannot name B's, which it was never sent.
        assert_eq!(server.clients[1].resolve_ref(Table::Mob, ref_a), Some(900));
        assert_eq!(server.clients[0].resolve_ref(Table::Mob, ref_b), None);

        // A's mob leaves B's cache: B gets an OffView record with the same key.
        server.world.as_mut().unwrap().objects.update(900, |o| o.x = 200);
        server.changed_objects.push(900);
        server.flush_object_deltas();
        server.poll(Duration::ZERO).unwrap();
        let gone = b.read_until(S2C_WORLDSTATE);
        let (_, body) = gone.last().unwrap();
        assert_eq!(&body[3..7], &ref_a.to_le_bytes());
        assert_eq!(&body[7..9], &key.to_le_bytes());
        assert_eq!(&body[9..13], &[0xff; 4]);
        assert_eq!(server.clients[1].resolve_ref(Table::Mob, ref_a), None);
    }

    #[test]
    fn walking_recentres_the_map_cache_and_carries_vision_changes() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let mut world = crate::net::wire::capture_world_for_tests();
        world.width = 60;
        world.height = 60;
        world.turf_ids = vec![vec![1; 3600]].into();
        world.turf_appids = vec![vec![2; 3600]].into();
        world.turf_area_index = vec![vec![0; 3600]].into();
        world.refs.assign(Table::Obj, 1, 0, 1);
        world.refs.reserve(Table::Mob, 0, 2);
        server.set_world(world);
        let addr = server.local_addr().unwrap();
        let mut a = MockClient::login(&mut server, addr);
        let conn = server.clients[0].conn_id;
        let target = ViewTarget { mob: 900, eye: 900, pos: Some((20, 20, 0)), dir: 2, view: (0, 0), eye_perspective: false, mob_mapped: true };
        assert!(server.bind_target(conn, target, None));
        server.poll(Duration::ZERO).unwrap();
        a.read_until(S2C_STAT_PANEL);
        let types = |frames: &[(u16, Vec<u8>)]| frames.iter().map(|(t, _)| *t).collect::<Vec<_>>();
        // Four tiles east is inside DD's slack: no turf message.
        for x in 21..=24 {
            assert!(server.apply_moved_to(conn, 900, (x, 20, 0), 4));
            server.poll(Duration::ZERO).unwrap();
            let frames = a.read_until(S2C_WORLDSTATE);
            assert!(!types(&frames).contains(&S2C_MAPGRID_DELTA), "step to {x}");
        }
        // The fifth recentres it: an incremental 0x0014 and its 0x0020, ahead
        // of the world state. The mob's see_invisible changed meanwhile, so
        // the movement frame carries it in the vision sub-block.
        server.clients[0].view.as_mut().unwrap().eye_state.see_invisible = 25;
        assert!(server.apply_moved_to(conn, 900, (25, 20, 0), 4));
        server.poll(Duration::ZERO).unwrap();
        let frames = a.read_until(S2C_WORLDSTATE);
        let t = types(&frames);
        let at = |typ| t.iter().position(|&x| x == typ).unwrap();
        assert!(at(S2C_MAPGRID_DELTA) < at(S2C_TURFGRID) && at(S2C_TURFGRID) < at(S2C_WORLDSTATE));
        let (_, state) = frames.last().unwrap();
        // 0x03 x axis, 0x08 the view origin moved, 0x80 the vision sub-block;
        // the origin also went out in a 0x0008 header just before.
        assert_eq!(state[0], 0x8b);
        let (typ, origin) = &frames[frames.len() - 2];
        assert_eq!((*typ, origin[0]), (S2C_INVIEW, 0x03));
        assert!(state.windows(2).any(|w| w == [0x02, 25]));
        let (_, map) = &frames[at(S2C_MAPGRID_DELTA)];
        let world = server.world.as_ref().unwrap();
        let (ox, oy, _, _) = world.cache_rect(25, 20, world.viewport());
        assert_eq!(&map[..6], &[ox as u8, 0, oy as u8, 0, 0, 0]);
        assert_eq!(server.clients[0].cache_centre, Some((25, 20, 0)));
        // The next step is back inside the slack around the new centre.
        assert!(server.apply_moved_to(conn, 900, (26, 20, 0), 4));
        server.poll(Duration::ZERO).unwrap();
        assert!(!types(&a.read_until(S2C_WORLDSTATE)).contains(&S2C_MAPGRID_DELTA));
    }

    /// The 0x08/0x10 origin words of a `0x0007` carrying the eye block.
    fn worldstate_origin(body: &[u8]) -> (Option<u16>, Option<u16>) {
        let flags = body[0];
        let mut at = 1 + if flags & 0x02 != 0 { 4 } else { 0 } + if flags & 0x04 != 0 { 4 } else { 0 } + 22;
        let mut word = |bit: u8| {
            (flags & bit != 0).then(|| {
                let v = u16::from_le_bytes([body[at], body[at + 1]]);
                at += 2;
                v
            })
        };
        let x = word(0x08);
        (x, word(0x10))
    }

    #[test]
    fn teleports_send_and_record_the_clamped_view_origin() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let mut world = crate::net::wire::capture_world_for_tests();
        world.width = 60;
        world.height = 60;
        world.turf_ids = vec![vec![1; 3600]].into();
        world.turf_appids = vec![vec![2; 3600]].into();
        world.turf_area_index = vec![vec![0; 3600]].into();
        world.refs.assign(Table::Obj, 1, 0, 1);
        world.refs.reserve(Table::Mob, 0, 2);
        server.set_world(world);
        let addr = server.local_addr().unwrap();
        let mut a = MockClient::login(&mut server, addr);
        let conn = server.clients[0].conn_id;
        let target = ViewTarget { mob: 900, eye: 900, pos: Some((20, 20, 0)), dir: 2, view: (0, 0), eye_perspective: false, mob_mapped: true };
        assert!(server.bind_target(conn, target, None));
        server.poll(Duration::ZERO).unwrap();
        a.read_until(S2C_STAT_PANEL);
        let clamped = |server: &Server, x, y| {
            let world = server.world.as_ref().unwrap();
            world.view_origin_clamped(x, y, server.clients[0].viewport_in(world)).unwrap()
        };
        let last_two = |frames: &[(u16, Vec<u8>)]| {
            let n = frames.len();
            assert_eq!(frames[n - 1].0, S2C_WORLDSTATE);
            (frames[n - 2].clone(), frames[n - 1].1.clone())
        };

        // A y-only teleport: the y axis and the y origin, in both frames.
        server.teleport_own_mob(900, (20, 40, 0), true);
        server.poll(Duration::ZERO).unwrap();
        let ((typ, header), state) = last_two(&a.read_until(S2C_WORLDSTATE));
        let (_, oy) = clamped(&server, 20, 40);
        assert_eq!((typ, header[0]), (S2C_INVIEW, 0x05));
        assert_eq!(&header[1..3], &oy.to_le_bytes());
        assert_eq!(state[0] & 0x1e, 0x14, "y axis and y origin only");
        assert_eq!(worldstate_origin(&state), (None, Some(oy)));
        assert_eq!(server.clients[0].view_origin_sent, clamped(&server, 20, 40));

        // East steps then move only the x origin: y is already current.
        assert!(server.apply_moved_to(conn, 900, (21, 40, 0), 4));
        server.poll(Duration::ZERO).unwrap();
        let ((typ, header), state) = last_two(&a.read_until(S2C_WORLDSTATE));
        let (ox, _) = clamped(&server, 21, 40);
        assert_eq!((typ, header[0]), (S2C_INVIEW, 0x03));
        assert_eq!(state[0] & 0x1e, 0x0a);
        assert_eq!(worldstate_origin(&state), (Some(ox), None));

        // Near the right edge the origin both frames carry is the clamped one.
        server.teleport_own_mob(900, (58, 40, 0), true);
        server.poll(Duration::ZERO).unwrap();
        let ((typ, header), state) = last_two(&a.read_until(S2C_WORLDSTATE));
        let (ox, _) = clamped(&server, 58, 40);
        assert!(ox < 58 - 7, "clamped to the world edge");
        assert_eq!((typ, header[0]), (S2C_INVIEW, 0x03));
        assert_eq!(&header[1..3], &ox.to_le_bytes());
        assert_eq!(worldstate_origin(&state), (Some(ox), None));
        assert_eq!(server.clients[0].view_origin_sent, clamped(&server, 58, 40));

        // A west step that keeps the clamped origin sends no origin at all.
        assert!(server.apply_moved_to(conn, 900, (57, 40, 0), 8));
        server.poll(Duration::ZERO).unwrap();
        let frames = a.read_until(S2C_WORLDSTATE);
        assert!(!frames.iter().any(|(t, _)| *t == S2C_INVIEW));
        assert_eq!(frames.last().unwrap().1[0] & 0x18, 0);
    }

    #[test]
    fn popup_menu_assignment_preserves_other_config_and_only_updates_its_link() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let addr = server.local_addr().unwrap();
        let mut a = MockClient::login(&mut server, addr);
        let initial = a.read_until(S2C_CLIENT_READY);
        let original = &initial.iter().find(|(typ, _)| *typ == S2C_CONFIG).unwrap().1;
        let mut b = MockClient::login(&mut server, addr);
        b.read_until(S2C_CLIENT_READY);
        let conn = server.clients[0].conn_id;
        assert!(server.bind_vm_client(conn, 19));
        server.set_popup_menus(19, false);
        server.set_popup_menus(19, false);
        server.sync_perspective(0, true);
        server.set_popup_menus(19, true);
        let other = server.clients[1].conn_id;
        assert!(server.send_to_connection(other, S2C_SYNC_MARKER, &42u32.to_le_bytes()));
        server.poll(Duration::ZERO).unwrap();
        let mut expected = original.clone();
        set_config_flag(&mut expected, NO_POPUP_MENUS, true);
        assert_eq!(a.read_until(S2C_CONFIG).last().unwrap().1, expected);
        set_eye_perspective(&mut expected, true);
        assert_eq!(a.read_until(S2C_CONFIG).last().unwrap().1, expected);
        set_config_flag(&mut expected, NO_POPUP_MENUS, false);
        assert_eq!(a.read_until(S2C_CONFIG).last().unwrap().1, expected);
        assert!(a.nothing_pending());
        assert!(!b.read_until(S2C_SYNC_MARKER).iter().any(|(typ, _)| *typ == S2C_CONFIG));
    }

    #[test]
    fn both_skin_frames_carry_the_current_control_word() {
        for (skin, change) in [("", None), ("fixture skin", Some(0x103u16))] {
            let config = ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                control_freak: 0x202,
                skin: skin.into(),
                resources: vec![ResourceFile::new("fixture.txt", vec![1])],
                ..ServerConfig::default()
            };
            let mut server = Server::bind(config).unwrap();
            let addr = server.local_addr().unwrap();
            let mut client = MockClient::login(&mut server, addr);
            let initial = client.read_until(S2C_CLIENT_READY);
            assert!(initial.contains(&(S2C_SKIN_RES, skin_resource(u32::MAX, "", 0x202))));
            if let Some(value) = change {
                let conn = server.clients[0].conn_id;
                assert!(server.bind_vm_client(conn, 19));
                server.set_control_freak(19, value);
            }
            client.send(&mut server, C2S_PRODUCED, &[]);
            let world = client.read_until(S2C_SKIN_TEXT);
            if let Some(value) = change {
                assert!(world.contains(&(S2C_CONTROL_FREAK, value.to_le_bytes().to_vec())));
            }
            assert_eq!(world.last().unwrap().1, skin_text(skin, "", change.unwrap_or(0x202)));
        }
    }

    #[test]
    fn verb_panel_changes_keep_the_other_client_and_other_config_fields_intact() {
        let mut config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        config.world_flags |= NO_VERB_PANEL;
        let mut server = Server::bind(config).unwrap();
        let addr = server.local_addr().unwrap();
        let mut a = MockClient::login(&mut server, addr);
        let initial = a.read_until(S2C_CLIENT_READY);
        let mut expected = initial.iter().find(|(typ, _)| *typ == S2C_CONFIG).unwrap().1.clone();
        assert_eq!(expected[5], 0);
        let mut b = MockClient::login(&mut server, addr);
        b.read_until(S2C_CLIENT_READY);
        let conn = server.clients[0].conn_id;
        assert!(server.bind_vm_client(conn, 19));
        server.set_popup_menus(19, false);
        server.set_verb_panel(19, true);
        server.set_verb_panel(19, true);
        server.sync_perspective(0, true);
        server.set_verb_panel(19, false);
        let other = server.clients[1].conn_id;
        assert!(server.send_to_connection(other, S2C_SYNC_MARKER, &42u32.to_le_bytes()));
        server.poll(Duration::ZERO).unwrap();
        set_config_flag(&mut expected, NO_POPUP_MENUS, true);
        assert_eq!(a.read_until(S2C_CONFIG).last().unwrap().1, expected);
        set_config_flag(&mut expected, NO_VERB_PANEL, false);
        expected[5] = 1;
        assert_eq!(a.read_until(S2C_CONFIG).last().unwrap().1, expected);
        set_eye_perspective(&mut expected, true);
        assert_eq!(a.read_until(S2C_CONFIG).last().unwrap().1, expected);
        set_config_flag(&mut expected, NO_VERB_PANEL, true);
        expected[5] = 0;
        assert_eq!(a.read_until(S2C_CONFIG).last().unwrap().1, expected);
        assert!(a.nothing_pending());
        assert!(!b.read_until(S2C_SYNC_MARKER).iter().any(|(typ, _)| *typ == S2C_CONFIG));
    }

    #[test]
    fn perspective_config_tracks_vm_changes() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let addr = server.local_addr().unwrap();
        let mut a = MockClient::login(&mut server, addr);
        let login = a.read_until(S2C_CLIENT_READY);
        let cfg = login.iter().find(|(t, _)| *t == S2C_CONFIG).unwrap().1.clone();
        let flags = |b: &[u8]| u32::from_le_bytes(b[12..16].try_into().unwrap());
        assert_eq!(flags(&cfg) & 0x0800_0000, 0);
        assert!(!server.clients[0].perspective_sent);

        server.sync_perspective(0, true);
        server.poll(Duration::ZERO).unwrap();
        let frames = a.read_until(S2C_CONFIG);
        let eye_cfg = &frames.last().unwrap().1;
        assert_eq!(flags(eye_cfg), flags(&cfg) | 0x0800_0000);
        assert_eq!(eye_cfg[20], cfg[20], "the link-local byte survives the patch");
        assert!(server.clients[0].perspective_sent);

        server.sync_perspective(0, false);
        server.poll(Duration::ZERO).unwrap();
        let frames = a.read_until(S2C_CONFIG);
        let mob_cfg = &frames.last().unwrap().1;
        assert_eq!(flags(mob_cfg), flags(&cfg));
        assert!(!server.clients[0].perspective_sent);

        server.sync_perspective(0, false);
        server.poll(Duration::ZERO).unwrap();
        assert!(a.nothing_pending());
    }

    #[test]
    fn south_facing_east_step_sends_the_x_axis() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        server.set_world(crate::net::wire::capture_world_for_tests());
        let addr = server.local_addr().unwrap();
        let mut a = MockClient::login(&mut server, addr);
        let conn = server.clients[0].conn_id;
        let target = ViewTarget {
            mob: 900, eye: 900, pos: Some((5, 5, 0)), dir: 2,
            view: (0, 0), eye_perspective: false, mob_mapped: true,
        };
        assert!(server.bind_target(conn, target, None));
        server.poll(Duration::ZERO).unwrap();
        a.read_until(S2C_STAT_PANEL);

        assert!(server.apply_moved_to(conn, 900, (6, 5, 0), 2));
        server.poll(Duration::ZERO).unwrap();
        let frames = a.read_until(S2C_WORLDSTATE);
        let state = &frames.last().unwrap().1;
        assert_eq!(state[0] & 0x06, 0x02, "x movement uses x even while facing south");
        assert_eq!(state[0] & 0x01, 0x01);
    }

    fn anim_input(object: u32, steps: &[(u64, &[u8], &[u8])]) -> super::super::animate::AnimInput {
        let calls: Vec<_> = steps.iter().map(|&(uid, from, to)| (uid, uid, false, from, to)).collect();
        anim_input_calls(object, &calls)
    }

    fn anim_input_calls(object: u32, steps: &[(u64, u64, bool, &[u8], &[u8])])
        -> super::super::animate::AnimInput
    {
        use super::super::animate::{AnimInput, AnimStepInput};
        let body = |tail: &[u8]| {
            let mut b = vec![0u8; 4];
            b.extend_from_slice(tail);
            b
        };
        AnimInput {
            object,
            steps: steps.iter().map(|&(uid, call_id, continued, from, to)| AnimStepInput {
                uid,
                call_id,
                continued,
                from: Some(body(from)),
                to: Some(body(to)),
                step: WireAnimStep {
                    from: 0xffff, to: 0xffff, time: 5.0, loops: 1, easing: 0, flags: 0,
                    start: 10.0, seq: uid as u16, tag: 0, command: None, slice: 0.0,
                },
                // These synthetic steps are already over, so their looks may
                // be recycled as the animation tests expect.
                retain_until: 0.0,
            }).collect(),
            send: true,
            immediate: false,
        }
    }

    fn image_anim_input_calls(object: u32, steps: &[(u64, u64, bool, &[u8], &[u8])])
        -> super::super::animate::AnimInput
    {
        let mut input = anim_input_calls(object, steps);
        input.immediate = true;
        input
    }

    #[test]
    fn private_image_animation_fanout_shares_looks_and_never_pins_the_scene() {
        use super::super::images::{Out, WireImage};
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default()
        }).unwrap();
        server.set_world(crate::net::wire::capture_world_for_tests());
        let mut inputs = Vec::new();
        let mut updates = HashMap::new();
        // Every image belongs to just one link, but an animation dispatch
        // still checks authoritative map, HUD and image ownership on each.
        for id in 1..=8u32 {
            let (mut c, _peer) = loopback_client();
            c.conn_id = id.into();
            c.sent_refresh = true;
            c.phase = Phase::Active;
            c.key = Some(7);
            c.begin_map();
            server.clients.push(c);
            for n in 0..32 {
                let object = id * 1000 + n;
                let call = u64::from(object);
                let image = WireImage {object, image_id:n+1, appid:0xffff, loc_kind:0, loc_id:0, vis:vec![]};
                server.images.held.entry(id.into()).or_default().add(image.clone());
                server.pending_image_frames.push(PendingImageFrame {
                    added_at: None,
                    conn:id.into(), order:call, frame:Out::Modify(image.clone()), children:vec![], retracted:None
                });
                updates.insert(call, vec![(id.into(),image)]);
                inputs.push(image_anim_input_calls(object,&[(call,call,false,b"A",b"B")]));
            }
        }
        let before = server.world.as_ref().unwrap().turf_appids.holders();
        server.send_animation_frames_with(inputs, 10.0, 10.0, &updates);
        // Previously 8*256 broadcasts + two modify frames per call + the
        // per-link replay each held a separate full WireWorld descriptor.
        assert_eq!(server.world.as_ref().unwrap().turf_appids.holders(), before);
    }

    fn appearances(frames: &[(u16, Vec<u8>)]) -> Vec<(u32, Vec<u8>)> {
        frames.iter()
            .filter(|(t, _)| *t == S2C_APPEARANCE)
            .map(|(_, b)| (le32(b).unwrap(), b[4..].to_vec()))
            .collect()
    }

    /// A record naming overlay/underlay members: id `id`, `icon_state` `state`.
    fn layered_body(id: u32, state: &str, overlays: Vec<u32>, underlays: Vec<u32>) -> Vec<u8> {
        let mut record = super::super::appearance::AppearanceRecord::template(world::APP_OBSTACLE).unwrap();
        record.id = id;
        record.icon_state = state.to_string();
        record.overlays = overlays;
        record.underlays = underlays;
        record.encode([32, 32])
    }

    #[test]
    fn unique_overlays_recycle_after_the_last_nested_parent_and_publication() {
        use crate::net::wire::OverlaySink;
        let mut world = crate::net::wire::capture_world_for_tests();
        let mut high = 0;
        for generation in 1..=512 {
            let mut sink = LiveOverlays::new(&mut world);
            let leaf = sink.intern(2 * generation, layered_body(0, &generation.to_string(), vec![], vec![]), 1., true);
            let member = sink.intern(2 * generation + 1, layered_body(0, "nested", vec![leaf,leaf], vec![leaf]), 1., true);
            let (left,_,_) = world.intern_appearance(layered_body(0,"left",vec![member],vec![]));
            let (right,_,_) = world.intern_appearance(layered_body(0,"right",vec![],vec![member]));
            world.finish_overlay_publication();
            world.release_appearance(left);
            world.finish_overlay_publication();
            assert!(world.appearance_body(leaf).is_some());
            assert!(world.appearance_body(member).is_some());
            world.release_appearance(right);
            assert!(world.appearance_body(member).is_some(), "earlier frames still need its binding");
            world.finish_overlay_publication();
            assert!(world.layered_appids.is_empty());
            assert!(world.appearance_body(member).is_none() && world.appearance_body(leaf).is_none());
            if generation == 1 { high = world.next_appid(); }
            assert_eq!(world.next_appid(), high);
        }
    }

    #[test]
    fn delayed_ordinal_replaces_a_nested_member_without_rebinding_the_old_endpoint() {
        use crate::net::wire::OverlaySink;
        let mut world = crate::net::wire::capture_world_for_tests();
        let mut sink = LiveOverlays::new(&mut world);
        let stale = sink.intern(40, layered_body(0, "missing", vec![], vec![]), 1., false);
        let initial = sink.provisional_reuses();
        assert_eq!(sink.known(40), Some((stale, 1.)));
        let complete = sink.provisional_reuses() == initial;
        assert!(!complete);
        let old = sink.intern(41, layered_body(0, "outer", vec![stale], vec![]), 1., complete);
        let (endpoint,_,_) = world.intern_appearance(layered_body(0,"fade",vec![old],vec![]));
        world.finish_overlay_publication();
        assert_eq!(world.layered_missed.get(&41), Some(&old));
        let mut sink = LiveOverlays::new(&mut world);
        let resolved = sink.intern(40, layered_body(0, "declared", vec![], vec![]), 1., true);
        let new = sink.intern(41, layered_body(0, "outer", vec![resolved], vec![]), 1., true);
        let (current,_,_) = world.intern_appearance(layered_body(0, "current", vec![new], vec![]));
        world.finish_overlay_publication();
        assert_ne!(stale, resolved);
        assert_ne!(old, new);
        assert_eq!(referenced_appids(world.appearance_body(endpoint).unwrap()), [old]);
        assert_eq!(referenced_appids(world.appearance_body(old).unwrap()), [stale]);
        assert_eq!(world.appearance_body(stale).unwrap(), layered_body(stale, "missing", vec![],vec![]));
        world.release_appearance(endpoint);
        world.finish_overlay_publication();
        assert!(world.appearance_body(stale).is_none());
        assert_eq!(world.layered_appids.get(&40), Some(&(resolved, 1.)));
        assert_eq!(world.layered_appids.get(&41), Some(&(new, 1.)));
        world.release_appearance(current);
        world.finish_overlay_publication();
        assert!(world.layered_appids.is_empty() && world.missed_overlay_ids().is_empty());
    }

    #[test]
    fn hud_members_survive_an_unchanged_delta_and_other_links_until_disconnect() {
        use crate::net::wire::{OverlaySink, WireHudPlacement};
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(), ..Default::default()
        }).unwrap();
        server.set_world(crate::net::wire::capture_world_for_tests());
        let mut peers = Vec::new();
        for conn in [1,2] {
            let (mut c, peer) = loopback_client();
            c.stream.set_nonblocking(true).unwrap();
            c.conn_id = conn;
            c.vm_client = Some(conn as u32 + 100);
            peers.push(peer);
            server.clients.push(c);
        }
        let world = server.world.as_mut().unwrap();
        let leaf = LiveOverlays::new(world).intern(50, layered_body(0,"badge",vec![],vec![]), 0., true);
        let hud_id = world.alloc_appid();
        let placement = WireHudPlacement {object_id:700, ref_id:1, key:1, ver:1, appid:hud_id, kind:2, icon:0xffff};
        let full = WireHud {
            appearances:vec![(hud_id, layered_body(hud_id,"screen",vec![leaf],vec![]))],
            placements:vec![placement.clone()],
        };
        assert!(server.set_client_hud(1, full.clone()));
        assert!(server.set_client_hud(2, full));
        server.finish_overlay_publication();
        assert!(server.update_client_hud(2, WireHud { appearances:vec![], placements:vec![placement] }));
        assert!(server.update_client_hud(1, WireHud::default()));
        server.finish_overlay_publication();
        assert!(server.world.as_ref().unwrap().appearance_body(leaf).is_some());
        assert!(server.disconnect_vm_client(102));
        server.finish_overlay_publication();
        assert!(server.world.as_ref().unwrap().appearance_body(leaf).is_none());
    }

    #[test]
    fn queued_nested_member_versions_reach_the_wire_before_reuse() {
        use crate::net::wire::OverlaySink;
        fn run(serial: bool) -> Vec<u8> {
            let mut out = Vec::new();
            crate::runtime::with_test_vm(|vm| {
                vm.engine.jobs = crate::engine::jobs::JobSystem::new(2);
                let mut server = Server::bind(ServerConfig {
                    listen:"127.0.0.1:0".parse().unwrap(), ..Default::default()
                }).unwrap();
                server.capture_serial = serial;
                server.set_world(crate::net::wire::capture_world_for_tests());
                let (mut c, _peer) = loopback_client();
                c.sent_refresh = true;
                c.key = Some(321);
                c.phase = Phase::Active;
                c.cache = Some((0,0,0,8,8));
                server.clients.push(c);
                for pass in 0..3 {
                    server.begin_map_tick(vm);
                    let world = server.world.as_mut().unwrap();
                    let mut sink = LiveOverlays::new(world);
                    let child = sink.intern(60 + pass, layered_body(0,&pass.to_string(),vec![],vec![]),1.,true);
                    let fresh = std::mem::take(&mut sink.recycled);
                    let (parent,_,reused) = world.intern_appearance(layered_body(0,"cell",vec![child],vec![]));
                    for id in fresh { server.invalidate_appid(id); }
                    if reused { server.invalidate_appid(parent); }
                    let world = server.world.as_mut().unwrap();
                    server.map_journal.cell(&mut server.clients,&world.appearances,(0,0,0),0,parent,0,None);
                    world.release_appearance(parent);
                    if !serial {
                        let busy = vm.world.globals.borrow();
                        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| server.finish_map_tick(vm))).is_err());
                        drop(busy);
                        server.finish_overlay_publication();
                        assert!(server.world.as_ref().unwrap().appearance_body(child).is_some());
                    }
                    server.finish_map_tick(vm);
                    server.finish_overlay_publication();
                    assert!(server.world.as_ref().unwrap().appearance_body(child).is_none());
                    let queue = server.clients[0].out.to_vec();
                    let mut frames = FrameReader::new();
                    frames.feed(&queue[out.len()..]);
                    let mut ids = Vec::new();
                    while let Some(frame) = frames.next().unwrap() {
                        if frame.typ == S2C_APPEARANCE {
                            let plain = decrypt_body(&frame.payload,321).unwrap();
                            ids.push(le32(&plain).unwrap());
                        }
                    }
                    assert_eq!(ids, [child,parent]);
                    out = queue;
                }
            });
            out
        }
        assert_eq!(run(false), run(true));
    }

    #[test]
    fn dm_client_version_and_build_belong_to_the_peer() {
        let (mut c, _peer) = loopback_client();
        c.client_version = 515;
        c.build = 1647;
        let login = c.login_event();
        assert_eq!((login.version, login.build), (515, 1647));
    }

    #[test]
    fn cursor_rebind_declares_its_resource_appearance_and_preserves_verbs() {
        use crate::net::appearance::Pointer;
        crate::runtime::with_test_vm(|vm| {
            let mut server = Server::bind(ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..Default::default() }).unwrap();
            server.set_world(crate::net::wire::capture_world_for_tests());
            let (mut active, _active_peer) = loopback_client();
            let (mut observer, _observer_peer) = loopback_client();
            for (client, object) in [(&mut active, 12), (&mut observer, 13)] {
                client.phase = Phase::Active;
                client.sent_refresh = true;
                client.key = Some(321);
                client.vm_client = Some(object);
            }
            server.clients.extend([active, observer]);
            let resource = vm.icon_store.cache_resource("aim.dmi".into(), Vec::new());
            vm.icon_store.set_client_ordinal(resource.data, 41);
            let id = server.refresh_client_appearance(vm, 12, &[8, 10], resource).unwrap();
            let queue = server.clients[0].out.to_vec();
            let mut frames = FrameReader::new();
            frames.feed(&queue);
            let mut next = |typ| {
                let frame = frames.next().unwrap().unwrap();
                assert_eq!(frame.typ, typ);
                decrypt_body(&frame.payload, 321).unwrap()
            };
            let child = AppearanceRecord::decode(&next(S2C_APPEARANCE), false).unwrap();
            let parent = AppearanceRecord::decode(&next(S2C_APPEARANCE), false).unwrap();
            assert_eq!(child.icon, 41);
            assert_eq!(parent.pointers[0], Pointer::Appearance(child.id));
            assert_eq!(parent.verbs, [8, 10]);
            assert_eq!(parent.id, id);
            assert_eq!(next(S2C_CLIENTBIND), WireWorld::clientbind_body(id));
            assert!(frames.next().unwrap().is_none());
            assert_eq!(server.refresh_client_appearance(vm, 12, &[8, 10], resource), Some(id));
            assert_eq!(server.clients[0].out.len(), queue.len());
            let clear = server.refresh_client_appearance(vm, 12, &[8, 10], Val::null()).unwrap();
            let world = server.world.as_ref().unwrap();
            let cleared = AppearanceRecord::decode(world.appearance_body(clear).unwrap(), false).unwrap();
            assert_eq!(cleared.pointers[0], Pointer::Number(0));
            assert_eq!(cleared.verbs, [8, 10]);
            assert_ne!(id, clear);
            assert!(server.clients[1].out.to_vec().is_empty());
            assert!(server.clients[1].desktop_appid.is_none());
        });
    }

    /// `client.color` rides on the client's own appearance. Stock sent a 56
    /// byte `0x0026`, the bind and an empty `0x0007` for `"#88aaff"`.
    #[test]
    fn client_color_rebinds_the_client_appearance_and_refreshes_the_view() {
        crate::runtime::with_test_vm(|vm| {
            let mut server = Server::bind(ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..Default::default() }).unwrap();
            server.set_world(crate::net::wire::capture_world_for_tests());
            let client = vm.heap().alloc(crate::runtime::BUILTIN_CLIENT_CLASS, &[]);
            // Name the var before the first appearance is built.
            vm.set_field_by_name(Val::object(client), "color", Val::null());
            let (mut link, _peer) = loopback_client();
            link.phase = Phase::Active;
            link.key = Some(321);
            link.sent_refresh = true;
            link.vm_client = Some(client);
            server.clients.push(link);
            let plain = server.refresh_client_appearance(vm, client, &[], Val::null()).unwrap();
            let before = plain_frames(&server.clients[0]).len();
            // No colour yet: the appearance comes out the same and nothing is sent.
            server.refresh_client_color(vm, client, &[], Val::null());
            assert_eq!(plain_frames(&server.clients[0]).len(), before);
            // client.color = "#88aaff"
            let color = Val { tag: 0x06, data: vm.alloc_name("#88aaff") };
            vm.set_field_by_name(Val::object(client), "color", color);
            server.refresh_client_color(vm, client, &[], Val::null());
            server.flush_empty_worldstates();
            let frames = plain_frames(&server.clients[0]);
            let sent = &frames[before..];
            assert_eq!(
                sent.iter().map(|frame| frame.0).collect::<Vec<_>>(),
                vec![S2C_APPEARANCE, S2C_CLIENTBIND, S2C_WORLDSTATE],
            );
            let record = AppearanceRecord::decode(&sent[0].1, false).unwrap();
            assert_eq!(record.vars.color, [0x88, 0xaa, 0xff, 0xff]);
            assert_ne!(record.id, plain);
            assert_eq!(sent[0].1.len(), 56);
            assert_eq!(sent[1].1, WireWorld::clientbind_body(record.id));
            assert_eq!(sent[2].1, EMPTY_TABLE_BODY.to_vec());
            // The same colour again: nothing more.
            server.refresh_client_color(vm, client, &[], Val::null());
            server.flush_empty_worldstates();
            assert_eq!(plain_frames(&server.clients[0]).len(), frames.len());
        });
    }

    #[test]
    fn client_animation_sends_historical_offsets_only_to_its_own_connection() {
        use super::super::animate::S2C_ANIMATE;
        crate::runtime::with_test_vm(|vm| {
            let mut server = Server::bind(ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(), ..Default::default()
            }).unwrap();
            server.set_world(crate::net::wire::capture_world_for_tests());
            let client = Val::object(vm.heap().alloc(crate::runtime::BUILTIN_CLIENT_CLASS, &[]));
            server.test_add_active_link(Some(client.data));
            server.test_add_active_link(Some(client.data + 1));
            for c in &mut server.clients { c.sent_refresh = true; }
            let mut frame = vm.standalone_frame(Val::null(), 0);
            for (target, x) in [(vec![client], 7.), (vec![], -2.)] {
                let args = vm.lists().create(target, false);
                for (name, value) in [("pixel_x", x), ("pixel_y", -x), ("time", 3.)] {
                    vm.lists().set(args, Val { tag: 6, data: vm.alloc_name(name) }, Val::num(value));
                }
                vm.animate_op(&mut frame, Val { tag: 0x28, data: args }, 0).unwrap();
            }
            server.send_animations(vm, vm.take_animations(), &HashMap::new());
            let sent = plain_frames(&server.clients[0]);
            let looks: Vec<_> = sent.iter().filter(|(typ, _)| *typ == S2C_APPEARANCE)
                .map(|(_, body)| AppearanceRecord::decode(body, false).unwrap()).collect();
            assert_eq!(looks.iter().map(|a| a.vars.pixel).collect::<Vec<_>>(),
                [[0; 4], [7, -7, 0, 0], [-2, 2, 0, 0]]);
            assert!(looks.iter().all(|a| a.name == b"client"));
            let animations: Vec<_> = sent.iter().filter(|(typ, _)| *typ == S2C_ANIMATE).collect();
            assert_eq!(animations.len(), 1);
            let body = &animations[0].1;
            assert_eq!(&body[..7], &[5, 0, 0, 0, 0, 0, 0]);
            assert_eq!(&body[11..14], &[1, 2, 0]);
            assert!(plain_frames(&server.clients[1]).is_empty());
        });
    }

    #[test]
    fn turf_and_area_animations_follow_each_connections_cell_cache_and_area_bindings() {
        use super::super::animate::S2C_ANIMATE;
        crate::runtime::with_test_vm(|vm| {
            let turf = vm.heap().alloc(5, &[]);
            let area = vm.heap().alloc(6, &[]);
            vm.world.grid.borrow_mut().positions.insert(turf, (6, 5, 1));
            let mut w = crate::net::wire::capture_world_for_tests();
            w.resize_grid(9, 9, 2);
            w.area_index.insert(area, 11);
            let mut server = Server::bind(ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(), ..Default::default()
            }).unwrap();
            server.set_world(w);
            for z in 0..2 {
                server.test_add_active_link(None);
                let link = server.clients.last_mut().unwrap();
                link.sent_refresh = true;
                link.cache = Some((0, 0, z, 9, 9));
                if z == 0 { link.areas_bound.insert(11); }
            }
            let mut frame = vm.standalone_frame(Val::null(), 0);
            for object in [turf, area] {
                let args = vm.lists().create(vec![Val::object(object)], false);
                for (name, value) in [("alpha", 127.), ("time", 60.)] {
                    vm.lists().set(args, Val { tag: 6, data: vm.alloc_name(name) }, Val::num(value));
                }
                vm.animate_op(&mut frame, Val { tag: 0x28, data: args }, 0).unwrap();
            }
            let frames = |c: &Client| plain_frames(c).into_iter().filter(|(typ, _)| *typ == S2C_ANIMATE)
                .map(|(_, body)| (body[0], le32(&body[1..]).unwrap(), u16::from_le_bytes([body[5], body[6]]), body[11], body[12]))
                .collect::<Vec<_>>();
            let expected = [(4, 11, 0, 1, 1), (1, 41, 0, 1, 1)];
            server.send_animations(vm, vm.take_animations(), &HashMap::new());
            assert_eq!(frames(&server.clients[0]), expected);
            assert!(frames(&server.clients[1]).is_empty());
            server.clients[1].cache = Some((0, 0, 0, 9, 9));
            server.clients[1].areas_bound.insert(11);
            server.send_animations(vm, Vec::new(), &HashMap::new());
            server.send_animations(vm, Vec::new(), &HashMap::new());
            assert_eq!(frames(&server.clients[0]), expected);
            assert_eq!(frames(&server.clients[1]), expected);
        });
    }

    #[test]
    fn turf_replay_uses_reverse_cell_order_and_private_image_anchors_refresh_shared_cells() {
        use super::super::images::WireImage;
        use super::super::animate::S2C_ANIMATE;
        crate::runtime::with_test_vm(|vm| {
            let mut world = crate::net::wire::capture_world_for_tests();
            world.resize_grid(9, 9, 1);
            world.objects = Default::default();
            let mut server = Server::bind(ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(), ..Default::default()
            }).unwrap();
            server.set_world(world);
            let mut frame = vm.standalone_frame(Val::null(), 0);
            let mut explicit = None;
            for x in [3, 5, 2, 4] {
                let object = Val::object(vm.heap().alloc(5, &[]));
                vm.world.grid.borrow_mut().positions.insert(object.data, (x, 4, 1));
                if x == 5 { explicit = Some(object); }
                let args = vm.lists().create(vec![object], false);
                for (name, value) in [("alpha", 231.), ("time", 6.)] {
                    vm.lists().set(args, Val { tag: 6, data: vm.alloc_name(name) }, Val::num(value));
                }
                vm.animate_op(&mut frame, Val { tag: 0x28, data: args }, 0).unwrap();
            }
            server.send_animations(vm, vm.take_animations(), &HashMap::new());
            for _ in 0..2 {
                server.test_add_active_link(None);
                let link = server.clients.last_mut().unwrap();
                link.sent_refresh = true;
                link.cache = Some((0, 0, 0, 9, 9));
            }
            let history = |c: &Client| plain_frames(c).into_iter().filter(|(typ, _)| *typ == S2C_ANIMATE)
                .map(|(_, body)| (le32(&body[1..]).unwrap(), body[12])).collect::<Vec<_>>();
            server.send_animations(vm, Vec::new(), &HashMap::new());
            let initial = [(31, 1), (30, 1), (29, 1), (28, 1)];
            for c in &server.clients { assert_eq!(history(c), initial); }
            let placed = WireObject { x: 2, y: 3, z: 0, ..vis_obj(100, 1, 2) };
            server.world.as_mut().unwrap().objects.insert(placed); // Cell 29.
            let image = WireImage { object: 101, image_id: 0, loc_kind: 7, loc_id: 30, appid: 0, vis: Vec::new() };
            server.images.held.entry(server.clients[0].conn_id).or_default().add(image);
            vm.null_animate_op(&mut frame, explicit.unwrap()).unwrap();
            server.send_animations(vm, vm.take_animations(), &HashMap::new());
            vm.world.time.set(10.);
            server.send_animations(vm, vm.take_animations(), &HashMap::new());
            for link in &server.clients {
                let mut stops = history(link)[initial.len()..].to_vec();
                assert_eq!(stops.remove(0), (31, 0), "explicit stop on an empty turf");
                stops.sort_unstable();
                assert_eq!(stops, [(29, 0), (30, 0)]);
            }
        });
    }

    #[test]
    fn client_transform_only_writes_the_dm_value_but_keeps_the_displayed_matrix() {
        crate::runtime::with_test_vm(|vm| {
            let client = Val::object(vm.heap().alloc(crate::runtime::BUILTIN_CLIENT_CLASS, &[]));
            let mut frame = vm.standalone_frame(Val::null(), 0);
            let first = [1., 0., 3., 0., 1., 4.];
            let second = [2., 0., 1., 0., 2., -1.];
            for (matrix, with_color) in [(first, true), (second, false)] {
                let args = vm.lists().create(vec![client], false);
                let transform = vm.new_matrix(&frame, matrix).unwrap();
                vm.lists().set(args, Val { tag: 6, data: vm.transform_id }, transform);
                if with_color {
                    vm.lists().set(args, Val { tag: 6, data: vm.alloc_name("color") }, Val { tag: 6, data: vm.alloc_name("#55bbff") });
                }
                vm.lists().set(args, Val { tag: 6, data: vm.alloc_name("time") }, Val::num(3.));
                vm.animate_op(&mut frame, Val { tag: 0x28, data: args }, 0).unwrap();
            }
            let dm_transform = vm.field_by_name(client, "transform").unwrap();
            assert_eq!(vm.matrix_components(&frame, dm_transform), Some(second));
            assert_eq!(vm.world.animations.client_matrix(client.data), Some(first));
            let updates = vm.take_animations();
            let steps = &updates[0].steps;
            assert_eq!(**steps[0].client_matrices.as_ref().unwrap(), [None, Some(first)]);
            assert_eq!(**steps[1].client_matrices.as_ref().unwrap(), [Some(first), Some(first)]);
        });
    }

    #[test]
    fn login_hud_and_mob_animations_survive_pre_refresh_ticks_and_replay_after_burst() {
        use super::super::animate::S2C_ANIMATE;
        crate::runtime::with_test_vm(|vm| {
            let mut server = Server::bind(ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(), ..Default::default()
            }).unwrap();
            server.set_world(crate::net::wire::capture_world_for_tests());
            let client_id = vm.heap().alloc(crate::runtime::BUILTIN_CLIENT_CLASS, &[]);
            let obj_class = vm.class_paths.iter().position(|p| p == "/obj").unwrap() as u32;
            let mob_class = vm.class_paths.iter().position(|p| p == "/mob").unwrap() as u32;
            let hud_obj = vm.heap().alloc(obj_class, &[(vm.type_field, Val { tag: 0x3f, data: obj_class })]);
            let mob_obj = vm.heap().alloc(mob_class, &[(vm.type_field, Val { tag: 0x3f, data: mob_class })]);
            vm.set_field_by_name(Val::object(hud_obj), "screen_loc", Val { tag: 6, data: vm.alloc_name("1,1") });
            let screen = vm.lists().create(vec![Val::object(hud_obj)], false);
            vm.set_field_by_name(Val::object(client_id), "screen", Val { tag: 0x28, data: screen });
            let conn = server.test_add_active_link(Some(client_id));
            server.bind_self_mob(0, mob_obj);

            // Start HUD and mob animations while `!sent_refresh` and before the HUD snapshot exists.
            let mut frame = vm.standalone_frame(Val::null(), 0);
            for (target, alpha, loops) in [
                (Some(Val::object(hud_obj)), 110.0, Some(-1.0)),
                (None, 255.0, None),
                (Some(Val::object(mob_obj)), 140.0, Some(-1.0)),
            ] {
                let args = vm.lists().create(target.into_iter().collect(), false);
                vm.lists().set(args, Val { tag: 6, data: vm.alloc_name("alpha") }, Val::num(alpha));
                vm.lists().set(args, Val { tag: 6, data: vm.alloc_name("time") }, Val::num(10.0));
                if let Some(l) = loops {
                    vm.lists().set(args, Val { tag: 6, data: vm.alloc_name("loop") }, Val::num(l));
                }
                vm.animate_op(&mut frame, Val { tag: 0x28, data: args }, 0).unwrap();
            }

            let anim_frames = |c: &Client| plain_frames(c).into_iter()
                .filter(|(typ, _)| *typ == S2C_ANIMATE)
                .map(|(_, body)| (body[0], le32(&body[1..]).unwrap(), body[12]))
                .collect::<Vec<_>>();

            // Pre-refresh animation passes must not send frames or clear pending replays.
            server.send_animations(vm, vm.take_animations(), &HashMap::new());
            assert!(anim_frames(&server.clients[0]).is_empty());
            assert!(server.refresh_client_hud(vm, &[], conn, client_id));
            server.send_animations(vm, Vec::new(), &HashMap::new());
            assert!(anim_frames(&server.clients[0]).is_empty());

            let hud_ref = server.clients[0].hud_by_object[&hud_obj].ref_id;
            let mob_ref = server.clients[0].self_rec.reference;
            server.clients[0].player_ready = true;
            server.clients[0].out.clear();
            server.send_world_burst(0);
            server.clients[0].out.clear();
            server.send_animations(vm, Vec::new(), &HashMap::new());

            let got = anim_frames(&server.clients[0]);
            assert_eq!(got, vec![(3, mob_ref, 1), (2, hud_ref, 2)]);
            // Cached HUD animation endpoints retained `screen_loc` even though they were built before refresh_client_hud.
            let screen_locs: Vec<String> = plain_frames(&server.clients[0]).into_iter()
                .filter(|(typ, _)| *typ == S2C_APPEARANCE)
                .filter_map(|(_, body)| AppearanceRecord::decode(&body, false))
                .filter(|a| !a.screen_loc.is_empty())
                .map(|a| a.screen_loc)
                .collect();
            assert!(!screen_locs.is_empty() && screen_locs.iter().all(|s| s == "1,1"), "screen_locs={screen_locs:?}");

            // A subsequent pass must not duplicate the replayed frames.
            server.clients[0].out.clear();
            server.send_animations(vm, Vec::new(), &HashMap::new());
            assert!(anim_frames(&server.clients[0]).is_empty());
        });
    }

    #[test]
    fn client_pixel_offset_and_shake_animation_widen_and_shrink_0x3e_bounds() {
        crate::runtime::with_test_vm(|vm| {
            let mut world = crate::net::wire::capture_world_for_tests();
            world.resize_grid(80, 80, 1);
            world.tile_w = 32;
            world.tile_h = 32;
            let mut server = Server::bind(ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(), ..Default::default()
            }).unwrap();
            server.set_world(world);
            let client_id = vm.heap().alloc(crate::runtime::BUILTIN_CLIENT_CLASS, &[]);
            let mob_class = vm.class_paths.iter().position(|p| p == "/mob").unwrap() as u32;
            let mob_obj = vm.heap().alloc(mob_class, &[(vm.type_field, Val { tag: 0x3f, data: mob_class })]);
            let conn = server.test_add_active_link(Some(client_id));
            server.clients[0].sent_refresh = true;
            let target_with = |view: (u16, u16)| ViewTarget {
                mob: mob_obj, eye: mob_obj, pos: Some((39, 39, 0)), dir: 2,
                view, eye_perspective: false, mob_mapped: true,
            };
            let bounds_of = |c: &Client| -> Vec<Vec<u16>> {
                plain_frames(c).into_iter()
                    .filter(|(typ, _)| *typ == 0x003e)
                    .map(|(_, body)| body.chunks_exact(2)
                        .map(|b| u16::from_le_bytes([b[0], b[1]])).collect())
                    .collect()
            };
            let origins_of = |c: &Client| -> Vec<(u16, u16)> {
                plain_frames(c).into_iter()
                    .filter(|(typ, _)| *typ == S2C_MAPGRID)
                    .map(|(_, body)| (
                        u16::from_le_bytes([body[0], body[1]]),
                        u16::from_le_bytes([body[2], body[3]]),
                    ))
                    .collect()
            };

            // Initial sync establishes 15x15 with base margin [2,2,2,2].
            server.resync_view(vm, conn, target_with((15, 15)));
            server.clients[0].out.clear();

            // client.pixel_x = 1 widens right margin to 3.
            vm.set_field_by_name(Val::object(client_id), "pixel_x", Val::num(1.0));
            server.resync_view(vm, conn, target_with((15, 15)));
            assert_eq!(bounds_of(&server.clients[0]), vec![vec![80, 80, 28, 27, 20, 19, 15, 15, 2, 2, 3, 2]]);
            assert_eq!(origins_of(&server.clients[0]), vec![(26, 26)]);
            server.clients[0].out.clear();

            // Returning to pixel_x = 0 stays at margin 3 (1-tile hysteresis): no 0x003e.
            vm.set_field_by_name(Val::object(client_id), "pixel_x", Val::num(0.0));
            server.resync_view(vm, conn, target_with((15, 15)));
            assert!(bounds_of(&server.clients[0]).is_empty());
            server.clients[0].out.clear();

            // Changing client.view to 19x15 preserves the hysteretic right margin 3.
            server.resync_view(vm, conn, target_with((19, 15)));
            assert_eq!(bounds_of(&server.clients[0]), vec![vec![80, 80, 32, 27, 24, 19, 19, 15, 2, 2, 3, 2]]);
            assert_eq!(origins_of(&server.clients[0]), vec![(24, 26)]);
            server.clients[0].out.clear();

            // Client shake animation to (-64, +64) and back widens left & top to 4 and shifts cache origin west.
            vm.world.time.set(10.0);
            let mut frame = vm.standalone_frame(Val::null(), 0);
            for (target, px, py) in [(Some(Val::object(client_id)), -64.0, 64.0), (None, 0.0, 0.0)] {
                let args = vm.lists().create(target.into_iter().collect(), false);
                vm.lists().set(args, Val { tag: 6, data: vm.alloc_name("pixel_x") }, Val::num(px));
                vm.lists().set(args, Val { tag: 6, data: vm.alloc_name("pixel_y") }, Val::num(py));
                vm.lists().set(args, Val { tag: 6, data: vm.alloc_name("time") }, Val::num(2.0));
                vm.animate_op(&mut frame, Val { tag: 0x28, data: args }, 0).unwrap();
            }
            assert!(server.needs_margin_sync(vm));
            server.resync_view(vm, conn, target_with((19, 15)));
            assert_eq!(bounds_of(&server.clients[0]), vec![vec![80, 80, 34, 29, 26, 21, 19, 15, 4, 2, 3, 4]]);
            assert_eq!(origins_of(&server.clients[0]), vec![(22, 26)]);
            server.clients[0].out.clear();

            // Publishing the animation clears step field snapshots; retained pixel bounds must still hold margins.
            assert_eq!(vm.take_animations().len(), 1);
            vm.world.time.set(11.0);
            server.resync_view(vm, conn, target_with((19, 15)));
            assert!(bounds_of(&server.clients[0]).is_empty());

            // Still inside the 3.5-tick grace window (end = 14.0): margin holds.
            vm.world.time.set(15.0);
            server.resync_view(vm, conn, target_with((19, 15)));
            assert!(bounds_of(&server.clients[0]).is_empty());

            // At end + 3.5 = 17.5: left & top shrink 4 -> 2 while right stays 3 via hysteresis.
            vm.world.time.set(17.5);
            server.resync_view(vm, conn, target_with((19, 15)));
            assert_eq!(bounds_of(&server.clients[0]), vec![vec![80, 80, 32, 27, 24, 19, 19, 15, 2, 2, 3, 2]]);
            assert_eq!(origins_of(&server.clients[0]), vec![(24, 26)]);
        });
    }

    #[test]
    fn cursor_toggle_across_ticks_reuses_cached_appearance_without_resending_0x26() {
        crate::runtime::with_test_vm(|vm| {
            let mut server = Server::bind(ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..Default::default() }).unwrap();
            server.set_world(crate::net::wire::capture_world_for_tests());
            let (mut active, _peer) = loopback_client();
            active.phase = Phase::Active;
            active.sent_refresh = true;
            active.key = Some(321);
            active.vm_client = Some(12);
            server.clients.push(active);

            let examine = vm.icon_store.cache_resource("examine.dmi".into(), Vec::new());
            vm.icon_store.set_client_ordinal(examine.data, 41);

            // First bind of default (null) and examine cursors send 0x0026 once each.
            let id_null = server.refresh_client_appearance(vm, 12, &[8, 10], Val::null()).unwrap();
            server.finish_overlay_publication();
            let id_exam = server.refresh_client_appearance(vm, 12, &[8, 10], examine).unwrap();
            server.finish_overlay_publication();
            assert_ne!(id_null, id_exam);
            server.clients[0].out.clear();

            // Toggling examine -> null -> examine -> null across ticks reuses both cached
            // appids and emits ONLY S2C_CLIENTBIND (0x0038), with 0 S2C_APPEARANCE (0x0026).
            for (cursor, expected) in [(Val::null(), id_null), (examine, id_exam), (Val::null(), id_null), (examine, id_exam)] {
                let got = server.refresh_client_appearance(vm, 12, &[8, 10], cursor).unwrap();
                server.finish_overlay_publication();
                assert_eq!(got, expected);
            }
            let frames = plain_frames(&server.clients[0]);
            assert_eq!(
                frames.iter().map(|(typ, _)| *typ).collect::<Vec<_>>(),
                vec![S2C_CLIENTBIND, S2C_CLIENTBIND, S2C_CLIENTBIND, S2C_CLIENTBIND],
            );

            // Exceeding CLIENT_DESKTOP_CACHE_LIMIT evicts the oldest cached appid cleanly.
            // Start with `desktop_appid = id_exam` and `cache = [id_null]` (len 1), so
            // adding CLIENT_DESKTOP_CACHE_LIMIT distinct cursors pushes len to limit + 1
            // and evicts `id_null` without another allocation recycling its id yet.
            for ord in 100u32..(100 + CLIENT_DESKTOP_CACHE_LIMIT as u32) {
                let icon = vm.icon_store.cache_resource(format!("c{ord}.dmi"), Vec::new());
                vm.icon_store.set_client_ordinal(icon.data, ord);
                server.refresh_client_appearance(vm, 12, &[8, 10], icon).unwrap();
                server.finish_overlay_publication();
            }
            assert_eq!(server.clients[0].desktop_appid_cache.len(), CLIENT_DESKTOP_CACHE_LIMIT);
            assert!(!server.clients[0].desktop_appid_cache.contains(&id_null));
            assert!(server.world.as_ref().unwrap().appearance_body(id_null).is_none());

            // Disconnecting releases both current and cached desktop appearances.
            let pinned: Vec<u32> = server.clients[0].desktop_appid.into_iter()
                .chain(server.clients[0].desktop_appid_cache.iter().copied())
                .collect();
            assert!(server.disconnect_vm_client(12));
            server.finish_overlay_publication();
            for id in pinned {
                assert!(server.world.as_ref().unwrap().appearance_body(id).is_none(), "leaked desktop appid {id}");
            }
        });
    }

    #[test]
    fn client_bind_sends_one_empty_worldstate_when_standing_and_none_when_moved() {
        for serial in [true, false] {
            crate::runtime::with_test_vm(|vm| {
                let mut server = Server::bind(ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..Default::default() }).unwrap();
                server.capture_serial = serial;
                server.set_world(crate::net::wire::capture_world_for_tests());
                let (mut active, _peer) = loopback_client();
                active.phase = Phase::Active;
                active.sent_refresh = true;
                active.key = Some(321);
                active.vm_client = Some(12);
                server.clients.push(active);

                let examine = vm.icon_store.cache_resource("examine.dmi".into(), Vec::new());
                vm.icon_store.set_client_ordinal(examine.data, 41);

                // Warm both cached appearances first.
                server.refresh_client_appearance(vm, 12, &[8, 10], Val::null()).unwrap();
                server.refresh_client_appearance(vm, 12, &[8, 10], examine).unwrap();
                server.flush_empty_worldstates();
                server.finish_overlay_publication();
                server.clients[0].out.clear();

                // Standing tick with two 0x0038 toggles -> [0x0038, 0x0038, 0x0007(EMPTY)].
                server.begin_map_tick(vm);
                server.refresh_client_appearance(vm, 12, &[8, 10], Val::null()).unwrap();
                server.refresh_client_appearance(vm, 12, &[8, 10], examine).unwrap();
                server.flush_empty_worldstates();
                server.finish_map_tick(vm);
                let standing = plain_frames(&server.clients[0]);
                assert_eq!(
                    standing.iter().map(|(t, _)| *t).collect::<Vec<_>>(),
                    vec![S2C_CLIENTBIND, S2C_CLIENTBIND, S2C_WORLDSTATE],
                    "serial={serial}"
                );
                assert_eq!(standing[2].1, EMPTY_TABLE_BODY.to_vec());

                // Walking tick: 0x0038 followed by a real move 0x0007 -> no extra empty 0x0007.
                server.clients[0].out.clear();
                let move_body = world::worldstate_for_move(4, 10, 10);
                server.begin_map_tick(vm);
                server.refresh_client_appearance(vm, 12, &[8, 10], Val::null()).unwrap();
                server.clients[0].send(S2C_WORLDSTATE, &move_body);
                server.flush_empty_worldstates();
                server.finish_map_tick(vm);
                let walking = plain_frames(&server.clients[0]);
                assert_eq!(
                    walking.iter().map(|(t, _)| *t).collect::<Vec<_>>(),
                    vec![S2C_CLIENTBIND, S2C_WORLDSTATE],
                    "serial={serial}"
                );
                assert_eq!(walking[1].1, move_body);
            });
        }
    }

    #[test]
    fn client_appearance_before_world_burst_stages_without_premature_0x38() {
        crate::runtime::with_test_vm(|vm| {
            let mut server = Server::bind(ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..Default::default() }).unwrap();
            server.set_world(crate::net::wire::capture_world_for_tests());
            let (mut active, _peer) = loopback_client();
            active.phase = Phase::Active;
            active.sent_refresh = false;
            active.key = Some(321);
            active.vm_client = Some(12);
            server.clients.push(active);

            let examine = vm.icon_store.cache_resource("examine.dmi".into(), Vec::new());
            vm.icon_store.set_client_ordinal(examine.data, 41);

            let id = server.refresh_client_appearance(vm, 12, &[8, 10], examine).unwrap();
            server.flush_empty_worldstates();
            assert_eq!(server.clients[0].desktop_appid, Some(id));
            assert!(plain_frames(&server.clients[0]).is_empty());
        });
    }

    #[test]
    fn verb_definition_refresh_only_sends_unseen_ids() {
        let mut verb_definitions = HashMap::new();
        for id in [10u32, 20, 30] {
            let mut def = vec![0u8; 8];
            def[..4].copy_from_slice(&id.to_le_bytes());
            verb_definitions.insert(id, def);
        }
        let config = ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            verb_definitions,
            ..ServerConfig::default()
        };
        let mut server = Server::bind(config).unwrap();
        let (mut active, _peer) = loopback_client();
        active.phase = Phase::Active;
        active.key = Some(321);
        active.vm_client = Some(12);
        active.sent_verb_defs.insert(10);
        server.clients.push(active);

        // First call: 10 was already sent at login, so only 20 goes out.
        assert_eq!(server.send_client_verb_definitions(12, &[10, 20]), 1);
        let first = plain_frames(&server.clients[0]);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].0, 0x0011);
        assert_eq!(&first[0].1[..2], &20u16.to_le_bytes());

        // No-op toggle back to [10, 20] sends nothing.
        server.clients[0].out.clear();
        assert_eq!(server.send_client_verb_definitions(12, &[10, 20]), 0);
        assert!(plain_frames(&server.clients[0]).is_empty());

        // Adding 30 sends only 30.
        assert_eq!(server.send_client_verb_definitions(12, &[10, 20, 30]), 1);
        let third = plain_frames(&server.clients[0]);
        assert_eq!(third.len(), 1);
        assert_eq!(&third[0].1[..2], &30u16.to_le_bytes());
    }

    #[test]
    fn wide_verb_ids_survive_defs_request_and_input() {
        let wide_id = 70_805u32;
        let mut def = wide_id.to_le_bytes().to_vec();
        def.extend_from_slice(b"Eject Contents\0\0Object\0");
        let mut verb_definitions = HashMap::new();
        verb_definitions.insert(wide_id, def.clone());
        let config = ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            verb_definitions,
            ..ServerConfig::default()
        };
        let mut server = Server::bind(config).unwrap();
        let (mut active, _peer) = loopback_client();
        active.phase = Phase::Active;
        active.key = Some(321);
        active.vm_client = Some(12);
        active.res_listed = true;
        server.clients.push(active);

        // Dynamic send_client_verb_definitions sends wide_id once.
        assert_eq!(server.send_client_verb_definitions(12, &[wide_id]), 1);
        let frames = plain_frames(&server.clients[0]);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].0, 0x0011);
        assert_eq!(frames[0].1, def);
        assert_eq!(server.send_client_verb_definitions(12, &[wide_id]), 0);

        // C2S_VERB_REQUEST resolves u32 proc ids above u16::MAX.
        server.clients[0].out.clear();
        server.on_command(0, C2S_VERB_REQUEST, &wide_id.to_le_bytes()).unwrap();
        let req_frames = plain_frames(&server.clients[0]);
        assert_eq!(req_frames.len(), 1);
        assert_eq!(req_frames[0].0, 0x0011);
        assert_eq!(req_frames[0].1, def);
    }

    #[test]
    fn skin_resource_and_skin_text_carry_live_world_hub() {
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            skin_id: 0x1a88_ad21,
            skin: "window \"main\"".into(),
            hub: "Exadv1.spacestation13".into(),
            control_freak: 1,
            ..ServerConfig::default()
        }).unwrap();
        let addr = server.local_addr().unwrap();
        let mut first = MockClient::login(&mut server, addr);
        let burst = first.read_until(S2C_CLIENT_READY);
        let skin_res = burst.iter().find(|(t, _)| *t == S2C_SKIN_RES).map(|(_, b)| b.clone()).unwrap();
        assert_eq!(skin_res, skin_resource(0x1a88_ad21, "Exadv1.spacestation13", 1));
        first.send(&mut server, C2S_PRODUCED, &[]);
        let skin_txt = first.read_until(S2C_SKIN_TEXT).pop().unwrap().1;
        assert_eq!(skin_txt, skin_text("window \"main\"", "Exadv1.spacestation13", 1));

        // Runtime world.hub update takes effect for subsequent logins.
        assert!(server.update_world_hub("Runtime.Hub"));
        assert!(!server.update_world_hub("Runtime.Hub"));
        let mut second = MockClient::login(&mut server, addr);
        let burst2 = second.read_until(S2C_CLIENT_READY);
        let skin_res2 = burst2.iter().find(|(t, _)| *t == S2C_SKIN_RES).map(|(_, b)| b.clone()).unwrap();
        assert_eq!(skin_res2, skin_resource(0x1a88_ad21, "Runtime.Hub", 1));
        second.send(&mut server, C2S_PRODUCED, &[]);
        let skin_txt2 = second.read_until(S2C_SKIN_TEXT).pop().unwrap().1;
        assert_eq!(skin_txt2, skin_text("window \"main\"", "Runtime.Hub", 1));
    }

    #[test]
    fn client_config_carries_runtime_flags_guest_local_and_same_tick_perspective() {
        let base_flags = 0x61e6_050du32 | WORLD_INVISIBLE;
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            world_flags: base_flags,
            config_body: world_config(base_flags, 0, BYOND_BUILD, Some("Commands")),
            ..ServerConfig::default()
        }).unwrap();
        server.set_profile_running(true);
        let addr = server.local_addr().unwrap();
        let mut client = MockClient::login(&mut server, addr);
        let conn = server.take_logins().pop().unwrap().connection;
        assert!(server.bind_vm_client(conn, 10));
        let burst = client.read_until(S2C_CLIENT_READY);
        let cfg = burst.iter().find(|(t, _)| *t == S2C_CONFIG).map(|(_, b)| b.clone()).unwrap();
        assert_eq!(le32(&cfg[12..]).unwrap(), 0x61e7_250d);
        assert_eq!(&cfg[20..22], &[0, 0], "loopback guest link reports local 0/0");

        // Same-tick EYE_PERSPECTIVE -> MOB_PERSPECTIVE emits both 0x003b frames.
        server.clients[0].out.clear();
        server.set_perspective(10, true);
        server.set_perspective(10, false);
        let toggles: Vec<u32> = plain_frames(&server.clients[0]).into_iter()
            .filter(|(t, _)| *t == S2C_CONFIG)
            .map(|(_, b)| le32(&b[12..]).unwrap())
            .collect();
        assert_eq!(toggles, [0x69e7_250d, 0x61e7_250d]);

        // Stopping profiler clears PROFILE_RUNNING for future config frames without pushing one.
        server.clients[0].out.clear();
        server.set_profile_running(false);
        assert!(plain_frames(&server.clients[0]).is_empty());
        server.set_perspective(10, true);
        let after_stop: Vec<u32> = plain_frames(&server.clients[0]).into_iter()
            .filter(|(t, _)| *t == S2C_CONFIG)
            .map(|(_, b)| le32(&b[12..]).unwrap())
            .collect();
        assert_eq!(after_stop, [0x69e6_250d]);
    }

    #[test]
    fn client_dir_suppresses_redundant_unchanged_frame() {
        let mut server = Server::bind(ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..Default::default() }).unwrap();
        let (mut active, _peer) = loopback_client();
        active.phase = Phase::Active;
        active.key = Some(321);
        active.vm_client = Some(12);
        server.clients.push(active);

        server.set_client_dir(12, 4);
        server.set_client_dir(12, 4);
        server.set_client_dir(12, 8);
        let frames = plain_frames(&server.clients[0]);
        assert_eq!(
            frames,
            vec![(S2C_CLIENT_DIR, vec![4]), (S2C_CLIENT_DIR, vec![8])]
        );
    }

    #[test]
    fn repeated_appearance_pointers_own_the_target_until_publication() {
        use crate::net::appearance::Pointer;
        let mut world = crate::net::wire::capture_world_for_tests();
        let (pointer,_,_) = world.intern_appearance(layered_body(0,"pointer",vec![],vec![]));
        let mut record = AppearanceRecord::template(world::APP_OBSTACLE).unwrap();
        record.pointers[0] = Pointer::Appearance(pointer);
        record.pointers[2] = Pointer::Appearance(pointer);
        let raw = record.encode([32,32]);
        let (parent,_,_) = world.intern_appearance(raw);
        world.release_appearance(pointer);
        world.finish_overlay_publication();
        assert!(world.appearance_body(pointer).is_some());
        world.release_appearance(parent);
        world.finish_overlay_publication();
        assert!(world.appearance_body(pointer).is_none());
    }

    #[test]
    fn private_identity_child_survives_the_matching_scene_body() {
        let mut server = Server::bind(ServerConfig { listen:"127.0.0.1:0".parse().unwrap(), ..Default::default() }).unwrap();
        server.set_world(crate::net::wire::capture_world_for_tests());
        let (c, _peer) = loopback_client();
        let conn = c.conn_id;
        server.clients.push(c);
        let world = server.world.as_mut().unwrap();
        let (child,_,_) = world.intern_appearance(layered_body(0,"appearance",vec![],vec![]));
        let (id,body,_) = world.intern_appearance(layered_body(0,"identity",vec![child],vec![]));
        let boot_id = world.player.appid;
        assert!(server.set_player_identity(conn, 900, id, &body));
        let world = server.world.as_mut().unwrap();
        world.release_appearance(child);
        world.release_appearance(id);
        server.finish_overlay_publication();
        assert!(server.world.as_ref().unwrap().appearance_body(child).is_some());
        assert!(server.set_player_identity(conn, 900, boot_id, &layered_body(boot_id,"new",vec![],vec![])));
        server.finish_overlay_publication();
        assert!(server.world.as_ref().unwrap().appearance_body(child).is_none());
    }

    #[test]
    fn replacing_the_scene_retracts_a_hud_before_its_child_id_can_alias() {
        use crate::net::wire::{OverlaySink, WireHudPlacement};
        let mut server = Server::bind(ServerConfig { listen:"127.0.0.1:0".parse().unwrap(), ..Default::default() }).unwrap();
        let (mut c, _peer) = loopback_client();
        c.key = Some(123);
        c.phase = Phase::Active;
        let conn = c.conn_id;
        server.clients.push(c);
        server.set_world(crate::net::wire::capture_world_for_tests());
        let world = server.world.as_mut().unwrap();
        let child = LiveOverlays::new(world).intern(42,layered_body(0,"old",vec![],vec![]),1.,true);
        let hud = world.alloc_appid();
        server.set_client_hud(conn, WireHud {
            placements:vec![WireHudPlacement {object_id:11,ref_id:22,key:1,ver:1,appid:hud,kind:2,icon:0xffff}],
            appearances:vec![(hud,layered_body(hud,"hud",vec![child],vec![]))],
        });
        server.finish_overlay_publication();
        let mut replacement = crate::net::wire::capture_world_for_tests();
        let (rebound,_,_) = replacement.intern_appearance(layered_body(0,"different",vec![],vec![]));
        assert_eq!(rebound, child);
        server.set_world(replacement);
        assert!(server.clients[0].hud.as_ref().unwrap().placements.is_empty());
        assert!(server.clients[0].hud_members.is_empty());
    }

    #[test]
    fn dormant_value_hints_stay_bounded_when_permanent_wire_body_is_shared() {
        use crate::net::wire::OverlaySink;
        let mut world = crate::net::wire::capture_world_for_tests();
        let boot = world.alloc_appid();
        let body = layered_body(boot, "boot", vec![], vec![]);
        world.appids.remember(boot, body[4..].to_vec());
        world.set_appearance_body(boot, body);
        for value in 100..612 {
            let mut sink = LiveOverlays::new(&mut world);
            assert_eq!(sink.intern(value, layered_body(0,"boot",vec![],vec![]), 1., true), boot);
            assert_eq!(sink.known(value), Some((boot,1.)), "also available to this HUD build");
            world.finish_overlay_publication();
        }
        assert!(world.layered_appids.len() <= 8);
        assert!(world.appearance_body(boot).is_some());
    }

    #[test]
    fn own_mob_and_screen_records_go_out_after_their_overlay_members() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let mut world = crate::net::wire::capture_world_for_tests();
        world.refs.assign(Table::Obj, 1, 0, 1);
        world.refs.reserve(Table::Mob, 0, 2);
        server.set_world(world);
        let addr = server.local_addr().unwrap();
        let mut a = MockClient::login(&mut server, addr);
        let conn = server.clients[0].conn_id;
        let target = ViewTarget { mob: 900, eye: 900, pos: Some((5, 5, 0)), dir: 2, view: (0, 0), eye_perspective: false, mob_mapped: true };
        assert!(server.bind_target(conn, target, None));
        server.poll(Duration::ZERO).unwrap();
        a.read_until(S2C_STAT_PANEL);
        // Members are interned into the scene, as `LiveOverlays` does; one has
        // its own overlay, which must go out before it.
        let world = server.world.as_mut().unwrap();
        // As `from_vm` reserves them (the capture fixture does not).
        let boot: Vec<u32> = world.appearances.keys().copied().chain([world.player.appid]).collect();
        world.appids.reserve_boot(boot);
        let (inner, _, _) = world.intern_appearance(layered_body(0, "inner", vec![], vec![]));
        let (over, _, _) = world.intern_appearance(layered_body(0, "over", vec![inner], vec![]));
        let (under, _, _) = world.intern_appearance(layered_body(0, "under", vec![], vec![]));
        let player = world.player.appid;
        let mob = layered_body(player, "body", vec![over, 0xffff], vec![under]);
        assert!(server.set_player_identity(conn, 900, player, &mob));
        server.poll(Duration::ZERO).unwrap();
        let frames = a.read_until(S2C_REFBIND);
        let ids: Vec<u32> = appearances(&frames).into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids, vec![inner, over, under, player]);
        // The same members are not sent twice; a new screen object naming one
        // of them and a new member sends only the new member, then the object.
        let world = server.world.as_mut().unwrap();
        let (badge, _, _) = world.intern_appearance(layered_body(0, "badge", vec![], vec![]));
        let hud_id = world.alloc_appid();
        let hud = WireHud {
            appearances: vec![(hud_id, layered_body(hud_id, "screen", vec![badge, over], vec![]))],
            placements: vec![crate::net::wire::WireHudPlacement { object_id: 777, ref_id: 40, key: 1, ver: 1, appid: hud_id, kind: 2, icon: 0xffff }],
        };
        assert!(server.update_client_hud(conn, hud));
        server.poll(Duration::ZERO).unwrap();
        let frames = a.read_until(S2C_HUD);
        let ids: Vec<u32> = appearances(&frames).into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids, vec![badge, hud_id]);
    }

    #[test]
    fn animate_frames_resend_recycled_appearances_and_follow_new_records() {
        use super::super::animate::S2C_ANIMATE;
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let mut world = crate::net::wire::capture_world_for_tests();
        world.refs.assign(Table::Obj, 1, 0, 1);
        world.refs.reserve(Table::Mob, 0, 2);
        server.set_world(world);
        let addr = server.local_addr().unwrap();
        let mut a = MockClient::login(&mut server, addr);
        let conn = server.clients[0].conn_id;
        let target = ViewTarget { mob: 900, eye: 900, pos: Some((5, 5, 0)), dir: 2, view: (0, 0), eye_perspective: false, mob_mapped: true };
        assert!(server.bind_target(conn, target, None));
        server.poll(Duration::ZERO).unwrap();
        a.read_until(S2C_STAT_PANEL);
        // An obj next to the client's mob, which the client then holds as a record.
        let place = |server: &mut Server, object: u32, x: u16| {
            let world = server.world.as_mut().unwrap();
            let (reference, key) = world.refs.ensure(Table::Obj, object);
            world.objects.insert(WireObject { pixel: [0; 4],
                object_id: object, appid: 3, x, y: 5, z: 0, dir: 2, kind: 0x09, reference, key,
            });
            server.changed_objects.push(object);
            server.flush_object_deltas();
            (reference, key)
        };
        let (reference, key) = place(&mut server, 950, 6);
        server.send_animation_frames(Vec::new(), 10.0);
        server.poll(Duration::ZERO).unwrap();
        a.read_until(S2C_INVIEW);
        assert!(a.nothing_pending(), "an object with no animation gets no frame");

        // Frame 1: X -> Y. Both bodies go out before the frame, which names the record.
        server.send_animation_frames(vec![anim_input(950, &[(1, b"X", b"Y")])], 10.0);
        server.poll(Duration::ZERO).unwrap();
        let frames = a.read_until(S2C_ANIMATE);
        let first = appearances(&frames);
        assert_eq!(first.iter().map(|(_, b)| b.clone()).collect::<Vec<_>>(), vec![b"X".to_vec(), b"Y".to_vec()]);
        let anim = &frames.last().unwrap().1;
        assert_eq!(anim[0], 2);
        assert_eq!(&anim[1..5], &reference.to_le_bytes());
        assert_eq!(&anim[5..7], &key.to_le_bytes());
        let old_ids: Vec<u32> = first.iter().map(|(id, _)| *id).collect();

        // Frame 2 replaces the step: P and Q get new ids, X and Y's are released.
        server.send_animation_frames(vec![anim_input(950, &[(2, b"P", b"Q")])], 10.0);
        server.poll(Duration::ZERO).unwrap();
        let second = appearances(&a.read_until(S2C_ANIMATE));
        assert_eq!(second.len(), 2);
        assert!(second.iter().all(|(id, _)| !old_ids.contains(id)));

        // Frame 3 interns a new body into a recycled id: the client already has
        // that id with X or Y, so the new body must be sent again.
        server.send_animation_frames(vec![anim_input(950, &[(3, b"R", b"R")])], 10.0);
        server.poll(Duration::ZERO).unwrap();
        let third = appearances(&a.read_until(S2C_ANIMATE));
        assert_eq!(third.len(), 1);
        assert!(old_ids.contains(&third[0].0), "the id is recycled");
        assert_eq!(third[0].1, b"R".to_vec());

        // A kept step (same uid) reuses its ids: no appearance is sent again.
        server.send_animation_frames(vec![anim_input(950, &[(3, b"", b"")])], 10.0);
        server.poll(Duration::ZERO).unwrap();
        let again = a.read_until(S2C_ANIMATE);
        assert!(appearances(&again).is_empty());

        // An empty list stops the animation: a 14-byte frame with no steps.
        server.send_animation_frames(vec![anim_input(950, &[])], 10.0);
        server.poll(Duration::ZERO).unwrap();
        let stop = a.read_until(S2C_ANIMATE);
        let body = &stop.last().unwrap().1;
        assert_eq!(body.len(), 14);
        assert_eq!(&body[12..14], &[0, 0]);

        // An object animated out of view is sent its list when it comes into view,
        // with the delay measured from the send time.
        let world = server.world.as_mut().unwrap();
        let (far_ref, _) = world.refs.ensure(Table::Obj, 951);
        world.objects.insert(WireObject { pixel: [0; 4],
            object_id: 951, appid: 3, x: 200, y: 5, z: 0, dir: 2, kind: 0x09, reference: far_ref, key: 1,
        });
        // The step was made by a continued call, but a replay after entering view
        // sends the whole list as a fresh frame.
        server.send_animation_frames(vec![anim_input_calls(951, &[(4, 4, true, b"S", b"T")])], 10.0);
        server.poll(Duration::ZERO).unwrap();
        assert!(a.nothing_pending(), "nobody holds the object yet");
        server.world.as_mut().unwrap().objects.update(951, |o| o.x = 7);
        server.changed_objects.push(951);
        server.flush_object_deltas();
        server.send_animation_frames(Vec::new(), 12.0);
        server.poll(Duration::ZERO).unwrap();
        let late = a.read_until(S2C_ANIMATE);
        assert_eq!(appearances(&late).iter().map(|(_, b)| b.clone()).collect::<Vec<_>>(), vec![b"S".to_vec(), b"T".to_vec()]);
        let body = &late.last().unwrap().1;
        assert_eq!(&body[1..5], &far_ref.to_le_bytes());
        assert_eq!(body[11], 1, "a replay is fresh");
        assert_eq!(f32::from_le_bytes(body[7..11].try_into().unwrap()), -2.0);
    }

    #[test]
    fn worker_fields_preserve_distinct_historical_looks_on_one_image() {
        crate::runtime::with_test_vm(|vm| {
            vm.engine.jobs = crate::engine::jobs::JobSystem::new(2);
            let mut server = Server::bind(ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(), ..Default::default()
            }).unwrap();
            server.capture_serial = false;
            let alpha = vm.alloc_string("alpha".to_owned());
            let class = vm.class_paths.iter().position(|p| p == "/image").unwrap() as u32;
            let object = vm.heap().alloc(class, &[(vm.type_field, Val { tag: 0x3f, data: class })]);
            let mut snapshots = Vec::new();
            for value in [10., 20., 30., 40.] {
                vm.heap().set(object, alpha, Val::num(value));
                snapshots.push(vm.fields_of(object));
            }
            // The live object now differs from every historical endpoint.
            vm.heap().set(object, alpha, Val::num(50.));
            let batch = server.prepare_recorded_looks(vm, snapshots.iter().map(|f| (object, f)));
            assert_eq!(batch.len(), snapshots.len());
            let mut prev = None;
            for fields in &snapshots {
                let recorded = crate::net::wire::RecordedAppearance { vm, object, fields, filters: &[] };
                let prepared = crate::net::wire::PreparedAppearanceSource {
                    source: &recorded, object, fields: batch.get(&(object, std::ptr::from_ref(fields) as usize)),
                };
                let mut world_a = crate::net::wire::capture_world_for_tests();
                let mut sink_a = LiveOverlays::new(&mut world_a);
                let ordinary = image_appearance_body(&recorded, &[], object, 0, &mut sink_a).unwrap();
                let mut world_b = crate::net::wire::capture_world_for_tests();
                let mut sink_b = LiveOverlays::new(&mut world_b);
                assert_ne!(prev.as_ref(), Some(&ordinary));
                assert_eq!(image_appearance_body(&prepared, &[], object, 0, &mut sink_b), Some(ordinary.clone()));
                prev = Some(ordinary);
            }
        });
    }

    #[test]
    fn unheld_animation_update_preserves_allocation_order_and_offers_its_identity_for_collection() {
        use crate::runtime::{ImageEvent, Val};
        crate::runtime::with_test_vm(|vm| {
            let mut server = Server::bind(ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(), ..Default::default()
            }).unwrap();
            server.set_world(crate::net::wire::capture_world_for_tests());
            let class = vm.class_paths.iter().position(|path| path == "/image").unwrap() as u32;
            let create = || vm.heap().alloc(class, &[(vm.type_field, Val { tag: 0x3f, data: class })]);
            let hidden = create();
            let visible = create();
            let fields = std::rc::Rc::new(vm.fields_of(hidden));
            let update = || ImageEvent::Update { image: hidden, fields: fields.clone(), filters: None, call_id: 1, order: 1 };
            server.images.held.entry(5).or_default();
            assert!(server.record_animate_image_updates(vm, &[], vec![update(), update()]).is_empty());
            assert_eq!(server.images.census()["ids"], 1);
            assert_eq!(server.images.census()["looks"], 1);
            let world = server.world.as_mut().unwrap();
            let mut released = Vec::new();
            server.images.finish_publication(world, vec![], |id| released.push(id));
            assert_eq!(released, [hidden]);
            assert_eq!(server.images.census()["looks"], 0);
            assert_eq!(server.images.census()["ids"], 1);
            let fields2 = std::rc::Rc::new(vm.fields_of(visible));
            let second = server.images.record_snapshot(vm, &[], world, visible, &fields2, None, None, &mut vec![]).unwrap();
            assert_eq!(second.image_id, 1);
            let first = server.images.record_snapshot(vm, &[], world, hidden, &fields, None, None, &mut vec![]).unwrap();
            assert_eq!(first.image_id, 0, "a surviving image keeps the number assigned before its first create");
            server.images.held.get_mut(&5).unwrap().add(first);
            let updates = server.record_animate_image_updates(vm, &[], vec![update()]);
            assert_eq!(updates[&1][0].0, 5);
            assert_eq!(updates[&1][0].1.image_id, 0);
        });
    }

    #[test]
    fn refresh_client_images_declares_dynamic_overlay_icons_before_encoding() {
        use super::super::appearance::AppearanceRecord;
        use crate::runtime::Val;
        crate::runtime::with_test_vm(|vm| {
            let mut server = Server::bind(ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(), ..Default::default()
            }).unwrap();
            server.set_world(crate::net::wire::capture_world_for_tests());
            let (mut link, _peer) = loopback_client();
            link.conn_id = 1;
            link.key = Some(321);
            link.phase = Phase::Active;
            link.sent_refresh = true;
            let client_id = vm.heap().alloc(0, &[]);
            link.vm_client = Some(client_id);
            server.clients.push(link);

            let frame = vm.standalone_frame(crate::runtime::WORLD, 0);
            let ma_class = vm.class_paths.iter().position(|p| p == "/mutable_appearance").unwrap() as u32;
            let tile_bytes = include_bytes!("../../tests/probes_diff/imageoverlays/tile.dmi").to_vec();
            let dyn_res = vm.icon_store.cache_resource("dyn.dmi".into(), tile_bytes);
            vm.icon_store.want_on_client(dyn_res.data);

            let country_id = vm.heap().alloc(ma_class, &[
                (vm.type_field, Val { tag: 0x3f, data: ma_class }),
                (vm.icon_field, dyn_res),
            ]);
            vm.world.dir_set.init_image_family(country_id, ma_class);
            let far_id = vm.heap().alloc(ma_class, &[(vm.type_field, Val { tag: 0x3f, data: ma_class })]);
            vm.world.dir_set.init_image_family(far_id, ma_class);
            let overlays_id = vm.alloc_name("overlays");
            let ov_list = vm.lists().create(vec![Val::object(country_id)], false);
            vm.heap().set(far_id, overlays_id, Val { tag: 0x28, data: ov_list });

            let aerial = vm.new_image(&frame, &[], Val::null()).unwrap();
            vm.write_appearance(&frame, aerial.data, Val::object(far_id));
            let images_id = vm.alloc_name("images");
            let img_list = vm.lists().create(vec![aerial], false);
            vm.heap().set(client_id, images_id, Val { tag: 0x28, data: img_list });
            vm.register_client_images(client_id, img_list);

            server.refresh_client_images(vm, &[]);
            let conn = server.clients[0].conn_id;
            let held = &server.images.held[&conn].images;
            assert_eq!(held.len(), 1);
            let world = server.world.as_ref().unwrap();
            let parent = AppearanceRecord::decode(world.appearance_body(held[0].appid).unwrap(), false).unwrap();
            assert_eq!(parent.overlays.len(), 1);
            let ov = AppearanceRecord::decode(world.appearance_body(parent.overlays[0]).unwrap(), false).unwrap();
            assert_eq!(ov.icon, 0, "dynamic overlay icon must get its declared ordinal, not 0xffff");
        });
    }

    #[test]
    fn animate_image_modify_is_sent_before_its_calls_frame() {
        use super::super::animate::S2C_ANIMATE;
        use super::super::images::{WireImage, S2C_IMAGE_MODIFY};
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let mut world = crate::net::wire::capture_world_for_tests();
        world.refs.assign(Table::Obj, 1, 0, 1);
        world.refs.reserve(Table::Mob, 0, 2);
        server.set_world(world);
        let addr = server.local_addr().unwrap();
        let mut a = MockClient::login(&mut server, addr);
        let conn = server.clients[0].conn_id;
        let target = ViewTarget { mob: 900, eye: 900, pos: Some((5, 5, 0)), dir: 2,
            view: (0, 0), eye_perspective: false, mob_mapped: true };
        assert!(server.bind_target(conn, target, None));
        server.poll(Duration::ZERO).unwrap();
        a.read_until(S2C_STAT_PANEL);
        let world = server.world.as_mut().unwrap();
        let (reference, key) = world.refs.ensure(Table::Obj, 954);
        world.objects.insert(WireObject { pixel: [0; 4], object_id: 954, appid: 3,
            x: 6, y: 5, z: 0, dir: 2, kind: 0x09, reference, key });
        server.changed_objects.push(954);
        server.flush_object_deltas();
        server.poll(Duration::ZERO).unwrap();
        a.read_until(S2C_INVIEW);
        let (appid, _, _) = server.world.as_mut().unwrap().intern_appearance(vec![0, 0, 0, 0, 0x55]);
        let mut updates = HashMap::new();
        updates.insert(77u64, vec![(conn, WireImage {
            object: 954, image_id: 12, appid, loc_kind: 7, loc_id: 0, vis: Vec::new(),
        })]);
        let calls = [(1, 77, false, b"F".as_slice(), b"G".as_slice())];
        server.send_animation_frames_with(
            vec![image_anim_input_calls(954, &calls)], 9.5, 10.0, &updates,
        );
        server.poll(Duration::ZERO).unwrap();
        let frames = a.read_until(S2C_ANIMATE);
        let types: Vec<u16> = frames.iter().map(|(typ, _)| *typ).collect();
        let modify = types.iter().position(|&typ| typ == S2C_IMAGE_MODIFY).unwrap();
        let animate = types.iter().position(|&typ| typ == S2C_ANIMATE).unwrap();
        assert!(modify < animate, "the look must change before the fade starts: {types:?}");
    }

    #[test]
    fn animate_image_modifies_are_interleaved_per_call() {
        use super::super::animate::S2C_ANIMATE;
        use super::super::images::{WireImage, S2C_IMAGE_MODIFY};
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let mut world = crate::net::wire::capture_world_for_tests();
        world.refs.assign(Table::Obj, 1, 0, 1);
        world.refs.reserve(Table::Mob, 0, 2);
        server.set_world(world);
        let addr = server.local_addr().unwrap();
        let mut a = MockClient::login(&mut server, addr);
        let conn = server.clients[0].conn_id;
        let target = ViewTarget { mob: 900, eye: 900, pos: Some((5, 5, 0)), dir: 2,
            view: (0, 0), eye_perspective: false, mob_mapped: true };
        assert!(server.bind_target(conn, target, None));
        server.poll(Duration::ZERO).unwrap();
        a.read_until(S2C_STAT_PANEL);
        let world = server.world.as_mut().unwrap();
        let (reference, key) = world.refs.ensure(Table::Obj, 954);
        world.objects.insert(WireObject { pixel: [0; 4], object_id: 954, appid: 3,
            x: 6, y: 5, z: 0, dir: 2, kind: 0x09, reference, key });
        server.changed_objects.push(954);
        server.flush_object_deltas();
        server.poll(Duration::ZERO).unwrap();
        a.read_until(S2C_INVIEW);
        let (app1, _, _) = server.world.as_mut().unwrap().intern_appearance(vec![0, 0, 0, 0, 0x55]);
        let (app2, _, _) = server.world.as_mut().unwrap().intern_appearance(vec![0, 0, 0, 0, 0x66]);
        let mut updates = HashMap::new();
        updates.insert(77u64, vec![(conn, WireImage {
            object: 954, image_id: 12, appid: app1, loc_kind: 7, loc_id: 0, vis: Vec::new(),
        })]);
        updates.insert(78u64, vec![(conn, WireImage {
            object: 954, image_id: 12, appid: app2, loc_kind: 7, loc_id: 0, vis: Vec::new(),
        })]);
        let calls = [
            (1, 77, false, b"F".as_slice(), b"G".as_slice()),
            (2, 78, false, b"G".as_slice(), b"H".as_slice()),
        ];
        server.send_animation_frames_with(
            vec![image_anim_input_calls(954, &calls)], 9.5, 10.0, &updates,
        );
        server.poll(Duration::ZERO).unwrap();
        let first = a.read_until(S2C_ANIMATE);
        let second = a.read_until(S2C_ANIMATE);
        let types: Vec<u16> = first.into_iter().chain(second).map(|(typ, _)| typ)
            .filter(|typ| *typ == S2C_IMAGE_MODIFY || *typ == S2C_ANIMATE)
            .collect();
        assert_eq!(types, vec![
            S2C_IMAGE_MODIFY, S2C_ANIMATE, S2C_IMAGE_MODIFY, S2C_ANIMATE,
        ], "each look change must precede its own call's frame: {types:?}");
    }

    #[test]
    fn image_change_refreshes_empty_obj_and_mob_tables() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let mut world = crate::net::wire::capture_world_for_tests();
        world.refs.assign(Table::Obj, 1, 0, 1);
        world.refs.reserve(Table::Mob, 0, 2);
        server.set_world(world);
        let addr = server.local_addr().unwrap();
        let mut a = MockClient::login(&mut server, addr);
        let conn = server.clients[0].conn_id;
        let target = ViewTarget { mob: 900, eye: 900, pos: Some((5, 5, 0)), dir: 2,
            view: (0, 0), eye_perspective: false, mob_mapped: true };
        assert!(server.bind_target(conn, target, None));
        server.poll(Duration::ZERO).unwrap();
        a.read_until(S2C_STAT_PANEL);

        server.send_map_table_refresh(HashSet::from([conn]));
        server.poll(Duration::ZERO).unwrap();
        let frames = a.read_until(S2C_WORLDSTATE);
        let n = frames.len();
        assert!(n >= 2, "expected the refresh pair: {frames:?}");
        assert_eq!(frames[n - 2].0, S2C_INVIEW);
        assert_eq!(frames[n - 2].1.as_slice(), &super::EMPTY_TABLE_BODY);
        assert_eq!(frames[n - 1].0, S2C_WORLDSTATE);
        assert_eq!(frames[n - 1].1.as_slice(), &super::EMPTY_TABLE_BODY);
    }

    #[test]
    fn newer_image_create_waits_for_older_animation_frame() {
        use super::super::animate::S2C_ANIMATE;
        use super::super::images::{Out, WireImage, S2C_IMAGE_CREATE};
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let mut world = crate::net::wire::capture_world_for_tests();
        world.refs.assign(Table::Obj, 1, 0, 1);
        world.refs.reserve(Table::Mob, 0, 2);
        server.set_world(world);
        let addr = server.local_addr().unwrap();
        let mut a = MockClient::login(&mut server, addr);
        let conn = server.clients[0].conn_id;
        let target = ViewTarget { mob: 900, eye: 900, pos: Some((5, 5, 0)), dir: 2,
            view: (0, 0), eye_perspective: false, mob_mapped: true };
        assert!(server.bind_target(conn, target, None));
        server.poll(Duration::ZERO).unwrap();
        a.read_until(S2C_STAT_PANEL);
        let world = server.world.as_mut().unwrap();
        let (reference, key) = world.refs.ensure(Table::Obj, 954);
        world.objects.insert(WireObject { pixel: [0; 4], object_id: 954, appid: 3,
            x: 6, y: 5, z: 0, dir: 2, kind: 0x09, reference, key });
        server.changed_objects.push(954);
        server.flush_object_deltas();
        server.poll(Duration::ZERO).unwrap();
        a.read_until(S2C_INVIEW);
        let (appid, _, _) = server.world.as_mut().unwrap().intern_appearance(vec![0, 0, 0, 0, 0x77]);
        server.pending_image_frames.push(super::PendingImageFrame {
            added_at: None,
            order: 20,
            conn,
            frame: Out::Create { image: WireImage {
                object: 955, image_id: 13, appid, loc_kind: 7, loc_id: 0, vis: Vec::new(),
            }, flush: Vec::new() },
            children: Vec::new(),
            retracted: None,
        });
        let calls = [(1, 10, false, b"F".as_slice(), b"G".as_slice())];
        server.send_animation_frames_with(
            vec![anim_input_calls(954, &calls)], 9.5, 10.0, &HashMap::new(),
        );
        server.poll(Duration::ZERO).unwrap();
        let frames = a.read_until(S2C_IMAGE_CREATE);
        let types: Vec<u16> = frames.iter().map(|(typ, _)| *typ)
            .filter(|typ| *typ == S2C_ANIMATE || *typ == S2C_IMAGE_CREATE)
            .collect();
        assert_eq!(types, vec![S2C_ANIMATE, S2C_IMAGE_CREATE],
            "an older fade must reach the client before a newer image: {types:?}");
    }

    #[test]
    fn deleted_and_retracted_image_children_release_only_their_own_looks() {
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(), ..Default::default()
        }).unwrap();
        server.set_world(crate::net::wire::capture_world_for_tests());
        let world = server.world.as_mut().unwrap();
        let body = vec![0, 0, 0, 0, 0xd1];
        let (look, encoded, _) = world.intern_appearance(body.clone());
        world.objects.insert(WireObject { appid: look, ..vis_obj(940, 180, 2) });
        // An image child can be mapped at the same time or use the same
        // body as a different map record. Each membership holds its own user.
        for id in [940, 941] {
            let (child_look, _, _) = world.intern_appearance(body.clone());
            assert_eq!(child_look, look);
            server.image_child_looks.replace(id, child_look, world);
        }
        let desired = HashMap::from([(1, HashMap::from([(940, (Table::Obj, 180))]))]);
        server.image_child_looks.finish(world, &desired);
        assert!(!server.image_child_looks.current.contains_key(&941));

        server.apply_deleted_mutation(940);
        let world = server.world.as_mut().unwrap();
        assert_eq!(world.appearance_body(look), Some(encoded.as_slice()), "pending frame must still see the old child");
        let queued = world.appearances.clone();
        server.image_child_looks.finish(world, &HashMap::new());
        assert!(world.appearance_body(look).is_none());
        let (new_look, _, recycled) = world.intern_appearance(vec![0, 0, 0, 0, 0xd2]);
        assert_eq!((new_look, recycled), (look, true));
        assert_eq!(queued.get(&look).unwrap().as_slice(), encoded.as_slice());
    }

    #[test]
    fn image_vis_children_follow_their_image_frame() {
        use super::super::images::{Out, WireImage, S2C_IMAGE_CREATE};
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let mut world = crate::net::wire::capture_world_for_tests();
        world.refs.assign(Table::Obj, 1, 0, 1);
        world.refs.reserve(Table::Mob, 0, 2);
        server.set_world(world);
        let addr = server.local_addr().unwrap();
        let mut a = MockClient::login(&mut server, addr);
        let conn = server.clients[0].conn_id;
        let target = ViewTarget { mob: 900, eye: 900, pos: Some((5, 5, 0)), dir: 2,
            view: (0, 0), eye_perspective: false, mob_mapped: true };
        assert!(server.bind_target(conn, target, None));
        server.poll(Duration::ZERO).unwrap();
        a.read_until(S2C_STAT_PANEL);
        let (appid, _, _) = server.world.as_mut().unwrap().intern_appearance(vec![0, 0, 0, 0, 0x77]);
        let (child_appid, _, _) = server.world.as_mut().unwrap().intern_appearance(vec![0, 0, 0, 0, 0x88]);
        let (reference, key) = server.world.as_mut().unwrap().refs.ensure(Table::Obj, 954);
        server.pending_image_frames.push(super::PendingImageFrame {
            added_at: None,
            order: 20,
            conn,
            frame: Out::Create { image: WireImage {
                object: 955, image_id: 13, appid, loc_kind: 7, loc_id: 0, vis: vec![(2, reference)],
            }, flush: Vec::new() },
            children: vec![WireObject { pixel: [0; 4], object_id: 954, appid: child_appid,
                x: 0xffff, y: 0xffff, z: 0xffff, dir: 2, kind: 0x09, reference, key }],
            retracted: None,
        });
        server.flush_image_frames(10.0);
        server.poll(Duration::ZERO).unwrap();
        let frames = a.read_until(S2C_INVIEW);
        let types: Vec<u16> = frames.iter().map(|(typ, _)| *typ).collect();
        let image = types.iter().position(|&t| t == S2C_IMAGE_CREATE).unwrap();
        // The first appearance is the image's own; the child's follows the frame.
        let appearance = types.iter().enumerate()
            .find(|&(i, t)| i > image && *t == S2C_APPEARANCE)
            .map(|(i, _)| i).expect("child appearance after image frame");
        let record = types.iter().position(|&t| t == S2C_INVIEW).unwrap();
        assert!(image < appearance && appearance < record,
            "the image must name its child before the child's record: {types:?}");
    }

    #[test]
    fn animation_before_image_child_publication_replays_to_the_new_holder() {
        use super::super::animate::S2C_ANIMATE;
        use super::super::images::{Out, WireImage, S2C_IMAGE_CREATE};
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let mut world = crate::net::wire::capture_world_for_tests();
        world.refs.assign(Table::Obj, 1, 0, 1);
        world.refs.reserve(Table::Mob, 0, 2);
        server.set_world(world);
        let addr = server.local_addr().unwrap();
        let mut a = MockClient::login(&mut server, addr);
        let conn = server.clients[0].conn_id;
        let target = ViewTarget { mob: 900, eye: 900, pos: Some((5, 5, 0)), dir: 2,
            view: (0, 0), eye_perspective: false, mob_mapped: true };
        assert!(server.bind_target(conn, target, None));
        server.poll(Duration::ZERO).unwrap();
        a.read_until(S2C_STAT_PANEL);
        let (appid, _, _) = server.world.as_mut().unwrap().intern_appearance(vec![0, 0, 0, 0, 0x77]);
        let (child_appid, _, _) = server.world.as_mut().unwrap().intern_appearance(vec![0, 0, 0, 0, 0x88]);
        let (reference, key) = server.world.as_mut().unwrap().refs.ensure(Table::Obj, 954);
        // TG calls animate() in SetElement(), before show_to() publishes the
        // holder image and its vis_contents children. The child cannot be named
        // by the first frame, so it needs the cached list when its record lands.
        server.pending_image_frames.push(super::PendingImageFrame {
            added_at: None,
            order: 20,
            conn,
            frame: Out::Create { image: WireImage {
                object: 955, image_id: 13, appid, loc_kind: 7, loc_id: 0, vis: vec![(2, reference)],
            }, flush: Vec::new() },
            children: vec![WireObject { pixel: [0; 4], object_id: 954, appid: child_appid,
                x: 0xffff, y: 0xffff, z: 0xffff, dir: 2, kind: 0x09, reference, key }],
            retracted: None,
        });
        server.send_animation_frames_with(
            vec![anim_input(954, &[(1, b"F", b"G")])], 9.5, 10.0, &HashMap::new(),
        );
        server.poll(Duration::ZERO).unwrap();
        let frames = a.read_until(S2C_ANIMATE);
        let types: Vec<u16> = frames.iter().map(|(typ, _)| *typ).collect();
        let image = types.iter().position(|&t| t == S2C_IMAGE_CREATE).unwrap();
        let record = types.iter().position(|&t| t == S2C_INVIEW).unwrap();
        assert!(image < record,
            "the image must name its child before the child's record: {types:?}");
        let animate = types.iter().rposition(|&t| t == S2C_ANIMATE)
            .expect("the new holder must get the cached animation list");
        assert!(record < animate,
            "the child record must be published before its animation: {types:?}");
    }

    #[test]
    fn image_delete_retracts_orphaned_vis_children() {
        use super::super::images::{Out, WireImage, S2C_IMAGE_DELETE};
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let mut world = crate::net::wire::capture_world_for_tests();
        world.refs.assign(Table::Obj, 1, 0, 1);
        world.refs.reserve(Table::Mob, 0, 2);
        server.set_world(world);
        let addr = server.local_addr().unwrap();
        let mut a = MockClient::login(&mut server, addr);
        let conn = server.clients[0].conn_id;
        let target = ViewTarget { mob: 900, eye: 900, pos: Some((5, 5, 0)), dir: 2,
            view: (0, 0), eye_perspective: false, mob_mapped: true };
        assert!(server.bind_target(conn, target, None));
        server.poll(Duration::ZERO).unwrap();
        a.read_until(S2C_STAT_PANEL);
        let (child_appid, _, _) = server.world.as_mut().unwrap().intern_appearance(vec![0, 0, 0, 0, 0x88]);
        let (reference, key) = server.world.as_mut().unwrap().refs.ensure(Table::Obj, 954);
        let child = WireObject { pixel: [0; 4], object_id: 954, appid: child_appid,
            x: 0xffff, y: 0xffff, z: 0xffff, dir: 2, kind: 0x09, reference, key };
        server.clients[0].hold(Table::Obj, &child);
        server.clients[0].image_children.insert(954, (Table::Obj, reference));
        server.pending_image_frames.push(super::PendingImageFrame {
            added_at: None,
            order: 20,
            conn,
            frame: Out::Delete(vec![WireImage {
                object: 955, image_id: 13, appid: 7, loc_kind: 7, loc_id: 0,
                vis: vec![(2, reference)],
            }]),
            children: Vec::new(),
            retracted: Some(Arc::new(vec![super::ImageRetraction {
                object: 954, table: Table::Obj, reference, key,
            }].into())),
        });
        server.flush_image_frames(10.0);
        server.poll(Duration::ZERO).unwrap();
        let frames = a.read_until(S2C_INVIEW);
        let delete = frames.iter().position(|(typ, _)| *typ == S2C_IMAGE_DELETE).unwrap();
        let record = frames.iter().position(|(typ, _)| *typ == S2C_INVIEW).unwrap();
        assert!(delete < record, "the retraction must follow the 0x0034: {frames:?}");
        assert_eq!(frames[delete].1, [13, 0, 0, 0]);
        assert_eq!(frames[record].1,
            WireWorld::delete_frames(Table::Obj, &[(reference, key)]).remove(0).1);
        assert!(!server.clients[0].held_by_object.contains_key(&954));
    }

    #[test]
    fn image_child_stays_when_a_later_image_still_names_it() {
        use super::super::images::{Out, WireImage, S2C_IMAGE_DELETE};
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let mut world = crate::net::wire::capture_world_for_tests();
        world.refs.assign(Table::Obj, 1, 0, 1);
        world.refs.reserve(Table::Mob, 0, 2);
        server.set_world(world);
        let addr = server.local_addr().unwrap();
        let mut a = MockClient::login(&mut server, addr);
        let conn = server.clients[0].conn_id;
        let target = ViewTarget { mob: 900, eye: 900, pos: Some((5, 5, 0)), dir: 2,
            view: (0, 0), eye_perspective: false, mob_mapped: true };
        assert!(server.bind_target(conn, target, None));
        server.poll(Duration::ZERO).unwrap();
        a.read_until(S2C_STAT_PANEL);
        let (child_appid, _, _) = server.world.as_mut().unwrap().intern_appearance(vec![0, 0, 0, 0, 0x88]);
        let (reference, key) = server.world.as_mut().unwrap().refs.ensure(Table::Obj, 954);
        let child = WireObject { pixel: [0; 4], object_id: 954, appid: child_appid,
            x: 0xffff, y: 0xffff, z: 0xffff, dir: 2, kind: 0x09, reference, key };
        server.clients[0].hold(Table::Obj, &child);
        server.clients[0].image_children.insert(954, (Table::Obj, reference));
        server.pending_image_frames.push(super::PendingImageFrame {
            added_at: None,
            order: 20,
            conn,
            frame: Out::Delete(vec![WireImage {
                object: 955, image_id: 13, appid: 7, loc_kind: 7, loc_id: 0,
                vis: vec![(2, reference)],
            }]),
            children: Vec::new(),
            retracted: None,
        });
        server.flush_image_frames(10.0);
        let desired = HashMap::from([(conn, HashMap::from([(954, (Table::Obj, reference))]))]);
        server.reconcile_image_children(&desired);
        server.poll(Duration::ZERO).unwrap();
        let frames = a.read_until(S2C_IMAGE_DELETE);
        assert_eq!(frames.len(), 1);
        assert!(a.nothing_pending(), "a child still named by an image must not be retracted");
        assert!(server.clients[0].held_by_object.contains_key(&954));
    }

    #[test]
    fn atom_animation_flushes_the_complete_chain_and_tick_delay() {
        use super::super::animate::S2C_ANIMATE;
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let mut world = crate::net::wire::capture_world_for_tests();
        world.refs.assign(Table::Obj, 1, 0, 1);
        world.refs.reserve(Table::Mob, 0, 2);
        server.set_world(world);
        let addr = server.local_addr().unwrap();
        let mut a = MockClient::login(&mut server, addr);
        let conn = server.clients[0].conn_id;
        let target = ViewTarget { mob: 900, eye: 900, pos: Some((5, 5, 0)), dir: 2,
            view: (0, 0), eye_perspective: false, mob_mapped: true };
        assert!(server.bind_target(conn, target, None));
        server.poll(Duration::ZERO).unwrap();
        a.read_until(S2C_STAT_PANEL);
        let (reference, _) = {
            let world = server.world.as_mut().unwrap();
            let (reference, key) = world.refs.ensure(Table::Obj, 952);
            world.objects.insert(WireObject { pixel: [0; 4], object_id: 952, appid: 3,
                x: 6, y: 5, z: 0, dir: 2, kind: 0x09, reference, key });
            (reference, key)
        };
        server.changed_objects.push(952);
        server.flush_object_deltas();
        server.poll(Duration::ZERO).unwrap();
        a.read_until(S2C_INVIEW);

        // Three calls on an atom coalesce into one fresh complete chain.
        let calls = [(1, 10, false, b"A".as_slice(), b"B".as_slice()),
                     (2, 11, true, b"B".as_slice(), b"C".as_slice()),
                     (3, 12, true, b"C".as_slice(), b"D".as_slice())];
        server.send_animation_frames(vec![anim_input_calls(952, &calls)], 9.5);
        server.poll(Duration::ZERO).unwrap();
        let frames = a.read_until(S2C_ANIMATE);
        let anims: Vec<_> = frames.iter().filter(|(typ, _)| *typ == S2C_ANIMATE).collect();
        assert_eq!(anims.len(), 1);
        let body = &anims[0].1;
        assert_eq!(&body[1..5], &reference.to_le_bytes());
        assert_eq!(body[11], 1, "the complete chain replaces the cached list");
        assert_eq!(u16::from_le_bytes([body[12], body[13]]), 3, "all steps in one frame");
        assert_eq!(f32::from_le_bytes(body[7..11].try_into().unwrap()), 0.5);
        assert!(a.nothing_pending());

        // A client that starts holding an already-animated object gets the whole
        // cached list in one fresh frame, as DD's animation sender does. TG's
        // status-display marquee needs its looping step and zero-time
        // continuation to arrive in the same frame.
        let world = server.world.as_mut().unwrap();
        let (late_ref, _) = world.refs.ensure(Table::Obj, 953);
        world.objects.insert(WireObject { pixel: [0; 4], object_id: 953, appid: 3,
            x: 200, y: 5, z: 0, dir: 2, kind: 0x09, reference: late_ref, key: 1 });
        let late_calls = [(20, 30, false, b"U".as_slice(), b"V".as_slice()),
                          (21, 31, true, b"V".as_slice(), b"W".as_slice())];
        server.send_animation_frames(vec![anim_input_calls(953, &late_calls)], 9.5);
        server.poll(Duration::ZERO).unwrap();
        assert!(a.nothing_pending(), "nobody holds the replayed object yet");
        server.world.as_mut().unwrap().objects.update(953, |o| o.x = 7);
        server.changed_objects.push(953);
        server.flush_object_deltas();
        server.send_animation_frames(Vec::new(), 12.0);
        server.poll(Duration::ZERO).unwrap();
        let frames = a.read_until(S2C_ANIMATE);
        let body = &frames.iter().rev()
            .find(|(typ, _)| *typ == S2C_ANIMATE)
            .expect("a replay frame")
            .1;
        assert_eq!(&body[1..5], &late_ref.to_le_bytes());
        assert_eq!(body[11], 1, "the cached list is replayed fresh");
        assert_eq!(u16::from_le_bytes([body[12], body[13]]), 2,
            "all cached steps are in one frame");
        assert!(a.nothing_pending());
    }

    #[test]
    fn image_create_replays_only_steps_already_recorded_for_each_viewer() {
        use super::super::animate::S2C_ANIMATE;
        use super::super::images::{Event, WireImage, replay, S2C_IMAGE_CREATE};
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default()
        }).unwrap();
        server.set_world(crate::net::wire::capture_world_for_tests());
        let addr = server.local_addr().unwrap();
        let bind = |server: &mut Server, conn, mob| {
            let target = ViewTarget { mob, eye: mob, pos: Some((5, 5, 0)), dir: 2,
                view: (0, 0), eye_perspective: false, mob_mapped: true };
            assert!(server.bind_target(conn, target, None));
            server.poll(Duration::ZERO).unwrap();
        };
        let add = |server: &mut Server, conn, order, added_at| {
            let object = 700;
            server.images.held.entry(conn).or_default();
            let event = Event::Add { conn, object, fields: Default::default(), filters: None, order };
            let image = WireImage { object, image_id: 23, appid: 3, loc_kind: 0, loc_id: 0xffff, vis: vec![] };
            for (order, conn, frame) in replay(&mut server.images.held, &[conn], &[event], |_, _| Some(image.clone())) {
                server.pending_image_frames.push(PendingImageFrame { order, added_at, conn, frame, children: vec![], retracted: None });
            }
        };
        let check = |frames: &[(u16, Vec<u8>)], fresh, steps, delay| {
            let animation: Vec<_> = frames.iter().filter(|(t, _)| *t == S2C_ANIMATE).collect();
            assert_eq!(animation.len(), 1);
            let body = &animation[0].1;
            assert_eq!(&body[..7], &[0x0d, 23, 0, 0, 0, 0, 0]);
            assert_eq!(body[11], fresh);
            assert_eq!(u16::from_le_bytes([body[12], body[13]]), steps);
            assert_eq!(f32::from_le_bytes(body[7..11].try_into().unwrap()), delay);
        };
        let mut a = MockClient::login(&mut server, addr);
        let conn_a = server.clients.last().unwrap().conn_id;
        bind(&mut server, conn_a, 900);
        a.read_until(S2C_STAT_PANEL);
        add(&mut server, conn_a, 13, None);
        let calls = [(1, 10, false, &b"A"[..], &b"B"[..]),
                     (2, 11, true, &b"B"[..], &b"C"[..]),
                     (3, 14, true, &b"C"[..], &b"D"[..])];
        server.send_animation_frames(vec![image_anim_input_calls(700, &calls)], 10.0);
        server.poll(Duration::ZERO).unwrap();
        check(&a.read_until(S2C_IMAGE_CREATE), 1, 2, 0.0);
        check(&a.read_until(S2C_ANIMATE), 0, 1, 0.0);
        assert!(a.nothing_pending());

        let mut b = MockClient::login(&mut server, addr);
        let conn_b = server.clients.last().unwrap().conn_id;
        bind(&mut server, conn_b, 901);
        b.read_until(S2C_STAT_PANEL);
        add(&mut server, conn_b, 20, Some(11.5));
        server.send_animation_frames(Vec::new(), 12.0);
        server.poll(Duration::ZERO).unwrap();
        check(&b.read_until(S2C_IMAGE_CREATE), 1, 3, -1.5);
        assert!(b.nothing_pending());
    }

    #[test]
    fn image_animation_uses_the_client_image_id() {
        use super::super::animate::S2C_ANIMATE;
        use super::super::images::{Held, WireImage};
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        server.set_world(crate::net::wire::capture_world_for_tests());
        let addr = server.local_addr().unwrap();
        let mut a = MockClient::login(&mut server, addr);
        let conn = server.clients[0].conn_id;
        let target = ViewTarget { mob: 900, eye: 900, pos: Some((5, 5, 0)), dir: 2, view: (0, 0), eye_perspective: false, mob_mapped: true };
        assert!(server.bind_target(conn, target, None));
        server.poll(Duration::ZERO).unwrap();
        a.read_until(S2C_STAT_PANEL);

        // The client was sent this image in a 0x0033; animate() must use that
        // per-client id, not the VM object id, and DD writes a zero version.
        let mut held = Held::default();
        held.add(WireImage {
            object: 700, image_id: 23, appid: 3,
            loc_kind: 0, loc_id: 0xffff, vis: Vec::new(),
        });
        server.images.held.insert(conn, held);
        server.send_animation_frames(vec![anim_input(700, &[(1, b"X", b"Y")])], 10.0);
        server.poll(Duration::ZERO).unwrap();
        let frames = a.read_until(S2C_ANIMATE);
        assert_eq!(appearances(&frames).iter().map(|(_, b)| b.clone()).collect::<Vec<_>>(),
            vec![b"X".to_vec(), b"Y".to_vec()]);
        let body = &frames.last().unwrap().1;
        assert_eq!(body[0], 0x0d, "an image is named by ref type 0x0d");
        assert_eq!(&body[1..5], &23u32.to_le_bytes());
        assert_eq!(&body[5..7], &0u16.to_le_bytes());
    }

    #[test]
    fn verb_expansion_and_resolve_frames_reach_the_vm_queues() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let addr = server.local_addr().unwrap();
        let mut client = MockClient::login(&mut server, addr);
        let connection = server.clients[0].conn_id;

        // The real 0x0a40 shape for TG's Jump To Area: filter 0x000a, area
        // mask 0x100, own-mob src, no prior args, typed/picked text.
        let mut body = 0x0au16.to_le_bytes().to_vec();
        body.extend_from_slice(&0x100u32.to_le_bytes());
        body.push(0x02);
        body.extend_from_slice(&0x29u32.to_le_bytes());
        body.push(0);
        body.extend_from_slice(b"AI-Upload-Area\0");

        client.send(&mut server, C2S_VERB_EXPAND, &body);
        let expands = server.take_verb_expands();
        assert_eq!(expands.len(), 1);
        assert_eq!(expands[0].connection, connection);
        assert_eq!(expands[0].request.filter, 0x0a);
        assert_eq!(expands[0].request.type_mask, 0x100);
        assert_eq!((expands[0].request.src_kind, expands[0].request.src_ref), (2, 0x29));
        assert_eq!(expands[0].request.text, "AI-Upload-Area");
        assert!(server.take_verb_resolves().is_empty());

        client.send(&mut server, C2S_LIST_RESOLVE, &body);
        let resolves = server.take_verb_resolves();
        assert_eq!(resolves.len(), 1);
        assert_eq!(resolves[0].connection, connection);
        assert_eq!(resolves[0].request.text, "AI-Upload-Area");
        assert!(server.take_verb_expands().is_empty());

        // The VM-side answer must go back to the connection that asked, by
        // stable connection id rather than the VM client currently bound to it.
        let choices = vec!["AI-Upload-Area".to_owned()];
        let expected = input_choices(&choices);
        assert!(server.send_to_connection(connection, S2C_INPUT_CHOICES, &expected));
        server.poll(Duration::ZERO).unwrap();
        let frames = client.read_until(S2C_INPUT_CHOICES);
        assert_eq!(frames.last().unwrap(), &(S2C_INPUT_CHOICES, expected));

        let expected = input_resolved(0x04, 0x2a);
        assert!(server.send_to_connection(connection, S2C_INPUT_RESOLVED, &expected));
        server.poll(Duration::ZERO).unwrap();
        let frames = client.read_until(S2C_INPUT_RESOLVED);
        assert_eq!(frames.last().unwrap(), &(S2C_INPUT_RESOLVED, expected));
        assert!(!server.send_to_connection(connection + 1, S2C_INPUT_RESOLVED, &[]));

        // A truncated request is ignored instead of reaching the VM.
        client.send(&mut server, C2S_VERB_EXPAND, b"short");
        assert!(server.take_verb_expands().is_empty());
    }

    #[test]
    fn world_arg_expansion_and_plain_name_resolve_reach_the_vm_queues() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let addr = server.local_addr().unwrap();
        let mut client = MockClient::login(&mut server, addr);
        let connection = server.clients[0].conn_id;

        // Jump To Mob's `in world` mask, with a plain name as DD's 0x007c
        // popup sends it. The trailing NUL is optional in the stock frame.
        let mut body = 0x0001u32.to_le_bytes().to_vec();
        body.extend_from_slice(b"Assistant");
        client.send(&mut server, C2S_WORLD_ARG_EXPAND, &body);
        server.poll(Duration::from_millis(50)).unwrap();
        let expands = server.take_world_args();
        assert_eq!(expands.len(), 1);
        assert!(!expands[0].resolving);
        assert_eq!(expands[0].connection, connection);
        assert_eq!(expands[0].type_mask, 1);
        assert_eq!(expands[0].text, "Assistant");
        assert!(server.take_world_args().is_empty());

        body.push(0);
        client.send(&mut server, C2S_ATOM_ARG_RESOLVE, &body);
        assert!(server.take_world_args().is_empty());
        server.new_tick();
        server.poll(Duration::ZERO).unwrap();
        let resolves = server.take_world_args();
        assert_eq!(resolves.len(), 1);
        assert!(resolves[0].resolving);
        assert_eq!(resolves[0].connection, connection);
        assert_eq!(resolves[0].type_mask, 1);
        assert_eq!(resolves[0].text, "Assistant");
        assert!(server.take_world_args().is_empty());

        // A `.0x` ref still takes DD's immediate reply path.
        let mut ref_body = 0x0001u32.to_le_bytes().to_vec();
        ref_body.extend_from_slice(b"Assistant.0x3000123\0");
        client.send(&mut server, C2S_ATOM_ARG_RESOLVE, &ref_body);
        assert!(server.take_world_args().is_empty());
        server.poll(Duration::from_millis(50)).unwrap();
        let frames = client.read_until(S2C_INPUT_RESOLVED);
        assert_eq!(frames.last().unwrap().1, input_resolved(2, 0x123));
    }

    #[test]
    fn mock_client_handshake_login_and_resource_pull() {
        let data = vec![0x5a; 3000];
        let res = ResourceFile::new("icon.dmi", data.clone());
        let config = ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            resources: vec![res.clone()],
            ..ServerConfig::default()
        };
        let mut server = Server::bind(config).unwrap();
        let addr = server.local_addr().unwrap();
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        stream.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut reader = FrameReader::new();

        // 1. Unsequenced, unencrypted 0x0001 handshake.
        let hs = Handshake {
            proto: 516,
            field2: 276,
            field3: 0x1122_3344,
            extra1: (0x0694 << 16) | 7,
        };
        let base = session_key(&hs);
        stream.write_all(&encode_frame(C2S_HANDSHAKE, &hs.encode()).unwrap()).unwrap();
        server.poll(Duration::ZERO).unwrap();

        let reply = recv_handshake(&mut server, &mut stream, &mut reader);
        assert_eq!(reply.typ, S2C_HANDSHAKE);
        let plain = decrypt_body(&reply.payload, base).expect("handshake reply must decrypt under base key");
        assert!(plain.len() >= 11);
        let nonce = &plain[11..];
        let key = login_key(base, nonce);
        assert_eq!(key, base.wrapping_add(0x1357_9bdf));

        // 2. Sequenced, encrypted 0x1a login.
        stream
            .write_all(&encode_c2s(7, C2S_LOGIN, b"guest", key).unwrap())
            .unwrap();
        server.poll(Duration::ZERO).unwrap();

        let mut init_types = Vec::new();
        for _ in 0..8 {
            let f = recv_frame(&mut stream, &mut reader);
            let body = decrypt_body(&f.payload, key).unwrap();
            init_types.push(f.typ);
            if f.typ == S2C_RESLIST {
                assert_eq!(body.len(), 5);
                assert_eq!(le32(&body[..4]), Some(res.id));
                assert_eq!(body[4], res.kind);
            }
            if init_types.contains(&S2C_RESLIST)
                && init_types.contains(&S2C_CONFIG)
                && init_types.contains(&S2C_CLIENT_READY)
            {
                break;
            }
        }
        assert!(init_types.contains(&S2C_RESLIST), "{init_types:?}");
        assert!(init_types.contains(&S2C_CONFIG), "{init_types:?}");
        assert!(init_types.contains(&S2C_CLIENT_READY), "{init_types:?}");

        // The client's 0x00b7 after resource preload releases the rest of init.
        stream
            .write_all(&encode_c2s(7, C2S_PRODUCED, &[], key).unwrap())
            .unwrap();
        server.poll(Duration::ZERO).unwrap();
        let mut world_types = Vec::new();
        for _ in 0..25 {
            let f = recv_frame(&mut stream, &mut reader);
            let _ = decrypt_body(&f.payload, key).unwrap();
            world_types.push(f.typ);
            if f.typ == S2C_STAT_PANEL {
                break;
            }
        }
        assert_eq!(world_types.first(), Some(&S2C_RESOURCE), "{world_types:?}");
        assert!(world_types.contains(&S2C_SELFREF), "{world_types:?}");
        assert!(world_types.contains(&S2C_MAPGRID), "{world_types:?}");
        assert!(world_types.contains(&S2C_TURFGRID), "{world_types:?}");
        assert!(world_types.contains(&S2C_WORLDSTATE), "{world_types:?}");
        assert_eq!(world_types.last(), Some(&S2C_STAT_PANEL), "{world_types:?}");

        // 3. Declare ordinal 0, then answer the offer's pull requests.
        stream
            .write_all(&encode_c2s(8, C2S_RESDECLARE, &0u32.to_le_bytes(), key).unwrap())
            .unwrap();
        server.poll(Duration::ZERO).unwrap();

        let offer = recv_frame(&mut stream, &mut reader);
        assert_eq!(offer.typ, S2C_RESOURCE);
        let offer_body = decrypt_body(&offer.payload, key).unwrap();
        assert_eq!(le32(&offer_body[..4]), Some(res.id));
        assert_eq!(le32(&offer_body[8..12]), Some(0)); // packet 0 = offer
        let total = le32(&offer_body[12..16]).unwrap();
        assert!(total > 1);
        assert_eq!(&offer_body[22..22 + "resources".len()], b"resources");
        assert_eq!(&offer_body[32..32 + "##action=load_rsc".len()], b"##action=load_rsc");

        let expected = build_bundle(&[BundleFile {
            id: res.id,
            kind: res.kind,
            name: res.name.clone(),
            data: data.clone(),
        }]);
        let mut reassembled = Vec::new();
        for pkt in 1..total {
            stream
                .write_all(&encode_c2s(8 + pkt as u16, C2S_RESOURCE, &make_pull(res.id, pkt), key).unwrap())
                .unwrap();
            server.poll(Duration::ZERO).unwrap();
            let f = recv_frame(&mut stream, &mut reader);
            assert_eq!(f.typ, S2C_RESOURCE);
            let body = decrypt_body(&f.payload, key).unwrap();
            assert_eq!(le32(&body[..4]), Some(res.id));
            assert_eq!(le32(&body[8..12]), Some(pkt));
            assert_eq!(le32(&body[12..16]), Some(total));
            reassembled.extend_from_slice(&body[20..]);
        }
        assert_eq!(reassembled, expected);

        // A runtime browse_rsc must announce its new resource with 0x000e
        // before the 0x00fe record, or the client never declares the ordinal.
        let dynamic_data = vec![0xa5; 256];
        let file = ResourceFile::new("tgui.bundle.js", dynamic_data.clone());
        let ordinal = server.add_dynamic_resource(&file);
        server.send_browse_rsc(&[], ordinal, &file.name);
        server.poll(Duration::ZERO).unwrap();

        let declaration = recv_frame(&mut stream, &mut reader);
        assert_eq!(declaration.typ, S2C_RESLIST);
        assert_eq!(
            decrypt_body(&declaration.payload, key).unwrap(),
            res_list(&[(file.id, file.kind)])
        );
        let named = recv_frame(&mut stream, &mut reader);
        assert_eq!(named.typ, S2C_BROWSE_RSC);
        let named_body = decrypt_body(&named.payload, key).unwrap();
        assert_eq!(le32(&named_body[..4]), Some(ordinal));
        assert_eq!(&named_body[4..], b"tgui.bundle.js\0");

        let mut seq = 8 + total as u16;
        stream
            .write_all(&encode_c2s(seq, C2S_RESDECLARE, &ordinal.to_le_bytes(), key).unwrap())
            .unwrap();
        seq += 1;
        server.poll(Duration::ZERO).unwrap();

        let offer = recv_frame(&mut stream, &mut reader);
        assert_eq!(offer.typ, S2C_RESOURCE);
        let offer_body = decrypt_body(&offer.payload, key).unwrap();
        let rid = le32(&offer_body[..4]).unwrap();
        assert_eq!(rid, file.id);
        let dynamic_total = le32(&offer_body[12..16]).unwrap();
        let mut reassembled = Vec::new();
        for pkt in 1..dynamic_total {
            stream
                .write_all(&encode_c2s(seq, C2S_RESOURCE, &make_pull(rid, pkt), key).unwrap())
                .unwrap();
            seq += 1;
            server.poll(Duration::ZERO).unwrap();
            let f = recv_frame(&mut stream, &mut reader);
            let body = decrypt_body(&f.payload, key).unwrap();
            reassembled.extend_from_slice(&body[20..]);
        }
        assert_eq!(
            reassembled,
            build_bundle(&[BundleFile {
                id: file.id,
                kind: file.kind,
                name: file.name.clone(),
                data: dynamic_data,
            }])
        );

        // A resource first sent to another client (or before this one
        // connected) never reached this connection's list. The next browse_rsc
        // that names a later ordinal must append both entries, in order, so the
        // client's numbering matches the server's.
        let other = ResourceFile::new("other.png", vec![0x11; 64]);
        server.add_dynamic_resource(&other);
        server.send_browse_rsc(&[0xdead_beef], ordinal + 1, &other.name);
        let later = ResourceFile::new("later.css", vec![0x22; 64]);
        let later_ordinal = server.add_dynamic_resource(&later);
        assert_eq!(later_ordinal, ordinal + 2);
        server.send_browse_rsc(&[], later_ordinal, &later.name);
        server.poll(Duration::ZERO).unwrap();
        let catch_up = recv_frame(&mut stream, &mut reader);
        assert_eq!(catch_up.typ, S2C_RESLIST);
        assert_eq!(
            decrypt_body(&catch_up.payload, key).unwrap(),
            res_list(&[(other.id, other.kind), (later.id, later.kind)])
        );
        let named = recv_frame(&mut stream, &mut reader);
        assert_eq!(named.typ, S2C_BROWSE_RSC);
        assert_eq!(le32(&decrypt_body(&named.payload, key).unwrap()[..4]), Some(later_ordinal));
    }

    #[test]
    fn z_only_growth_leaves_clients_on_lower_levels_undisturbed() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let mut world = crate::net::wire::capture_world_for_tests();
        world.width = 60;
        world.height = 60;
        world.depth = 1;
        world.turf_ids = vec![vec![1; 3600]].into();
        world.turf_appids = vec![vec![2; 3600]].into();
        world.turf_area_index = vec![vec![0; 3600]].into();
        world.refs.assign(Table::Obj, 1, 0, 1);
        world.refs.reserve(Table::Mob, 0, 2);
        server.set_world(world);
        let addr = server.local_addr().unwrap();
        let mut a = MockClient::login(&mut server, addr);
        let conn = server.clients[0].conn_id;
        let target = ViewTarget { mob: 900, eye: 900, pos: Some((20, 20, 0)), dir: 2, view: (0, 0), eye_perspective: false, mob_mapped: true };
        assert!(server.bind_target(conn, target, None));
        server.poll(Duration::ZERO).unwrap();
        a.read_until(S2C_STAT_PANEL);
        assert!(server.clients[0].view_sent.is_some());
        let saved_view = server.clients[0].view_sent.clone();

        // Growing maxz only: no 0x003e sent, client keeps its view_sent and cache.
        let level0_ptr = server.world.as_ref().unwrap().turf_appids[0].as_ptr();
        assert!(server.world.as_mut().unwrap().resize_grid(60, 60, 2));
        server.notify_world_resize((60, 60), 1);
        assert_eq!(server.world.as_ref().unwrap().turf_appids[0].as_ptr(), level0_ptr);
        assert!(server.clients[0].view_sent.is_some());
        assert!(server.clients[0].out.is_empty());

        // Shrinking maxz below a client's z invalidates only that client.
        server.clients[0].player_z = 1;
        server.clients[0].cache = Some((0, 0, 1, 27, 27));
        assert!(server.world.as_mut().unwrap().resize_grid(60, 60, 1));
        server.notify_world_resize((60, 60), 2);
        assert!(server.clients[0].view_sent.is_none());
        assert!(server.clients[0].cache.is_none());

        // Single-axis width growth away from the edge sends 0x003e without
        // forcing a 0x0061 resync; dual-axis growth sends 0x003e + 0x0012 + 0x0020 + 0x0008 + 0x0007.
        server.clients[0].player_z = 0;
        server.clients[0].cache = Some((7, 7, 0, 27, 27));
        server.clients[0].view_sent = saved_view;
        assert!(server.world.as_mut().unwrap().resize_grid(70, 60, 1));
        server.notify_world_resize((60, 60), 1);
        assert!(server.clients[0].view_sent.is_some());
        let key = server.clients[0].key.unwrap();
        let single_frames = decode_queued_frames(&server.clients[0].out.to_vec(), key);
        assert_eq!(single_frames.iter().map(|(t, _)| *t).collect::<Vec<_>>(), vec![0x003e]);
        assert!(server.clients[0].pending_resize_ready);
        server.clients[0].out.clear();

        // Dual-axis growth in one tick sends 0x003e + 0x0012 + 0x0020 + 0x0008 + 0x0007 (not 0x0061).
        assert!(server.world.as_mut().unwrap().resize_grid(80, 70, 1));
        server.notify_world_resize((70, 60), 1);
        assert!(server.clients[0].view_sent.is_some());
        let dual_frames = decode_queued_frames(&server.clients[0].out.to_vec(), key);
        let dual_types: Vec<u16> = dual_frames.iter().map(|(t, _)| *t).collect();
        assert_eq!(
            dual_types,
            vec![0x003e, S2C_MAPGRID_RESIZE, S2C_TURFGRID, S2C_INVIEW, S2C_WORLDSTATE]
        );
        assert_eq!(dual_frames[3].1, EMPTY_TABLE_BODY);
        assert_eq!(dual_frames[4].1, EMPTY_TABLE_BODY);
    }

    fn decode_queued_frames(bytes: &[u8], key: u32) -> Vec<(u16, Vec<u8>)> {
        let mut reader = FrameReader::new();
        reader.feed(bytes);
        let mut out = Vec::new();
        while let Some(f) = reader.next().unwrap() {
            let body = decrypt_body(&f.payload, key).unwrap();
            out.push((f.typ, body));
        }
        out
    }

    #[test]
    fn finding1_resdeclare_dedups_shares_buffers_and_allows_one_per_wave() {
        let resources: Vec<ResourceFile> = (0u8..4)
            .map(|i| ResourceFile::new(&format!("r{i}.dmi"), vec![0x30 + i; 64 * 1024]))
            .collect();
        let expected_ptrs: Vec<*const u8> = resources.iter().map(|r| r.data.as_ptr()).collect();
        let config = ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            resources: resources.clone(),
            ..ServerConfig::default()
        };
        let mut server = Server::bind(config).unwrap();
        let (mut c, _peer) = loopback_client();
        let key = 0x4242_1111;
        c.phase = Phase::Active;
        c.key = Some(key);
        c.skin_sent = true;
        c.res_listed = true;
        c.res_sent = resources.len();
        c.res_decl_credits = 1;
        c.apply_limits(&server.config.client_limits);
        server.clients.push(c);

        // Hostile declaration: 10,000 repeated entries across 4 resources (before fix:
        // copied 10,000 * 64 KiB = 640 MiB twice into per-link heap buffers).
        let mut body = Vec::with_capacity(10_000 * 4);
        for i in 0u32..10_000 {
            body.extend_from_slice(&(i % 4).to_le_bytes());
        }
        server.on_command(0, C2S_RESDECLARE, &body).unwrap();

        assert_eq!(server.clients[0].drops.ids_truncated, 10_000 - 4);
        assert_eq!(server.clients[0].res_decl_credits, 0);
        assert_eq!(server.clients[0].transfers.len(), 1);
        let rid = resources[0].id;
        let transfer = server.clients[0].transfers.get(&rid).unwrap();
        match &transfer.payload {
            TransferPayload::Bundle(stream) => {
                assert_eq!(stream.file_count(), 4);
                assert_eq!(stream.file_ptrs(), expected_ptrs);
                assert!(
                    stream.owned_metadata_bytes() < 2048,
                    "bundle must not copy payload bytes; metadata={}",
                    stream.owned_metadata_bytes()
                );
            }
            TransferPayload::File { .. } => panic!("expected zero-copy BundleStream"),
        }

        // Pull packet 1 and confirm byte parity with build_bundle of the 4 unique files.
        server.clients[0].out.clear();
        server.on_command(0, C2S_RESOURCE, &make_pull(rid, 1)).unwrap();
        let frames = decode_queued_frames(&server.clients[0].out.to_vec(), key);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].0, S2C_RESOURCE);
        let expected_bundle = build_bundle(
            &resources
                .iter()
                .map(|r| BundleFile { id: r.id, kind: r.kind, name: r.name.clone(), data: r.data.to_vec() })
                .collect::<Vec<_>>(),
        );
        assert_eq!(&frames[0].1[20..], expected_bundle.as_slice());

        // Second declaration without a new S2C_RESLIST wave is refused.
        server.clients[0].out.clear();
        let repeat_body: Vec<u8> = (0u32..4).flat_map(|i| i.to_le_bytes()).collect();
        server.on_command(0, C2S_RESDECLARE, &repeat_body).unwrap();
        assert_eq!(server.clients[0].drops.res_declare_refused, 1);
        assert!(server.clients[0].out.is_empty());

        // A dynamic browse_rsc wave grants one fresh credit; already-declared
        // ordinals remain deduplicated while the new ordinal is served.
        let dyn_file = ResourceFile::new("dyn.js", vec![0x77; 128]);
        let dyn_ord = server.add_dynamic_resource(&dyn_file);
        server.send_browse_rsc(&[], dyn_ord, &dyn_file.name);
        assert_eq!(server.clients[0].res_decl_credits, 1);
        server.clients[0].out.clear();
        let mut wave2 = Vec::new();
        wave2.extend_from_slice(&0u32.to_le_bytes()); // already declared
        wave2.extend_from_slice(&dyn_ord.to_le_bytes());
        server.on_command(0, C2S_RESDECLARE, &wave2).unwrap();
        assert_eq!(server.clients[0].res_decl_credits, 0);
        let transfer2 = server.clients[0].transfers.get(&dyn_file.id).unwrap();
        match &transfer2.payload {
            TransferPayload::Bundle(stream) => assert_eq!(stream.file_count(), 1),
            _ => panic!("expected bundle"),
        }
    }

    #[test]
    fn slow_first_join_drains_large_bundle_and_waiting_offers() {
        let mut resource = ResourceFile::new("resource.dmi", vec![42; 1024 * 1024]);
        let mut resources = Vec::new();
        for id in 1..=200 {
            resource.id = id;
            resources.push(resource.clone());
        }
        let config = ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            resources,
            client_limits: ClientLimits { max_active_transfers: 1, ..Default::default() },
            ..Default::default()
        };
        let mut server = Server::bind(config).unwrap();
        let (mut c, _peer) = loopback_client();
        c.phase = Phase::Active;
        c.skin_sent = true;
        c.key = Some(13);
        c.vm_client = Some(7);
        c.res_decl_credits = 2;
        c.res_sent = 200;
        server.clients.push(c);
        server.answer_declaration(0, &(0..199).collect::<Vec<_>>());
        server.answer_declaration(0, &[199]);
        assert_eq!(server.clients[0].waiting_offers.len(), 1);
        let (total, bundle_len) = {
            let t = &server.clients[0].transfers[&1];
            (t.total, t.payload.len())
        };
        // The next legal pull cannot fit yet. It survives the partial write.
        let c = &mut server.clients[0];
        c.out.clear();
        let cap = c.out_queue_cap;
        c.out.extend_from_slice(&vec![0; cap - 1024]);
        server.receive_command(0, C2S_RESOURCE, make_pull(1, 1)).unwrap();
        assert!(server.clients[0].intake.blocked());
        server.clients[0].out.consume(512);
        server.service_pending(0).unwrap();
        assert!(server.clients[0].intake.blocked());
        server.clients[0].out.clear();
        server.service_pending(0).unwrap();
        assert!(!server.clients[0].intake.blocked());
        let mut payload_bytes = 0;
        for pkt in 1..total {
            if pkt > 1 {
                server.receive_command(0, C2S_RESOURCE, make_pull(1, pkt)).unwrap();
            }
            let c = &mut server.clients[0];
            assert!(!c.out_overflow && c.total_queued_bytes() <= cap);
            let len = decode_queued_frames(&c.out.to_vec(), 13)[0].1.len() - 20;
            payload_bytes += len;
            c.out.clear();
            if pkt == 1 {
                let later = Instant::now() + Duration::from_secs(95);
                assert_eq!(c.expire_transfers(later, Duration::from_secs(60)), 0);
            }
        }
        assert_eq!(payload_bytes, bundle_len);
        let c = &mut server.clients[0];
        c.resume_offers(1);
        assert!(c.waiting_offers.is_empty() && c.transfers.contains_key(&200));
        let later = Instant::now() + Duration::from_secs(61);
        assert_eq!(c.expire_transfers(later, Duration::from_secs(60)), 1);
        server.answer_declaration(0, &[199]);
        let last = &server.clients[0].transfers[&200];
        let (total, expected) = (last.total, last.payload.len());
        let mut received = 0;
        for pkt in 1..total {
            server.clients[0].out.clear();
            server.receive_command(0, C2S_RESOURCE, make_pull(200, pkt)).unwrap();
            let frames = decode_queued_frames(&server.clients[0].out.to_vec(), 13);
            received += frames[0].1.len() - 20;
        }
        assert_eq!(received, expected);
        assert!(server.clients[0].transfers.is_empty());
        assert!(!server.clients[0].out_overflow);
    }

    #[test]
    fn file_export_completes_on_its_own_client_result() {
        let mut server = Server::bind(ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..Default::default() }).unwrap();
        let addr = server.local_addr().unwrap();
        let _peer = MockClient::login(&mut server, addr);
        let conn = server.clients[0].conn_id;
        server.file_requests.insert((conn + 1, 0), (123, 41, Instant::now()));
        server.file_requests.insert((conn, 0), (123, 42, Instant::now()));
        let cached = Writer::new().u32le(123).u32le(0).u8(1).finish();
        server.on_command(0, C2S_RESOURCE, &cached).unwrap();
        assert!(server.take_prompt_replies().is_empty());
        let done = Writer::new().u32le(0).u8(1).u8(0).finish();
        server.on_command(0, C2S_FILE_RESULT, &done).unwrap();
        let replies = server.take_prompt_replies();
        assert_eq!(replies.len(), 1);
        assert_eq!((replies[0].id, &replies[0].answer), (42, &PromptAnswer::Num(1.)));
        assert!(server.file_requests.contains_key(&(conn + 1, 0)));
    }

    #[test]
    fn pushed_packets_release_their_charge_and_same_id_offers_wait() {
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            client_limits: ClientLimits { max_out_queue_bytes: FILE_PACKET * 2 + 2048, ..Default::default() },
            ..Default::default()
        }).unwrap();
        let (mut c, _peer) = loopback_client();
        c.phase = Phase::Active;
        c.skin_sent = true;
        c.vm_client = Some(7);
        c.key = Some(42);
        server.clients.push(c);
        server.send_file(&[7], 12, 0, "a", "", vec![3; 2 * FILE_PACKET], None);
        server.send_file(&[7], 12, 0, "b", "", vec![4; 8], None);
        assert_eq!(server.clients[0].waiting_offers.len(), 1);
        for pkt in [2, 1] {
            server.clients[0].out.clear();
            server.receive_command(0, C2S_RESOURCE, make_pull(12, pkt)).unwrap();
            assert!(!server.clients[0].out_overflow);
            let data = decode_queued_frames(&server.clients[0].out.to_vec(), 42);
            assert_eq!(data[0].1[20..], vec![3; FILE_PACKET]);
        }
        let c = &mut server.clients[0];
        c.resume_offers(64);
        assert_eq!(c.pushed_transfer_bytes, 8);
        c.out.clear();
        server.receive_command(0, C2S_RESOURCE, make_pull(12, 1)).unwrap();
        assert_eq!(server.clients[0].pushed_transfer_bytes, 0);
        assert_eq!(decode_queued_frames(&server.clients[0].out.to_vec(), 42)[0].1[20..], [4; 8]);
    }

    #[test]
    fn finding2_out_queue_fifo_and_shrink_without_front_shift() {
        let mut q = OutQueue::new();
        let mut expected = Vec::new();
        let mut actual = Vec::new();
        for i in 0u32..256 {
            let chunk: Vec<u8> = (0..1024).map(|j| ((i as usize + j) & 0xff) as u8).collect();
            q.extend_from_slice(&chunk);
            expected.extend_from_slice(&chunk);
            let mut want = 377usize;
            while want > 0 && !q.is_empty() {
                let s = q.front_slice();
                let take = s.len().min(want);
                actual.extend_from_slice(&s[..take]);
                q.consume(take);
                want -= take;
            }
        }
        while !q.is_empty() {
            let s = q.front_slice();
            let take = s.len().min(509);
            actual.extend_from_slice(&s[..take]);
            q.consume(take);
        }
        assert_eq!(actual, expected);
        assert!(q.is_empty());
        assert!(q.buf.capacity() <= 64 * 1024);
    }

    #[test]
    fn finding2_out_queue_cap_ends_stalled_link_and_bounds_memory() {
        assert_eq!(ClientLimits::default().max_out_queue_bytes, 8 * 1024 * 1024);
        let mut limits = ClientLimits::default();
        limits.max_out_queue_bytes = 64 * 1024;
        let config = ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            client_limits: limits,
            ..ServerConfig::default()
        };
        let mut server = Server::bind(config).unwrap();
        let addr = server.local_addr().unwrap();
        let _stalled = MockClient::login(&mut server, addr);
        let conn = server.clients[0].conn_id;
        server.clients[0].skin_sent = true;

        // Queue 200 * 2 KiB (~400 KiB) without the peer reading.
        let payload = vec![b'A'; 2048];
        for _ in 0..200 {
            server.clients[0].send(S2C_OUTPUT, &payload);
        }
        assert!(server.clients[0].out_overflow);
        assert!(
            server.clients[0].total_queued_bytes() <= 64 * 1024,
            "queued bytes {} exceeded 64 KiB cap",
            server.clients[0].total_queued_bytes()
        );

        server.poll(Duration::ZERO).unwrap();
        assert!(server.clients.is_empty(), "stalled link over cap must be ended");
        assert!(server.take_closed_connections().contains(&conn));
    }

    #[test]
    fn finding2_transfer_pull_refuses_repeats_and_amplification_capped() {
        let big = ResourceFile::new("big.dmi", vec![0x41; 600 * 1024]);
        let mut verb_definitions = HashMap::new();
        for id in 1u32..=4 {
            let mut def = vec![0u8; 64];
            def[..4].copy_from_slice(&id.to_le_bytes());
            verb_definitions.insert(id, def);
        }
        let mut limits = ClientLimits::default();
        limits.appearance_resends_per_sec = 10;
        limits.appearance_resend_burst = 4;
        let config = ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            resources: vec![big.clone()],
            verb_definitions,
            client_limits: limits,
            ..ServerConfig::default()
        };
        let mut server = Server::bind(config).unwrap();
        let mut world = crate::net::wire::capture_world_for_tests();
        for appid in 100u32..125 {
            let mut body = appid.to_le_bytes().to_vec();
            body.extend_from_slice(&[0u8; 40]);
            world.set_appearance_body(appid, body);
        }
        server.set_world(world);

        let (mut c, _peer) = loopback_client();
        let key = 0x5555_2222;
        c.phase = Phase::Active;
        c.key = Some(key);
        c.skin_sent = true;
        c.res_listed = true;
        c.res_sent = 1;
        c.res_decl_credits = 1;
        c.apply_limits(&server.config.client_limits);
        server.clients.push(c);

        // Part A: Transfer packet repeats are refused (0 bytes queued instead of 20 * 512 KiB).
        server.on_command(0, C2S_RESDECLARE, &0u32.to_le_bytes()).unwrap();
        server.clients[0].out.clear();
        server.on_command(0, C2S_RESOURCE, &make_pull(big.id, 1)).unwrap();
        assert!(server.clients[0].out.len() > 500 * 1024);
        server.clients[0].out.clear();
        for _ in 0..20 {
            server.on_command(0, C2S_RESOURCE, &make_pull(big.id, 1)).unwrap();
        }
        assert_eq!(server.clients[0].out.len(), 0);
        assert_eq!(server.clients[0].drops.res_pull_repeat, 20);
        // Pulling packet 2 completes and removes the transfer.
        server.on_command(0, C2S_RESOURCE, &make_pull(big.id, 2)).unwrap();
        assert!(!server.clients[0].out.is_empty());
        assert!(server.clients[0].transfers.is_empty());

        // One definition per ID in a batch. A later cache miss can fetch it again.
        server.clients[0].out.clear();
        let verb_spam: Vec<u8> = std::iter::repeat_n(1u32, 500)
            .flat_map(|id| id.to_le_bytes())
            .collect();
        server.receive_command(0, C2S_VERB_REQUEST, verb_spam).unwrap();
        let verb_frames = decode_queued_frames(&server.clients[0].out.to_vec(), key);
        assert_eq!(verb_frames.len(), 1);
        assert_eq!(verb_frames[0].0, 0x0011);
        server.clients[0].out.clear();
        server.receive_command(0, C2S_VERB_REQUEST, 1u32.to_le_bytes().to_vec()).unwrap();
        assert_eq!(decode_queued_frames(&server.clients[0].out.to_vec(), key), verb_frames);

        // Part C: C2S_APPEARANCE_REQUEST deduplicates within a frame and enforces token bucket.
        server.clients[0].out.clear();
        let dup_app: Vec<u8> = std::iter::repeat_n(100u32, 100)
            .flat_map(|id| id.to_le_bytes())
            .collect();
        server.receive_command(0, C2S_APPEARANCE_REQUEST, dup_app).unwrap();
        let app_frames = decode_queued_frames(&server.clients[0].out.to_vec(), key);
        assert_eq!(app_frames.len(), 1, "100 duplicate appids must send once");

        server.clients[0].out.clear();
        let flood_apps: Vec<u8> = (101u32..121)
            .flat_map(|id| id.to_le_bytes())
            .collect();
        server.receive_command(0, C2S_APPEARANCE_REQUEST, flood_apps).unwrap();
        let flood_frames = decode_queued_frames(&server.clients[0].out.to_vec(), key);
        assert_eq!(flood_frames.len(), 3, "burst 4 minus 1 used leaves 3 replies");
        assert!(server.clients[0].intake.blocked());
        server.clients[0].appearance_resend_bucket = TokenBucket::new(10, 20);
        server.service_pending(0).unwrap();
        assert!(!server.clients[0].intake.blocked());
        assert_eq!(decode_queued_frames(&server.clients[0].out.to_vec(), key).len(), 20);
    }

    #[test]
    fn finding9_poll_and_area_queries_cap_ids_dedup_and_use_maps() {
        let config = ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            ..ServerConfig::default()
        };
        let mut server = Server::bind(config).unwrap();
        let mut world = crate::net::wire::capture_world_for_tests();
        let mut areas = Vec::new();
        for id in 0u32..120 {
            let appid = 200 + id;
            let mut body = appid.to_le_bytes().to_vec();
            body.extend_from_slice(&[0u8; 32]);
            world.set_appearance_body(appid, body);
            areas.push((id, appid));
        }
        world.area_appids = areas.into();
        server.set_world(world);

        let (mut c, _peer) = loopback_client();
        let key = 0x7777_1111;
        c.phase = Phase::Active;
        c.key = Some(key);
        c.skin_sent = true;
        c.apply_limits(&server.config.client_limits);
        let placements: Vec<_> = (0u32..120)
            .map(|i| super::super::wire::WireHudPlacement {
                object_id: 5000 + i,
                ref_id: i,
                key: 1,
                ver: 1,
                appid: 200 + i,
                kind: 2,
                icon: 0,
            })
            .collect();
        c.set_hud(Arc::new(WireHud { placements, appearances: Vec::new() }));
        assert_eq!(c.resolve_ref(Table::Obj, 77), Some(5077));
        server.clients.push(c);

        // The first service answers 4,096 IDs. The rest survive across polls.
        let area_body: Vec<u8> = (0u32..10_000).flat_map(|id| id.to_le_bytes()).collect();
        server.receive_command(0, C2S_AREA_QUERY, area_body).unwrap();
        assert!(server.clients[0].intake.blocked());
        let frames = decode_queued_frames(&server.clients[0].out.to_vec(), key);
        let area_answers = frames
            .iter()
            .filter(|(t, _)| *t == S2C_AREA_APPEARANCE || *t == S2C_AREA_GONE)
            .count();
        assert_eq!(area_answers, 4096);
        for _ in 0..2 { server.service_pending(0).unwrap(); }
        assert!(!server.clients[0].intake.blocked());
        let areas: Vec<_> = decode_queued_frames(&server.clients[0].out.to_vec(), key)
            .into_iter()
            .filter(|(typ, _)| matches!(*typ, S2C_AREA_APPEARANCE | S2C_AREA_GONE))
            .map(|(_, body)| le32(&body[..4]).unwrap()).collect();
        assert_eq!(areas, (0..10_000).collect::<Vec<_>>());

        // Duplicate area IDs in one frame are deduplicated.
        server.clients[0].out.clear();
        let dup_areas: Vec<u8> = std::iter::repeat_n(5u32, 500)
            .flat_map(|id| id.to_le_bytes())
            .collect();
        server.receive_command(0, C2S_AREA_QUERY, dup_areas).unwrap();
        let dup_frames = decode_queued_frames(&server.clients[0].out.to_vec(), key);
        let dup_answers = dup_frames
            .iter()
            .filter(|(t, _)| *t == S2C_AREA_APPEARANCE)
            .count();
        assert_eq!(dup_answers, 1);

        // HUD refs resolve through the index and all unknown refs get their release.
        server.clients[0].out.clear();
        let poll_body: Vec<u8> = (0u32..10_000).flat_map(|id| id.to_le_bytes()).collect();
        server.receive_command(0, C2S_POLL_OBJS, poll_body).unwrap();
        for _ in 0..2 { server.service_pending(0).unwrap(); }
        assert!(!server.clients[0].intake.blocked());
        assert_eq!(server.clients[0].drops.ids_truncated, 0);
        let poll_frames = decode_queued_frames(&server.clients[0].out.to_vec(), key);
        let binds = poll_frames.iter().filter(|(t, _)| *t == S2C_OBJBIND).count();
        let gone_ids: usize = poll_frames
            .iter()
            .filter(|(t, _)| *t == S2C_OBJ_GONE)
            .map(|(_, b)| b.len() / 4)
            .sum();
        assert_eq!(binds, 120);
        assert_eq!(gone_ids, 10_000 - 120);
    }

    #[test]
    fn eighty_loopback_players_have_independent_default_budgets() {
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(), ..Default::default()
        }).unwrap();
        let addr = server.local_addr().unwrap();
        let _peers: Vec<_> = (0..80).map(|_| MockClient::login(&mut server, addr)).collect();
        for link in &mut server.clients {
            let frame = encode_c2s(1, C2S_TOPIC, b"n=1", link.key.unwrap()).unwrap();
            link.reader.feed(&frame.repeat(33));
        }
        server.poll(Duration::ZERO).unwrap();
        let mut counts = HashMap::new();
        for t in server.take_topics() { *counts.entry(t.connection).or_insert(0) += 1; }
        assert_eq!(counts.len(), 80);
        assert!(counts.values().all(|&n| n == 32));
        // The VM advances just after polling. Actions it is about to dispatch
        // count in the new tick even if it polls again before the next deadline.
        server.advance_tick_after_poll();
        server.poll(Duration::ZERO).unwrap();
        assert!(server.take_topics().is_empty());
        server.advance_tick_after_poll();
        server.poll(Duration::ZERO).unwrap();
        let resumed: HashSet<_> = server.take_topics().into_iter().map(|t| t.connection).collect();
        assert_eq!(resumed, counts.into_keys().collect());
    }

    #[test]
    fn admitted_header_and_exact_size_topic_use_wire_lengths() {
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(), ..Default::default()
        }).unwrap();
        let addr = server.local_addr().unwrap();
        let _peer = MockClient::login(&mut server, addr);
        let link = &mut server.clients[0];
        let key = link.key.unwrap();
        let mut href = vec![b'x'; 65536];
        href.push(0);
        link.reader.feed(&encode_c2s(1, C2S_TOPIC, &href, key).unwrap());
        server.poll(Duration::ZERO).unwrap();
        assert_eq!(server.take_topics()[0].href.len(), 65536);
        // Sequence + extended header, with no body delivered.
        let mut header = vec![0, 2, 0, 0xa0, 0, 6];
        header.extend(C2S_TOPIC.to_be_bytes());
        header.extend(65539u32.to_be_bytes());
        server.clients[0].reader.feed(&header);
        server.poll(Duration::ZERO).unwrap();
        assert!(server.clients.is_empty());
    }

    #[test]
    fn map_plan_reserves_ui_before_cloning_or_pushing_files() {
        let (mut client, _peer) = loopback_client();
        client.key = Some(321);
        client.out_queue_cap = 4096;
        client.out.extend_from_slice(&[1; 2000]);
        client.begin_map();
        client.send(S2C_OUTPUT, &[2; 1500]);
        assert_eq!(client.total_queued_bytes(), 3505);
        client.send(S2C_OUTPUT, &[3; 700]);
        assert!(client.out_overflow && client.plan.as_ref().unwrap().original.out_overflow);
        assert_eq!(client.plan.as_ref().unwrap().reserved_frames, 1505);
    }

    #[test]
    fn lag_burst_preserves_actions_and_other_links_keep_running() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..Default::default() };
        let mut server = Server::bind(config).unwrap();
        let addr = server.local_addr().unwrap();
        let _first = MockClient::login(&mut server, addr);
        let _second = MockClient::login(&mut server, addr);
        server.clients[0].vm_client = Some(7);
        server.clients[1].vm_client = Some(8);
        let key = server.clients[0].key.unwrap();
        let mut wire = Vec::new();
        let mut push = |typ, body: &[u8]| wire.extend(encode_c2s(1, typ, body, key).unwrap());
        let mut click = vec![3, 0, 0xff, 0xff, 3, 13, 0, 24, 0, 3, 0, 3, 13, 0, 24, 0];
        click.extend_from_slice(b"\x02main.map\0\x02left=1\0");
        let mut vlist = 10u16.to_le_bytes().to_vec();
        vlist.extend_from_slice(&[0, 1, 0, 0, 2, 1, 0, 0, 0, 0, b'A', 0]);
        for i in 0..100 { push(C2S_TOPIC, format!("n={i}\0").as_bytes()); }
        for _ in 0..150 { push(C2S_INPUT, &click); }
        for _ in 0..50 { push(C2S_VERB_EXPAND, &vlist); }
        for _ in 0..20 { push(C2S_STAT_TAB, &[1, 0, 7, b'A', 0]); }
        for _ in 0..100 { push(C2S_INPUT, &[0, 0, 2]); }
        server.clients[0].reader.feed(&wire);
        let peer_key = server.clients[1].key.unwrap();
        server.clients[1].reader.feed(&encode_c2s(1, C2S_TOPIC, b"peer", peer_key).unwrap());
        let mut topics = Vec::new();
        let mut totals = [0; 4];
        for tick in 0..20 {
            if tick > 0 { server.new_tick(); }
            server.poll(Duration::ZERO).unwrap();
            let mut batch = server.take_topics();
            if tick == 0 {
                assert_eq!(batch.len(), 33);
                assert_eq!(batch.pop().unwrap().href, "peer");
            }
            assert!(batch.len() <= 32);
            topics.extend(batch.into_iter().map(|t| t.href));
            let counts = [server.take_mouse().len(), server.take_verb_expands().len(),
                server.take_stat_tabs().len(), server.take_commands().len()];
            for ((total, n), budget) in totals.iter_mut().zip(counts).zip([64, 16, 4, 64]) {
                assert!(n <= budget);
                *total += n;
            }
        }
        assert_eq!(topics, (0..100).map(|i| format!("n={i}")).collect::<Vec<_>>());
        assert_eq!(totals, [150, 50, 20, 100]);
        assert!(!server.clients[0].intake.blocked());
    }

    #[test]
    fn finding14_transfers_expire_pushed_files_and_pending_ui_count_against_cap_and_disconnect_cleans_up() {
        // Part A: Unpulled transfer expires after 60 s.
        let config = ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            ..ServerConfig::default()
        };
        let mut server = Server::bind(config).unwrap();
        let addr = server.local_addr().unwrap();
        let _peer = MockClient::login(&mut server, addr);
        server.clients[0].vm_client = Some(42);
        server.clients[0].skin_sent = true;
        server.send_file(&[42], 0x9999, 0, "notes.txt", "##action=ftp", vec![0x61; 4096], None);
        assert_eq!(server.clients[0].transfers.len(), 1);
        assert_eq!(server.clients[0].pushed_transfer_bytes, 4096);
        server.clients[0].transfers.get_mut(&0x9999).unwrap().last_activity =
            Instant::now() - Duration::from_secs(61);
        server.poll(Duration::ZERO).unwrap();
        assert!(server.clients[0].transfers.is_empty());
        assert_eq!(server.clients[0].pushed_transfer_bytes, 0);
        assert_eq!(server.clients[0].drops.transfer_expired, 1);

        // Part C: Disconnect clears all per-connection maps.
        let conn = server.clients[0].conn_id;
        server.prompts.insert(
            1,
            PromptRegistration { client: 42, choices: vec![("A".into(), 0, 1)] },
        );
        server.images.held.insert(conn, super::super::images::Held::default());
        server.lifecycle.last_input.insert(conn, 10);
        server.lifecycle.held.insert(conn);
        server.pending_latency.insert(conn, Vec::new());
        server.disconnect_vm_client(42);
        assert!(server.clients.is_empty());
        assert!(server.prompts.is_empty());
        assert!(server.take_prompt_replies().iter().any(|r| r.id == 1 && matches!(r.answer, PromptAnswer::Null)));
        assert!(server.images.held.is_empty());
        assert!(server.lifecycle.last_input.is_empty());
        assert!(server.lifecycle.held.is_empty());
        assert!(server.pending_latency.is_empty());
        assert_eq!(server.take_closed_connections(), vec![conn]);

        // Part B: pending_ui and pushed files share the outgoing queue cap and end the link.
        let mut limits = ClientLimits::default();
        limits.max_out_queue_bytes = 32 * 1024;
        let config2 = ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            client_limits: limits,
            ..ServerConfig::default()
        };
        let mut server2 = Server::bind(config2).unwrap();
        let addr2 = server2.local_addr().unwrap();
        let _peer2 = MockClient::login(&mut server2, addr2);
        let conn2 = server2.clients[0].conn_id;
        server2.clients[0].vm_client = Some(99);
        server2.clients[0].skin_sent = false;
        server2.clients[0].out.clear();
        server2.clients[0].send(S2C_OUTPUT, &vec![b'U'; 20 * 1024]);
        assert!(server2.clients[0].pending_ui_bytes >= 20 * 1024);
        assert!(!server2.clients[0].out_overflow);

        // Pushing a 16 KiB file pushes combined total past 32 KiB -> overflow + link ended.
        server2.send_file(&[99], 0xaaaa, 0, "big.bin", "##action=ftp", vec![0xab; 16 * 1024], None);
        assert!(server2.clients[0].out_overflow);
        assert!(server2.clients[0].transfers.is_empty());
        assert!(server2.clients[0].total_queued_bytes() <= 32 * 1024);
        server2.poll(Duration::ZERO).unwrap();
        assert!(server2.clients.is_empty());
        assert!(server2.take_closed_connections().contains(&conn2));
    }

    #[test]
    fn item7_admitted_frame_size_cap_ends_link_before_command_dispatch() {
        let config = ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            ..ServerConfig::default()
        };
        let mut server = Server::bind(config).unwrap();
        let (mut c, _peer) = loopback_client();
        let key = 0x1234_5678;
        c.phase = Phase::Active;
        c.key = Some(key);
        c.skin_sent = true;
        c.apply_limits(&server.config.client_limits);
        server.clients.push(c);

        // 64 KiB + 1 plaintext Topic frame is rejected before decrypt_body / on_command.
        let oversize = Frame {
            typ: C2S_TOPIC,
            payload: encrypt_body(&vec![b't'; 64 * 1024 + 2], key),
        };
        let err = server.handle_frame(0, 1, oversize).unwrap_err();
        assert_eq!(err, "quit reason 2");
        assert_eq!(server.clients[0].drops.frame_oversize, 1);
        assert!(server.take_topics().is_empty());
        let frames = decode_queued_frames(&server.clients[0].out.to_vec(), key);
        assert_eq!(frames, vec![(S2C_QUIT, 2u16.to_le_bytes().to_vec())]);

        // Manifest-scaled C2S_RESDECLARE cap: 20,000 resources -> 80,000-byte cap.
        let big_resources: Vec<ResourceFile> = (0u32..20_000)
            .map(|i| ResourceFile { id: i + 1, kind: 3, name: String::new(), data: Arc::from([]), data_crc: 0 })
            .collect();
        let mut server_big = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            resources: big_resources,
            ..ServerConfig::default()
        })
        .unwrap();
        let (mut c2, _peer2) = loopback_client();
        c2.phase = Phase::Active;
        c2.key = Some(key);
        c2.skin_sent = true;
        c2.apply_limits(&server_big.config.client_limits);
        server_big.clients.push(c2);
        let ok_resdecl = Frame {
            typ: C2S_RESDECLARE,
            payload: encrypt_body(&vec![0u8; 70_000], key),
        };
        assert!(server_big.handle_frame(0, 1, ok_resdecl).is_ok());
        let bad_resdecl = Frame {
            typ: C2S_RESDECLARE,
            payload: encrypt_body(&vec![0u8; 90_000], key),
        };
        assert_eq!(server_big.handle_frame(0, 2, bad_resdecl).unwrap_err(), "quit reason 2");
        assert_eq!(server_big.clients[0].drops.frame_oversize, 1);

        // Over real TCP, a 100-byte C2S_RESOURCE (> 64 B small-control cap) ends the link.
        let addr = server.local_addr().unwrap();
        server.clients.clear();
        let mut client = MockClient::login(&mut server, addr);
        let _ = client.read_until(S2C_CLIENT_READY);
        client.send(&mut server, C2S_RESOURCE, &vec![0u8; 100]);
        assert!(server.clients.is_empty(), "oversize control frame must end link");
        let quit_frames = client.read_until(S2C_QUIT);
        assert_eq!(quit_frames.last().unwrap(), &(S2C_QUIT, 2u16.to_le_bytes().to_vec()));
    }

    fn assert_peer_closed(server: &mut Server, peer: &mut TcpStream) {
        peer.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut buf = [0u8; 16];
        loop {
            server.poll(Duration::from_millis(2)).unwrap();
            match peer.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => panic!("expected closed link with no reply, got {n} bytes: {:02x?}", &buf[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                    ) =>
                {
                    return;
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    assert!(Instant::now() < deadline, "peer was not closed before deadline");
                }
                Err(e) => panic!("unexpected read error: {e}"),
            }
        }
    }

    #[test]
    fn accept_limits_enforce_total_preadmit_per_ip_and_connect_rate() {
        // Exercise strict loopback opt-in with deliberately small per-IP limits.
        let limits = crate::net::limits::NetLimits {
            limit_loopback: true, max_preadmit_per_ip: 4, max_connects_per_ip: 10, ..Default::default()
        };
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), limits, ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let addr = server.local_addr().unwrap();

        let mut held_peers: Vec<TcpStream> = Vec::new();
        for _ in 0..4 {
            held_peers.push(TcpStream::connect(addr).unwrap());
            server.poll(Duration::from_millis(2)).unwrap();
        }
        assert_eq!(server.clients.len(), 4);

        // 5th pre-admission connection from the same address is closed at once.
        let mut fifth = TcpStream::connect(addr).unwrap();
        assert_peer_closed(&mut server, &mut fifth);
        assert_eq!(server.clients.len(), 4);
        assert_eq!(server.limit_stats().rejected_preadmit_per_ip, 1);

        // Close those 4, then make 6 more connections (total 10 in 10 s).
        drop(held_peers);
        for _ in 0..20 {
            server.poll(Duration::from_millis(2)).unwrap();
            if server.clients.is_empty() {
                break;
            }
        }
        assert!(server.clients.is_empty());
        for _ in 0..6 {
            let p = TcpStream::connect(addr).unwrap();
            server.poll(Duration::from_millis(2)).unwrap();
            drop(p);
            for _ in 0..20 {
                server.poll(Duration::from_millis(2)).unwrap();
                if server.clients.is_empty() {
                    break;
                }
            }
        }
        // 11th connection within 10 s hits the per-IP connect rate limit.
        let mut eleventh = TcpStream::connect(addr).unwrap();
        assert_peer_closed(&mut server, &mut eleventh);
        assert_eq!(server.limit_stats().rejected_connect_rate, 1);

        // Advancing 10 s lets the address connect again.
        server.advance_clock(Duration::from_secs(10));
        let _ok = TcpStream::connect(addr).unwrap();
        server.poll(Duration::from_millis(2)).unwrap();
        assert_eq!(server.clients.len(), 1);

        // 2. Total link cap (configured small for test) counts admitted + pre-admit links,
        //    and pre-admit total cap frees a slot once a link is admitted.
        let mut limits = super::super::limits::NetLimits::default();
        limits.max_connections = 3;
        limits.max_preadmit_total = 2;
        limits.max_preadmit_per_ip = 4;
        limits.max_connects_per_ip = 20;
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), limits, ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let addr = server.local_addr().unwrap();

        let _a = MockClient::login(&mut server, addr); // admitted (1 total, 0 pre-admit)
        let _p1 = TcpStream::connect(addr).unwrap();
        let _p2 = TcpStream::connect(addr).unwrap();
        server.poll(Duration::from_millis(2)).unwrap();
        assert_eq!(server.clients.len(), 3);

        // 4th link hits total cap (3).
        let mut over_total = TcpStream::connect(addr).unwrap();
        assert_peer_closed(&mut server, &mut over_total);
        assert_eq!(server.limit_stats().rejected_total_links, 1);

        // Drop admitted link: now 2 total, 2 pre-admit -> hits pre-admit total cap (2).
        drop(_a);
        for _ in 0..20 {
            server.poll(Duration::from_millis(2)).unwrap();
            if server.clients.len() == 2 {
                break;
            }
        }
        let mut over_preadmit = TcpStream::connect(addr).unwrap();
        assert_peer_closed(&mut server, &mut over_preadmit);
        assert_eq!(server.limit_stats().rejected_preadmit_total, 1);
    }

    #[test]
    fn admission_applies_before_the_next_coalesced_frame() {
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(), ..Default::default()
        }).unwrap();
        let addr = server.local_addr().unwrap();
        let mut peer = MockClient::handshake(&mut server, addr);
        let mut batch = encode_c2s(peer.seq, C2S_LOGIN, b"guest", peer.key).unwrap();
        let href = "x".repeat(5000);
        let mut body = href.as_bytes().to_vec();
        body.push(0);
        batch.extend(encode_c2s(peer.seq + 1, C2S_TOPIC, &body, peer.key).unwrap());
        peer.stream.write_all(&batch).unwrap();
        // The second frame may stay in TCP until the next poll.
        server.poll(Duration::ZERO).unwrap();
        server.poll(Duration::ZERO).unwrap();
        assert_eq!(server.take_topics().pop().unwrap().href, href);
    }

    #[test]
    fn voluntary_quit_acknowledges_then_closes_only_the_requesting_link() {
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(), ..Default::default()
        }).unwrap();
        let addr = server.local_addr().unwrap();
        let mut leaving = MockClient::login(&mut server, addr);
        let mut other = MockClient::login(&mut server, addr);
        let logins = server.take_logins();
        assert!(server.bind_vm_client(logins[0].connection, 11));
        assert!(server.bind_vm_client(logins[1].connection, 12));
        leaving.read_until(S2C_CLIENT_READY);
        other.read_until(S2C_CLIENT_READY);

        leaving.send(&mut server, C2S_QUIT, &[]);
        assert_eq!(leaving.read_until(S2C_QUIT).last().unwrap().1, [0, 0]);
        assert_eq!(leaving.stream.read(&mut [0u8; 1]).unwrap(), 0);
        assert_eq!(server.take_closed_clients(), [11]);
        assert_eq!(server.take_closed_connections(), [logins[0].connection]);
        assert_eq!(server.clients.len(), 1);
        other.send(&mut server, C2S_KEEPALIVE, &[]);
        assert!(other.read_until(S2C_KEEPALIVE).last().unwrap().1.is_empty());
    }

    #[test]
    fn loopback_mock_clients_can_wait_together_and_reconnect_with_defaults() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..Default::default() };
        let mut server = Server::bind(config).unwrap();
        server.set_login_gate(true);
        let addr = server.local_addr().unwrap();
        for _ in 0..2 {
            let mut peers: Vec<_> = (0..40).map(|_| MockClient::login(&mut server, addr)).collect();
            let logins = server.take_logins();
            assert_eq!(logins.len(), peers.len());
            for (login, peer) in logins.into_iter().zip(&mut peers) {
                assert!(server.admit_login(login.connection));
                server.poll(Duration::ZERO).unwrap();
                peer.read_until(S2C_CLIENT_READY);
                peer.send(&mut server, C2S_KEEPALIVE, &[]);
                assert_eq!(peer.read_until(S2C_KEEPALIVE).last().unwrap().1, Vec::<u8>::new());
            }
            drop(peers);
            let deadline = Instant::now() + Duration::from_secs(2);
            while !server.clients.is_empty() {
                server.poll(Duration::from_millis(2)).unwrap();
                assert!(Instant::now() < deadline);
            }
        }
    }

    #[test]
    fn held_login_releases_capacity_on_admission_and_refusal() {
        let limits = crate::net::limits::NetLimits { max_preadmit_total: 1, ..Default::default() };
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(), limits, ..Default::default()
        }).unwrap();
        server.set_login_gate(true);
        let addr = server.local_addr().unwrap();
        let mut held = MockClient::login(&mut server, addr);
        let login = server.take_logins().pop().unwrap();
        let mut waiting = TcpStream::connect(addr).unwrap();
        assert_peer_closed(&mut server, &mut waiting);
        server.send_to_clients(&[], S2C_TEXT_OUTPUT, b"broadcast");
        held.send(&mut server, C2S_SYNC_MARKER, b"before");
        held.send(&mut server, C2S_TOPIC, b"held=1\0");
        assert!(server.take_topics().is_empty());
        assert!(!server.clients[0].intake.blocked());
        assert!(held.nothing_pending());
        assert!(server.admit_login(login.connection));
        server.poll(Duration::ZERO).unwrap();
        held.read_until(S2C_CLIENT_READY);
        held.send(&mut server, C2S_SYNC_MARKER, b"after");
        assert_eq!(held.read_until(S2C_SYNC_MARKER).last().unwrap().1, b"after");

        let _refused = MockClient::login(&mut server, addr);
        let refused = server.take_logins().pop().unwrap();
        assert!(server.refuse_banned(refused.connection, None));
        let _next = MockClient::login(&mut server, addr);
        assert_eq!(server.take_logins().len(), 1);
    }

    #[test]
    fn accept_error_is_counted_and_server_keeps_serving() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let addr = server.local_addr().unwrap();

        let _existing = MockClient::login(&mut server, addr);
        assert_eq!(server.clients.len(), 1);

        // Inject transient per-connection and resource accept errors.
        server.inject_accept_error(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "peer reset before accept",
        ));
        server.inject_accept_error(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "connection aborted in backlog",
        ));
        #[cfg(windows)]
        let resource_err = io::Error::from_raw_os_error(10024); // WSAEMFILE
        #[cfg(not(windows))]
        let resource_err = io::Error::new(io::ErrorKind::Other, "too many open files");
        server.inject_accept_error(resource_err);

        // Poll handles all three transient errors without stopping the server.
        server.poll(Duration::ZERO).unwrap();
        assert_eq!(server.accept_errors(), 3);

        // A new real TCP client still connects and logs in while the existing one stays alive.
        let _second = MockClient::login(&mut server, addr);
        assert_eq!(server.clients.len(), 2);

        // A fatal listening-socket error stops the server with a clear message.
        #[cfg(windows)]
        let fatal_err = io::Error::from_raw_os_error(10038); // WSAENOTSOCK
        #[cfg(not(windows))]
        let fatal_err = io::Error::new(io::ErrorKind::InvalidInput, "not a listening socket");
        server.inject_accept_error(fatal_err);
        let err = server.poll(Duration::ZERO).unwrap_err();
        assert!(
            err.to_string().contains("listening socket failed"),
            "unexpected fatal message: {err}"
        );
        assert_eq!(server.accept_errors(), 4);
    }

    #[test]
    fn preadmit_oversized_frame_header_ends_link_without_buffering() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        server.set_login_gate(true);
        let addr = server.local_addr().unwrap();

        // 1. Pre-handshake short header announcing 4097 bytes (no body sent at all).
        let mut p1 = TcpStream::connect(addr).unwrap();
        p1.write_all(&[0x00, 0x01, 0x10, 0x01]).unwrap();
        assert_peer_closed(&mut server, &mut p1);
        assert!(server.clients.is_empty());

        // 2. Pre-handshake extended header announcing 16 MiB (0xffffff).
        let mut p2 = TcpStream::connect(addr).unwrap();
        p2.write_all(&[0x00, 0xa0, 0x00, 0x06, 0x00, 0x01, 0x00, 0xff, 0xff, 0xff])
            .unwrap();
        assert_peer_closed(&mut server, &mut p2);
        assert!(server.clients.is_empty());

        // 3. Held login (post-handshake, still not admitted): 4 KiB cap still applies.
        let mut held = MockClient::login(&mut server, addr);
        let login = server.take_logins().pop().unwrap();
        assert_eq!(server.clients.len(), 1);
        held.stream
            .write_all(&[0x00, 0x08, 0x00, 0x16, 0x10, 0x01])
            .unwrap();
        assert_peer_closed(&mut server, &mut held.stream);
        assert!(server.clients.is_empty());
        assert!(!server.admit_login(login.connection));

        // 4. After admission, the pre-admission cap is replaced by max_admitted_frame_bytes (None by default).
        let mut admitted = MockClient::login(&mut server, addr);
        let login = server.take_logins().pop().unwrap();
        assert!(server.admit_login(login.connection));
        server.poll(Duration::ZERO).unwrap();
        admitted.read_until(S2C_CLIENT_READY);
        let href = "x".repeat(5000);
        admitted.send(&mut server, C2S_TOPIC, href.as_bytes());
        assert_eq!(server.take_topics().pop().unwrap().href, href);
    }

    #[test]
    fn connection_test_answers_five_per_minute_then_drops() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let addr = server.local_addr().unwrap();
        let req = encode_frame(C2S_CONNECTION_TEST, &[]).unwrap();

        // First 5 connection tests each get s2c 0x00bf [1] and close.
        for i in 0..5 {
            let mut peer = TcpStream::connect(addr).unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            peer.write_all(&req).unwrap();
            let mut reply = [0u8; 5];
            let deadline = Instant::now() + Duration::from_secs(2);
            peer.set_nonblocking(true).unwrap();
            let mut got = 0usize;
            while got < reply.len() {
                server.poll(Duration::from_millis(2)).unwrap();
                match peer.read(&mut reply[got..]) {
                    Ok(0) => panic!("connection test #{i} closed before reply"),
                    Ok(n) => got += n,
                    Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {
                        assert!(Instant::now() < deadline, "connection test #{i} timed out");
                    }
                    Err(e) => panic!("read failed: {e}"),
                }
            }
            assert_eq!(reply, [0x00, 0xbf, 0x00, 0x01, 0x01]);
            assert_peer_closed(&mut server, &mut peer);
            assert!(server.clients.is_empty());
        }

        // 6th within the same minute is dropped with no reply.
        let mut sixth = TcpStream::connect(addr).unwrap();
        sixth.write_all(&req).unwrap();
        assert_peer_closed(&mut server, &mut sixth);
        assert_eq!(server.limit_stats().rejected_conn_test_rate, 1);

        // After 60 s the rate window expires and connection test answers again.
        server.advance_clock(Duration::from_secs(60));
        let mut again = TcpStream::connect(addr).unwrap();
        again.write_all(&req).unwrap();
        again.set_nonblocking(true).unwrap();
        let mut reply = [0u8; 5];
        let mut got = 0usize;
        let deadline = Instant::now() + Duration::from_secs(2);
        while got < reply.len() {
            server.poll(Duration::from_millis(2)).unwrap();
            match again.read(&mut reply[got..]) {
                Ok(0) => panic!("post-window connection test closed before reply"),
                Ok(n) => got += n,
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {
                    assert!(Instant::now() < deadline);
                }
                Err(e) => panic!("read failed: {e}"),
            }
        }
        assert_eq!(reply, [0x00, 0xbf, 0x00, 0x01, 0x01]);
    }

    #[test]
    fn proof_failure_counter_bans_and_expires_through_server_api() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let peer: std::net::IpAddr = "203.0.113.42".parse().unwrap();

        for _ in 0..9 {
            assert!(!server.record_proof_failure(peer));
            assert!(!server.is_proof_banned(peer));
        }
        assert!(server.record_proof_failure(peer));
        assert!(server.is_proof_banned(peer));
        assert_eq!(server.limit_stats().rejected_proof_ban, 1);

        server.advance_clock(Duration::from_secs(299));
        assert!(server.is_proof_banned(peer));
        assert_eq!(server.limit_stats().rejected_proof_ban, 2);

        server.advance_clock(Duration::from_secs(1));
        assert!(!server.is_proof_banned(peer));
    }

    #[test]
    fn forced_panic_in_one_link_ends_only_that_link_and_second_link_keeps_working() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let addr = server.local_addr().unwrap();

        let mut a = MockClient::login(&mut server, addr);
        let mut b = MockClient::login(&mut server, addr);
        assert_eq!(server.clients.len(), 2);
        let conn_a = server.clients[0].conn_id;
        let conn_b = server.clients[1].conn_id;

        // Force a panic while handling C2S_KEEPALIVE on link A only.
        server.panic_on_c2s = Some((conn_a, C2S_KEEPALIVE));

        // Previously accepted items from the failed link must also disappear.
        a.stream.write_all(&encode_c2s(9, C2S_TOPIC, b"?discard=1\0", a.key).unwrap()).unwrap();
        // Both clients send frames concurrently.
        let frame_a = encode_c2s(10, C2S_KEEPALIVE, &[], a.key).unwrap();
        a.stream.write_all(&frame_a).unwrap();
        let frame_b = encode_c2s(10, C2S_KEEPALIVE, &[], b.key).unwrap();
        b.stream.write_all(&frame_b).unwrap();
        let topic_b = encode_c2s(11, C2S_TOPIC, b"?still_alive=1\0", b.key).unwrap();
        b.stream.write_all(&topic_b).unwrap();

        // Poll must succeed (no panic escapes, server keeps running).
        for _ in 0..20 {
            server.poll(Duration::from_millis(5)).unwrap();
            if server.clients.len() == 1 && server.topics.iter().any(|t| t.connection == conn_b) {
                break;
            }
        }
        // Only link A was ended; link B stays live.
        assert_eq!(server.clients.len(), 1);
        assert_eq!(server.clients[0].conn_id, conn_b);

        // Link A's socket sees EOF or reset (server shut it down).
        a.stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut drain = [0u8; 256];
        let mut saw_eof = false;
        for _ in 0..16 {
            match a.stream.read(&mut drain) {
                Ok(0) => {
                    saw_eof = true;
                    break;
                }
                Ok(_) => continue,
                Err(e) if matches!(e.kind(), io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted) => {
                    saw_eof = true;
                    break;
                }
                Err(e) => panic!("expected EOF or reset: {e}"),
            }
        }
        assert!(saw_eof, "panicking link A must be closed");

        // Link B received its keepalive reply and its Topic reached the queue.
        let frames_b = b.read_until(S2C_KEEPALIVE);
        assert!(frames_b.iter().any(|(t, _)| *t == S2C_KEEPALIVE));
        let topics = server.take_topics();
        assert_eq!(topics.len(), 1);
        assert_eq!(topics[0].connection, conn_b);
        assert_eq!(topics[0].href, "still_alive=1");

        // Link B continues to be served on subsequent polls.
        b.send(&mut server, C2S_KEEPALIVE, &[]);
        server.poll(Duration::from_millis(10)).unwrap();
        let more_b = b.read_until(S2C_KEEPALIVE);
        assert!(more_b.iter().any(|(t, _)| *t == S2C_KEEPALIVE));
    }

    #[test]
    fn resumed_input_fault_discards_its_link_once() {
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            client_limits: ClientLimits { topics_per_tick: 1, ..Default::default() },
            ..Default::default()
        }).unwrap();
        let addr = server.local_addr().unwrap();
        let mut first = MockClient::login(&mut server, addr);
        let mut second = MockClient::login(&mut server, addr);
        let conn = server.clients[0].conn_id;
        server.set_login_gate(true);

        first.send(&mut server, C2S_TOPIC, b"first\0");
        first.send(&mut server, C2S_TOPIC, b"second\0");
        assert!(server.clients[0].intake.blocked());
        assert_eq!(server.take_topics()[0].href, "first");
        server.panic_on_c2s = Some((conn, C2S_TOPIC));
        server.new_tick();
        server.poll(Duration::ZERO).unwrap();

        assert_eq!(server.clients.len(), 1);
        assert!(server.take_topics().is_empty());
        assert_eq!(server.take_failed_links(), vec![conn]);
        assert!(server.take_closed_connections().is_empty());
        second.send(&mut server, C2S_KEEPALIVE, &[]);
        assert_eq!(second.read_until(S2C_KEEPALIVE).last().unwrap().0, S2C_KEEPALIVE);
    }

    #[test]
    fn vm_unwind_closes_all_peers_without_resuming_dispatch() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let (address_tx, address_rx) = std::sync::mpsc::channel();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let worker = std::thread::Builder::new().stack_size(8 * 1024 * 1024).spawn(move || {
            let mut server = Server::bind(config).unwrap();
            address_tx.send(server.local_addr().unwrap()).unwrap();
            ready_rx.recv().unwrap();
            server.poll(Duration::ZERO).unwrap();
            assert_eq!(server.clients.len(), 2);
            crate::runtime::with_test_vm(|vm| {
                let _bound = vm.exec.bind_world(&vm.world);
                server.dispatch_shared(1, "login bind", |_| {
                    // The fixture stores its new object into global[0]. Hold
                    // a reader so the actual VM write unwinds after allocation.
                    let _held = vm.world.globals.borrow();
                    let _ = vm.call(0, Vec::new(), 0, crate::runtime::WORLD);
                });
            });
        }).unwrap();
        let addr = address_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let peers = [TcpStream::connect(addr).unwrap(), TcpStream::connect(addr).unwrap()];
        ready_tx.send(()).unwrap();
        let fatal = super::super::panic_payload_text(&*worker.join().unwrap_err());
        assert!(fatal.contains("shared game state during login bind") && fatal.contains("borrowed"), "{fatal}");
        for mut peer in peers {
            peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            match peer.read(&mut [0]) {
                Ok(0) => {}
                Err(e) if matches!(e.kind(), io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted) => {}
                result => panic!("worker failed to close its socket: {result:?}"),
            }
        }
    }

    #[test]
    fn key_with_line_break_is_rejected_and_ban_log_is_single_line() {
        fn build_login_with_key(name: &[u8]) -> Vec<u8> {
            fn tfm_encode(data: &mut [u8], key: &[u8]) {
                let mut sum = 0u8;
                let mut key_idx = 0usize;
                for i in (0..data.len()).rev() {
                    let plain = data[i];
                    let next_sum = sum.wrapping_add(plain);
                    data[i] = plain.wrapping_add(key[key_idx]).wrapping_add(sum);
                    sum = next_sum;
                    key_idx = if key_idx + 1 < key.len() { key_idx + 1 } else { 0 };
                }
            }
            let mut record = vec![0u8; name.len() + 1 + 7];
            record[0] = (name.len() + 1) as u8;
            record[1..1 + name.len()].copy_from_slice(name);
            let n = record.len();
            record[n - 2] = record[..n - 2].iter().fold(0u8, |a, &b| a ^ b);
            record[n - 1] = record[..n - 1].iter().fold(0u8, |a, &b| a.wrapping_add(b));
            tfm_encode(&mut record, LOGIN_TFM_KEY);
            let mut body = vec![0, 0]; // empty TopicData, mode 0
            body.extend_from_slice(&record);
            body.extend_from_slice(&[0; 6]);
            body
        }

        // Control-character and line-break keys are refused at decode time.
        for bad in [
            &b"Evil\nForged"[..],
            &b"Evil\rForged"[..],
            &b"Evil\tTab"[..],
            &b"Evil\x1bEsc"[..],
            &b"Evil\x7fDel"[..],
            "Evil\u{2028}Sep".as_bytes(),
            "Evil\u{2029}Para".as_bytes(),
        ] {
            let body = build_login_with_key(bad);
            assert_eq!(
                parse_login(&body, &[]).account_key,
                None,
                "control-char key {:?} must be rejected",
                String::from_utf8_lossy(bad)
            );
        }

        // Clean keys still decode normally.
        for name in ["Clean Player_1", "A.J-X", "O'Brien", "MixedCase99", "CafÃ©"] {
            let good = build_login_with_key(name.as_bytes());
            assert_eq!(parse_login(&good, &[]).account_key.as_deref(), Some(name));
        }

        // Defense in depth: even if a crafted key with line breaks reaches the
        // ban log formatter directly, it produces strictly one log line.
        let ban_line = super::super::log_limit::format_ban_denial_log(
            "Evil\nDenied access to 'Admin' connecting from 1.2.3.4\r",
            "10.0.0.5".parse().unwrap(),
        );
        assert_eq!(ban_line.lines().count(), 1);
        assert!(!ban_line.contains('\n'));
        assert!(!ban_line.contains('\r'));
    }

    #[test]
    fn capture_open_failure_disables_capture_for_link_without_stopping_server() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        // Point capture_dir at a regular file so opening `dir/link-1.s2c` fails.
        let blocker = std::env::temp_dir().join(format!(
            "rustyond-wp113-cap-blocker-{}-{:?}.tmp",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::write(&blocker, b"not a directory").unwrap();
        server.capture_dir = Some(blocker.clone());

        let addr = server.local_addr().unwrap();
        let mut client = MockClient::login(&mut server, addr);
        assert_eq!(server.clients.len(), 1);
        assert!(server.clients[0].capture.is_none(), "capture must be disabled on open failure");

        // Link continues operating normally.
        client.send(&mut server, C2S_KEEPALIVE, &[]);
        server.poll(Duration::from_millis(10)).unwrap();
        let frames = client.read_until(S2C_KEEPALIVE);
        assert!(frames.iter().any(|(t, _)| *t == S2C_KEEPALIVE));

        let _ = std::fs::remove_file(&blocker);
    }

    #[test]
    fn admitted_frame_budget_caps_single_poll_and_drains_fifo() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let addr = server.local_addr().unwrap();
        let mut client = MockClient::login(&mut server, addr);
        let conn = server.take_logins().pop().unwrap().connection;
        assert!(server.bind_vm_client(conn, 1));
        server.clients[0].out.clear();

        // Queue 80 sync markers in a single write; one poll must dispatch at most 64.
        let mut wire = Vec::new();
        for n in 1u32..=80 {
            wire.extend_from_slice(&encode_c2s(client.seq, C2S_SYNC_MARKER, &n.to_le_bytes(), client.key).unwrap());
            client.seq += 1;
        }
        client.stream.write_all(&wire).unwrap();

        server.poll(Duration::ZERO).unwrap();
        let mut seen = Vec::new();
        while seen.len() < 64 {
            let f = recv_frame(&mut client.stream, &mut client.reader);
            if f.typ == S2C_SYNC_MARKER {
                let plain = decrypt_body(&f.payload, client.key).unwrap();
                seen.push(le32(&plain).unwrap());
            }
        }
        assert_eq!(seen, (1u32..=64).collect::<Vec<_>>());
        assert!(client.nothing_pending(), "poll must stop after 64 admitted frames");

        server.poll(Duration::ZERO).unwrap();
        while seen.len() < 80 {
            let f = recv_frame(&mut client.stream, &mut client.reader);
            if f.typ == S2C_SYNC_MARKER {
                let plain = decrypt_body(&f.payload, client.key).unwrap();
                seen.push(le32(&plain).unwrap());
            }
        }
        assert_eq!(seen, (1u32..=80).collect::<Vec<_>>());
    }

    /// `0x0073` is not an id list the server answers, so `max_ids_per_message` does not cut
    /// it: DD forgets every appearance the client says it freed.
    #[test]
    fn appearance_dropped_forgets_every_listed_id() {
        let mut limits = ClientLimits::default();
        limits.max_ids_per_message = 4;
        let config = ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            client_limits: limits,
            ..ServerConfig::default()
        };
        let mut server = Server::bind(config).unwrap();
        let addr = server.local_addr().unwrap();
        let mut client = MockClient::login(&mut server, addr);
        let conn = server.take_logins().pop().unwrap().connection;
        assert!(server.bind_vm_client(conn, 1));
        for id in 1u32..=9 {
            server.clients[0].sent_appids.insert(id);
        }
        let mut body = Vec::new();
        for id in 1u32..=8 {
            body.extend_from_slice(&id.to_le_bytes());
        }
        client.send(&mut server, C2S_APPEARANCE_DROPPED, &body);
        for id in 1u32..=8 {
            assert!(!server.clients[0].sent_appids.contains(&id), "appearance {id} is still marked as sent");
        }
        assert!(server.clients[0].sent_appids.contains(&9), "an appearance the client did not list was forgotten");
    }

    /// The fault a cut-off `0x0073` caused: the client frees a turf's appearance and one of
    /// its overlays, listing them far apart. When the turf is named again its appearance
    /// goes out again, and the overlay must go out before it (DD sends an appearance's
    /// members first); with the overlay still marked as sent the client drew the turf
    /// without that overlay.
    #[test]
    fn overlay_dropped_late_in_a_long_list_is_sent_again_with_its_turf() {
        let mut limits = ClientLimits::default();
        limits.max_ids_per_message = 4;
        let config = ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            client_limits: limits,
            ..ServerConfig::default()
        };
        let mut server = Server::bind(config).unwrap();
        let (turf, kept, dropped) = (7001u32, 7002u32, 7003u32);
        let mut world = crate::net::wire::capture_world_for_tests();
        world.set_appearance_body(kept, layered_body(kept, "quarter kept", vec![], vec![]));
        world.set_appearance_body(dropped, layered_body(dropped, "quarter dropped", vec![], vec![]));
        world.set_appearance_body(turf, layered_body(turf, "sand", vec![kept, dropped], vec![]));
        server.set_world(world);
        let (mut c, _peer) = loopback_client();
        let key = 0x7373_0001;
        c.phase = Phase::Active;
        c.key = Some(key);
        c.skin_sent = true;
        c.apply_limits(&server.config.client_limits);
        server.clients.push(c);
        let sent_ids = |server: &mut Server| -> Vec<u32> {
            let frames = decode_queued_frames(&server.clients[0].out.to_vec(), key);
            server.clients[0].out.clear();
            appearances(&frames).into_iter().map(|(id, _)| id).collect()
        };

        let world = server.world.as_ref().unwrap();
        server.clients[0].ensure_appid(world, turf);
        assert_eq!(sent_ids(&mut server), vec![kept, dropped, turf]);

        // The turf's appearance is first in the list; the overlay comes after more ids
        // than `max_ids_per_message`.
        let list: Vec<u8> = [turf, 11, 12, 13, 14, 15, 16, dropped].into_iter()
            .flat_map(|id: u32| id.to_le_bytes())
            .collect();
        server.receive_command(0, C2S_APPEARANCE_DROPPED, list).unwrap();
        assert!(!server.clients[0].intake.blocked());

        let world = server.world.as_ref().unwrap();
        server.clients[0].ensure_appid(world, turf);
        assert_eq!(sent_ids(&mut server), vec![dropped, turf],
            "the dropped overlay goes out again before the turf appearance that names it; the kept one does not");
    }

    /// What the real client did on the beach planet where turfs stayed drawn without
    /// quarters of their ground: it had dropped an overlay, read a turf appearance that
    /// lists it, built that without the overlay, and only then reported the overlay
    /// dropped. After a report, every cell of the map cache whose turf appearance the
    /// client is counted as not holding whole gets that appearance again, after what it
    /// lists that is not held, and is named again.
    #[test]
    fn report_of_an_overlay_the_map_shows_sends_its_turfs_whole_and_names_their_cells() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let (turf, far_turf, kept, dropped, thing, plain) = (7201u32, 7202u32, 7203u32, 7204u32, 7205u32, 7206u32);
        let mut world = crate::net::wire::capture_world_for_tests();
        world.set_appearance_body(kept, layered_body(kept, "quarter kept", vec![], vec![]));
        world.set_appearance_body(dropped, layered_body(dropped, "quarter dropped", vec![], vec![]));
        world.set_appearance_body(turf, layered_body(turf, "sand", vec![kept, dropped], vec![]));
        world.set_appearance_body(far_turf, layered_body(far_turf, "grass", vec![kept, dropped], vec![]));
        world.set_appearance_body(thing, layered_body(thing, "thing", vec![], vec![dropped]));
        world.set_appearance_body(plain, layered_body(plain, "rock", vec![kept], vec![]));
        let width = u32::from(world.width);
        let cell = |x: u32, y: u32| y * width + x;
        // The map cache is the 5x3 cells from (2, 1). Every cell of it shows `plain`, but
        // for two that show `turf`; `far_turf` is on a cell outside it.
        for y in 1..4 {
            for x in 2..7 {
                world.set_turf_appid(cell(x, y) as usize, plain);
            }
        }
        for (x, y, id) in [(3, 2, turf), (5, 2, turf), (9, 2, far_turf)] {
            world.set_turf_appid(cell(x, y) as usize, id);
        }
        server.set_world(world);
        let (mut c, _peer) = loopback_client();
        let key = 0x7373_0003;
        c.phase = Phase::Active;
        c.key = Some(key);
        c.skin_sent = true;
        c.sent_refresh = true;
        c.cache = Some((2, 1, 0, 5, 3));
        c.apply_limits(&server.config.client_limits);
        server.clients.push(c);
        // Each appearance sent (with its id) and each cell refresh (with its number of cells).
        let frames = |server: &mut Server| -> Vec<(u16, u32)> {
            let frames = decode_queued_frames(&server.clients[0].out.to_vec(), key);
            server.clients[0].out.clear();
            frames.iter().filter(|(typ, _)| matches!(*typ, S2C_APPEARANCE | S2C_CELL_REFRESH))
                .map(|(typ, body)| (*typ, if *typ == S2C_APPEARANCE { le32(body).unwrap() } else {
                    u32::from(u16::from_le_bytes([body[0], body[1]]))
                }))
                .collect()
        };
        let name = |server: &mut Server, id: u32| {
            let world = server.world.as_ref().unwrap();
            server.clients[0].ensure_appid(world, id);
        };
        let repair = |server: &mut Server| {
            let world = server.world.as_ref().unwrap();
            server.clients[0].repair_screen(world);
        };
        let report = |server: &mut Server, ids: &[u32]| {
            let list: Vec<u8> = ids.iter().flat_map(|id| id.to_le_bytes()).collect();
            server.receive_command(0, C2S_APPEARANCE_DROPPED, list).unwrap();
        };
        let look = |id: u32| (S2C_APPEARANCE, id);

        for id in [plain, turf, far_turf, thing] {
            name(&mut server, id);
        }
        assert_eq!(frames(&mut server), vec![look(kept), look(plain), look(dropped), look(turf), look(far_turf), look(thing)]);
        repair(&mut server);
        assert!(frames(&mut server).is_empty(), "without a report there is nothing to repair");

        // An appearance that no cell of the map cache needs: DD's case, nothing is sent.
        report(&mut server, &[far_turf, thing, 31, 32]);
        repair(&mut server);
        assert!(frames(&mut server).is_empty(), "a report of what the map does not show is not answered");

        // An overlay of a turf the map shows.
        report(&mut server, &[dropped]);
        assert!(frames(&mut server).is_empty(), "the answer waits for the map tick");
        assert!(!server.clients[0].sent_appids.contains(&dropped));
        repair(&mut server);
        assert_eq!(frames(&mut server), vec![look(dropped), look(turf), (S2C_CELL_REFRESH, 2)],
            "the overlay once, then the turf appearance that lists it, then the two cells that show it; not the \
             overlay the client kept, the cells whose turf does not list it, or what is outside the map cache");
        assert!(server.clients[0].sent_appids.contains(&dropped));
        repair(&mut server);
        assert!(frames(&mut server).is_empty(), "a report is answered once");

        // The same report again, before any map frame: it was written before the answer
        // arrived, so nothing is sent a second time.
        report(&mut server, &[dropped]);
        repair(&mut server);
        assert!(frames(&mut server).is_empty(), "what an answer sent is not answered again before a map frame");
        // Another overlay of the same turf is a new reason, map frame or not.
        report(&mut server, &[kept]);
        repair(&mut server);
        assert_eq!(frames(&mut server), vec![look(kept), look(plain), look(dropped), look(turf), (S2C_CELL_REFRESH, 15)],
            "both overlays are counted as dropped now, and every cell of the cache shows a turf that lists one");
        report(&mut server, &[kept, dropped, turf, plain]);
        repair(&mut server);
        assert!(frames(&mut server).is_empty(), "all of it was sent by an answer since the last map frame");

        // After a map frame sent for another reason those reports count: the client is
        // sent everything it listed that the map shows.
        server.clients[0].note_map_frame();
        report(&mut server, &[31]);
        repair(&mut server);
        assert_eq!(frames(&mut server), vec![look(kept), look(plain), look(dropped), look(turf), (S2C_CELL_REFRESH, 15)]);

        // The turf's own appearance reported dropped while the map shows it.
        server.clients[0].note_map_frame();
        report(&mut server, &[turf]);
        repair(&mut server);
        assert_eq!(frames(&mut server), vec![look(turf), (S2C_CELL_REFRESH, 2)]);
    }

    /// The same rule when a map frame names a cell: the client holds the turf's appearance,
    /// has reported an overlay it lists dropped, and the map names the cell again. DD sends
    /// nothing then, since the client has the turf's appearance. A turf named on the map
    /// goes out whole instead.
    #[test]
    fn turf_named_again_after_its_overlay_was_dropped_goes_out_whole() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let (turf, other_turf, kept, dropped, nested, holder) = (7201u32, 7202u32, 7203u32, 7204u32, 7205u32, 7206u32);
        let mut world = crate::net::wire::capture_world_for_tests();
        world.set_appearance_body(kept, layered_body(kept, "quarter kept", vec![], vec![]));
        world.set_appearance_body(dropped, layered_body(dropped, "quarter dropped", vec![], vec![]));
        world.set_appearance_body(turf, layered_body(turf, "sand", vec![kept, dropped], vec![]));
        world.set_appearance_body(other_turf, layered_body(other_turf, "grass", vec![dropped], vec![]));
        // An overlay that has an overlay of its own, under a third turf appearance.
        world.set_appearance_body(nested, layered_body(nested, "quarter with a shadow", vec![dropped], vec![]));
        world.set_appearance_body(holder, layered_body(holder, "rock", vec![nested], vec![]));
        server.set_world(world);
        let (mut c, _peer) = loopback_client();
        let key = 0x7373_0004;
        c.phase = Phase::Active;
        c.key = Some(key);
        c.skin_sent = true;
        c.apply_limits(&server.config.client_limits);
        server.clients.push(c);
        let sent_ids = |server: &mut Server| -> Vec<u32> {
            let frames = decode_queued_frames(&server.clients[0].out.to_vec(), key);
            server.clients[0].out.clear();
            appearances(&frames).into_iter().map(|(id, _)| id).collect()
        };
        // One map frame naming these turf appearances, in order.
        let name = |server: &mut Server, ids: &[u32]| {
            let world = server.world.as_ref().unwrap();
            let mut whole = HashMap::new();
            for &id in ids {
                server.clients[0].ensure_turf_look(&world.appearances, id, &mut whole);
            }
        };
        let report = |server: &mut Server, ids: &[u32]| {
            let list: Vec<u8> = ids.iter().flat_map(|id| id.to_le_bytes()).collect();
            server.receive_command(0, C2S_APPEARANCE_DROPPED, list).unwrap();
        };

        name(&mut server, &[turf, other_turf, holder]);
        assert_eq!(sent_ids(&mut server), vec![kept, dropped, turf, other_turf, nested, holder]);
        name(&mut server, &[turf, other_turf, holder]);
        assert!(sent_ids(&mut server).is_empty(), "a client that reported nothing holds all of it");

        // The client keeps the three turf appearances and drops the overlay they share.
        report(&mut server, &[dropped]);
        assert!(sent_ids(&mut server).is_empty(), "the report itself sends nothing");
        // DD's rule, which everything that is not a turf on the map keeps: the client
        // has the appearance, so nothing goes out.
        let world = server.world.as_ref().unwrap();
        server.clients[0].ensure_appid(world, turf);
        assert!(sent_ids(&mut server).is_empty());

        name(&mut server, &[turf, other_turf, holder]);
        assert_eq!(sent_ids(&mut server), vec![dropped, turf, other_turf, nested, holder],
            "the dropped overlay once, then every body named in the frame that lists it, directly or through              another overlay; not the overlay the client kept");
        name(&mut server, &[turf, other_turf, holder]);
        assert!(sent_ids(&mut server).is_empty(), "whole again, so the next frame sends nothing");

        // The turf's own appearance dropped is DD's case and stays as it was.
        report(&mut server, &[turf]);
        name(&mut server, &[turf]);
        assert_eq!(sent_ids(&mut server), vec![turf]);
    }

    #[test]
    fn pending_latency_waits_for_partial_write_until_out_written_reaches_target() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let addr = server.local_addr().unwrap();
        let _client = MockClient::login(&mut server, addr);
        let conn = server.clients[0].conn_id;
        server.clients[0].out.clear();
        server.clients[0].out.extend_from_slice(&[0u8; 100]);
        let start_written = server.clients[0].out.written;

        server.note_command_dispatched(conn, Instant::now(), "test_partial", None);
        server.anchor_pending_latency();
        assert_eq!(server.pending_latency[&conn][0].target_written, Some(start_written + 100));

        // Partial write (40 of 100 bytes): entry stays pending.
        server.clients[0].out.consume(40);
        server.complete_pending_latency();
        assert_eq!(server.pending_latency.get(&conn).map(Vec::len), Some(1));

        // Completing the remaining 60 bytes drains the entry.
        server.clients[0].out.consume(60);
        server.complete_pending_latency();
        assert!(!server.pending_latency.contains_key(&conn));
    }

    #[test]
    fn empty_load_rsc_sent_once_on_zero_resdecl_and_resumes_queued_file_offer() {
        let res = ResourceFile::new("icons/a.dmi", vec![1, 2, 3, 4]);
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            resources: vec![res],
            ..ServerConfig::default()
        }).unwrap();
        let addr = server.local_addr().unwrap();

        // Case 1: warm DreamSeeker reconnect sends C2S_PRODUCED with no C2S_RESDECLARE.
        let mut peer = MockClient::login(&mut server, addr);
        peer.read_until(S2C_CLIENT_READY);
        let conn = server.clients[0].conn_id;
        assert!(server.bind_vm_client(conn, 42));
        peer.send(&mut server, C2S_PRODUCED, &[]);
        let frames = peer.read_until(S2C_STAT_PANEL);
        let offers: Vec<&Vec<u8>> = frames.iter()
            .filter(|(t, _)| *t == S2C_RESOURCE)
            .map(|(_, b)| b)
            .collect();
        assert_eq!(offers.len(), 1, "zero-resdecl reconnect must send empty load_rsc offer");
        assert_eq!(offers[0].as_slice(), make_empty_bundle_offer().as_slice());

        // Pushed files queue behind the active load_rsc bundle until it finishes pulling.
        server.send_file(&[42], 0x1234_5678, 0, "typing_indicator.html", "##action=output_file;window=commandbar_spy", b"<html></html>".to_vec(), None);
        server.poll(Duration::ZERO).unwrap();
        assert_eq!(server.clients[0].waiting_offers.len(), 1);

        // Pulling packet 1 serves stock's 20-byte empty gzip and releases the queued offer.
        peer.send(&mut server, C2S_RESOURCE, &super::super::resource::make_pull(u32::MAX, 1));
        let after = peer.read_until(S2C_RESOURCE);
        assert_eq!(after[0].1, make_data(u32::MAX, u32::MAX, 1, 2, 0, &EMPTY_LOAD_RSC_GZIP));
        let next = peer.read_until(S2C_RESOURCE);
        assert_eq!(next.len(), 1);
        assert_eq!(le32(&next[0].1[..4]), Some(0x1234_5678));

        // Case 2: empty C2S_RESDECLARE followed by C2S_PRODUCED sends empty load_rsc exactly once.
        let mut peer2 = MockClient::login(&mut server, addr);
        peer2.read_until(S2C_CLIENT_READY);
        peer2.send(&mut server, C2S_RESDECLARE, &[]);
        peer2.send(&mut server, C2S_PRODUCED, &[]);
        let frames2 = peer2.read_until(S2C_STAT_PANEL);
        let offers2: Vec<&Vec<u8>> = frames2.iter()
            .filter(|(t, _)| *t == S2C_RESOURCE)
            .map(|(_, b)| b)
            .collect();
        assert_eq!(offers2.len(), 1, "empty C2S_RESDECLARE + C2S_PRODUCED must not duplicate load_rsc");
        assert_eq!(offers2[0].as_slice(), make_empty_bundle_offer().as_slice());
    }

    #[test]
    fn non_door_login_waits_for_produced_then_emits_header_before_client_new_and_binds_in_order() {
        let res = ResourceFile::new("icons/a.dmi", vec![1, 2, 3, 4]);
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            resources: vec![res],
            skin: "mainwindow".into(),
            ..ServerConfig::default()
        }).unwrap();
        server.set_world(crate::net::wire::capture_world_for_tests());
        let addr = server.local_addr().unwrap();

        let mut peer = MockClient::login(&mut server, addr);
        let init = peer.read_until(S2C_CLIENT_READY);
        assert!(init.iter().any(|(t, _)| *t == S2C_CONFIG));
        assert!(init.iter().any(|(t, _)| *t == S2C_SKIN_RES));
        assert!(init.iter().any(|(t, _)| *t == S2C_RESLIST));
        assert!(!init.iter().any(|(t, _)| matches!(*t, S2C_TIMING | S2C_SKIN_TEXT | 0x00c8 | 0x0072)));

        let login = server.take_logins().pop().unwrap();
        assert!(server.defer_login_until_preload(login.clone()));
        assert!(server.take_ready_logins().is_empty());

        // Client finishes warm preload with C2S_PRODUCED -> server sends empty
        // load_rsc + world header + skin, and releases login for /client/New.
        peer.send(&mut server, C2S_PRODUCED, &[]);
        let ready = server.take_ready_logins();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].connection, login.connection);

        crate::runtime::with_test_vm(|vm| {
            let mob_class = vm.class_paths.iter().position(|p| p == "/mob").unwrap() as u32;
            let mob = vm.heap().alloc(mob_class, &[]);
            let client_id = vm.heap().alloc(crate::runtime::BUILTIN_CLIENT_CLASS, &[]);
            vm.set_field_by_name(Val::object(client_id), "mob", Val::object(mob));
            assert!(server.bind_vm_client(login.connection, client_id));

            // Pre-..() UI goes directly on wire (skin already installed), followed
            // by 0x0071, mob/Login() UI, 0x0009 + 0x0038, post-..() UI, then map burst.
            server.send_to_clients(&[client_id], S2C_WINSET, &winset("pre", "is-visible=false"));
            server.emit_login_selfref(client_id, mob);
            server.send_to_clients(&[client_id], S2C_WINSET, &winset("in_login", "is-disabled=false"));
            server.emit_login_bind(vm, client_id, mob);
            server.send_to_clients(&[client_id], S2C_WINSET, &winset("post", "is-visible=true"));

            let target = ViewTarget {
                mob, eye: mob, pos: Some((8, 5, 0)), dir: 2,
                view: (3, 3), eye_perspective: false, mob_mapped: true,
            };
            assert!(server.bind_target(login.connection, target, None));
        });
        server.poll(Duration::ZERO).unwrap();
        let after = peer.read_until(S2C_STAT_PANEL);
        let types: Vec<u16> = after.iter().map(|(t, _)| *t).collect();
        let pos = |t: u16| types.iter().position(|x| *x == t).expect("expected frame type");
        assert!(pos(S2C_RESOURCE) < pos(S2C_TIMING), "{types:04x?}");
        assert!(pos(S2C_TIMING) < pos(0x00c8), "{types:04x?}");
        assert!(pos(0x00c8) < pos(0x003e), "{types:04x?}");
        assert!(pos(0x003e) < pos(0x008d), "{types:04x?}");
        assert!(pos(0x008d) < pos(S2C_SKIN_TEXT), "{types:04x?}");
        assert!(pos(S2C_SKIN_TEXT) < pos(0x0072), "{types:04x?}");
        let winsets: Vec<(usize, String)> = after.iter().enumerate()
            .filter(|(_, (t, _))| *t == S2C_WINSET)
            .map(|(i, (_, b))| (i, String::from_utf8_lossy(b).into_owned()))
            .collect();
        assert_eq!(winsets.len(), 3, "{winsets:?}");
        assert!(pos(0x0072) < winsets[0].0 && winsets[0].1.starts_with("pre\0"));
        assert!(winsets[0].0 < pos(S2C_SELFREF));
        assert!(pos(S2C_SELFREF) < winsets[1].0 && winsets[1].1.starts_with("in_login\0"));
        assert!(winsets[1].0 < pos(S2C_REFBIND));
        assert!(pos(S2C_REFBIND) < pos(S2C_CLIENTBIND));
        assert!(pos(S2C_CLIENTBIND) < winsets[2].0 && winsets[2].1.starts_with("post\0"));
        assert!(winsets[2].0 < pos(S2C_MAPGRID));
        assert!(pos(S2C_MAPGRID) < pos(S2C_WORLDSTATE));
        // Header, selfref, and bindings must not be duplicated by send_world_burst.
        assert_eq!(types.iter().filter(|&&t| t == S2C_SKIN_TEXT).count(), 1);
        assert_eq!(types.iter().filter(|&&t| t == S2C_SELFREF).count(), 1);
        assert_eq!(types.iter().filter(|&&t| t == S2C_REFBIND).count(), 1);
        assert_eq!(types.iter().filter(|&&t| t == S2C_CLIENTBIND).count(), 1);
    }

    #[test]
    fn hud_animations_cached_before_world_burst_replay_after_sent_refresh() {
        use super::super::animate::S2C_ANIMATE;
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            ..ServerConfig::default()
        }).unwrap();
        server.set_world(crate::net::wire::capture_world_for_tests());
        let addr = server.local_addr().unwrap();

        // A looping HUD animation already exists in server.animations (e.g. from
        // Visit 1 before reconnect) and a second HUD atom is animated during
        // /client/New while the new connection still has sent_refresh == false.
        server.send_animation_frames(vec![anim_input(701, &[(1, b"A", b"B")])], 10.0);

        let mut peer = MockClient::login(&mut server, addr);
        let login = server.take_logins().pop().unwrap();
        assert!(server.bind_vm_client(login.connection, 19));
        let hud = WireHud {
            placements: vec![
                super::super::wire::WireHudPlacement {
                    object_id: 701, ref_id: 41, key: 1, ver: 1, appid: 11, kind: 2, icon: 0,
                },
                super::super::wire::WireHudPlacement {
                    object_id: 702, ref_id: 42, key: 1, ver: 1, appid: 12, kind: 2, icon: 0,
                },
            ],
            appearances: vec![
                (11, vec![11, 0, 0, 0, 1]),
                (12, vec![12, 0, 0, 0, 2]),
            ],
        };
        server.update_client_hud(login.connection, hud);
        // Animation queued while !sent_refresh must remain cached and pending.
        server.send_animation_frames(vec![anim_input(702, &[(2, b"C", b"D")])], 12.0);
        assert!(!server.clients[0].sent_refresh);

        // Now release the world burst and run the post-burst animation pass.
        let target = ViewTarget {
            mob: 900, eye: 900, pos: Some((8, 5, 0)), dir: 2,
            view: (3, 3), eye_perspective: false, mob_mapped: true,
        };
        assert!(server.bind_target(login.connection, target, None));
        assert!(server.clients[0].sent_refresh);
        server.send_animation_frames(Vec::new(), 12.0);
        server.poll(Duration::ZERO).unwrap();

        let frames = peer.read_until(S2C_ANIMATE);
        // Drain any remaining S2C_ANIMATE in the same burst.
        let mut anim_refs: Vec<u32> = frames.iter()
            .filter(|(t, _)| *t == S2C_ANIMATE)
            .map(|(_, b)| le32(&b[1..5]).unwrap())
            .collect();
        if anim_refs.len() < 2 {
            for (t, b) in peer.read_until(S2C_ANIMATE) {
                if t == S2C_ANIMATE {
                    anim_refs.push(le32(&b[1..5]).unwrap());
                }
            }
        }
        anim_refs.sort_unstable();
        assert_eq!(anim_refs, vec![41, 42], "both cached and pre-burst HUD animations must emit after world burst");
    }

    #[test]
    fn contents_delta_tracks_obj_and_mob_add_update_and_remove_in_stock_format() {
        crate::runtime::with_test_vm(|vm| {
            let mob_class = vm.class_paths.iter().position(|p| p == "/mob").unwrap() as u32;
            let obj_class = vm.class_paths.iter().position(|p| p == "/obj").unwrap() as u32;
            let name_field = vm.strings.iter().position(|s| s == "name").unwrap() as u32;
            let text = |vm: &Vm<'_>, s: &str| Val { tag: 0x06, data: vm.alloc_string(s.to_owned()) };

            let player = vm.heap().alloc(mob_class, &[]);
            let client = vm.heap().alloc(crate::runtime::BUILTIN_CLIENT_CLASS, &[]);
            vm.set_field_by_name(Val::object(client), "mob", Val::object(player));

            let wrench_name = text(vm, "wrench");
            let corgi_name = text(vm, "corgi");
            let item = vm.heap().alloc(obj_class, &[(name_field, wrench_name)]);
            let sloc = text(vm, "CENTER-2:14,SOUTH:5");
            vm.set_field_by_name(Val::object(item), "screen_loc", sloc);
            let pet = vm.heap().alloc(mob_class, &[(name_field, corgi_name)]);

            let mut server = Server::bind(ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                ..ServerConfig::default()
            }).unwrap();
            server.set_world(crate::net::wire::capture_world_for_tests());
            let (mut c, _peer) = loopback_client();
            c.phase = Phase::Active;
            c.key = Some(99);
            c.sent_refresh = true;
            c.vm_client = Some(client);
            server.clients.push(c);

            // Empty inventory emits nothing.
            server.sync_client_contents(vm, client);
            assert!(plain_frames(&server.clients[0]).is_empty());

            // Put obj + mob inside player.contents -> sends 0x0026 appearances + 0x000a adds.
            let frame = vm.standalone_frame(Val::object(player), 0);
            crate::runtime::set_loc(&frame, item, Val::object(player));
            crate::runtime::set_loc(&frame, pet, Val::object(player));
            server.sync_client_contents(vm, client);
            let frames = plain_frames(&server.clients[0]);
            server.clients[0].out.clear();
            let c_pos = frames.iter().position(|(t, _)| *t == S2C_CONTENTS).expect("0x000a sent");
            assert!(frames[..c_pos].iter().any(|(t, _)| *t == S2C_APPEARANCE));
            let obj_ref = server.world.as_ref().unwrap().refs.get(Table::Obj, item).unwrap().0;
            let mob_ref = server.world.as_ref().unwrap().refs.get(Table::Mob, pet).unwrap().0;
            let obj_appid = server.clients[0].sent_contents[&(Table::Obj, obj_ref)].1;
            let mob_appid = server.clients[0].sent_contents[&(Table::Mob, mob_ref)].1;
            let obj_body = server.world.as_ref().unwrap().appearance_body(obj_appid).unwrap();
            let obj_rec = AppearanceRecord::decode(obj_body, false).unwrap();
            assert_eq!(obj_rec.screen_loc, "CENTER-2:14,SOUTH:5", "0x000a must preserve screen_loc for HUD items");
            assert_ne!(obj_rec.word & 0x200, 0, "0x000a screen item must set 0x200 like stock");
            let mob_body = server.world.as_ref().unwrap().appearance_body(mob_appid).unwrap();
            let mob_rec = AppearanceRecord::decode(mob_body, false).unwrap();
            assert!(mob_rec.screen_loc.is_empty(), "non-screen contents item must have empty screen_loc");
            assert_eq!(mob_rec.word & 0x200, 0, "non-screen contents item must leave 0x200 clear like stock");
            assert_eq!(frames[c_pos].1, contents_delta(&[], &[(obj_ref, obj_appid)], &[], &[(mob_ref, mob_appid)]));

            // Unchanged cycle emits nothing.
            server.sync_client_contents(vm, client);
            assert!(plain_frames(&server.clients[0]).is_empty());

            // Renaming carried obj re-emits it in the add section with its new appid.
            let renamed = text(vm, "gold wrench");
            vm.set_field_by_name(Val::object(item), "name", renamed);
            server.sync_client_contents(vm, client);
            let frames2 = plain_frames(&server.clients[0]);
            server.clients[0].out.clear();
            let c2 = frames2.iter().find(|(t, _)| *t == S2C_CONTENTS).expect("rename 0x000a");
            let new_obj_appid = server.clients[0].sent_contents[&(Table::Obj, obj_ref)].1;
            assert_ne!(new_obj_appid, obj_appid);
            assert_eq!(c2.1, contents_delta(&[], &[(obj_ref, new_obj_appid)], &[], &[]));

            // Removing both emits obj_rem and mob_rem.
            crate::runtime::set_loc(&frame, item, Val::null());
            crate::runtime::set_loc(&frame, pet, Val::null());
            server.sync_client_contents(vm, client);
            let frames3 = plain_frames(&server.clients[0]);
            let c3 = frames3.iter().find(|(t, _)| *t == S2C_CONTENTS).expect("remove 0x000a");
            assert_eq!(c3.1, contents_delta(&[obj_ref], &[], &[mob_ref], &[]));
        });
    }

    #[test]
    fn pre_burst_flick_on_hud_button_flushes_after_world_burst() {
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            ..ServerConfig::default()
        }).unwrap();
        server.set_world(crate::net::wire::capture_world_for_tests());
        let addr = server.local_addr().unwrap();

        let mut peer = MockClient::login(&mut server, addr);
        let login = server.take_logins().pop().unwrap();
        assert!(server.bind_vm_client(login.connection, 31));
        let hud = WireHud {
            placements: vec![super::super::wire::WireHudPlacement {
                object_id: 801, ref_id: 55, key: 1, ver: 1, appid: 14, kind: 2, icon: 9,
            }],
            appearances: vec![(14, vec![14, 0, 0, 0, 1])],
        };
        server.update_client_hud(login.connection, hud);

        // flick() during /mob/dead/new_player/Login before sent_refresh queues instead of dropping.
        server.send_flick(&[31], 801, 2, &FlickIcon::State("character_setup_enabled".into()));
        assert_eq!(server.clients[0].pending_flicks.len(), 1);

        let target = ViewTarget {
            mob: 900, eye: 900, pos: Some((8, 5, 0)), dir: 2,
            view: (3, 3), eye_perspective: false, mob_mapped: true,
        };
        assert!(server.bind_target(login.connection, target, None));
        server.poll(Duration::ZERO).unwrap();

        let frames = peer.read_until(S2C_FLICK_STATE);
        assert!(frames.iter().any(|(t, b)| *t == S2C_FLICK_TARGET && b == &flick_target(2, 55, 1, 14)));
        assert!(frames.iter().any(|(t, b)| *t == S2C_FLICK_STATE && b == &flick_state("character_setup_enabled", 2, 55, 9, 1)));
        assert!(server.clients[0].pending_flicks.is_empty());
    }

    #[test]
    fn lazy_verb_definitions_emit_on_first_appearance_not_in_init_burst() {
        let def_11 = vec![11u8, 0, 0xaa];
        let def_22 = vec![22u8, 0, 0xbb];
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            resources: vec![ResourceFile::new("icons/a.dmi", vec![1, 2, 3])],
            verb_frames: vec![def_11.clone(), def_22.clone()],
            verb_definitions: [(11, def_11.clone()), (22, def_22.clone())].into_iter().collect(),
            ..ServerConfig::default()
        }).unwrap();
        let world = crate::net::wire::capture_world_for_tests();
        let mut rec = AppearanceRecord::decode(super::world::APP_MOB, false).unwrap();
        rec.id = 999;
        rec.verbs = vec![11];
        let body = rec.encode([32, 32]);
        server.set_world(world);
        let addr = server.local_addr().unwrap();

        let mut peer = MockClient::login(&mut server, addr);
        let init = peer.read_until(S2C_CLIENT_READY);
        assert!(
            !init.iter().any(|(t, _)| *t == 0x0011),
            "init burst must not eagerly dump 0x0011 verb definitions before C2S_PRODUCED"
        );

        let w = server.world.as_ref().unwrap();
        server.clients[0].send_appearance(w, &body);
        server.clients[0].send_appearance(w, &body);
        server.poll(Duration::ZERO).unwrap();
        let mut got = Vec::new();
        for _ in 0..3 {
            got.extend(peer.read_until(S2C_APPEARANCE));
            if got.iter().filter(|(t, _)| *t == S2C_APPEARANCE).count() >= 2 {
                break;
            }
        }
        let verbs: Vec<&Vec<u8>> = got.iter().filter(|(t, _)| *t == 0x0011).map(|(_, b)| b).collect();
        assert_eq!(verbs, vec![&def_11], "referenced verb 11 must emit once; unused verb 22 must not emit");
        let first_verb = got.iter().position(|(t, _)| *t == 0x0011).unwrap();
        let first_app = got.iter().position(|(t, _)| *t == S2C_APPEARANCE).unwrap();
        assert!(first_verb < first_app, "0x0011 must precede the 0x0026 appearance that references it");
    }

    #[test]
    fn empty_load_rsc_does_not_expire_and_keeps_pushed_offers_queued() {
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            resources: vec![ResourceFile::new("icons/a.dmi", vec![1, 2, 3])],
            ..ServerConfig::default()
        }).unwrap();
        let (mut c, _peer) = loopback_client();
        c.phase = Phase::Active;
        c.key = Some(42);
        c.vm_client = Some(10);
        server.clients.push(c);

        // Offer empty load_rsc (rid = u32::MAX, held_file_bytes = 0) and a queued pushed file.
        server.send_empty_load_rsc(0);
        server.send_file(&[10], 1, 0, "typing_indicator.html", "##action=output_file", b"hi".to_vec(), None);
        assert_eq!(server.clients[0].transfers.len(), 1);
        assert_eq!(server.clients[0].waiting_offers.len(), 1);

        // Advancing well past the 60s transfer idle timeout must not expire empty load_rsc.
        let future = Instant::now() + Duration::from_secs(120);
        let expired = server.clients[0].expire_transfers(future, Duration::from_secs(60));
        assert_eq!(expired, 0);
        assert!(server.clients[0].transfers.contains_key(&u32::MAX));
        server.clients[0].resume_offers(server.config.client_limits.max_active_transfers);
        assert_eq!(server.clients[0].waiting_offers.len(), 1, "pushed file stays queued until empty load_rsc is pulled");
    }

    #[test]
    fn worldstate_sets_f40_when_eye_changes_area_and_omits_within_same_area() {
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            ..ServerConfig::default()
        }).unwrap();
        let mut world = crate::net::wire::capture_world_for_tests();
        let w = usize::from(world.width);
        let h = usize::from(world.height);
        let mut areas = vec![1u32; w * h];
        // Put tile (6, 5) in area 2 while (5, 5) and (5, 6) are in area 1.
        areas[5 * w + 6] = 2;
        world.turf_area_index = vec![areas].into();
        world.area_appids = vec![(0, 1), (1, 101), (2, 102)].into();
        server.set_world(world);
        let addr = server.local_addr().unwrap();

        let mut peer = MockClient::login(&mut server, addr);
        let conn = server.clients[0].conn_id;
        let target = ViewTarget {
            mob: 900, eye: 900, pos: Some((5, 5, 0)), dir: 2,
            view: (0, 0), eye_perspective: false, mob_mapped: true,
        };
        assert!(server.bind_target(conn, target, None));
        server.poll(Duration::ZERO).unwrap();
        let init = peer.read_until(S2C_WORLDSTATE);
        let init_ws = init.iter().rev().find(|(t, _)| *t == S2C_WORLDSTATE).unwrap();
        assert_ne!(init_ws.1[0] & 0x40, 0, "initial 0x0007 carries 0x40 area block");
        assert_eq!(server.clients[0].area_sent, Some(1));

        // Moving within area 1 ((5,5) -> (5,6)) omits 0x40.
        let snapshot = server.world.clone().unwrap();
        assert!(server.clients[0].moved(Some(&snapshot), 900, (5, 6, 0), 1));
        server.poll(Duration::ZERO).unwrap();
        let same_area = peer.read_until(S2C_WORLDSTATE);
        let ws1 = same_area.iter().rev().find(|(t, _)| *t == S2C_WORLDSTATE).unwrap();
        assert_eq!(ws1.1[0] & 0x40, 0, "moving within same area must omit 0x40");

        // Stepping into area 2 ((5,6) -> (6,5)) sets 0x40 with (4, area_ref=2, area_appid=102).
        assert!(server.clients[0].moved(Some(&snapshot), 900, (6, 5, 0), 4));
        server.poll(Duration::ZERO).unwrap();
        let diff_area = peer.read_until(S2C_WORLDSTATE);
        let ws2 = diff_area.iter().rev().find(|(t, _)| *t == S2C_WORLDSTATE).unwrap();
        assert_ne!(ws2.1[0] & 0x40, 0, "crossing into area 2 must set 0x40");
        let needle = [4u8, 2, 0, 0, 0, 102, 0, 0, 0];
        assert!(ws2.1.windows(needle.len()).any(|w| w == needle));
        assert_eq!(server.clients[0].area_sent, Some(2));

        // Teleporting back to area 1 ((6,5) -> (5,5)) sets 0x40 with (4, area_ref=1, area_appid=101).
        server.clients[0].teleport(&snapshot, 900, (5, 5, 0), true);
        server.poll(Duration::ZERO).unwrap();
        let tele = peer.read_until(S2C_WORLDSTATE);
        let ws3 = tele.iter().rev().find(|(t, _)| *t == S2C_WORLDSTATE).unwrap();
        assert_ne!(ws3.1[0] & 0x40, 0, "teleporting into area 1 must set 0x40");
        let needle1 = [4u8, 1, 0, 0, 0, 101, 0, 0, 0];
        assert!(ws3.1.windows(needle1.len()).any(|w| w == needle1));
    }

    #[test]
    fn login_images_flush_before_client_bind_without_post_burst_empty_refresh() {
        use super::super::images::S2C_IMAGE_CREATE;
        crate::runtime::with_test_vm(|vm| {
            let mob_class = vm.class_paths.iter().position(|p| p == "/mob").unwrap() as u32;
            let img_class = vm.class_paths.iter().position(|p| p == "/image").unwrap() as u32;
            let mob = vm.heap().alloc(mob_class, &[]);
            let client_id = vm.heap().alloc(crate::runtime::BUILTIN_CLIENT_CLASS, &[]);
            vm.set_field_by_name(Val::object(client_id), "mob", Val::object(mob));
            let img = vm.heap().alloc(img_class, &[(vm.type_field, Val { tag: 0x3f, data: img_class })]);
            let list_id = vm.lists().create(Vec::new(), false);
            vm.register_client_images(client_id, list_id);
            let frame = vm.standalone_frame(Val::object(mob), 0);
            vm.client_images_add(&frame, list_id, Val::object(img)).unwrap();

            let mut server = Server::bind(ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                ..ServerConfig::default()
            }).unwrap();
            server.set_world(crate::net::wire::capture_world_for_tests());
            let (mut c, _peer) = loopback_client();
            c.phase = Phase::Active;
            c.key = Some(77);
            c.header_sent = true;
            c.skin_sent = true;
            c.vm_client = Some(client_id);
            server.clients.push(c);

            // Simulate /client/New ..(): ClientSelfRef -> mob/Login image -> flush_login_images -> ClientBind.
            server.emit_login_selfref(client_id, mob);
            server.flush_login_images(vm);
            server.emit_login_bind(vm, client_id, mob);
            let pre_burst = plain_frames(&server.clients[0]);
            server.clients[0].out.clear();
            let pos = |t: u16| pre_burst.iter().position(|(k, _)| *k == t).unwrap();
            assert!(pos(S2C_SELFREF) < pos(S2C_IMAGE_CREATE), "0x0033 must follow 0x0071");
            assert!(pos(S2C_IMAGE_CREATE) < pos(S2C_REFBIND), "0x0033 must precede 0x0009");
            assert!(pos(S2C_REFBIND) < pos(S2C_CLIENTBIND), "0x0009 must precede 0x0038");
            assert!(
                !pre_burst.iter().any(|(t, b)| (*t == S2C_INVIEW || *t == S2C_WORLDSTATE) && b == &EMPTY_TABLE_BODY),
                "pre-burst flush_login_images must not send empty map-table refresh"
            );

            // World burst followed by regular flush_images_then_animations emits no trailing empty 0x0008/0x0007.
            let target = ViewTarget {
                mob, eye: mob, pos: Some((5, 5, 0)), dir: 2,
                view: (0, 0), eye_perspective: false, mob_mapped: true,
            };
            let conn = server.clients[0].conn_id;
            assert!(server.bind_target(conn, target, None));
            server.clients[0].sent_refresh = true;
            server.clients[0].out.clear();
            server.flush_images_then_animations(vm);
            let post_burst = plain_frames(&server.clients[0]);
            assert!(
                !post_burst.iter().any(|(t, b)| (*t == S2C_INVIEW || *t == S2C_WORLDSTATE) && b == &EMPTY_TABLE_BODY),
                "post-burst flush must not emit spurious empty 0x0008/0x0007 after login images: {post_burst:?}"
            );

            // A later image change is recorded by the tick's HUD pass and sent by the flush,
            // with the empty pair after it: without that a client draws the image only at its
            // next redraw.
            let later = vm.heap().alloc(img_class, &[(vm.type_field, Val { tag: 0x3f, data: img_class })]);
            for (frame_type, add) in [(S2C_IMAGE_CREATE, true), (super::super::images::S2C_IMAGE_DELETE, false)] {
                server.clients[0].out.clear();
                if add {
                    vm.client_images_add(&frame, list_id, Val::object(later)).unwrap();
                } else {
                    assert!(vm.client_images_remove(&frame, list_id, Val::object(later)));
                }
                server.refresh_client_images(vm, &[]);
                server.flush_images_then_animations(vm);
                let sent: Vec<u16> = plain_frames(&server.clients[0]).iter().map(|(t, _)| *t).collect();
                assert!(sent.ends_with(&[frame_type, S2C_INVIEW, S2C_WORLDSTATE]), "{sent:?}");
                server.clients[0].out.clear();
                server.flush_images_then_animations(vm);
                assert!(plain_frames(&server.clients[0]).is_empty(), "the pair goes out once");
            }
        });
    }

    #[test]
    fn single_target_browse_rsc_across_staged_ticks_preserves_res_sent_and_credits() {
        fn run(serial: bool) -> Vec<(u16, Vec<u8>)> {
            let mut recorded = Vec::new();
            crate::runtime::with_test_vm(|vm| {
                let static_res = ResourceFile::new("icons/base.dmi", vec![1, 2, 3, 4]);
                let mut server = Server::bind(ServerConfig {
                    listen: "127.0.0.1:0".parse().unwrap(),
                    resources: vec![static_res.clone()],
                    ..ServerConfig::default()
                }).unwrap();
                server.capture_serial = serial;
                server.set_world(crate::net::wire::capture_world_for_tests());
                let addr = server.local_addr().unwrap();
                let mut peer = MockClient::login(&mut server, addr);
                let _ = peer.read_until(S2C_CLIENT_READY);
                // Complete initial warm-cache preload (empty load_rsc pull + skin installed).
                peer.send(&mut server, C2S_PRODUCED, &[]);
                peer.send(&mut server, C2S_SYNC_MARKER, b"hdr");
                let _ = peer.read_until(S2C_SYNC_MARKER);
                peer.send(&mut server, C2S_RESOURCE, &make_pull(u32::MAX, 1));
                let _ = peer.read_until(S2C_RESOURCE);

                let conn = server.clients[0].conn_id;
                let client_id = 42u32;
                assert!(server.bind_vm_client(conn, client_id));
                server.clients[0].phase = Phase::Active;
                server.clients[0].skin_sent = true;
                // Client already saw the initial static resource during login.
                let mut client_table: Vec<(u32, u8)> = vec![(static_res.id, static_res.kind)];
                // Drain initial login declaration credit so only new waves grant credits.
                server.clients[0].res_decl_credits = 0;

                let drain_and_verify = |server: &mut Server,
                                        peer: &mut MockClient,
                                        table: &mut Vec<(u32, u8)>,
                                        out: &mut Vec<(u16, Vec<u8>)>|
                 -> Vec<(u32, String)> {
                    let mut named = Vec::new();
                    peer.send(server, C2S_SYNC_MARKER, b"tick");
                    let frames = peer.read_until(S2C_SYNC_MARKER);
                    for (typ, body) in frames {
                        if typ == S2C_SYNC_MARKER {
                            continue;
                        }
                        if typ == S2C_RESLIST {
                            assert_eq!(body.len() % 5, 0, "0x000e body must be 5-byte entries");
                            for entry in body.chunks_exact(5) {
                                let id = le32(&entry[..4]).unwrap();
                                let kind = entry[4];
                                assert!(
                                    !table.contains(&(id, kind)),
                                    "duplicate 0x000e resource entry ({id:#x}, {kind}) shifts client ordinals"
                                );
                                table.push((id, kind));
                            }
                        } else if typ == S2C_BROWSE_RSC {
                            let ord = le32(&body[..4]).unwrap();
                            let name_end = body[4..].iter().position(|&b| b == 0).unwrap();
                            let name = String::from_utf8(body[4..4 + name_end].to_vec()).unwrap();
                            named.push((ord, name));
                        }
                        out.push((typ, body));
                    }
                    named
                };

                // Tick 1: single-client browse_rsc for tgui.bundle.{js,css} inside a staged map tick.
                let tgui_js = ResourceFile::new("tgui.bundle.js", b"console.log('tgui')".to_vec());
                let tgui_css = ResourceFile::new("tgui.bundle.css", b"body{color:red}".to_vec());
                server.begin_map_tick(vm);
                let ord_tgui_js = server.add_dynamic_resource(&tgui_js);
                server.send_browse_rsc(&[client_id], ord_tgui_js, &tgui_js.name);
                let ord_tgui_css = server.add_dynamic_resource(&tgui_css);
                server.send_browse_rsc(&[client_id], ord_tgui_css, &tgui_css.name);
                server.finish_map_tick(vm);

                assert_eq!(server.clients[0].res_sent, 3, "res_sent must survive finish_map_tick");
                assert_eq!(server.clients[0].res_decl_credits, 2, "res_decl_credits must survive finish_map_tick");
                let named1 = drain_and_verify(&mut server, &mut peer, &mut client_table, &mut recorded);
                assert_eq!(named1, vec![(1, "tgui.bundle.js".into()), (2, "tgui.bundle.css".into())]);
                assert_eq!(client_table[1], (tgui_js.id, tgui_js.kind));
                assert_eq!(client_table[2], (tgui_css.id, tgui_css.kind));

                // Cold-cache client declares the newly announced ordinals; must not be refused.
                let mut decl1 = Vec::new();
                decl1.extend_from_slice(&ord_tgui_js.to_le_bytes());
                decl1.extend_from_slice(&ord_tgui_css.to_le_bytes());
                peer.send(&mut server, C2S_RESDECLARE, &decl1);
                assert_eq!(server.clients[0].drops.res_declare_refused, 0);
                let offer1 = peer.read_until(S2C_RESOURCE);
                let (_, offer1_body) = offer1.iter().find(|(t, _)| *t == S2C_RESOURCE).unwrap();
                assert_eq!(le32(&offer1_body[..4]), Some(tgui_js.id));

                // Tick 2: broadcast dynamic icon followed by single-client browse_rsc for tgui-panel.{js,css}.
                let dyn_icon = ResourceFile::new("", vec![0x89, 0x50, 0x4e, 0x47, 1, 2]);
                let panel_js = ResourceFile::new("tgui-panel.bundle.js", b"console.log('panel')".to_vec());
                let panel_css = ResourceFile::new("tgui-panel.bundle.css", b"body{color:blue}".to_vec());
                server.begin_map_tick(vm);
                let ord_icon = server.add_dynamic_resource(&dyn_icon);
                assert_eq!(ord_icon, 3);
                server.catch_up_resource_lists(&[]);
                let ord_panel_js = server.add_dynamic_resource(&panel_js);
                server.send_browse_rsc(&[client_id], ord_panel_js, &panel_js.name);
                let ord_panel_css = server.add_dynamic_resource(&panel_css);
                server.send_browse_rsc(&[client_id], ord_panel_css, &panel_css.name);
                server.finish_map_tick(vm);

                assert_eq!(server.clients[0].res_sent, 6);
                let named2 = drain_and_verify(&mut server, &mut peer, &mut client_table, &mut recorded);
                assert_eq!(named2, vec![(4, "tgui-panel.bundle.js".into()), (5, "tgui-panel.bundle.css".into())]);
                assert_eq!(client_table.len(), 6);
                assert_eq!(client_table[3], (dyn_icon.id, dyn_icon.kind));
                assert_eq!(client_table[4], (panel_js.id, panel_js.kind));
                assert_eq!(client_table[5], (panel_css.id, panel_css.kind));

                let mut decl2 = Vec::new();
                decl2.extend_from_slice(&ord_panel_js.to_le_bytes());
                decl2.extend_from_slice(&ord_panel_css.to_le_bytes());
                peer.send(&mut server, C2S_RESDECLARE, &decl2);
                assert_eq!(server.clients[0].drops.res_declare_refused, 0);
                let offer2 = peer.read_until(S2C_RESOURCE);
                let (_, offer2_body) = offer2.iter().find(|(t, _)| *t == S2C_RESOURCE).unwrap();
                assert_eq!(le32(&offer2_body[..4]), Some(panel_js.id));

                // Tick 3 & 4: single-client dynamic sound, then another single-client browse_rsc.
                let snd = ResourceFile::new("beep.ogg", b"OggS-test-beep".to_vec());
                let sprite = ResourceFile::new("chat_16x16.png", b"PNG-chat-sheet".to_vec());
                server.begin_map_tick(vm);
                let ord_snd = server.add_dynamic_resource(&snd);
                server.send_sound(&[client_id], &SoundFields::plain(ord_snd));
                server.finish_map_tick(vm);
                assert_eq!(server.clients[0].res_sent, 7);
                drain_and_verify(&mut server, &mut peer, &mut client_table, &mut recorded);

                server.begin_map_tick(vm);
                let ord_sprite = server.add_dynamic_resource(&sprite);
                server.send_browse_rsc(&[client_id], ord_sprite, &sprite.name);
                server.finish_map_tick(vm);
                assert_eq!(server.clients[0].res_sent, 8);
                let named4 = drain_and_verify(&mut server, &mut peer, &mut client_table, &mut recorded);
                assert_eq!(named4, vec![(7, "chat_16x16.png".into())]);
                assert_eq!(client_table.len(), 8);
                assert_eq!(client_table[6], (snd.id, snd.kind));
                assert_eq!(client_table[7], (sprite.id, sprite.kind));
            });
            recorded
        }
        assert_eq!(run(false), run(true), "staged single-target resource catch-up must match serial wire stream");
    }

    #[test]
    fn single_target_catch_up_grants_chunk_credits_above_6400() {
        crate::runtime::with_test_vm(|vm| {
            let mut server = Server::bind(ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                ..ServerConfig::default()
            }).unwrap();
            server.set_world(crate::net::wire::capture_world_for_tests());
            let (mut c, _peer) = loopback_client();
            c.phase = Phase::Active;
            c.key = Some(99);
            c.res_listed = true;
            c.res_sent = 0;
            c.res_decl_credits = 0;
            c.vm_client = Some(77);
            server.push_client(c);
            for i in 0..6401u32 {
                let mut f = ResourceFile::new("", i.to_le_bytes().to_vec());
                f.id = i + 1;
                server.dynamic_resources.push(f);
            }
            server.begin_map_tick(vm);
            server.catch_up_resource_lists(&[77]);
            server.finish_map_tick(vm);
            assert_eq!(server.clients[0].res_sent, 6401);
            assert_eq!(server.clients[0].res_decl_credits, 2);
            let frames = plain_frames(&server.clients[0]);
            let reslists: Vec<_> = frames.iter().filter(|(t, _)| *t == S2C_RESLIST).collect();
            assert_eq!(reslists.len(), 2);
            assert_eq!(reslists[0].1.len(), 6400 * 5);
            assert_eq!(reslists[1].1.len(), 5);
        });
    }
}
