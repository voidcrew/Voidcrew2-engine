//! BYOND wire protocol, server side.
//!
//! The formats here mirror `toomykins/fugue`'s `net/` and `proto/` modules so that
//! both Fugue and stock DreamSeeker can connect to this server.
//!
//! Wire summary (from Fugue's `net/frame.h`):
//!   s2c: [type u16 BE][len u16 BE][body]
//!   c2s: [seq u16 BE][type u16 BE][len u16 BE][body]
//!   extended escape (either direction): [00a0][0006][realType u16 BE][realLen u32 BE][body]
//!
//! Frame bodies after the handshake are encrypted with the self-keying additive
//! stream cipher in `cipher.rs`. The handshake reply is encrypted with the base
//! session key; all later frames use K_login.

pub mod animate;
pub mod appearance;
pub mod bytes;
pub mod cipher;
pub mod client_limits;
pub mod frame;
pub mod handshake;
pub mod ids;
pub mod images;
pub mod messages;
pub mod resource;
pub mod server;
pub mod view;
pub mod vis;
pub mod wire;
pub mod world;

/// `RUSTYOND_WIRE_LOG` tracing, by category. The variable holds a comma list of
/// `net` (frames and per-client events), `ui` (outbound browse/output/winset,
/// topics, verbs, mouse), `map` (every map, journal and visual mutation: one
/// line per turf change, millions during a /tg/station boot) and `hud_detail`
/// (every HUD refresh's raw screen list and placement IDs). `all` means
/// `net,ui,map`; any other word (`1`, `yes`, ...) means `net,ui`, so the old
/// "any value enables" still logs.
pub fn trace(category: &str) -> bool {
    use std::sync::OnceLock;
    static ENABLED: OnceLock<Vec<String>> = OnceLock::new();
    let enabled = ENABLED.get_or_init(|| {
        let Some(value) = std::env::var_os("RUSTYOND_WIRE_LOG") else { return Vec::new() };
        let value = value.to_string_lossy().to_ascii_lowercase();
        let mut list = Vec::new();
        for token in value.split(',').map(str::trim) {
            match token {
                "net" | "ui" | "map" | "hud" | "hud_detail" => list.push(token.to_string()),
                "all" => list.extend(["net", "ui", "map"].map(String::from)),
                _ => list.extend(["net", "ui"].map(String::from)),
            }
        }
        list
    });
    enabled.iter().any(|c| c == category)
}

pub mod snapshot;
