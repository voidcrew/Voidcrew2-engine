//! Encoders for the s2c messages the server emits, and parsers for the c2s
//! messages it handles. Formats follow Fugue's `proto/dec_s2c_*` decoders and
//! `net/session.cpp` handlers.

use super::bytes::{le32, Reader, Writer};
use super::client_limits::{
    DEFAULT_MAX_CONTROL_BYTES, DEFAULT_MAX_PARAMS_BYTES, DEFAULT_MAX_TEXT_ARG_BYTES,
};

/// Parse-time string length caps for client-to-server input messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParseStringLimits {
    pub max_control: usize,
    pub max_params: usize,
    pub max_text: usize,
}

impl Default for ParseStringLimits {
    fn default() -> Self {
        Self {
            max_control: DEFAULT_MAX_CONTROL_BYTES,
            max_params: DEFAULT_MAX_PARAMS_BYTES,
            max_text: DEFAULT_MAX_TEXT_ARG_BYTES,
        }
    }
}

pub const S2C_HANDSHAKE: u16 = 0x0001;
pub const S2C_WORLDSTATE: u16 = 0x0007;
pub const S2C_INVIEW: u16 = 0x0008;
pub const S2C_REFBIND: u16 = 0x0009;
/// Inventory delta for `usr.contents`: removed/added obj and mob refs.
pub const S2C_CONTENTS: u16 = 0x000a;
/// Obj-table appearance bind, the `0x0009` shape for the obj table.
pub const S2C_OBJBIND: u16 = 0x0024;
/// "Gone" answers to the atom-table poll: free these mob / obj ids.
pub const S2C_MOB_GONE: u16 = 0x006e;
pub const S2C_OBJ_GONE: u16 = 0x006f;
pub const S2C_RESLIST: u16 = 0x000e;
pub const S2C_CONFIG: u16 = 0x003b;
pub const S2C_CONTROL_FREAK: u16 = 0x00e2;
pub const S2C_APPEARANCE: u16 = 0x0026;
/// Plain `target << text` output: [value\n\0], with no skin control.
pub const S2C_TEXT_OUTPUT: u16 = 0x0027;
pub const S2C_TURFGRID: u16 = 0x0020;
/// Targeted turf/area cell refresh: `[count][cells][looks RLE][regs RLE]`.
pub const S2C_CELL_REFRESH: u16 = 0x00f1;
pub const S2C_REMOTE_REMOVE: u16 = 0x00c9;
pub const S2C_REMOTE_TURFS: u16 = 0x00ca;
pub const S2C_REMOTE_AREAS: u16 = 0x00cb;
/// vis_contents of turfs, objs and mobs (`super::vis`).
pub const S2C_VIS_REFRESH: u16 = 0x00d8;
pub const S2C_CLIENTBIND: u16 = 0x0038;
/// Timing: `[world tick ms][client frame ms]`; a `client.fps` write resends it.
pub const S2C_TIMING: u16 = 0x0037;
/// Map bounds and view: the world's width and height, then ten view words (window or
/// cache size, view, inner view, four margins). The grids that follow are that footprint.
pub const S2C_BOUNDS: u16 = 0x003e;
pub const S2C_MAPGRID: u16 = 0x0061;
/// In-place map refresh on world XY resize (shrink or both axes changed in one
/// tick): same header and RLE body as `0x0061`.
pub const S2C_MAPGRID_RESIZE: u16 = 0x0012;
/// Incremental map refresh: the `0x0061` header and RLE, over only the cells of
/// the new cache footprint outside the previous one (Fugue `g2_mapview.cpp`).
pub const S2C_MAPGRID_DELTA: u16 = 0x0014;
pub const S2C_FLICK_STATE: u16 = 0x006c;
// s2c 0x001e is the world-reboot frame (DreamSeeker reconnects on it); a kick
// is a plain socket shutdown.
pub const WORLD_REBOOT: u16 = 0x001e;
/// `0x000a` inventory delta for `usr.contents`:
/// `[obj_rem_cnt u16][obj_rem_ref u32]*`
/// `[obj_add_cnt u16][(obj_ref u32, appid u32)]*`
/// `[mob_rem_cnt u16][mob_rem_ref u32]*`
/// `[mob_add_cnt u16][(mob_ref u32, appid u32)]*`
pub fn contents_delta(
    obj_rem: &[u32],
    obj_add: &[(u32, u32)],
    mob_rem: &[u32],
    mob_add: &[(u32, u32)],
) -> Vec<u8> {
    let cap = 8 + obj_rem.len() * 4 + obj_add.len() * 8 + mob_rem.len() * 4 + mob_add.len() * 8;
    let mut w = Writer::with_capacity(cap);
    let n = |len: usize| len.min(usize::from(u16::MAX)) as u16;
    w.u16le(n(obj_rem.len()));
    for &r in obj_rem.iter().take(usize::from(u16::MAX)) {
        w.u32le(r);
    }
    w.u16le(n(obj_add.len()));
    for &(r, appid) in obj_add.iter().take(usize::from(u16::MAX)) {
        w.u32le(r).u32le(appid);
    }
    w.u16le(n(mob_rem.len()));
    for &r in mob_rem.iter().take(usize::from(u16::MAX)) {
        w.u32le(r);
    }
    w.u16le(n(mob_add.len()));
    for &(r, appid) in mob_add.iter().take(usize::from(u16::MAX)) {
        w.u32le(r).u32le(appid);
    }
    w.into_vec()
}

/// `[reason u16]` (+ `[version u32]` for reasons 4 and 5), then DD ends the link.
pub const S2C_QUIT: u16 = 0x0000;
/// An established DreamSeeker asks to close this one link.
pub const C2S_QUIT: u16 = 0x0000;
pub const S2C_KEEPALIVE: u16 = 0x0016;
/// `[u32 per member of the client mob's group]`, answering c2s 0x0019.
pub const S2C_GROUP: u16 = 0x0018;
/// `[area u32][appid u32]` / `[area u32]`, answering c2s 0x0085.
pub const S2C_AREA_APPEARANCE: u16 = 0x0086;
pub const S2C_AREA_GONE: u16 = 0x0087;
pub const S2C_SYNC_MARKER: u16 = 0x0090;
pub const S2C_CONNECTION_TEST: u16 = 0x00bf;
pub const S2C_INPUT_RESOLVED: u16 = 0x0039;
pub const S2C_INPUT_CHOICES: u16 = 0x003f;
pub const S2C_INPUT_PROMPT: u16 = 0x0062;
pub const S2C_STAT_PANEL: u16 = 0x006a;
/// `target << sound(...)`: play/update a sound on a client channel.
pub const S2C_SOUND: u16 = 0x006d;
pub const S2C_SELFREF: u16 = 0x0071;
pub const S2C_BROWSE: u16 = 0x0084;
pub const S2C_ALERT: u16 = 0x0092;
pub const S2C_RESOURCE: u16 = 0x009f;
pub const S2C_OUTPUT: u16 = 0x00a7;
pub const S2C_WINSET: u16 = 0x00a8;
pub const S2C_WINGET: u16 = 0x00a9;
/// `client.MeasureText()` query: `[text\0][style\0][width u16][id u32]`.
pub const S2C_MEASURE_TEXT: u16 = 0x00fc;
pub const S2C_SOUND_QUERY: u16 = 0x00fd;
pub const S2C_SKIN_TEXT: u16 = 0x00af;
pub const S2C_SKIN_RES: u16 = 0x00ef;
pub const S2C_CLIENT_READY: u16 = 0x00cd;
pub const S2C_FLICK_TARGET: u16 = 0x00c7;
pub const S2C_HUD: u16 = 0x0076;
pub const S2C_BROWSE_RSC: u16 = 0x00fe;

pub const C2S_HANDSHAKE: u16 = 0x0001;
pub const C2S_INPUT: u16 = 0x0002;
/// Atom-table poll: `[id u32]...` of mob ids / obj ids the client wants
/// re-bound (Fugue `model/resync.h`).
pub const C2S_POLL_MOBS: u16 = 0x000b;
pub const C2S_POLL_OBJS: u16 = 0x003d;
/// Client request for verb definitions it saw in an appearance but has not
/// received yet. The body is a list of little-endian u32 proc ids.
pub const C2S_VERB_REQUEST: u16 = 0x0010;
pub const C2S_KEEPALIVE: u16 = 0x0016;
pub const C2S_LOGIN: u16 = 0x001a;
pub const C2S_CERT_ANSWER: u16 = 0x0036;
/// Resolve a right-click verb's atom argument: `[type mask u32][name.0xref\0]`.
/// Answered with `S2C_INPUT_RESOLVED`; turfs use it because they have no atom
/// table ref and are named to the client by cell id.
pub const C2S_ATOM_ARG_RESOLVE: u16 = 0x002d;
/// Verb-argument expansion: ask the server to evaluate a verb's `in <list>`
/// argproc and return the names the client may pick from.
pub const C2S_VERB_EXPAND: u16 = 0x003f;
/// `in world` verb-argument expansion: `[type mask u32][text\0]`. DD answers
/// with `S2C_INPUT_CHOICES` like `C2S_VERB_EXPAND`, but builds the names from
/// world atoms rather than an argproc list.
pub const C2S_WORLD_ARG_EXPAND: u16 = 0x007c;
/// Verb-argument resolution: ask which value in that list a typed/picked name
/// means. Uses the same request body as `C2S_VERB_EXPAND`.
pub const C2S_LIST_RESOLVE: u16 = 0x0039;
pub const C2S_INPUT_RESOLVE: u16 = 0x0063;
pub const C2S_INPUT_EXPAND: u16 = 0x0064;
pub const C2S_RESDECLARE: u16 = 0x003c;
pub const C2S_FILE_RESULT: u16 = 0x009b;
pub const C2S_RESOURCE: u16 = 0x009f;
pub const C2S_TOPIC: u16 = 0x0081;
pub const C2S_IDLE_REPLY: u16 = 0x0090;
pub const C2S_PRODUCED: u16 = 0x00b7;
/// Single mob / obj resync: one u32 id, answered like the 0x000b/0x003d poll.
pub const C2S_RESYNC_MOB: u16 = 0x0004;
pub const C2S_RESYNC_OBJ: u16 = 0x0005;
/// Bare u32 appearance ids the client lacks (0x000c), or one id (0x0023).
pub const C2S_APPEARANCE_REQUEST: u16 = 0x000c;
pub const C2S_APPEARANCE_REQUEST_ONE: u16 = 0x0023;
/// Bare u32 appearance ids the client dropped from its cache.
pub const C2S_APPEARANCE_DROPPED: u16 = 0x0073;
pub const C2S_CLIENT_RATE: u16 = 0x0017;
pub const C2S_GROUP_REQUEST: u16 = 0x0019;
pub const C2S_AREA_QUERY: u16 = 0x0085;
/// Client's MeasureText answer: `[w u16][h u16][id u32]`.
pub const C2S_MEASURE_TEXT: u16 = 0x00fc;
pub const C2S_SOUND_QUERY: u16 = 0x00fd;
/// Prompt sync marker, echoed back as s2c 0x0090.
pub const C2S_SYNC_MARKER: u16 = 0x008f;
pub const C2S_CONNECTION_TEST: u16 = 0x00bf;

/// Server protocol version and minimum client version DD 516 reports (the
/// `0x0204` / `0x01ea` words of `0x003b`); a client below the minimum is
/// refused at its `0x0001`.
pub const SERVER_PROTOCOL_VERSION: u16 = 516;
pub const MIN_CLIENT_VERSION: u32 = 490;

/// DD's `0x0000` quit reasons.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum QuitReason {
    Unexpected = 2,
    DuplicateKey = 3,
    VersionTooNew = 4,
    VersionTooOld = 5,
    BadKey = 6,
    /// Reserved for an established clock-skew verdict.
    ClockSkew = 7,
    CertificateFailed = 9,
}

/// Whether DD 516 has a handler for this c2s id on a logged-in link (its
/// in-game dispatcher plus the link-level ids). Any other id ends the link
/// with reason 2.
pub fn dd_handles_c2s(typ: u16) -> bool {
    dd_handles_game_c2s(typ) || matches!(typ,
        // Link level, any login state.
        0x00 | 0x01 | 0x15 | 0x36 | 0x42 | 0x82 | 0x1f | 0x28 | 0x9e | 0x9f | 0xbf | 0xc2
    )
}

pub(super) fn dd_handles_game_c2s(typ: u16) -> bool {
    matches!(
        typ,
        // In-game dispatcher.
        0x02 | 0x03 | 0x04 | 0x05 | 0x0b | 0x0c | 0x0d | 0x10 | 0x16 | 0x17 | 0x19 | 0x1d | 0x1e
            | 0x23 | 0x2a | 0x2d | 0x39 | 0x3a | 0x3c | 0x3d | 0x3f | 0x5f | 0x62 | 0x63 | 0x64
            | 0x67 | 0x69 | 0x6a | 0x6b | 0x73 | 0x77 | 0x78 | 0x7c | 0x81 | 0x85 | 0x8f | 0x90
            | 0x92 | 0x9b | 0xa9 | 0xb5 | 0xb7 | 0xfc | 0xfd | 0x100 | 0x101
            // (0xd1, 0xd7 and 0xf5 are accepted only on web-client links.)
    )
}

/// c2s `0x006b`: the player picked a stat tab.
pub const C2S_STAT_TAB: u16 = 0x006b;

/// `0x006b` body `[u16 index][u8 token][name\0]`. DD reads the token and the
/// name only while bytes remain, so a short body still selects by index.
pub fn parse_stat_tab_bounded(body: &[u8], max_name: usize) -> Option<(u16, u8, Option<String>)> {
    let index = u16::from_le_bytes([*body.first()?, *body.get(1)?]);
    let token = body.get(2).copied().unwrap_or(0);
    let name = match body.get(3..).filter(|rest| !rest.is_empty()) {
        None => None,
        Some(rest) => {
            let limit = rest.len().min(max_name.saturating_add(1));
            let end = rest[..limit].iter().position(|&b| b == 0).unwrap_or(rest.len());
            if end > max_name {
                return None;
            }
            Some(String::from_utf8_lossy(&rest[..end]).into_owned())
        }
    };
    Some((index, token, name))
}

#[cfg(test)]
pub fn parse_stat_tab(body: &[u8]) -> Option<(u16, u8, Option<String>)> {
    parse_stat_tab_bounded(body, DEFAULT_MAX_CONTROL_BYTES)
}

// ---------------------------------------------------------------------------
// s2c builders
// ---------------------------------------------------------------------------

/// 0x000e: concatenated [id u32 LE][kind u8], no header.
pub fn res_list(entries: &[(u32, u8)]) -> Vec<u8> {
    let mut w = Writer::with_capacity(entries.len() * 5);
    for &(id, kind) in entries {
        w.u32le(id).u8(kind);
    }
    w.finish()
}

/// 0x00c7: the atom a `flick()` plays on. `aux` is the placement's key/version
/// and `appid` its current appearance id, matching the atom's live `0x0076` or
/// `0x0008` record.
pub fn flick_target(kind: u8, ref_id: u32, aux: u16, appid: u32) -> Vec<u8> {
    let mut w = Writer::with_capacity(11);
    w.u8(kind).u32le(ref_id).u16le(aux).u32le(appid);
    w.finish()
}

/// A whole icon is a VM cache id until delivery resolves its resource ordinal.
#[derive(Clone, Debug)]
pub enum FlickIcon {
    State(String),
    Resource(u32),
}

pub fn flick_resource(ordinal: u32, kind: u8, ref_id: u32, generation: u16) -> Vec<u8> {
    let mut w = Writer::with_capacity(12);
    w.u8(1).u32le(ordinal).u8(kind).u32le(ref_id);
    if generation != 0 { w.u16le(generation); }
    w.finish()
}

/// 0x006c: the icon state a `flick()` temporarily substitutes. The tail names
/// the same atom record as the preceding `0x00c7`, plus the icon resource
/// ordinal already bound to that appearance.
pub fn flick_state(state: &str, kind: u8, ref_id: u32, icon: u32, aux: u16) -> Vec<u8> {
    let mut w = Writer::with_capacity(state.len() + 12);
    w.u8(0).cstr_wire(state).u8(kind).u32le(ref_id).u32le(icon).u16le(aux);
    w.finish()
}

/// BYOND build number carried by the 0x003b body (516.1667).
pub const BYOND_BUILD: u32 = 1667;

/// Native client default associated with the two compiled preload flags.
pub fn compiled_preload_rsc(flags: u32) -> u8 {
    if flags & 0x1000 != 0 { 2 } else { u8::from(flags & 0x0800 == 0) }
}

/// 0x003b: global config.
///
/// Layout (DD's `ServerSendClientFlags`): `[0:8]` per-flag bytes, `[8:12]`
/// resource count, `[12:16]` FormatFlags (the DMB header flags), `[16:20]` the
/// server protocol version (516) and minimum client version (490) as u16s,
/// then the link's local/listed byte, that byte and FormatFlags `0x20000`,
/// the external `client.preload_rsc` URL cstring, the `/client` `default_verb_category`
/// cstring, an optional is-null byte (only when that cstring is empty), the
/// marker `0xff`, the BYOND build and the DMB compile version.
///
/// Flag bytes 3, 6 and 7 are `!(flags bit 6)`, `flags bit 11` and `flags bit
/// 12`; byte 5 carries `client.show_verb_panel` (DMB flag `0x0400` clears it).
/// Not derived yet: bytes 0-1 (set by flag bits 2/3, else whether `/client`
/// overrides two built-in procs), bytes 2 and 4 (unnamed link fields), the
/// extra flags word DD writes when bit 31 is set, the per-client external preload URL and
/// the DMB version, which is written as 516.
///
/// The local byte is written as 1; `set_link_local` patches it per connection.
///
/// `None` means the DM value is `null`; `Some("")` means an empty string. Stock
/// DD distinguishes them with the extra byte before `0xff`. Fugue only decodes
/// FormatFlags; the rest of the layout comes from `ServerSendClientFlags`.
pub fn world_config(
    flags: u32,
    resource_count: u32,
    build: u32,
    default_verb_category: Option<&str>,
) -> Vec<u8> {
    let mut w = Writer::with_capacity(48);
    // DMB FormatFlags bit 0x0400 is `client.show_verb_panel = 0`; stock sends
    // byte 5 as 0 in that case and 1 when the panel is shown.
    let show_verb_panel = flags & NO_VERB_PANEL == 0;
    let bit = |n: u32| ((flags >> n) & 1) as u8;
    w.raw(&[
        0x01, 0x01, 0x01,
        bit(6) ^ 1,
        0x00,
        if show_verb_panel { 1 } else { 0 },
        bit(11),
        bit(12),
    ])
        .u32le(resource_count)
        .u32le(flags)
        .u16le(SERVER_PROTOCOL_VERSION)
        .u16le(MIN_CLIENT_VERSION as u16)
        .u8(1)
        .u8(bit(17))
        .cstr_wire("");
    let category = default_verb_category.unwrap_or("");
    w.cstr_wire(category);
    if category.is_empty() {
        w.u8(if default_verb_category.is_none() { 1 } else { 0 });
    }
    w.u8(0xff)
        .u32le(build)
        .raw(&[0x04, 0x02, 0x00, 0x00]);
    w.into_vec()
}

/// Patch a `world_config` body's FormatFlags for `client.perspective`.
///
/// DD sets `0x0800_0000` when the link is in `EYE_PERSPECTIVE` and clears it
/// for `MOB_PERSPECTIVE` (`SetLinkEyePerspective`/`ServerSendClientFlags`,
/// 101cb540/101e1840). The other bytes of the 0x003b body do not depend on
/// this bit, so a live change only needs this word rewritten before the frame
/// goes out again.
pub fn set_eye_perspective(body: &mut [u8], eye: bool) {
    set_config_flag(body, 0x0800_0000, eye);
}

/// The desktop reads both byte 5 and this inverse format flag for the verb panel.
pub const NO_VERB_PANEL: u32 = 0x400;

/// Bit 13: world is invisible on the hub (`world.visibility == 0` / `-invisible`).
pub const WORLD_INVISIBLE: u32 = 0x0000_2000;

/// Bit 16: DM proc profiler is running (`world.Profile(PROFILE_START)`).
pub const PROFILE_RUNNING: u32 = 0x0001_0000;

/// The DMB default and the per-link 0x003b use the same inverted popup bit.
pub const NO_POPUP_MENUS: u32 = 0x1000_0000;

pub fn set_config_flag(body: &mut [u8], mask: u32, enabled: bool) {
    let Some(flags) = body.get(12..16).and_then(le32) else { return };
    let flags = if enabled { flags | mask } else { flags & !mask };
    if let Some(word) = body.get_mut(12..16) {
        word.copy_from_slice(&flags.to_le_bytes());
    }
}

/// Patch a `world_config` body for one link. DD's local byte is 1 for a
/// local host link (or an address listed in its config) and 0 otherwise; the
/// byte after it repeats it when FormatFlags `0x20000` is set.
pub fn set_link_local(body: &mut [u8], local: bool) {
    let Some(flags) = body.get(12..16).and_then(le32) else { return };
    if body.len() < 22 {
        return;
    }
    body[20] = u8::from(local);
    body[21] = u8::from(local && flags & 0x20000 != 0);
}

/// 0x00c8: `[icon_w u16][icon_h u16][map_format u16]`. The map format is the
/// raw DM constant, so `TILED_ICON_MAP` is `0x8000`.
pub fn tile_size(tile_w: u16, tile_h: u16, map_format: u16) -> Vec<u8> {
    let mut w = Writer::with_capacity(6);
    w.u16le(tile_w).u16le(tile_h).u16le(map_format);
    w.finish()
}

/// 32-character digest stock DD sends after `default` in `0x0072`. Captured
/// from a stock session and replayed: what it hashes is unknown (Fugue reads
/// only the leading world name), so it is not derived from the world.
const WORLD_INFO_DIGEST: &[u8; 32] =
    b"2f31c93010025e78848bc03c067da24f";

/// 0x0072: world info. The leading cstring is the live `world.name`; the four
/// bytes after the `SR` block are process-specific in stock DD and DreamSeeker
/// ignores them, so a fixed value is sufficient.
pub fn world_info(name: &str) -> Vec<u8> {
    let mut w = Writer::with_capacity(name.len() + 77);
    w.cstr_wire(name);
    w.cstr_wire("SR");
    w.raw(&[0; 9]);
    // Process-specific word from a stock capture; replayed as is.
    w.u32le(0x13d4_f712);
    w.raw(&[0x01, 0x00, 0x00]);
    w.cstr_wire("default");
    w.raw(&[0x04, 0x02, 0x00, 0x00]);
    w.u32le(2);
    w.u32le(1);
    w.raw(WORLD_INFO_DIGEST);
    w.u8(0);
    w.raw(&[0x04, 0x02, 0x00, 0x00]);
    w.into_vec()
}

/// 0x00ef: the world skin by resource id. 0xffffffff means no .dmf skin.
/// Layout: [resid u32][hub cstring][control_freak u16].
pub fn skin_resource(res_id: u32, hub: &str, control_freak: u16) -> Vec<u8> {
    let mut w = Writer::with_capacity(8 + hub.len());
    w.u32le(res_id).cstr_wire(hub).u16le(control_freak);
    w.finish()
}

/// 0x00af: [skin cstring][hub cstring][control_freak u16].
pub fn skin_text(dmf: &str, hub: &str, control_freak: u16) -> Vec<u8> {
    let mut w = Writer::new();
    w.cstr_wire(dmf).cstr_wire(hub).u16le(control_freak);
    w.finish()
}

/// 0x0027: [value\n\0]. Direct `target << text` has no control string at all.
/// dd.exe copies the string bytes unchanged, so text macros stay raw `FF xx`.
pub fn output_text(value: &str) -> Vec<u8> {
    let mut w = Writer::with_capacity(value.len() + 2);
    w.raw_wire(value).u8(b'\n').u8(0);
    w.finish()
}

/// 0x00a7: [value\n\0][control\0]. DM url-encodes `value` before it reaches the
/// wire. This is the `output(msg, control)` / `target << output(...)` form.
pub fn output(value: &str, control: &str) -> Vec<u8> {
    let mut w = Writer::with_capacity(value.len() + control.len() + 3);
    w.raw_wire(value).u8(b'\n').u8(0).cstr_wire(control);
    w.finish()
}

/// 0x00a8: [control\0][props\0].
pub fn winset(control: &str, props: &str) -> Vec<u8> {
    let mut w = Writer::new();
    w.cstr_wire(control).cstr_wire(props);
    w.finish()
}

/// 0x0084: [html\0][params\0][flag u8] (flag 1 closes the window).
pub fn browse(html: &str, params: &str, close: bool) -> Vec<u8> {
    let mut w = Writer::new();
    w.cstr_wire(html).cstr_wire(params).u8(if close { 1 } else { 0 });
    w.finish()
}

/// 0x00fe: repeating [ordinal u32][name cstring].
pub fn browse_rsc(records: &[(u32, &str)]) -> Vec<u8> {
    let mut w = Writer::new();
    for &(id, name) in records {
        w.u32le(id).cstr_wire(name);
    }
    w.finish()
}

/// 0x0062: [title\0][default\0][message\0][mask u32][filter u8][filterKind u8][id u32].
pub fn input_prompt(title: &str, default: &str, message: &str, mask: u32, filter: u8, kind: u8, id: u32) -> Vec<u8> {
    let mut w = Writer::new();
    w.cstr_wire(title).cstr_wire(default).cstr_wire(message);
    w.u32le(mask).u8(filter).u8(kind).u32le(id);
    w.finish()
}

/// 0x003f answer to a c2s 0x0064: [count u16][choice\0]*.
pub fn input_choices(choices: &[String]) -> Vec<u8> {
    let mut w = Writer::new();
    w.u16le(choices.len().min(u16::MAX as usize) as u16);
    for choice in choices.iter().take(u16::MAX as usize) {
        w.cstr_wire(choice);
    }
    w.finish()
}

/// 0x0039 answer to a c2s 0x0063: [kind u8][value u32][u32 0].
/// `kind = 0, value = 0xffff` is the null value for a name that is not in the list.
pub fn input_resolved(kind: u8, value: u32) -> Vec<u8> {
    let mut w = Writer::with_capacity(9);
    w.u8(kind).u32le(value).u32le(0);
    w.finish()
}

/// 0x00a9: [control\0][prop\0][reqid u32][flag u8].
pub fn winget_query(control: &str, prop: &str, reqid: u32, flag: u8) -> Vec<u8> {
    let mut w = Writer::new();
    w.cstr_wire(control).cstr_wire(prop).u32le(reqid).u8(flag);
    w.finish()
}

/// 0x00fc: [text\0][style\0][width u16][id u32]. DD measures maptext on the
/// client and parks the calling proc until the client answers.
pub fn measure_text_query(text: &str, style: &str, width: u16, id: u32) -> Vec<u8> {
    let mut w = Writer::new();
    w.cstr_wire(text).cstr_wire(style).u16le(width).u32le(id);
    w.finish()
}

/// Reply to a c2s 0x00a9: [value\0][reqid u32 LE], backslashes doubled.
pub fn winget_reply(value: &str, reqid: u32) -> Vec<u8> {
    let mut w = Writer::new();
    // DD writes the string id with PutStr; backslashes are doubled by the
    // winget reply grammar, and text macros stay raw `FF xx`.
    for &byte in &crate::runtime::text_macro_bytes(value) {
        if byte == b'\\' {
            w.u8(b'\\');
        }
        w.u8(byte);
    }
    w.u8(0).u32le(reqid);
    w.finish()
}

/// 0x0092: [id u32][message\0][title\0][count u16][button\0]*count.
/// DreamDaemon always writes three slots, padding unused buttons with empty strings.
pub fn alert_request(id: u32, message: &str, title: &str, buttons: &[String]) -> Vec<u8> {
    let mut w = Writer::new();
    w.u32le(id).cstr_wire(message).cstr_wire(title);
    let mut slots: Vec<&str> = buttons.iter().map(String::as_str).collect();
    slots.truncate(3);
    while slots.len() < 3 {
        slots.push("");
    }
    w.u16le(3);
    for button in slots {
        w.cstr_wire(button);
    }
    w.finish()
}

/// A null resource reference in a sound message (no file: stop or update).
pub const SOUND_NO_FILE: u32 = 0xffff;

/// The atom a `/sound` follows (`sound.atom`), as one client names it: wire
/// kind, wire ref and the record's generation key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SoundAtomRef {
    pub kind: u8,
    pub ref_id: u32,
    pub key: u16,
}

/// The fields of one sound play, in DD's stored form (after `/sound` var
/// conversion): `pan` is the 0..255 byte with 0x80 as centre, `volume` the
/// 0..255 byte, `environment` -1 for "no change" and -2 for an empty list.
#[derive(Clone, Debug, PartialEq)]
pub struct SoundFields {
    /// Cache reference of the file, `SOUND_NO_FILE` for none.
    pub resource_id: u32,
    /// The second and third entries of a list `file`, `SOUND_NO_FILE` when absent.
    pub extra_files: [u32; 2],
    pub repeat: u8,
    pub wait: u8,
    /// The channel as the script set it (`FloatTos2c`).
    pub channel: i16,
    pub volume: u16,
    pub pan: u16,
    pub frequency: f32,
    pub priority: u8,
    pub status: u8,
    pub environment: i8,
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub falloff: f32,
    /// `echo` given as a list: 18 clamped floats (flag 0x04).
    pub echo: Option<[f32; 18]>,
    /// `environment` given as a non-empty list: 23 clamped floats (flag 0x08).
    pub env_params: Option<[f32; 23]>,
    /// `offset` when it is a number (flag 0x40).
    pub offset: Option<f32>,
    /// `pitch` when it is a nonzero number (flag 0x100).
    pub pitch: Option<f32>,
    /// `params` as text (flag 0x200).
    pub params: Option<String>,
    /// VM object id and wire atom kind of `atom` (flag 0x400); each client
    /// resolves it to its own ref before encoding.
    pub atom: Option<(u32, u8)>,
    /// `transform` given as a list: 9 floats, identity-filled (flag 0x800).
    pub transform: Option<[f32; 9]>,
}

impl SoundFields {
    /// DD's `Sound` constructor state: what `target << 'file.ogg'` plays.
    /// pan 0xffff, volume 0xff and falloff 1.0 are the constructor's own
    /// values, not the `/sound` datum defaults.
    pub fn plain(resource_id: u32) -> Self {
        SoundFields {
            resource_id,
            extra_files: [SOUND_NO_FILE; 2],
            repeat: 0,
            wait: 0,
            channel: 0,
            volume: 0xff,
            pan: 0xffff,
            frequency: 0.0,
            priority: 0,
            status: 0,
            environment: -1,
            x: 0.0,
            y: 0.0,
            z: 0.0,
            falloff: 1.0,
            echo: None,
            env_params: None,
            offset: None,
            pitch: None,
            params: None,
            atom: None,
            transform: None,
        }
    }
}

/// `sound.echo` defaults and limits (18 entries; DM reference "echo var").
pub const SOUND_ECHO_DEFAULT: [f32; 18] = [
    0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.25, 1.5, 1.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 15.0,
];
pub const SOUND_ECHO_MIN: [f32; 18] = [
    -10000.0, -10000.0, -10000.0, -10000.0, -10000.0, 0.0, -10000.0, 0.0, 0.0, 0.0, -10000.0,
    0.0, -10000.0, 0.0, 0.0, 0.0, 0.0, 0.0,
];
pub const SOUND_ECHO_MAX: [f32; 18] = [
    1000.0, 0.0, 1000.0, 0.0, 0.0, 1.0, 0.0, 1.0, 10.0, 10.0, 0.0, 1.0, 0.0, 10.0, 10.0, 10.0,
    10.0, 63.0,
];
/// `sound.environment` list defaults and limits (23 entries; DM reference
/// "environment var").
pub const SOUND_ENV_DEFAULT: [f32; 23] = [
    7.5, 1.0, -1000.0, -100.0, 0.0, 1.49, 0.83, 1.0, -2602.0, 0.007, 200.0, 0.011, 0.25, 0.0,
    0.25, 0.0, -5.0, 5000.0, 250.0, 0.0, 100.0, 100.0, 831.0,
];
pub const SOUND_ENV_MIN: [f32; 23] = [
    1.0, 0.0, -10000.0, -10000.0, -10000.0, 0.1, 0.1, 0.1, -10000.0, 0.0, -10000.0, 0.0, 0.075,
    0.0, 0.04, 0.0, -100.0, 1000.0, 20.0, 0.0, 0.0, 0.0, 0.0,
];
pub const SOUND_ENV_MAX: [f32; 23] = [
    100.0, 1.0, 0.0, 0.0, 0.0, 20.0, 2.0, 2.0, 1000.0, 0.3, 2000.0, 0.1, 0.25, 1.0, 4.0, 1.0,
    0.0, 20000.0, 1000.0, 10.0, 100.0, 100.0, 1023.0,
];

/// `sound.pan` (-100..100) to DD's stored byte: 0 (or anything rounding to 0)
/// is 0x80; otherwise `pan * 1.28 + 0.5` truncated, pulled one step toward
/// zero when positive, plus 0x80, clamped to 0..255.
pub fn sound_pan_byte(pan: f32) -> u16 {
    let scaled = (pan * 1.28 + 0.5) as i32;
    if pan == 0.0 || scaled == 0 {
        return 0x80;
    }
    let step = if scaled >= 1 { scaled - 1 } else { scaled };
    (step + 0x80).clamp(0, 0xff) as u16
}

/// `sound.volume` (0..100) to DD's stored byte: `volume * 2.55 + 0.5`, clamped.
pub fn sound_volume_byte(volume: f32) -> u16 {
    ((volume as f64 * 2.55 + 0.5) as i32).clamp(0, 0xff) as u16
}

/// s2c 0x006d, as DD's sound message builder writes it:
/// `[file u32][repeat u8][wait u8][channel u8][volume u16]`, then, only when
/// some flag is set, a flags byte and the flagged blocks in bit order:
/// 0x01 pan u16 / frequency f32 / priority / status / environment i8;
/// 0x02 x, y, z, falloff f32; 0x04 echo 18 f32; 0x08 environment 23 f32;
/// 0x10 wide channel u16; 0x20 `[count u8]` + extra file refs; 0x40 offset f32;
/// 0x80 (flags past 0xff) the whole u32 flags word; 0x100 pitch f32;
/// 0x200 params text; 0x400 atom `[kind u8][ref u32][key u16]`;
/// 0x800 transform 9 f32. A channel at or past 128 goes in the head byte as
/// `(ch - 1) % 127 + 1` with the real channel in the 0x10 block; below -127
/// the head byte is 0xff. `atom` is this client's ref for `s.atom`; the 0x400
/// block is written only when the client knows the atom.
pub fn sound_play(s: &SoundFields, atom: Option<SoundAtomRef>) -> Vec<u8> {
    let mut flags = 0u32;
    let head_channel = if s.channel >= 0x80 {
        flags |= 0x10;
        ((s.channel as i32 - 1) % 0x7f + 1) as u8
    } else if s.channel < -0x7f {
        0xff
    } else {
        s.channel as u8
    };
    if s.pan != 0x80 || s.frequency != 0.0 || s.priority != 0 || s.status != 0 || s.environment != -1 {
        flags |= 0x01;
    }
    if s.x != 0.0 || s.y != 0.0 || s.z != 0.0 {
        flags |= 0x02;
    }
    if s.echo.is_some() {
        flags |= 0x04;
    }
    if s.env_params.is_some() {
        flags |= 0x08;
    }
    let extra: Vec<u32> = s.extra_files.iter().copied().filter(|&f| f != SOUND_NO_FILE).collect();
    if !extra.is_empty() {
        flags |= 0x20;
    }
    if s.offset.is_some() {
        flags |= 0x40;
    }
    if s.pitch.is_some() {
        flags |= 0x100;
    }
    if s.params.is_some() {
        flags |= 0x200;
    }
    if atom.is_some() {
        flags |= 0x400;
    }
    if s.transform.is_some() {
        flags |= 0x800;
    }
    if flags & !0xff != 0 {
        flags |= 0x80;
    }
    let mut w = Writer::with_capacity(32);
    w.u32le(s.resource_id).u8(s.repeat).u8(s.wait).u8(head_channel).u16le(s.volume);
    if flags == 0 {
        return w.into_vec();
    }
    w.u8(flags as u8);
    if flags & 0x01 != 0 {
        w.u16le(s.pan).f32le(s.frequency).u8(s.priority).u8(s.status).u8(s.environment as u8);
    }
    if flags & 0x02 != 0 {
        w.f32le(s.x).f32le(s.y).f32le(s.z).f32le(s.falloff);
    }
    for v in s.echo.iter().flatten() {
        w.f32le(*v);
    }
    for v in s.env_params.iter().flatten() {
        w.f32le(*v);
    }
    if flags & 0x10 != 0 {
        w.u16le(s.channel as u16);
    }
    if flags & 0x20 != 0 {
        w.u8(extra.len() as u8);
        for f in &extra {
            w.u32le(*f);
        }
    }
    if let Some(offset) = s.offset {
        w.f32le(offset);
    }
    if flags & 0x80 != 0 {
        w.u32le(flags);
    }
    if let Some(pitch) = s.pitch {
        w.f32le(pitch);
    }
    if let Some(params) = &s.params {
        w.cstr_wire(params);
    }
    if let Some(a) = atom {
        w.u8(a.kind).u32le(a.ref_id).u16le(a.key);
    }
    for v in s.transform.iter().flatten() {
        w.f32le(*v);
    }
    w.into_vec()
}

/// s2c 0x0079 `[url\0]`: `target << link(url)`. Fugue `model/browsing.h`:
/// a `?` / `byond://?` url is a Topic for this world, other `byond://` urls
/// join that world, http/https/ftp/mailto open outside the client.
pub const S2C_LINK: u16 = 0x0079;
pub fn link(url: &str) -> Vec<u8> {
    let mut w = Writer::new();
    w.cstr_wire(url);
    w.finish()
}

/// s2c 0x00b1 `[template\0][clone\0]`: `winclone(player, window_name, clone_name)`
/// (Fugue `skin/skinfeed.cpp`).
pub const S2C_WINCLONE: u16 = 0x00b1;
pub fn winclone(template: &str, clone: &str) -> Vec<u8> {
    let mut w = Writer::new();
    w.cstr_wire(template).cstr_wire(clone);
    w.finish()
}

/// s2c 0x00b2 `[window\0][show u8]`: `winshow(player, window, show)`
/// (Fugue `skin/skinfeed.cpp`).
pub const S2C_WINSHOW: u16 = 0x00b2;
pub fn winshow(window: &str, show: bool) -> Vec<u8> {
    let mut w = Writer::new();
    w.cstr_wire(window).u8(show as u8);
    w.finish()
}

/// The direction of the client map, encoded as one cardinal DM direction byte.
pub const S2C_CLIENT_DIR: u16 = 0x0070;
pub fn client_dir(dir: f32) -> Option<Vec<u8>> {
    [1.0, 2.0, 4.0, 8.0].contains(&dir).then(|| vec![dir as u8])
}

/// s2c 0x00b4 `[control\0]`: `target << output(null, control)` empties the
/// control. Stock sent this frame, 10 bytes of body, for
/// `output(null, "rdpicture")` and no `0x00a7`.
pub const S2C_WINDOW_CLEAR: u16 = 0x00b4;
pub fn window_clear(control: &str) -> Vec<u8> {
    let mut w = Writer::new();
    w.cstr_wire(control);
    w.finish()
}

/// Bytes per 0x009f data packet of a whole-file transfer (DD's FileSender).
pub const FILE_PACKET: usize = 0x7fe00;

/// Packet count of a whole-file transfer: the offer plus one packet per
/// started `FILE_PACKET` of data.
pub fn file_packet_count(len: usize) -> u32 {
    (len / FILE_PACKET) as u32 + 1 + (len % FILE_PACKET != 0) as u32
}

/// The 0x009f offer (packet 0) of an uncompressed whole-file transfer, as
/// DD's FileSender writes it: `[res_id][request or 0xffffffff][0][count][has_file u8 1]
/// [len u32][file type u8][name\0][params\0][compressed u8 0]`.
pub fn file_offer(res_id: u32, request: u32, len: usize, file_type: u8, name: &str, params: &str) -> Vec<u8> {
    let mut w = Writer::with_capacity(32 + name.len() + params.len());
    w.u32le(res_id)
        .u32le(request)
        .u32le(0)
        .u32le(file_packet_count(len))
        .u8(1)
        .u32le(len as u32)
        .u8(file_type);
    w.cstr_wire(name).cstr_wire(params);
    w.u8(0);
    w.finish()
}

/// DD's resource type byte for a file name, by extension (case-insensitive):
/// .dmi 3, .bmp 5, .png 6, .gif 0xd, .jpg/.jpeg 0xb, .ddmi 0xc, music
/// (.mid .midi .mod .s3m .xm .it .oxm) 1, sound (.wav .ogg .raw .wma .aiff
/// .mp3) 2, .zip 9, .rsc 10, .ttf/.otf 0xe, anything else 0.
pub fn file_name_type(name: &str) -> u8 {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "dmi" => 3,
        "bmp" => 5,
        "png" => 6,
        "gif" => 0xd,
        "jpg" | "jpeg" => 0xb,
        "ddmi" => 0xc,
        "mid" | "midi" | "mod" | "s3m" | "xm" | "it" | "oxm" => 1,
        "wav" | "ogg" | "raw" | "wma" | "aiff" | "mp3" => 2,
        "zip" => 9,
        "rsc" => 10,
        "ttf" | "otf" => 0xe,
        _ => 0,
    }
}

/// Whether DD refuses to push a file of this name to clients.
pub fn file_push_blocked(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [".exe", ".cab", ".jar", ".com", ".cmd", ".bat"].iter().any(|e| lower.ends_with(e))
}

/// A name in a c2s 0x003f expansion reply. DD's name builder only escapes a
/// leading quote or backslash; the client does the full `listPickText`
/// transformation when the user picks a row.
pub fn verb_choice_text(name: &str) -> String {
    if name.starts_with(['\\', '\'', '"']) {
        format!("\\{name}")
    } else {
        name.to_owned()
    }
}

/// The text stock DreamSeeker sends back in c2s 0x0039 for a picked expansion
/// choice: DM-escape it and write spaces as `-`, with no trailing space.
#[cfg(test)]
pub fn verb_pick_text(choice: &str) -> String {
    let escaped: String = choice.chars().filter(|&c| c != '\r').flat_map(|c| {
        if c == '\t' {
            "\\t".chars().collect::<Vec<_>>()
        } else if c == '\n' {
            "\\n".chars().collect::<Vec<_>>()
        } else if c == '\\' || c == '"' || c == '\'' {
            vec!['\\', c]
        } else {
            vec![c]
        }
    }).collect();
    escaped.replace(' ', "-")
}

/// BYOND's `FullWordsEquiv` for the delimiters that matter to verb names: an
/// exact case-insensitive match, then word-by-word with `-`, space, tab,
/// newline, `.` and backslash escapes treated as equivalent separators.
/// Returns the byte offset in `phrase` just after a full-word match, like
/// BYOND's `FullWordsEquiv` returning a cursor into the phrase. The caller
/// decides whether a partial match is enough.
fn full_words_equiv(w: &[u8], p: &[u8]) -> Option<usize> {
    if w.eq_ignore_ascii_case(p) {
        return Some(p.len());
    }
    let mut i = 0;
    let mut j = 0;
    loop {
        let wi = i;
        while i < w.len() && !matches!(w[i], b' ' | b'\t' | b'\n' | b'.' | b'-' | b'\\') {
            i += 1;
        }
        let seg = &w[wi..i];
        let pj = j;
        while j < p.len() && !matches!(p[j], b' ' | b'\t' | b'\n' | b'.' | b'-' | b'\\') {
            j += 1;
        }
        if p[pj..j].len() < seg.len()
            || !p[pj..pj + seg.len()].eq_ignore_ascii_case(seg)
        {
            return None;
        }
        j = pj + seg.len();
        let Some(sep) = w.get(i).copied() else { return Some(j) };
        let Some(psep) = p.get(j).copied() else { return None };
        match sep {
            b'\\' => {
                let Some(esc) = w.get(i + 1).copied() else { return Some(j) };
                let want = match esc {
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    other => other,
                };
                if psep != want {
                    return None;
                }
                i += 2;
                j += 1;
            }
            b'-' => {
                if psep != b'-' && psep != b' ' {
                    return None;
                }
                i += 1;
                j += 1;
            }
            b' ' | b'\t' | b'\n' => {
                if !matches!(psep, b' ' | b'\t' | b'\n' | b'-') {
                    return None;
                }
                i += 1;
                j += 1;
            }
            b'.' => {
                // A numeric dot suffix is a ref index, not part of the name.
                if psep != b'.' {
                    return None;
                }
                let digits = w[i + 1..].iter().take_while(|&&b| b.is_ascii_digit()).count();
                i += 1 + digits;
                j = (j + 1 + digits).min(p.len());
            }
            _ => unreachable!(),
        }
    }
}

/// One whitespace-delimited word of a name, using the same quote and backslash
/// rules as BYOND's word scanner (`FUN_1024c310`). Returns the start and end of
/// the next word, or `None` at the end of the text.
fn next_word(bytes: &[u8], mut at: usize) -> Option<(usize, usize)> {
    while at < bytes.len() && bytes[at].is_ascii_whitespace() {
        at += 1;
    }
    if at == bytes.len() {
        return None;
    }
    let start = at;
    if matches!(bytes[at], b'\'' | b'"') {
        let quote = bytes[at];
        at += 1;
        while at < bytes.len() {
            if bytes[at] == b'\\' && at + 1 < bytes.len() {
                at += 2;
            } else if bytes[at] == quote {
                return Some((at + 1, at + 1));
            } else {
                at += 1;
            }
        }
        return Some((start, bytes.len()));
    }
    while at < bytes.len() {
        if bytes[at] == b'\\' && at + 1 < bytes.len() {
            at += 2;
        } else if bytes[at].is_ascii_whitespace() {
            break;
        } else {
            at += 1;
        }
    }
    Some((start, at))
}

/// BYOND's `WordsEqual`: a typed word names a phrase if `FullWordsEquiv`
/// consumes the whole phrase from its start or from one of its later words.
pub fn words_equal(word: &str, phrase: &str) -> bool {
    let w = word.as_bytes();
    let bytes = phrase.as_bytes();
    let mut at = 0;
    while let Some((start, end)) = next_word(bytes, at) {
        if full_words_equiv(w, &bytes[start..]) == Some(bytes.len() - start) {
            return true;
        }
        at = end;
    }
    false
}

/// Expansion filters its list by whether the typed text contains the name as a
/// whole word. An empty typed string therefore offers every name.
pub fn contains_full_word(word: &str, text: &str) -> bool {
    let w = word.as_bytes();
    let bytes = text.as_bytes();
    let mut at = 0;
    while let Some((start, end)) = next_word(bytes, at) {
        if full_words_equiv(w, &bytes[start..]).is_some() {
            return true;
        }
        at = end;
    }
    false
}

/// The inverse of `verb_choice_text`: DD escapes only a leading `\`, `'`, or
/// `"` in a choice, and the client removes that one backslash before showing it.
pub fn unescape_verb_text(raw: &str) -> &str {
    if raw.starts_with('\\') && raw.len() > 1 { &raw[1..] } else { raw }
}

/// DreamSeeker appends `.0x<ref>` to atom names in a verb prompt, including in
/// the choice text it sends back with c2s `0x0039`. The server compares that
/// text with the argproc's plain DM names, so strip the suffix first. The
/// suffix itself is checked separately with `atom_arg_ref_from_text`.
pub fn verb_list_choice_text(raw: &str) -> &str {
    let Some((name, hex)) = raw.rsplit_once(".0x").or_else(|| raw.rsplit_once(".0X")) else {
        return raw;
    };
    if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return raw;
    }
    name
}

/// DD appends the typed/picked text to an argproc's arguments only when the
/// proc's declared argument count is exactly the prior arguments plus one.
pub fn verb_argproc_wants_text(declared: usize, prior: usize) -> bool {
    declared == prior + 1
}

/// A choice as stock DreamSeeker names it to the server in c2s 0x0063:
/// DM-escape the text, write spaces as `-`, and append one trailing space.
pub fn input_choice_text(choice: &str) -> String {
    let escaped: String = choice.chars().filter(|&c| c != '\r').flat_map(|c| {
        if c == '\t' {
            "\\t".chars().collect::<Vec<_>>()
        } else if c == '\n' {
            "\\n".chars().collect::<Vec<_>>()
        } else if c == '\\' || c == '"' || c == '\'' {
            vec!['\\', c]
        } else {
            vec![c]
        }
    }).collect();
    let mut named = escaped.replace(' ', "-");
    named.push(' ');
    named
}

// ---------------------------------------------------------------------------
// c2s parsers
// ---------------------------------------------------------------------------

/// c2s 0x003c: concatenated declaration ordinals (u32 LE), bounded to at most
/// `max_entries` so an oversized frame cannot force a huge allocation.
pub fn parse_res_declare_bounded(body: &[u8], max_entries: usize) -> Vec<u32> {
    body.chunks_exact(4).take(max_entries).filter_map(le32).collect()
}

#[derive(Clone, Debug)]
pub struct ResourcePull {
    pub rid: u32,
    pub request: u32,
    pub next_pkt: u32,
}

/// Completion of an application file request, separate from packet acknowledgements.
pub fn parse_file_result(body: &[u8]) -> Option<PromptReply> {
    let mut r = Reader::new(body);
    let id = r.u32le()?;
    let result = r.u8()? as i8;
    let text = if r.is_empty() { String::new() } else { r.cstr_lossy()? };
    if !r.is_empty() { return None; }
    let answer = if result < 0 { PromptAnswer::Null }
        else if !text.is_empty() { PromptAnswer::Text(text) }
        else { PromptAnswer::Num(f32::from(result)) };
    Some(PromptReply { id, answer })
}

/// Operation zero requests a packet. Nine-byte acknowledgements have no packet index.
pub fn parse_resource_pull(body: &[u8]) -> Option<ResourcePull> {
    if body.len() < 9 {
        return None;
    }
    let mut r = Reader::new(body);
    let rid = r.u32le()?;
    let request = r.u32le()?;
    if body.len() == 13 && r.u8()? == 0 {
        Some(ResourcePull { rid, request, next_pkt: r.u32le()? })
    } else {
        None
    }
}

#[derive(Clone, Debug)]
#[cfg(test)]
pub struct WingetRequest {
    pub control: String,
    pub prop: String,
    pub req_id: u32,
    pub flag: u8,
}

#[cfg(test)]
pub fn parse_winget(body: &[u8]) -> Option<WingetRequest> {
    let mut r = Reader::new(body);
    let control = r.cstr_lossy()?;
    let prop = r.cstr_lossy()?;
    let req_id = r.u32le()?;
    let flag = r.u8().unwrap_or(0);
    Some(WingetRequest { control, prop, req_id, flag })
}

/// A decoded `input()`/`alert()` answer. `Choice` is the `(kind, value)` pair
/// the server handed back in `0x0039` for an `in <list>` pick.
#[derive(Clone, Debug, PartialEq)]
pub enum PromptAnswer {
    Text(String),
    Num(f32),
    Sounds(Vec<PlayingSound>),
    Null,
    /// An in-list choice resolved to the index the VM registered in wire order.
    Index(usize),
    /// Raw server value, kept for parsers/tests; the net loop maps it to `Index`.
    Choice { kind: u8, value: u32 },
}

#[derive(Clone, Debug)]
pub struct PromptReply {
    pub id: u32,
    pub answer: PromptAnswer,
}

/// One playing channel reported by DreamSeeker. Resource numbers refer to
/// the same client manifest used by an outgoing sound.
#[derive(Clone, Debug, PartialEq)]
pub struct PlayingSound {
    pub channel: i16,
    pub resource: u32,
    pub repeat: u8,
    pub offset: f32,
    pub length: f32,
    pub wait: f32,
    pub status: u8,
}

pub fn parse_sound_query_reply(body: &[u8]) -> Option<PromptReply> {
    let mut r = Reader::new(body);
    let id = r.u32le()?;
    let count = usize::from(r.u16le()?);
    if r.remaining() != count * 21 { return None; }
    let mut channels = Vec::with_capacity(count);
    for _ in 0..count {
        channels.push(PlayingSound {
            channel: r.u16le()? as i16,
            resource: r.u32le()?,
            repeat: r.u8()?,
            offset: f32::from_bits(r.u32le()?),
            length: f32::from_bits(r.u32le()?),
            wait: f32::from_bits(r.u32le()?),
            status: r.u8()?,
        });
        r.u8()?; // reserved
    }
    Some(PromptReply { id, answer: PromptAnswer::Sounds(channels) })
}

/// c2s 0x00a9: `[value\0][reqid u32 LE]` with backslashes doubled in `value`.
pub fn parse_winget_reply(body: &[u8]) -> Option<(u32, String)> {
    let value_end = body.iter().position(|&b| b == 0)?;
    let raw = String::from_utf8_lossy(&body[..value_end]);
    let value = raw.replace("\\\\", "\\");
    let req_id = body.get(value_end + 1..value_end + 5).and_then(le32)?;
    Some((req_id, value))
}

/// c2s 0x0092: [id u32][answer\0].
pub fn parse_alert_reply_bounded(body: &[u8], max_text: usize) -> Option<PromptReply> {
    let mut r = Reader::new(body);
    let id = r.u32le()?;
    let answer = r.cstr_lossy_bounded(max_text)?;
    Some(PromptReply { id, answer: PromptAnswer::Text(answer) })
}

#[cfg(test)]
pub fn parse_alert_reply(body: &[u8]) -> Option<PromptReply> {
    parse_alert_reply_bounded(body, DEFAULT_MAX_TEXT_ARG_BYTES)
}

/// c2s 0x00fc: [w u16][h u16][id u32]. Both dimensions `0xffff` means null;
/// otherwise DD resumes with the string `"<w>x<h>"`.
pub fn parse_measure_reply(body: &[u8]) -> Option<PromptReply> {
    let mut r = Reader::new(body);
    let w = r.u16le()?;
    let h = r.u16le()?;
    let id = r.u32le()?;
    let answer = if w == 0xffff && h == 0xffff {
        PromptAnswer::Null
    } else {
        PromptAnswer::Text(format!("{w}x{h}"))
    };
    Some(PromptReply { id, answer })
}

/// c2s 0x0062: [kind u8][value][id u32]. Text (kind 2) is DM-escaped, num
/// (kind 1) is an f32, and kind 0 carries either the null ref or a server
/// value from an in-list resolution.
pub fn parse_input_reply_bounded(body: &[u8], max_text: usize) -> Option<PromptReply> {
    let mut r = Reader::new(body);
    let kind = r.u8()?;
    let answer = match kind {
        0x02 => {
            let raw = r.cstr_lossy_bounded(max_text)?;
            PromptAnswer::Text(unescape_input_text(&raw))
        }
        0x01 => PromptAnswer::Num(f32::from_bits(r.u32le()?)),
        0x00 => {
            let value_kind = r.u8()?;
            let value = r.u32le()?;
            if value_kind == 0 && value == 0x0000_ffff {
                PromptAnswer::Null
            } else {
                PromptAnswer::Choice { kind: value_kind, value }
            }
        }
        _ => return None,
    };
    let id = r.u32le()?;
    Some(PromptReply { id, answer })
}

#[cfg(test)]
pub fn parse_input_reply(body: &[u8]) -> Option<PromptReply> {
    parse_input_reply_bounded(body, DEFAULT_MAX_TEXT_ARG_BYTES)
}

/// c2s 0x0064: [00][id u32][u32 0], asking for an in-list prompt's choices.
pub fn parse_input_expand(body: &[u8]) -> Option<u32> {
    if body.first() != Some(&0) {
        return None;
    }
    if body.get(5..9).is_some_and(|tail| tail != [0, 0, 0, 0]) {
        return None;
    }
    le32(body.get(1..5)?)
}

#[derive(Clone, Debug)]
pub struct InputResolveRequest {
    pub choice: String,
    pub id: u32,
}

/// c2s 0x0063: [choice\0][id u32][u32 0].
pub fn parse_input_resolve_bounded(body: &[u8], max_text: usize) -> Option<InputResolveRequest> {
    let mut r = Reader::new(body);
    let choice = r.cstr_lossy_bounded(max_text)?;
    let id = r.u32le()?;
    if r.u32le()? != 0 {
        return None;
    }
    Some(InputResolveRequest { choice, id })
}

#[cfg(test)]
pub fn parse_input_resolve(body: &[u8]) -> Option<InputResolveRequest> {
    parse_input_resolve_bounded(body, DEFAULT_MAX_TEXT_ARG_BYTES)
}

/// c2s 0x002d: `[type mask u32][name.0xref\0]`. DS sends this when a verb
/// offered by right-click takes an `in world` atom it cannot encode directly:
/// a turf has no atom-table ref, so its text name carries the DM ref whose low
/// bits are the flat cell id.
pub fn parse_atom_arg_resolve_bounded(body: &[u8], max_text: usize) -> Option<(u32, String)> {
    let mut r = Reader::new(body);
    Some((r.u32le()?, r.cstr_lossy_bounded(max_text)?))
}

#[cfg(test)]
pub fn parse_atom_arg_resolve(body: &[u8]) -> Option<(u32, String)> {
    parse_atom_arg_resolve_bounded(body, DEFAULT_MAX_TEXT_ARG_BYTES)
}

/// c2s 0x007c: `[type mask u32][text]`. DD writes a NUL at the reader's cursor
/// before `ReadStringRef`, so a stock client's body may omit the terminator.
pub fn parse_world_arg_expand_bounded(body: &[u8], max_text: usize) -> Option<(u32, String)> {
    let mask = le32(body.get(0..4)?)?;
    let rest = body.get(4..)?;
    let limit = rest.len().min(max_text.saturating_add(1));
    let end = rest[..limit].iter().position(|&b| b == 0).unwrap_or(rest.len());
    if end > max_text {
        return None;
    }
    Some((mask, String::from_utf8_lossy(&rest[..end]).into_owned()))
}

#[cfg(test)]
pub fn parse_world_arg_expand(body: &[u8]) -> Option<(u32, String)> {
    parse_world_arg_expand_bounded(body, DEFAULT_MAX_TEXT_ARG_BYTES)
}

/// Turn the `.0x...` suffix DreamSeeker sends into a c2s atom ref. The high
/// byte is BYOND's ref type id; the remaining bits are the wire value: a flat
/// cell for turfs, an atom-table ref for mobs/objs/areas.
pub fn atom_arg_ref_from_text(text: &str) -> Option<(u8, u32)> {
    let hex = text.rsplit_once(".0x").or_else(|| text.rsplit_once(".0X"))?.1;
    let raw = u32::from_str_radix(hex, 16).ok()?;
    let value = raw & 0x00ff_ffff;
    match raw >> 24 {
        0x01 => Some((7, value)), // /turf: kind 7 carries the cell id
        0x02 => Some((1, value)), // /obj
        0x03 => Some((2, value)), // /mob
        0x04 => Some((4, value)), // /area
        _ => None,
    }
}

/// Reverse of `encodeInputText`: stock DreamSeeker escapes backslash, quotes,
/// tab and newline; any other backslash pair drops the backslash.
fn unescape_input_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => {}
            Some(other) => out.push(other),
            None => break,
        }
    }
    out
}

/// One argument of a c2s `0x0002` verb frame. The tags match stock
/// DreamSeeker/Fugue `encodeVerb`: text, number, or an atom reference.
#[derive(Clone, Debug)]
pub enum VerbArg {
    Text(String),
    Number(f32),
    Atom { kind: u8, ref_id: u32, x: u16, y: u16 },
}

fn read_verb_arg(r: &mut Reader<'_>, max_text: usize) -> Option<VerbArg> {
    Some(match read_mouse_value(r, max_text)? {
        MouseValue::Text(text) => VerbArg::Text(text),
        MouseValue::Number(number) => VerbArg::Number(number),
        MouseValue::Atom { kind, ref_id, x, y } => VerbArg::Atom { kind, ref_id, x, y },
    })
}

/// One c2s 0x003f (VerbExpansion) or 0x0039 (ListResolve) request. Both carry
/// the argument's argproc ordinal and type mask, the verb's real src, the
/// arguments already supplied, and the text typed/picked for this argument.
/// DD's `0x003f` handler validates the ordinal against the DMB argproc table;
/// `0x0039` uses the same layout with the choice text in place of the empty
/// expansion text.
#[derive(Clone, Debug)]
pub struct VerbListRequest {
    pub filter: u16,
    pub type_mask: u32,
    pub src_kind: u8,
    pub src_ref: u32,
    pub args: Vec<VerbArg>,
    pub text: String,
}

pub fn parse_verb_list_request_bounded(body: &[u8], max_text: usize) -> Option<VerbListRequest> {
    let mut r = Reader::new(body);
    let filter = r.u16le()?;
    let type_mask = r.u32le()?;
    let src_kind = r.u8()?;
    let src_ref = r.u32le()?;
    let argc = r.u8()? as usize;
    let mut args = Vec::with_capacity(argc);
    for _ in 0..argc {
        args.push(read_verb_arg(&mut r, max_text)?);
    }
    let text = r.cstr_lossy_bounded(max_text)?;
    if !r.is_empty() {
        return None;
    }
    Some(VerbListRequest { filter, type_mask, src_kind, src_ref, args, text })
}

#[cfg(test)]
pub fn parse_verb_list_request(body: &[u8]) -> Option<VerbListRequest> {
    parse_verb_list_request_bounded(body, DEFAULT_MAX_TEXT_ARG_BYTES)
}

/// c2s 0x0002 unified input. The verb shape sent by stock DreamSeeker 516 is
/// `[02 00][id][src kind u8][src ref u32][argc u8][args...]`, the id 4 bytes
/// in a wide-id world and 2 otherwise (the handshake's wide flag; a dd.exe
/// capture of `tests/live` sends `[02 00][03 00][02][01 00 00 00][00]`);
/// `id` is the DMB proc index advertised by the `0x0011` verb frames.
/// One value in a c2s mouse command. Stock DreamSeeker encodes `location` as
/// either an atom reference (tag 0) or a text string (tag 2, for secondary map
/// controls and `screen_loc` names).
#[derive(Clone, Debug)]
pub enum MouseValue {
    Atom { kind: u8, ref_id: u32, x: u16, y: u16 },
    Number(f32),
    Text(String),
}

/// A decoded c2s `0x0002` mouse command. Fugue's `proto/enc_c2s_0002_input.cpp`
/// documents the core shape: `[sub][00 ff ff][over ref][argc][location][control]
/// [params]`. DreamSeeker 516.1667 inserts two extra `00` bytes after the
/// `ff ff` prefix (516.1684 captures do not); the padding variants are all
/// accepted and must consume the whole body. Subtypes 3/4/5/6 are
/// Click/DblClick/MouseUp/MouseDown and 8 is hover; subtype 7
/// (drag/drop/wheel) has a different tail.
#[derive(Clone, Debug)]
pub struct MouseCommand {
    pub sub: u8,
    pub over: MouseValue,
    pub location: MouseValue,
    pub control: String,
    pub params: String,
}

/// A decoded c2s `0x0002` subtype 7 command: one call of the `/client`
/// mouse proc `proc_id` with the client's own argument list. Stock
/// DreamSeeker 516 (Fugue `encodeDragCmd` / `encodeWheelCmd`) writes
/// `[07 00][proc u16/u32][00 ff ff 00 00][argc u8][tagged values...]`.
/// The proc id uses the world's verb-id width: 4 bytes when large ids are in
/// use and the DMB has at least 0xffff procs, otherwise 2.
/// MouseDrop (0x92) and MouseDrag (0x93) carry 7 values, MouseWheel (0x10a) 6.
#[derive(Clone, Debug)]
pub struct MouseExtCommand {
    pub proc_id: u16,
    pub args: Vec<MouseValue>,
}

/// Built-in proc ids stock DreamSeeker names in a subtype 7 command.
pub const PROC_MOUSE_DROP: u16 = 0x0092;
pub const PROC_MOUSE_DRAG: u16 = 0x0093;
pub const PROC_MOUSE_WHEEL: u16 = 0x010a;

impl MouseExtCommand {
    /// The DM name of the proc, for the ids stock DreamSeeker sends.
    pub fn proc_name(&self) -> Option<&'static str> {
        match self.proc_id {
            PROC_MOUSE_DROP => Some("MouseDrop"),
            PROC_MOUSE_DRAG => Some("MouseDrag"),
            PROC_MOUSE_WHEEL => Some("MouseWheel"),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub enum InputCommand {
    Move { dir: u8 },
    Verb { id: u32, src_kind: u8, src_ref: u32, args: Vec<VerbArg> },
    Mouse(MouseCommand),
    MouseExt(MouseExtCommand),
    Other,
}

fn parse_mouse_ext(body: &[u8], wide: bool, limits: ParseStringLimits) -> Option<MouseExtCommand> {
    let mut r = Reader::new(body);
    if r.u8()? != 7 || r.u8()? != 0 {
        return None;
    }
    // DD's subtype-7 reader takes the proc id with the same 2-or-4-byte width
    // as verb ids. TG's wide-id world writes `92 00 00 00` for MouseDrop;
    // reading only the low half misaligns the prefix and drops every drag.
    let proc_id = if wide {
        let id = r.u32le()?;
        if id > u16::MAX as u32 {
            return None;
        }
        id as u16
    } else {
        r.u16le()?
    };
    if r.take(5)? != [0x00, 0xff, 0xff, 0x00, 0x00] {
        return None;
    }
    let argc = r.u8()? as usize;
    let mut args = Vec::with_capacity(argc);
    for idx in 0..argc {
        let max_len = match (proc_id, idx) {
            (PROC_MOUSE_DROP | PROC_MOUSE_DRAG, 4 | 5) => limits.max_control,
            (PROC_MOUSE_WHEEL, 4) => limits.max_control,
            _ => limits.max_params,
        };
        args.push(read_mouse_value(&mut r, max_len)?);
    }
    if !r.is_empty() {
        return None;
    }
    Some(MouseExtCommand { proc_id, args })
}

fn read_atom_ref(r: &mut Reader<'_>) -> Option<MouseValue> {
    let kind = r.u8()?;
    if kind == 3 {
        Some(MouseValue::Atom { kind, ref_id: 0, x: r.u16le()?, y: r.u16le()? })
    } else {
        Some(MouseValue::Atom { kind, ref_id: r.u32le()?, x: 0, y: 0 })
    }
}

fn read_mouse_value(r: &mut Reader<'_>, max_text: usize) -> Option<MouseValue> {
    match r.u8()? {
        0 => read_atom_ref(r),
        1 => Some(MouseValue::Number(f32::from_bits(r.u32le()?))),
        2 => Some(MouseValue::Text(r.cstr_lossy_bounded(max_text)?)),
        _ => None,
    }
}

fn mouse_text(value: MouseValue) -> Option<String> {
    match value {
        MouseValue::Text(text) => Some(text),
        // A null atom is how stock encodes an absent control/location.
        MouseValue::Atom { kind: 0, .. } => Some(String::new()),
        _ => None,
    }
}

fn parse_mouse_at(body: &[u8], sub: u8, padding: usize, limits: ParseStringLimits) -> Option<MouseCommand> {
    let mut r = Reader::new(body);
    if r.u8()? != sub || r.take(3)? != [0x00, 0xff, 0xff] {
        return None;
    }
    // 516.1667 pads the prefix with two zero bytes before the `over` atom ref;
    // 516.1684 (Fugue's captures) goes straight from `ff ff` to the ref.
    for _ in 0..padding {
        if r.u8()? != 0x00 {
            return None;
        }
    }
    let over = read_atom_ref(&mut r)?;
    if r.u8()? != 3 {
        return None;
    }
    let location = read_mouse_value(&mut r, limits.max_params)?;
    let control = mouse_text(read_mouse_value(&mut r, limits.max_control)?)?;
    let params = mouse_text(read_mouse_value(&mut r, limits.max_params)?)?;
    if !r.is_empty() {
        return None;
    }
    Some(MouseCommand { sub, over, location, control, params })
}

fn parse_mouse(body: &[u8], sub: u8, limits: ParseStringLimits) -> Option<MouseCommand> {
    for padding in [2, 1, 0] {
        if let Some(command) = parse_mouse_at(body, sub, padding, limits) {
            return Some(command);
        }
    }
    None
}

/// `wide`: the world's verb id width (`super::appearance::wide_verb_ids`).
pub fn parse_input_bounded(body: &[u8], wide: bool, limits: ParseStringLimits) -> Option<InputCommand> {
    let sub = *body.first()?;
    match sub {
        0 => Some(InputCommand::Move { dir: *body.get(2).unwrap_or(&0) }),
        2 => {
            let mut r = Reader::new(body);
            if r.u8()? != 0x02 || r.u8()? != 0x00 {
                return None;
            }
            let id = if wide {
                r.u32le()?
            } else {
                u32::from(r.u16le()?)
            };
            let src_kind = r.u8()?;
            let src_ref = r.u32le()?;
            let argc = r.u8()? as usize;
            let mut args = Vec::with_capacity(argc);
            for _ in 0..argc {
                // Verb arguments use the same tagged values as mouse commands:
                // [0] is an atom ref, whose kind is a second byte. Reading the
                // tag as the kind shifts every following byte by one and turns
                // a valid obj ref into null on the VM side.
                args.push(read_verb_arg(&mut r, limits.max_text)?);
            }
            Some(InputCommand::Verb { id, src_kind, src_ref, args })
        }
        3..=6 | 8 => parse_mouse(body, sub, limits).map(InputCommand::Mouse),
        7 => parse_mouse_ext(body, wide, limits).map(InputCommand::MouseExt),
        _ => Some(InputCommand::Other),
    }
}

#[cfg(test)]
pub fn parse_input(body: &[u8], wide: bool) -> Option<InputCommand> {
    parse_input_bounded(body, wide, ParseStringLimits::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_layout() {
        let b = output("hello", "mapwindow.map");
        assert_eq!(b, b"hello\n\0mapwindow.map\0");
    }

    #[test]
    fn plain_output_layout() {
        // Stock DD uses 0x0027 for direct `world << text`: no control cstring.
        assert_eq!(output_text("hello"), b"hello\n\0");
    }

    #[test]
    fn client_output_keeps_text_macro_bytes() {
        assert_eq!(output_text("light switch (\u{fffd}\u{16}Corporate Showroom)"),
            b"light switch (\xff\x16Corporate Showroom)\n\0");
        assert_eq!(output("x\u{fffd}\u{15}y", "\u{fffd}\u{16}ctl"), b"x\xff\x15y\n\0\xff\x16ctl\0");
        // A real replacement character is not a marker and stays UTF-8.
        assert_eq!(output_text("x\u{fffd}A"), "x\u{fffd}A\n\0".as_bytes());
    }

    #[test]
    fn dm_text_messages_keep_text_macro_bytes() {
        // Direct winset/browse text and screentips measured by MeasureText
        // keep the raw marker. Tgui titles do not: TG url_encodes a
        // json_encode'd payload, and both encoders consume the pair.
        assert_eq!(winset("air_alarm.window", "title.text=\u{fffd}\u{16}Air Alarm"),
            b"air_alarm.window\0title.text=\xff\x16Air Alarm\0");
        let html = browse("<b>\u{fffd}\u{16}Air Alarm</b>", "", false);
        assert!(html.windows(b"<b>\xff\x16Air Alarm</b>".len())
            .any(|w| w == b"<b>\xff\x16Air Alarm</b>"));
        assert_eq!(measure_text_query("\u{fffd}\u{16}Air Alarm", "", 32, 7),
            b"\xff\x16Air Alarm\0\0\x20\0\x07\0\0\0");
    }

    #[test]
    fn skin_frames_carry_control_freak_independently_of_hub() {
        assert_eq!(skin_resource(0xb5b7_a680, "", 0),
                   vec![0x80, 0xa6, 0xb7, 0xb5, 0, 0, 0]);
        assert_eq!(skin_text("abc", "", 0), b"abc\0\0\0\0");

        assert_eq!(skin_text("", "", 0x1234), &[0, 0, 0x34, 0x12]);
        assert_eq!(skin_resource(0x5d600bed, "Exadv1.spacestation13", 1),
                   [&[0xed, 0x0b, 0x60, 0x5d][..], b"Exadv1.spacestation13\0", &[1, 0][..]].concat());
        assert_eq!(skin_text("abc", "hub", 1), b"abc\0hub\0\x01\x00");
    }

    #[test]
    fn flick_frames_match_captures() {
        // Stock TG lobby button (FlickTarget then FlickState).
        assert_eq!(
            flick_target(2, 0x0eb3, 0x18c7, 0x1126),
            vec![0x02, 0xb3, 0x0e, 0x00, 0x00, 0xc7, 0x18, 0x26, 0x11, 0x00, 0x00]
        );
        assert_eq!(
            flick_state("character_setup_enabled", 2, 0x0eb3, 0x0e12, 0x18c7),
            [
                0x00, 0x63, 0x68, 0x61, 0x72, 0x61, 0x63, 0x74, 0x65, 0x72, 0x5f, 0x73, 0x65,
                0x74, 0x75, 0x70, 0x5f, 0x65, 0x6e, 0x61, 0x62, 0x6c, 0x65, 0x64, 0x00, 0x02,
                0xb3, 0x0e, 0x00, 0x00, 0x12, 0x0e, 0x00, 0x00, 0xc7, 0x18,
            ]
        );
        // Fugue's flickz-world obj capture (appid 3, aux 1, icon 0).
        assert_eq!(
            flick_target(2, 0, 1, 3),
            vec![0x02, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x03, 0x00, 0x00, 0x00]
        );
        assert_eq!(
            flick_state("f_oz1", 2, 0, 0, 1),
            vec![0x00, 0x66, 0x5f, 0x6f, 0x7a, 0x31, 0x00, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0]
        );
    }

    #[test]
    fn whole_icon_flick_names_the_replacement_resource_and_held_atom() {
        assert_eq!(flick_resource(0x1234, 2, 0x456, 7),
                   [1, 0x34, 0x12, 0, 0, 2, 0x56, 4, 0, 0, 7, 0]);
        assert_eq!(flick_resource(0, 1, 17, 0), [1, 0, 0, 0, 0, 1, 17, 0, 0, 0]);
    }

    #[test]
    fn numeric_preload_defaults_match_the_two_config_bytes() {
        for (flags, expected, switches) in [(0, 1, [0, 0]), (0x800, 0, [1, 0]),
                                             (0x1000, 2, [0, 1]), (0x1800, 2, [1, 1])] {
            assert_eq!(compiled_preload_rsc(flags), expected);
            let config = world_config(flags, 2, BYOND_BUILD, None);
            assert_eq!(&config[6..8], &switches);
            assert_eq!(config[22], 0);
        }
    }

    #[test]
    fn world_config_layout() {
        let b = world_config(0x61e6_050d, 5203, BYOND_BUILD, Some("Commands"));
        assert_eq!(b.len(), 41);
        assert_eq!(&b[0..8], &[1, 1, 1, 1, 0, 0, 0, 0]);
        assert_eq!(u32::from_le_bytes(b[8..12].try_into().unwrap()), 5203);
        assert_eq!(u32::from_le_bytes(b[12..16].try_into().unwrap()), 0x61e6_050d);
        assert_eq!(&b[16..20], &[0x04, 0x02, 0xea, 0x01]);
        assert_eq!(&b[20..23], &[0x01, 0x01, 0x00]);
        assert_eq!(&b[23..32], b"Commands\0");
        assert_eq!(b[32], 0xff);
        assert_eq!(u32::from_le_bytes(b[33..37].try_into().unwrap()), 1667);
        assert_eq!(&b[37..41], &[0x04, 0x02, 0x00, 0x00]);
    }

    #[test]
    fn world_config_carries_show_verb_panel() {
        // Stock DMBs with the panel enabled use FormatFlags without 0x0400 and
        // send byte 5 = 1. Setting `client.show_verb_panel = 0` adds 0x0400 and
        // clears that byte.
        let shown = world_config(0x0300, 0, BYOND_BUILD, Some("Commands"));
        assert_eq!(shown[5], 1);
        let hidden = world_config(0x0700, 0, BYOND_BUILD, Some("Commands"));
        assert_eq!(hidden[5], 0);
    }

    #[test]
    fn world_config_derives_flag_bytes_and_local() {
        // Bytes 3, 6, 7: !bit6, bit11, bit12. The second local byte needs 0x20000.
        let b = world_config(0x0040 | 0x0800 | 0x1000, 0, BYOND_BUILD, Some(""));
        assert_eq!((b[3], b[6], b[7]), (0, 1, 1));
        assert_eq!(&b[16..22], &[0x04, 0x02, 0xea, 0x01, 1, 0]);
        let mut tg = world_config(0x61e7_252d, 0, BYOND_BUILD, Some("Commands"));
        assert_eq!(&tg[20..23], &[1, 1, 0]);
        set_link_local(&mut tg, false);
        assert_eq!(&tg[20..23], &[0, 0, 0]);
        set_link_local(&mut tg, true);
        assert_eq!(&tg[20..23], &[1, 1, 0]);
    }

    #[test]
    fn world_config_eye_perspective_bit_toggles() {
        let original = world_config(0x61e6_050d, 0, BYOND_BUILD, Some("Commands"));
        let flags = |b: &[u8]| u32::from_le_bytes(b[12..16].try_into().unwrap());
        assert_eq!(flags(&original) & 0x0800_0000, 0);

        let mut b = original.clone();
        set_eye_perspective(&mut b, true);
        assert_eq!(flags(&b), flags(&original) | 0x0800_0000);
        set_link_local(&mut b, false);
        set_eye_perspective(&mut b, false);
        assert_eq!(flags(&b), flags(&original));
        assert_eq!(b[20], 0, "the link-local patch survives the perspective patch");
        assert_eq!(b[21], 0, "the repeated local byte follows it when bit 17 is set");
        assert_eq!(&b[..12], &original[..12]);
        assert_eq!(&b[16..20], &original[16..20]);
        assert_eq!(&b[22..], &original[22..]);
    }

    #[test]
    fn unexpected_c2s_ids() {
        assert!(dd_handles_c2s(0x0016));
        assert!(dd_handles_c2s(0x0101));
        assert!(!dd_handles_c2s(0x001a)); // login is only valid before login
        assert!(!dd_handles_c2s(0x00d1)); // web-client links only
        assert!(!dd_handles_c2s(0x0007));
    }

    #[test]
    fn world_config_carries_default_verb_category() {
        let b = world_config(0, 0, BYOND_BUILD, Some("Verbs"));
        assert_eq!(&b[23..29], b"Verbs\0");
        assert_eq!(b[29], 0xff);
        assert_eq!(u32::from_le_bytes(b[30..34].try_into().unwrap()), 1667);

        // Stock emits an extra 0 when the category is the empty string and 1
        // when it is null, so DreamSeeker can hide the verb panel.
        let empty = world_config(0, 0, BYOND_BUILD, Some(""));
        assert_eq!(&empty[23..26], &[0, 0, 0xff]);
        assert_eq!(empty.len(), 34);

        let null = world_config(0, 0, BYOND_BUILD, None);
        assert_eq!(&null[23..26], &[0, 1, 0xff]);
        assert_eq!(null.len(), 34);
    }

    #[test]
    fn tile_size_layout() {
        assert_eq!(tile_size(32, 32, 0), vec![0x20, 0x00, 0x20, 0x00, 0x00, 0x00]);
        assert_eq!(tile_size(64, 48, 0x8000), vec![0x40, 0x00, 0x30, 0x00, 0x00, 0x80]);
    }

    #[test]
    fn world_info_uses_live_name() {
        let b = world_info("Field Base");
        assert_eq!(b.len(), 87);
        assert_eq!(&b[..11], b"Field Base\0");
        let tail = &b[11..];
        assert_eq!(tail.len(), 76);
        assert_eq!(&tail[..12], b"SR\0\0\0\0\0\0\0\0\0\0");
        assert_eq!(u32::from_le_bytes(tail[12..16].try_into().unwrap()), 0x13d4_f712);
        assert_eq!(&tail[19..27], b"default\0");
        assert_eq!(&tail[27..31], &[0x04, 0x02, 0x00, 0x00]);
        assert_eq!(u32::from_le_bytes(tail[31..35].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(tail[35..39].try_into().unwrap()), 1);
        assert_eq!(&tail[39..71], WORLD_INFO_DIGEST);
        assert_eq!(&tail[71..], &[0x00, 0x04, 0x02, 0x00, 0x00]);
    }

    #[test]
    fn world_info_keeps_raw_text_markers() {
        // DS strips them in HandleWorldNameMsg; DD writes them raw. TG station
        // names use `\Roman99`, which must survive as FF 2C on the wire.
        let b = world_info("Bay\u{fffd}\u{16}Alpha");
        assert_eq!(&b[..11], b"Bay\xff\x16Alpha\0");
        assert!(!b.windows(3).any(|w| w == [0xef, 0xbf, 0xbd]));
    }

    #[test]
    fn world_config_matches_stock_tg_capture() {
        // The 41-byte 0x003b body a stock 516.1667 DreamDaemon sent for TG:
        // 5303 resources, FormatFlags 0x61e7252d, build 1667.
        let b = world_config(0x61e7_252d, 5303, BYOND_BUILD, Some("Commands"));
        assert_eq!(
            b,
            vec![
                0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00,
                0xb7, 0x14, 0x00, 0x00,
                0x2d, 0x25, 0xe7, 0x61,
                0x04, 0x02, 0xea, 0x01, 0x01, 0x01, 0x00,
                b'C', b'o', b'm', b'm', b'a', b'n', b'd', b's', 0,
                0xff,
                0x83, 0x06, 0x00, 0x00,
                0x04, 0x02, 0x00, 0x00,
            ]
        );
    }

    #[test]
    fn winget_roundtrip() {
        let q = winget_query("mapwindow.map", "style", 7, 1);
        let p = parse_winget(&q).unwrap();
        assert_eq!(p.control, "mapwindow.map");
        assert_eq!(p.prop, "style");
        assert_eq!(p.req_id, 7);
        assert_eq!(p.flag, 1);
        // Stock sends ordinary property requests ending immediately after the id.
        let ordinary = parse_winget(&q[..q.len() - 1]).unwrap();
        assert_eq!((ordinary.req_id, ordinary.flag), (7, 0));
        assert!(parse_winget(&q[..q.len() - 2]).is_none());
        let r = winget_reply(r"a\b", 7);
        assert_eq!(r, b"a\\\\b\0\x07\0\0\0");
        let r = winget_reply("\u{fffd}\u{16}Air Alarm", 8);
        assert_eq!(r, b"\xff\x16Air Alarm\0\x08\0\0\0");
    }

    #[test]
    fn resource_pull_parse() {
        let b = super::super::resource::make_pull(0x11223344, 3);
        let p = parse_resource_pull(&b).unwrap();
        assert_eq!(p.rid, 0x11223344);
        assert_eq!(p.next_pkt, 3);
    }

    #[test]
    fn verb_input_narrow_ids() {
        // dd.exe on tests/live (a small world): `Where` is proc 3 on the own mob.
        let frame = [0x02, 0x00, 0x03, 0x00, 0x02, 0x01, 0x00, 0x00, 0x00, 0x00];
        match parse_input(&frame, false).unwrap() {
            InputCommand::Verb { id, src_kind, src_ref, args } => {
                assert_eq!((id, src_kind, src_ref), (3, 2, 1));
                assert!(args.is_empty());
            }
            other => panic!("expected verb, got {other:?}"),
        }
    }

    #[test]
    fn verb_input_layout() {
        // Toggle Status Bar: id 34724, client src, no args.
        let frame = [0x02, 0x00, 0xa4, 0x87, 0, 0, 0x08, 0, 0, 0, 0, 0x00];
        match parse_input(&frame, true).unwrap() {
            InputCommand::Verb { id, src_kind, src_ref, args } => {
                assert_eq!(id, 34724);
                assert_eq!(src_kind, 8);
                assert_eq!(src_ref, 0);
                assert!(args.is_empty());
            }
            other => panic!("expected verb, got {other:?}"),
        }

        // Say: id 43662, own mob src, one text argument.
        let mut frame = vec![0x02, 0x00, 0x8e, 0xaa, 0, 0, 0x02, 0x4c, 0x0a, 0x00, 0x00, 0x01, 0x02];
        frame.extend_from_slice(b"hello\0");
        match parse_input(&frame, true).unwrap() {
            InputCommand::Verb { id, src_kind, src_ref, args } => {
                assert_eq!(id, 43662);
                assert_eq!(src_kind, 2);
                assert_eq!(src_ref, 0x0a4c);
                match &args[0] {
                    VerbArg::Text(s) => assert_eq!(s, "hello"),
                    other => panic!("expected text, got {other:?}"),
                }
            }
            other => panic!("expected verb, got {other:?}"),
        }

        // Wide verb id above u16::MAX (e.g. 70805 = 0x0001_1495, Eject Contents).
        let frame = [0x02, 0x00, 0x95, 0x14, 0x01, 0x00, 0x01, 0x09, 0x00, 0x00, 0x00, 0x00];
        match parse_input(&frame, true).unwrap() {
            InputCommand::Verb { id, src_kind, src_ref, args } => {
                assert_eq!((id, src_kind, src_ref), (70_805, 1, 9));
                assert!(args.is_empty());
            }
            other => panic!("expected verb, got {other:?}"),
        }
    }

    #[test]
    fn verb_input_atom_ref_layout() {
        // dd.exe on the minimal right-click probe: one obj argument, ref 0.
        let frame = [0x02, 0x00, 0x04, 0x00, 0x02, 0, 0, 0, 0, 0x01, 0x00, 0x01, 0, 0, 0, 0];
        match parse_input(&frame, false).unwrap() {
            InputCommand::Verb { args, .. } => match &args[0] {
                VerbArg::Atom { kind, ref_id, x, y } => {
                    assert_eq!((*kind, *ref_id, *x, *y), (1, 0, 0, 0));
                }
                other => panic!("expected atom ref, got {other:?}"),
            },
            other => panic!("expected verb, got {other:?}"),
        }

        // TG's obj argument names a live ref; the kind byte must not be read as
        // the first byte of the u32.
        let frame = [0x02, 0x00, 0x04, 0x00, 0x02, 0, 0, 0, 0, 0x01, 0x00, 0x01, 0x92, 0x20, 0, 0];
        match parse_input(&frame, false).unwrap() {
            InputCommand::Verb { args, .. } => match &args[0] {
                VerbArg::Atom { kind, ref_id, .. } => assert_eq!((*kind, *ref_id), (1, 0x2092)),
                other => panic!("expected atom ref, got {other:?}"),
            },
            other => panic!("expected verb, got {other:?}"),
        }

        // TG's View Variables is `in world`, so the client sends a turf cell id
        // (kind 7) rather than wire coordinates.
        let frame = [
            0x02, 0x00, 0x73, 0x70, 0x08, 0, 0, 0, 0, 0x01, 0x00, 0x07, 0xfe, 0x89, 0x01, 0x00,
        ];
        match parse_input(&frame, false).unwrap() {
            InputCommand::Verb { args, .. } => match &args[0] {
                VerbArg::Atom { kind, ref_id, x, y } => {
                    assert_eq!((*kind, *ref_id, *x, *y), (7, 0x189fe, 0, 0));
                }
                other => panic!("expected turf ref, got {other:?}"),
            },
            other => panic!("expected verb, got {other:?}"),
        }
    }

    #[test]
    fn mouse_input_layout() {
        // Stock 516 click on turf (14,25) from Fugue's secmapmouse capture.
        let mut body = vec![0x03, 0x00, 0xff, 0xff, 0x03, 0x0d, 0x00, 0x18, 0x00, 0x03];
        body.extend_from_slice(&[0x00, 0x03, 0x0d, 0x00, 0x18, 0x00]);
        body.extend_from_slice(b"\x02main.map\0");
        body.extend_from_slice(b"\x02icon-x=16;icon-y=16;left=1;button=left;screen-loc=9:16,7:16\0");
        match parse_input(&body, true).unwrap() {
            InputCommand::Mouse(mouse) => {
                assert_eq!(mouse.sub, 3);
                assert!(matches!(mouse.over, MouseValue::Atom { kind: 3, x: 13, y: 24, .. }));
                assert!(matches!(mouse.location, MouseValue::Atom { kind: 3, x: 13, y: 24, .. }));
                assert_eq!(mouse.control, "main.map");
                assert_eq!(mouse.params, "icon-x=16;icon-y=16;left=1;button=left;screen-loc=9:16,7:16");
            }
            other => panic!("expected mouse, got {other:?}"),
        }
    }

    #[test]
    fn hover_input_layout() {
        // Fugue's mousehover-world capture: entering obj ref 0 over turf (22,20).
        let mut body = vec![
            0x08, 0x00, 0xff, 0xff, 0x01, 0x00, 0x00, 0x00, 0x00, 0x03, 0x00, 0x03, 0x15, 0x00,
            0x13, 0x00,
        ];
        body.extend_from_slice(b"\x02main.map\0");
        body.extend_from_slice(
            b"\x02icon-x=16;icon-y=16;screen-loc=9:16,7:16\0",
        );
        match parse_input(&body, true).unwrap() {
            InputCommand::Mouse(mouse) => {
                assert_eq!(mouse.sub, 8);
                assert!(matches!(mouse.over, MouseValue::Atom { kind: 1, ref_id: 0, .. }));
                assert!(matches!(mouse.location, MouseValue::Atom { kind: 3, x: 21, y: 19, .. }));
                assert_eq!(mouse.control, "main.map");
                assert_eq!(mouse.params, "icon-x=16;icon-y=16;screen-loc=9:16,7:16");
            }
            other => panic!("expected mouse, got {other:?}"),
        }

        // Pointer leaving the map: over, location and control are null atoms.
        let leave = [
            0x08, 0x00, 0xff, 0xff, 0x00, 0xff, 0xff, 0x00, 0x00, 0x03, 0x00, 0x00, 0xff, 0xff,
            0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0x00, 0x00, 0x02, 0x00,
        ];
        match parse_input(&leave, true).unwrap() {
            InputCommand::Mouse(mouse) => {
                assert_eq!(mouse.sub, 8);
                assert!(matches!(mouse.over, MouseValue::Atom { kind: 0, .. }));
                assert_eq!(mouse.control, "");
                assert_eq!(mouse.params, "");
            }
            other => panic!("expected mouse, got {other:?}"),
        }
    }

    #[test]
    fn mouse_input_layout_516_1667() {
        // Real stock TG click on HUD object 10709 ("View Changelog"), captured
        // from DreamSeeker 516.1667. Its mouse bodies have two extra 00 bytes
        // after the `00 ff ff` prefix compared with Fugue's 516.1684 captures.
        let mut body = vec![
            0x03, 0x00, 0xff, 0xff, 0x00, 0x00, 0x01, 0xd5, 0x29, 0x00, 0x00, 0x03,
            0x00, 0x00, 0xff, 0xff, 0x00, 0x00,
        ];
        body.extend_from_slice(b"\x02mapwindow.map\0");
        body.extend_from_slice(
            b"\x02icon-x=16;icon-y=14;left=1;button=left;screen-loc=10:9,11:28\0",
        );
        match parse_input(&body, true).unwrap() {
            InputCommand::Mouse(mouse) => {
                assert_eq!(mouse.sub, 3);
                assert!(matches!(
                    mouse.over,
                    MouseValue::Atom { kind: 1, ref_id: 0x29d5, .. }
                ));
                assert!(matches!(mouse.location, MouseValue::Atom { kind: 0, .. }));
                assert_eq!(mouse.control, "mapwindow.map");
                assert_eq!(
                    mouse.params,
                    "icon-x=16;icon-y=14;left=1;button=left;screen-loc=10:9,11:28"
                );
            }
            other => panic!("expected mouse, got {other:?}"),
        }
    }

    #[test]
    fn alert_request_layout() {
        let buttons = vec!["Yes".to_owned(), "No".to_owned()];
        let b = alert_request(7, "msg", "title", &buttons);
        let mut expected = vec![7, 0, 0, 0];
        expected.extend_from_slice(b"msg\0title\0");
        expected.extend_from_slice(&[3, 0]);
        expected.extend_from_slice(b"Yes\0No\0\0");
        assert_eq!(b, expected);
    }

    #[test]
    fn input_frame_layouts() {
        let prompt = input_prompt("T", "D", "M", 0x1080, 0, 0x40, 9);
        let mut expected = b"T\0D\0M\0".to_vec();
        expected.extend_from_slice(&[0x80, 0x10, 0, 0, 0, 0x40, 9, 0, 0, 0]);
        assert_eq!(prompt, expected);

        let choices = input_choices(&["Plain Room".to_owned(), "Twin".to_owned()]);
        let mut expected = vec![2, 0];
        expected.extend_from_slice(b"Plain Room\0Twin\0");
        assert_eq!(choices, expected);

        assert_eq!(input_resolved(0x04, 1), [4, 1, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(input_resolved(0, 0xffff), [0, 0xff, 0xff, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn atom_arg_resolve_matches_stock() {
        // Captured from dd.exe on the minimal `T as turf in world` probe.
        let mut body = 0x20u32.to_le_bytes().to_vec();
        body.extend_from_slice(b"probe-wall.0x1000029\0");
        assert_eq!(
            parse_atom_arg_resolve(&body),
            Some((0x20, "probe-wall.0x1000029".to_owned()))
        );
        assert_eq!(
            atom_arg_ref_from_text("probe-wall.0x1000029"),
            Some((7, 0x29))
        );
        assert_eq!(input_resolved(7, 0x29), [7, 0x29, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(atom_arg_ref_from_text("obj.0x2002092"), Some((1, 0x2092)));
        assert_eq!(atom_arg_ref_from_text("datum.0x21000001"), None);
    }

    #[test]
    fn world_arg_expand_tolerates_missing_terminator() {
        let mut body = 0x0001u32.to_le_bytes().to_vec();
        body.extend_from_slice(b"assistant\0");
        assert_eq!(
            parse_world_arg_expand(&body),
            Some((1, "assistant".to_owned()))
        );
        body.pop();
        assert_eq!(
            parse_world_arg_expand(&body),
            Some((1, "assistant".to_owned()))
        );
        assert_eq!(parse_world_arg_expand(&[1, 0, 0]), None);
    }

    #[test]
    fn input_choice_text_matches_stock() {
        assert_eq!(input_choice_text("Plain Room"), "Plain-Room ");
        assert_eq!(input_choice_text("Captain's Office"), "Captain\\'s-Office ");
        assert_eq!(input_choice_text("Odd [x] a\\b"), "Odd-[x]-a\\\\b ");
    }

    #[test]
    fn resolve_matches_already_escaped_choice() {
        // DreamSeeker sends listPickText(shown); the server must compare it
        // directly with input_choice_text(shown), not escape the request twice.
        let shown = "Regular Restart";
        let sent = input_choice_text(shown);
        let mut resolve = sent.clone().into_bytes();
        resolve.push(0);
        resolve.extend_from_slice(&41u32.to_le_bytes());
        resolve.extend_from_slice(&[0, 0, 0, 0]);
        let req = parse_input_resolve(&resolve).unwrap();
        assert_eq!(req.choice, "Regular-Restart ");
        assert_eq!(req.choice, input_choice_text(shown));
        assert_ne!(input_choice_text(&req.choice), req.choice);
    }

    #[test]
    fn prompt_reply_parsing() {
        let mut text = vec![2];
        text.extend_from_slice(b"a\\nb\\tc\\\\d\0");
        text.extend_from_slice(&9u32.to_le_bytes());
        let reply = parse_input_reply(&text).unwrap();
        assert_eq!(reply.id, 9);
        assert_eq!(reply.answer, PromptAnswer::Text("a\nb\tc\\d".into()));

        let mut num = vec![1];
        num.extend_from_slice(&42.5f32.to_bits().to_le_bytes());
        num.extend_from_slice(&7u32.to_le_bytes());
        assert_eq!(parse_input_reply(&num).unwrap().answer, PromptAnswer::Num(42.5));

        let mut null = vec![0, 0];
        null.extend_from_slice(&0x0000_ffffu32.to_le_bytes());
        null.extend_from_slice(&3u32.to_le_bytes());
        assert_eq!(parse_input_reply(&null).unwrap().answer, PromptAnswer::Null);

        let mut value = vec![0, 0x06];
        value.extend_from_slice(&0x1b7u32.to_le_bytes());
        value.extend_from_slice(&3u32.to_le_bytes());
        assert_eq!(
            parse_input_reply(&value).unwrap().answer,
            PromptAnswer::Choice { kind: 0x06, value: 0x1b7 }
        );

        let mut alert = 4u32.to_le_bytes().to_vec();
        alert.extend_from_slice(b"Yes\0");
        let reply = parse_alert_reply(&alert).unwrap();
        assert_eq!(reply.id, 4);
        assert_eq!(reply.answer, PromptAnswer::Text("Yes".into()));
    }

    #[test]
    fn measure_text_query_layout() {
        let body = measure_text_query("<b>hi</b>", "font-size:24px", 321, 77);
        let mut expected = b"<b>hi</b>\0font-size:24px\0".to_vec();
        expected.extend_from_slice(&321u16.to_le_bytes());
        expected.extend_from_slice(&77u32.to_le_bytes());
        assert_eq!(body, expected);
    }

    #[test]
    fn measure_text_reply_parsing() {
        let mut body = 91u16.to_le_bytes().to_vec();
        body.extend_from_slice(&22u16.to_le_bytes());
        body.extend_from_slice(&12u32.to_le_bytes());
        let reply = parse_measure_reply(&body).unwrap();
        assert_eq!(reply.id, 12);
        assert_eq!(reply.answer, PromptAnswer::Text("91x22".into()));

        let mut null = vec![0xff, 0xff, 0xff, 0xff];
        null.extend_from_slice(&3u32.to_le_bytes());
        let reply = parse_measure_reply(&null).unwrap();
        assert_eq!(reply.id, 3);
        assert_eq!(reply.answer, PromptAnswer::Null);
    }

    #[test]
    fn prompt_request_parsing() {
        let mut expand = vec![0];
        expand.extend_from_slice(&11u32.to_le_bytes());
        expand.extend_from_slice(&[0, 0, 0, 0]);
        assert_eq!(parse_input_expand(&expand), Some(11));

        let mut resolve = b"Plain-Room \0".to_vec();
        resolve.extend_from_slice(&11u32.to_le_bytes());
        resolve.extend_from_slice(&[0, 0, 0, 0]);
        let req = parse_input_resolve(&resolve).unwrap();
        assert_eq!(req.id, 11);
        assert_eq!(req.choice, "Plain-Room ");
    }

    #[test]
    fn plain_sound_matches_dd_constructor() {
        // `<< 'x.ogg'`: pan 0xffff forces flag 0x01; env -1 rides along.
        let b = sound_play(&SoundFields::plain(5), None);
        let mut want = vec![5, 0, 0, 0, 0, 0, 0, 0xff, 0x00, 0x01, 0xff, 0xff];
        want.extend_from_slice(&0f32.to_le_bytes());
        want.extend_from_slice(&[0, 0, 0xff]);
        assert_eq!(b, want);
    }

    #[test]
    fn centred_sound_has_no_flag_byte() {
        let mut s = SoundFields::plain(SOUND_NO_FILE);
        s.pan = sound_pan_byte(0.0);
        s.volume = sound_volume_byte(100.0);
        s.channel = 3;
        assert_eq!(sound_play(&s, None), vec![0xff, 0xff, 0, 0, 0, 0, 3, 0xff, 0]);
    }

    #[test]
    fn sound_channels_fold_past_127() {
        let mut s = SoundFields::plain(1);
        s.pan = 0x80;
        s.channel = 127;
        assert_eq!(sound_play(&s, None)[6], 127);
        assert_eq!(sound_play(&s, None).len(), 9);
        s.channel = 128;
        let b = sound_play(&s, None);
        assert_eq!((b[6], b[9]), (1, 0x10));
        assert_eq!(&b[10..], &128u16.to_le_bytes());
        s.channel = 1024;
        let b = sound_play(&s, None);
        assert_eq!(b[6], ((1024 - 1) % 127 + 1) as u8);
        assert_eq!(&b[10..], &1024u16.to_le_bytes());
        s.channel = -128;
        assert_eq!(sound_play(&s, None)[6], 0xff);
    }

    #[test]
    fn sound_pan_and_volume_bytes() {
        assert_eq!(sound_pan_byte(0.0), 0x80);
        assert_eq!(sound_pan_byte(100.0), 0xff);
        assert_eq!(sound_pan_byte(-100.0), 1);
        assert_eq!(sound_pan_byte(50.0), 0x80 + 63);
        assert_eq!(sound_pan_byte(0.3), 0x80);
        assert_eq!(sound_volume_byte(100.0), 255);
        assert_eq!(sound_volume_byte(50.0), 127);
        assert_eq!(sound_volume_byte(-5.0), 0);
    }

    #[test]
    fn sound_long_flags_order() {
        // xyz -> 0x02 (falloff only rides along); offset 0x40; params 0x200
        // pushes the flags past a byte: 0x80 and the u32 word after offset.
        let mut s = SoundFields::plain(2);
        s.pan = 0x80;
        s.falloff = 7.0;
        assert_eq!(sound_play(&s, None).len(), 9, "falloff alone sets no flag");
        s.x = 1.0;
        s.offset = Some(2.5);
        s.params = Some("on-end=.x".into());
        s.atom = Some((9, 2));
        let atom = SoundAtomRef { kind: 2, ref_id: 0x44, key: 3 };
        let b = sound_play(&s, Some(atom));
        let flags = 0x02 | 0x40 | 0x200 | 0x400 | 0x80u32;
        assert_eq!(b[9], flags as u8);
        let mut want = b[..10].to_vec();
        for v in [1.0f32, 0.0, 0.0, 7.0, 2.5] {
            want.extend_from_slice(&v.to_le_bytes());
        }
        want.extend_from_slice(&flags.to_le_bytes());
        want.extend_from_slice(b"on-end=.x\0");
        want.push(2);
        want.extend_from_slice(&0x44u32.to_le_bytes());
        want.extend_from_slice(&3u16.to_le_bytes());
        assert_eq!(b, want);
    }

    #[test]
    fn sound_blocks_and_extra_files() {
        let mut s = SoundFields::plain(2);
        s.pan = 0x80;
        s.echo = Some(SOUND_ECHO_DEFAULT);
        s.env_params = Some(SOUND_ENV_DEFAULT);
        s.extra_files = [7, SOUND_NO_FILE];
        s.transform = Some([1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0]);
        let b = sound_play(&s, None);
        assert_eq!(b[9], 0x04 | 0x08 | 0x20 | 0x80);
        // head 9, flags 1, echo 72, env 92, files 5, flag word 4, transform 36
        assert_eq!(b.len(), 9 + 1 + 72 + 92 + 5 + 4 + 36);
        assert_eq!(&b[10 + 72 + 92..10 + 72 + 92 + 5], &[1, 7, 0, 0, 0]);
    }

    #[test]
    fn skin_frames() {
        assert_eq!(winclone("popupwindow", "camera"), b"popupwindow\0camera\0");
        assert_eq!(winshow("camera", false), b"camera\0\0");
        assert_eq!(winshow("camera", true), b"camera\0\x01");
        assert_eq!(link("byond://?src=1"), b"byond://?src=1\0");
    }

    #[test]
    fn whole_file_offer_layout() {
        assert_eq!(file_packet_count(0), 1);
        assert_eq!(file_packet_count(1), 2);
        assert_eq!(file_packet_count(FILE_PACKET), 2);
        assert_eq!(file_packet_count(FILE_PACKET + 1), 3);
        let b = file_offer(0x1234, u32::MAX, 10, 6, "a.png", "##action=ftp");
        assert_eq!(&b[..4], &0x1234u32.to_le_bytes());
        assert_eq!(&b[4..8], &[0xff; 4]);
        assert_eq!(&b[8..12], &0u32.to_le_bytes());
        assert_eq!(&b[12..16], &2u32.to_le_bytes());
        assert_eq!(b[16], 1);
        assert_eq!(&b[17..21], &10u32.to_le_bytes());
        assert_eq!(b[21], 6);
        assert_eq!(&b[22..], b"a.png\0##action=ftp\0\0");
        assert_eq!(file_name_type("x.OGG"), 2);
        assert_eq!(file_name_type("x.xm"), 1);
        assert_eq!(file_name_type("x.txt"), 0);
        assert!(file_push_blocked("setup.EXE"));
    }

    #[test]
    fn mouse_ext_layouts_from_stock() {
        // MouseWheel per Fugue encodeWheelCmd: over obj 0x12, dx 0, dy -1.
        // Fugue's captures are from a narrow-id world, so the proc id is u16.
        let mut b = vec![0x07, 0x00, 0x0a, 0x01, 0x00, 0xff, 0xff, 0x00, 0x00, 6];
        b.extend_from_slice(&[0x00, 0x01, 0x12, 0, 0, 0]);
        for f in [0.0f32, -1.0] {
            b.push(0x01);
            b.extend_from_slice(&f.to_le_bytes());
        }
        for t in ["map", "mapwindow.map", "screen-loc=map:8:16,7:16"] {
            b.push(0x02);
            b.extend_from_slice(t.as_bytes());
            b.push(0);
        }
        let Some(InputCommand::MouseExt(c)) = parse_input(&b, false) else { panic!("not parsed") };
        assert_eq!(c.proc_name(), Some("MouseWheel"));
        assert_eq!(c.args.len(), 6);
        assert!(matches!(c.args[0], MouseValue::Atom { kind: 1, ref_id: 0x12, .. }));
        assert!(matches!(c.args[2], MouseValue::Number(n) if n == -1.0));
        // MouseDrop: src mob, over turf (3,4), locations null and a string.
        let mut d = vec![0x07, 0x00, 0x92, 0x00, 0x00, 0xff, 0xff, 0x00, 0x00, 7];
        d.extend_from_slice(&[0x00, 0x02, 0x05, 0, 0, 0]);
        d.extend_from_slice(&[0x00, 0x03, 0x02, 0x00, 0x03, 0x00]);
        d.extend_from_slice(&[0x00, 0x00, 0xff, 0xff, 0x00, 0x00]);
        d.extend_from_slice(b"\x02\0");
        for t in ["mapwindow.map", "mapwindow.map", "left=1"] {
            d.push(0x02);
            d.extend_from_slice(t.as_bytes());
            d.push(0);
        }
        let Some(InputCommand::MouseExt(c)) = parse_input(&d, false) else { panic!("not parsed") };
        assert_eq!(c.proc_name(), Some("MouseDrop"));
        assert_eq!(c.args.len(), 7);
        assert!(matches!(c.args[1], MouseValue::Atom { kind: 3, x: 2, y: 3, .. }));
        assert!(matches!(&c.args[3], MouseValue::Text(t) if t.is_empty()));
        // Trailing bytes are not a valid command.
        d.push(0);
        assert!(parse_input(&d, false).is_none());
    }

    #[test]
    fn mouse_ext_wide_proc_id_from_tg() {
        // Stock 516.1667 TG MouseDrop: src obj 0xa81a dropped on obj 0x122 at
        // turf (165,96) -> (165,97). The proc id is four bytes because TG has
        // large ids and at least 0xffff procs.
        let mut b = vec![
            0x07, 0x00, 0x92, 0x00, 0x00, 0x00, // wide proc id
            0x00, 0xff, 0xff, 0x00, 0x00, 0x07, // prefix and argc
            0x00, 0x01, 0x1a, 0xa8, 0x00, 0x00,
            0x00, 0x02, 0x22, 0x01, 0x00, 0x00,
            0x00, 0x03, 0xa5, 0x00, 0x60, 0x00,
            0x00, 0x03, 0xa5, 0x00, 0x61, 0x00,
        ];
        b.extend_from_slice(b"\x02mapwindow.map\0");
        b.extend_from_slice(b"\x02mapwindow.map\0");
        b.extend_from_slice(
            b"\x02icon-x=16;icon-y=21;left=1;button=left;screen-loc=10:16,8:21\0",
        );
        let Some(InputCommand::MouseExt(c)) = parse_input(&b, true) else { panic!("not parsed") };
        assert_eq!(c.proc_name(), Some("MouseDrop"));
        assert_eq!(c.args.len(), 7);
        assert!(matches!(c.args[0], MouseValue::Atom { kind: 1, ref_id: 0xa81a, .. }));
        assert!(matches!(c.args[1], MouseValue::Atom { kind: 2, ref_id: 0x122, .. }));
        assert!(matches!(c.args[2], MouseValue::Atom { kind: 3, x: 165, y: 96, .. }));
        assert!(matches!(c.args[3], MouseValue::Atom { kind: 3, x: 165, y: 97, .. }));
        // The same bytes in a narrow-id world are not a valid command.
        assert!(parse_input(&b, false).is_none());
        // MouseDrag differs only in the wide proc id.
        let mut drag = b.clone();
        drag[2] = 0x93;
        let Some(InputCommand::MouseExt(c)) = parse_input(&drag, true) else { panic!("not parsed") };
        assert_eq!(c.proc_name(), Some("MouseDrag"));
    }

    #[test]
    fn verb_list_request_layout() {
        // 0x0a40: filter 0x000a, area mask 0x100, src mob ref 0x29, no prior
        // arguments, typed text. The resolve frame uses the same prefix.
        let mut body = 0x0au16.to_le_bytes().to_vec();
        body.extend_from_slice(&0x100u32.to_le_bytes());
        body.push(0x02);
        body.extend_from_slice(&0x29u32.to_le_bytes());
        body.push(0);
        body.extend_from_slice(b"AI-Upload-Area\0");
        let req = parse_verb_list_request(&body).unwrap();
        assert_eq!(req.filter, 0x0a);
        assert_eq!(req.type_mask, 0x100);
        assert_eq!((req.src_kind, req.src_ref), (2, 0x29));
        assert!(req.args.is_empty());
        assert_eq!(req.text, "AI-Upload-Area");
        // One tagged prior argument: text, then the picked choice.
        let mut prior = body[..12].to_vec();
        prior[11] = 1;
        prior.push(2);
        prior.extend_from_slice(b"Admin\0");
        prior.extend_from_slice(b"AI-Upload-Area\0");
        let prior = parse_verb_list_request(&prior).unwrap();
        assert_eq!(prior.args.len(), 1);
        assert!(matches!(&prior.args[0], VerbArg::Text(t) if t == "Admin"));
        assert_eq!(prior.text, "AI-Upload-Area");
        body.push(0);
        assert!(parse_verb_list_request(&body).is_none());
    }

    #[test]
    fn verb_choice_and_pick_text() {
        assert_eq!(verb_choice_text("Assistant"), "Assistant");
        assert_eq!(verb_choice_text("'quoted"), "\\'quoted");
        assert_eq!(verb_choice_text("\\slash"), "\\\\slash");
        assert_eq!(unescape_verb_text("\\'quoted"), "'quoted");
        assert_eq!(verb_pick_text("AI Upload Area"), "AI-Upload-Area");
        assert_eq!(verb_pick_text("Captain's Office"), "Captain\\'s-Office");
        assert_eq!(verb_pick_text("a\tb\r\nc"), "a\\tb\\nc");
        assert_eq!(input_choices(&["A".into(), "B".into()]), [2, 0, b'A', 0, b'B', 0]);
        assert_eq!(input_resolved(4, 0x2a), [4, 0x2a, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn verb_word_matching() {
        // WordsEqual requires FullWordsEquiv to consume the rest of the phrase
        // from one of its word starts: a single middle word is not enough.
        assert!(!words_equal("Upload", "AI Upload Area"));
        assert!(words_equal("AI Upload Area", "AI Upload Area"));
        assert!(words_equal("AI-Upload-Area", "AI Upload Area"));
        assert!(words_equal("area", "AI Upload Area"));
        assert!(words_equal("Upload Area", "AI Upload Area"));
        assert!(!words_equal("AI", "AI Upload Area"));
        assert!(contains_full_word("", "AI Upload Area"));
        assert!(contains_full_word("Upload", "AI Upload Area"));
        assert!(contains_full_word("upload-area", "AI Upload Area"));
        // Expansion's filter only needs any FullWordsEquiv cursor, so a typed
        // prefix still offers the name; resolution above is the strict check.
        assert!(contains_full_word("Up", "AI Upload Area"));
        assert!(!contains_full_word("Zulu", "AI Upload Area"));
        assert!(verb_argproc_wants_text(1, 0));
        assert!(!verb_argproc_wants_text(0, 0));
        assert!(!verb_argproc_wants_text(2, 0));
    }

    #[test]
    fn verb_picked_atom_ref() {
        assert_eq!(
            verb_list_choice_text("reinforced-window.0x2007ead"),
            "reinforced-window"
        );
        assert_eq!(verb_list_choice_text("monkey-(42).0x300000b"), "monkey-(42)");
        assert_eq!(verb_list_choice_text("AI Upload Area"), "AI Upload Area");
        assert_eq!(verb_list_choice_text("area.0xzz"), "area.0xzz");
        assert_eq!(atom_arg_ref_from_text("reinforced-window.0x2007ead"), Some((1, 0x7ead)));
        assert_eq!(atom_arg_ref_from_text("monkey-(42).0x300000b"), Some((2, 0xb)));
        assert_eq!(atom_arg_ref_from_text("floor.0x100007f"), Some((7, 0x7f)));
        assert_eq!(atom_arg_ref_from_text("AI Upload.0x4000001"), Some((4, 1)));
        assert_eq!(atom_arg_ref_from_text("AI Upload Area"), None);
        assert!(words_equal(
            verb_list_choice_text("reinforced-window.0x2007ead"),
            "reinforced window"
        ));
    }

    #[test]
    fn word_matching_handles_backslash_before_multibyte_utf8() {
        // Regression: byte stepping `+= 2` past `\` followed by multi-byte UTF-8
        // must never slice `&str` on a non-char boundary.
        let bad = "\\\u{fffd} \\é \"\\é\"";
        let _ = words_equal(bad, bad);
        let _ = contains_full_word("\\\u{fffd}", "\u{fffd}");
        let _ = contains_full_word("x", "a\\\u{fffd} b");
        assert!(contains_full_word("b", "a\\\u{fffd} b"));
    }

    #[test]
    fn finding10_parse_time_string_caps_reject_oversize_fields() {
        let cap = super::super::client_limits::DEFAULT_MAX_CONTROL_BYTES;
        let limits = ParseStringLimits::default();
        assert_eq!(cap, 64 * 1024);

        // Mouse control and params strings: accepted at exact 64 KiB, rejected at 64 KiB + 1.
        let make_mouse = |control_len: usize, params_len: usize| {
            let mut body = vec![0x03, 0x00, 0xff, 0xff, 0x03, 0x0d, 0x00, 0x18, 0x00, 0x03];
            body.extend_from_slice(&[0x00, 0x03, 0x0d, 0x00, 0x18, 0x00]);
            body.push(0x02);
            body.extend(std::iter::repeat_n(b'c', control_len));
            body.push(0);
            body.push(0x02);
            body.extend(std::iter::repeat_n(b'p', params_len));
            body.push(0);
            body
        };
        assert!(parse_input_bounded(&make_mouse(cap, 16), true, limits).is_some());
        assert!(parse_input_bounded(&make_mouse(cap + 1, 16), true, limits).is_none());
        assert!(parse_input_bounded(&make_mouse(16, cap), true, limits).is_some());
        assert!(parse_input_bounded(&make_mouse(16, cap + 1), true, limits).is_none());

        // Verb text argument capped at parse time.
        let make_verb = |len: usize| {
            let mut body = vec![0x02, 0x00, 0x01, 0x00, 0x02, 0, 0, 0, 0, 0x01, 0x02];
            body.extend(std::iter::repeat_n(b'x', len));
            body.push(0);
            body
        };
        assert!(parse_input_bounded(&make_verb(cap), false, limits).is_some());
        assert!(parse_input_bounded(&make_verb(cap + 1), false, limits).is_none());

        // Verb list expand/resolve text capped at parse time.
        let make_vlist = |len: usize| {
            let mut body = 0x0au16.to_le_bytes().to_vec();
            body.extend_from_slice(&0x100u32.to_le_bytes());
            body.push(0x02);
            body.extend_from_slice(&1u32.to_le_bytes());
            body.push(0);
            body.extend(std::iter::repeat_n(b'a', len));
            body.push(0);
            body
        };
        assert!(parse_verb_list_request_bounded(&make_vlist(cap), cap).is_some());
        assert!(parse_verb_list_request_bounded(&make_vlist(cap + 1), cap).is_none());

        // World arg expand/resolve, prompt replies and stat tab capped at parse time.
        let mut world_big = 1u32.to_le_bytes().to_vec();
        world_big.extend(std::iter::repeat_n(b'w', cap + 1));
        assert!(parse_world_arg_expand_bounded(&world_big, cap).is_none());
        world_big.push(0);
        assert!(parse_atom_arg_resolve_bounded(&world_big, cap).is_none());

        let mut tab_big = vec![1, 0, 7];
        tab_big.extend(std::iter::repeat_n(b't', cap + 1));
        tab_big.push(0);
        assert!(parse_stat_tab_bounded(&tab_big, cap).is_none());
    }
}
