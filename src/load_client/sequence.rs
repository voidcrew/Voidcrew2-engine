//! Every frame one benchmark player receives and sends, one JSON line each, numbered per
//! visit. A visit is one connection: `reconnect` and `replace` in the script start the next
//! one. `tests/tools/compare_visits.py` compares two visits category by category.
//! With bodies kept (`--bodies`), `tools/vc/client_diff.py` decodes the record offline and
//! compares what two servers sent for the same script.
use crate::net::{bytes::Reader, messages::*};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{BufWriter, Write},
    path::PathBuf,
};

const TIMING: u16 = 0x0037;
const TILE_SIZE: u16 = 0x00c8;
const BOUNDS: u16 = 0x003e;
const WORLD_INFO: u16 = 0x0072;
const CLIENT_SCRIPT: u16 = 0x008d;
const VERB: u16 = 0x0011;
const HOST_TEXT: u16 = 0x00b6;
const IMAGE_CREATE: u16 = 0x0033;
const IMAGE_DELETE: u16 = 0x0034;
const IMAGE_MODIFY: u16 = 0x0035;
const ANIMATE: u16 = 0x00f0;
/// Longest text kept in a row's `key`.
const KEY_LIMIT: usize = 240;
/// Longest body kept in hex. A longer one keeps its length and checksum only.
const BODY_LIMIT: usize = 256 * 1024;

/// What a message from the server restores on the client. The names are the comparison's
/// rows, so a message that restores nothing a player sees is "link" or "other".
pub(super) fn category(typ: u16, body: &[u8]) -> &'static str {
    match typ {
        S2C_HANDSHAKE | S2C_QUIT | S2C_KEEPALIVE | S2C_SYNC_MARKER | C2S_SYNC_MARKER
        | S2C_CONNECTION_TEST | WORLD_REBOOT | S2C_LINK => "link",
        TIMING => "timing",
        S2C_CONFIG | TILE_SIZE | BOUNDS | WORLD_INFO | CLIENT_SCRIPT | S2C_CONTROL_FREAK
        | S2C_CLIENT_READY => "world settings",
        S2C_RESLIST | S2C_RESOURCE | S2C_BROWSE_RSC => "resources",
        S2C_SKIN_RES | S2C_SKIN_TEXT | S2C_WINSET | S2C_WINGET | S2C_WINCLONE | S2C_WINSHOW
        | S2C_WINDOW_CLEAR | S2C_MEASURE_TEXT => "interface",
        S2C_BROWSE => "browser",
        // output() to a browser control calls a script function in its page.
        S2C_OUTPUT if output_control(body).contains(&b':') => "browser",
        S2C_OUTPUT | S2C_TEXT_OUTPUT | HOST_TEXT => "output",
        S2C_SELFREF | S2C_CLIENTBIND | S2C_CLIENT_DIR => "eye",
        S2C_MAPGRID | S2C_MAPGRID_RESIZE | S2C_MAPGRID_DELTA | S2C_TURFGRID | S2C_CELL_REFRESH | S2C_INVIEW
        | S2C_REMOTE_TURFS | S2C_REMOTE_AREAS | S2C_REMOTE_REMOVE
        | S2C_WORLDSTATE | S2C_VIS_REFRESH | S2C_REFBIND | S2C_OBJBIND | S2C_MOB_GONE
        | S2C_OBJ_GONE | S2C_AREA_APPEARANCE | S2C_AREA_GONE | S2C_GROUP | S2C_FLICK_STATE
        | S2C_FLICK_TARGET | IMAGE_CREATE | IMAGE_DELETE | IMAGE_MODIFY | ANIMATE => "map",
        S2C_APPEARANCE => "appearance",
        S2C_HUD => "hud",
        VERB => "verbs",
        S2C_STAT_PANEL => "stat",
        S2C_SOUND | S2C_SOUND_QUERY => "sound",
        S2C_INPUT_RESOLVED | S2C_INPUT_CHOICES | S2C_INPUT_PROMPT | S2C_ALERT => "prompt",
        _ => "other",
    }
}

fn output_control(body: &[u8]) -> &[u8] {
    // [text][\n][\0][control\0]: the control is the last string of the body.
    let body = body.strip_suffix(&[0]).unwrap_or(body);
    match body.iter().rposition(|&b| b == 0) {
        Some(at) => &body[at + 1..],
        None => &[],
    }
}

fn text(bytes: &[u8]) -> String {
    let mut s: String = String::from_utf8_lossy(bytes).chars().take(KEY_LIMIT).collect();
    if bytes.len() > s.len() {
        s.push_str("...");
    }
    s
}

/// What a message is about, for matching the same message in another visit: the control a
/// winset names, the window a page opens in, the file an asset is. `None` leaves the body
/// checksum as the only identity.
pub(super) fn key(typ: u16, body: &[u8]) -> Option<String> {
    let mut r = Reader::new(body);
    Some(match typ {
        S2C_WINSET => {
            let control = r.cstr()?;
            format!("{} | {}", text(control), text(r.cstr()?))
        }
        S2C_WINGET => {
            let control = r.cstr()?;
            format!("{} | {}", text(control), text(r.cstr()?))
        }
        S2C_BROWSE => {
            let page = r.cstr()?;
            let options = r.cstr()?;
            let close = r.u8().unwrap_or(0);
            format!("{} | page {} bytes{}", text(options), page.len(), if close != 0 { " | close" } else { "" })
        }
        S2C_BROWSE_RSC => {
            let mut names = Vec::new();
            while r.u32le().is_some() {
                names.push(text(r.cstr()?));
            }
            names.join(", ")
        }
        S2C_OUTPUT => {
            let control = output_control(body);
            let value = &body[..body.len().saturating_sub(control.len() + 1)];
            format!("{} | {} bytes", text(control), value.len())
        }
        S2C_WINCLONE => {
            let template = r.cstr()?;
            format!("{} | {}", text(template), text(r.cstr()?))
        }
        S2C_WINSHOW | S2C_WINDOW_CLEAR | S2C_LINK | WORLD_INFO => text(r.cstr()?),
        S2C_QUIT => format!("reason {}", r.u16le()?),
        TIMING | S2C_CONFIG | TILE_SIZE | BOUNDS | S2C_SELFREF | S2C_CLIENTBIND
        | S2C_CONTROL_FREAK | S2C_CLIENT_DIR => body.iter().map(|b| format!("{b:02x}")).collect(),
        _ => return None,
    })
}

pub(super) struct SequenceLog {
    output: BufWriter<File>,
    /// Keep each received body in hex, for decoding offline.
    bodies: bool,
    rows: u64,
}

impl SequenceLog {
    pub(super) fn create(path: PathBuf) -> Result<Self, String> {
        let file = File::create(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(Self { output: BufWriter::with_capacity(1 << 16, file), bodies: false, rows: 0 })
    }

    pub(super) fn keep_bodies(&mut self) {
        self.bodies = true;
    }

    /// One row. `body` is the decrypted body when the frame had one the link could read.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn frame(
        &mut self,
        visit: u32,
        number: u64,
        ms: f64,
        received: bool,
        typ: u16,
        wire_len: usize,
        body: Option<&[u8]>,
    ) -> Result<(), String> {
        let mut row = json!({"visit":visit, "n":number, "ms":(ms * 10.0).round() / 10.0,
            "dir":if received { "s2c" } else { "c2s" }, "type":format!("0x{typ:04x}"), "len":wire_len});
        if let Some(body) = body {
            row["crc32"] = crc32fast::hash(body).into();
            if received {
                row["category"] = category(typ, body).into();
                if typ == S2C_APPEARANCE && let Some(id) = Reader::new(body).u32le() {
                    row["appearance_id"] = id.into();
                }
                row["key"] = key(typ, body).map_or(Value::Null, Value::from);
                if self.bodies {
                    if body.len() <= BODY_LIMIT {
                        use std::fmt::Write as _;
                        let mut hex = String::with_capacity(body.len() * 2);
                        for b in body {
                            let _ = write!(hex, "{b:02x}");
                        }
                        row["hex"] = hex.into();
                    } else {
                        row["body_bytes"] = body.len().into();
                    }
                }
            }
        }
        writeln!(self.output, "{row}").map_err(|e| e.to_string())?;
        self.rows += 1;
        // A killed client must not lose the last seconds of a session.
        if self.rows % 256 == 0 {
            self.output.flush().map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// Something that is not a frame, at its place among them: a mark from the script
    /// (`mark`), a mark from the game (`server-mark`) or a wait that ran out (`mark-timeout`).
    pub(super) fn note(&mut self, visit: u32, ms: f64, event: &str, detail: &str) -> Result<(), String> {
        writeln!(self.output, "{}", json!({"visit":visit, "event":event, "detail":detail,
            "ms":(ms * 10.0).round() / 10.0}))
            .and_then(|_| self.output.flush())
            .map_err(|e| e.to_string())
    }

    /// A visit's start or end, in the same file and order as its frames.
    pub(super) fn mark(&mut self, visit: u32, event: &str, detail: &str) -> Result<(), String> {
        writeln!(self.output, "{}", json!({"visit":visit, "event":event, "detail":detail}))
            .and_then(|_| self.output.flush())
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn categories_separate_browser_calls_from_plain_output() {
        let chat = output("payload", "browseroutput:update");
        assert_eq!(category(S2C_OUTPUT, &chat), "browser");
        assert_eq!(key(S2C_OUTPUT, &chat).unwrap(), "browseroutput:update | 9 bytes");
        let plain = output("hello", "");
        assert_eq!(category(S2C_OUTPUT, &plain), "output");
        assert_eq!(category(S2C_BROWSE, &browse("<html>", "window=browseroutput", false)), "browser");
        assert_eq!(
            key(S2C_BROWSE, &browse("<html>", "window=browseroutput", false)).unwrap(),
            "window=browseroutput | page 6 bytes"
        );
    }

    #[test]
    fn keys_name_the_control_and_the_asset() {
        assert_eq!(
            key(S2C_WINSET, &winset("mainwindow.split", "splitter=50")).unwrap(),
            "mainwindow.split | splitter=50"
        );
        assert_eq!(key(S2C_BROWSE_RSC, &browse_rsc(&[(4, "a.css"), (9, "b.js")])).unwrap(), "a.css, b.js");
        assert_eq!(key(S2C_QUIT, &[3, 0]).unwrap(), "reason 3");
        assert_eq!(key(TIMING, &[100, 100]).unwrap(), "6464");
        assert_eq!(category(TIMING, &[]), "timing");
        assert_eq!(category(S2C_HUD, &[]), "hud");
        assert_eq!(category(VERB, &[]), "verbs");
        assert_eq!(category(S2C_RESLIST, &[]), "resources");
        assert_eq!(category(S2C_MAPGRID, &[]), "map");
        assert_eq!(category(S2C_SELFREF, &[]), "eye");
        assert_eq!(key(S2C_HUD, &[1, 2]), None);
    }
}
