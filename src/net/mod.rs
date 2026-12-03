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
pub mod frame;
pub mod handshake;
pub mod ids;
pub mod images;
pub mod log_limit;
pub mod messages;
pub mod resource;
pub mod server;
pub mod view;
pub mod vis;
pub mod wire;
pub mod world;

pub use log_limit::{
    check_public_debug_switches, escape_log_text, is_public_listen_addr, panic_payload_text,
    sanitize_single_line, DiagKind,
};

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

thread_local! {
    static IN_LINK_BOUNDARY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A caught network panic has its own escaped diagnostic with peer and
/// operation. Keep the existing hook for all other threads and boundaries.
pub(crate) fn install_link_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if !IN_LINK_BOUNDARY.get() { previous(info); }
    }));
}

pub(super) fn catch_link_panic<T>(work: impl FnOnce() -> T) -> std::thread::Result<T> {
    let previous = IN_LINK_BOUNDARY.replace(true);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
    IN_LINK_BOUNDARY.set(previous);
    result
}

static WIRE_LOG_SECRETS_CLI: AtomicBool = AtomicBool::new(false);

/// Opt in to printing unredacted login bodies and Topic strings in the wire log
/// (enabled by `--wire-log-secrets`).
pub fn enable_wire_log_secrets() {
    WIRE_LOG_SECRETS_CLI.store(true, Ordering::Relaxed);
}

/// Whether the operator explicitly enabled unredacted login bodies and Topic
/// strings in the wire log (`--wire-log-secrets` or `RUSTYOND_WIRE_LOG_SECRETS`).
pub fn wire_log_secrets() -> bool {
    if WIRE_LOG_SECRETS_CLI.load(Ordering::Relaxed) {
        return true;
    }
    static ENV_SECRETS: OnceLock<bool> = OnceLock::new();
    *ENV_SECRETS.get_or_init(|| {
        let Some(value) = std::env::var_os("RUSTYOND_WIRE_LOG_SECRETS") else {
            return false;
        };
        let value = value.to_string_lossy();
        value.trim() == "1"
    })
}

/// Whether `RUSTYOND_WIRE_LOG` is configured in the environment.
pub fn wire_log_configured() -> bool {
    std::env::var_os("RUSTYOND_WIRE_LOG").is_some_and(|v| !v.is_empty())
}

/// Whether `RUSTYOND_MAP_CAPTURE` is configured in the environment.
pub fn map_capture_configured() -> bool {
    std::env::var_os("RUSTYOND_MAP_CAPTURE").is_some_and(|v| !v.is_empty())
}

/// Whether a c2s frame body carries sensitive login or Topic contents that must
/// be redacted in the wire log unless `--wire-log-secrets` / `RUSTYOND_WIRE_LOG_SECRETS`
/// is set.
pub fn is_sensitive_c2s_type(typ: u16) -> bool {
    matches!(typ, messages::C2S_LOGIN | messages::C2S_TOPIC | 0x0083)
}

/// Format an inbound decoded frame line for the wire log, hiding login bodies
/// and Topic frames (length only) unless `include_secrets` is true.
pub fn format_wire_frame_rx(
    addr: SocketAddr,
    seq: u16,
    typ: u16,
    payload: &[u8],
    include_secrets: bool,
) -> String {
    if !include_secrets && is_sensitive_c2s_type(typ) {
        format!(
            "[net] <- {addr} seq={seq} type=0x{typ:04x} len={} <redacted>",
            payload.len()
        )
    } else {
        let mut hex = String::with_capacity(payload.len() * 3);
        for &x in payload {
            use std::fmt::Write as _;
            let _ = write!(hex, "{x:02x} ");
        }
        format!("[net] <- {addr} seq={seq} type=0x{typ:04x} len={} {hex}", payload.len())
    }
}

/// Format an outbound frame line for the wire log, hiding world Topic replies
/// (length only) unless `include_secrets` is true.
pub fn format_wire_frame_tx(
    addr: SocketAddr,
    typ: u16,
    frame: &[u8],
    include_secrets: bool,
) -> String {
    if !include_secrets && typ == 0x0083 {
        format!("[net] -> {addr} type=0x{typ:04x} len={} <redacted>", frame.len())
    } else {
        let mut hex = String::with_capacity(frame.len() * 3);
        for &x in frame {
            use std::fmt::Write as _;
            let _ = write!(hex, "{x:02x} ");
        }
        format!("[net] -> {addr} type=0x{typ:04x} {hex}")
    }
}

/// Format the high-level wire log entry for a login frame (`0x001a`).
pub fn format_wire_login_log(
    key: &str,
    topic: &str,
    body_len: usize,
    include_secrets: bool,
) -> String {
    if include_secrets {
        format!(
            "login 0x1a key={} topic={} ({body_len} bytes)",
            escape_log_text(key),
            escape_log_text(topic)
        )
    } else {
        format!(
            "login 0x1a ({body_len} bytes, topic {} bytes) <redacted>",
            topic.len()
        )
    }
}

/// Format the high-level wire log entry for a client or world Topic string.
pub fn format_wire_topic_log(
    label: &str,
    topic: &str,
    suffix: Option<&str>,
    include_secrets: bool,
) -> String {
    let tail = suffix.map_or(String::new(), |s| format!(" {s}"));
    if include_secrets {
        format!("{label} {}{tail}", escape_log_text(topic))
    } else {
        format!("{label} ({} bytes){tail}", topic.len())
    }
}

/// `RUSTYOND_WIRE_LOG` tracing, by category. The variable holds a comma list of
/// `net` (frames and per-client events), `ui` (outbound browse/output/winset,
/// topics, verbs, mouse), `map` (every map, journal and visual mutation: one
/// line per turf change, millions during a /tg/station boot) and `hud_detail`
/// (every HUD refresh's raw screen list and placement IDs). `all` means
/// `net,ui,map`; any other word (`1`, `yes`, ...) means `net,ui`, so the old
/// "any value enables" still logs.
pub fn trace(category: &str) -> bool {
    static ENABLED: OnceLock<Vec<String>> = OnceLock::new();
    let enabled = ENABLED.get_or_init(|| {
        let Some(value) = std::env::var_os("RUSTYOND_WIRE_LOG") else { return Vec::new() };
        let value = value.to_string_lossy().to_ascii_lowercase();
        if value.trim().is_empty() {
            return Vec::new();
        }
        let mut list = Vec::new();
        for token in value.split(',').map(str::trim).filter(|t| !t.is_empty()) {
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

#[cfg(test)]
mod fuzz_tests;

#[cfg(test)]
mod wire_redaction_tests {
    use super::*;

    #[test]
    fn wire_log_hides_login_and_topic_bodies_by_default() {
        let addr: SocketAddr = "127.0.0.1:29520".parse().unwrap();
        let secret = b"secret_admin_token=abc123\0";

        let rx_login = format_wire_frame_rx(addr, 1, messages::C2S_LOGIN, secret, false);
        assert!(rx_login.contains("<redacted>"));
        assert!(rx_login.contains(&format!("len={}", secret.len())));
        assert!(!rx_login.contains("73 65 63 72 65 74"));

        let rx_topic = format_wire_frame_rx(addr, 2, messages::C2S_TOPIC, secret, false);
        assert!(rx_topic.contains("<redacted>"));
        assert!(!rx_topic.contains("73 65 63 72 65 74"));

        let rx_wtopic = format_wire_frame_rx(addr, 0, 0x0083, secret, false);
        assert!(rx_wtopic.contains("<redacted>"));
        assert!(!rx_wtopic.contains("73 65 63 72 65 74"));

        let reply = format_wire_frame_tx(addr, 0x0083, secret, false);
        assert!(reply.contains("<redacted>") && !reply.contains("73 65 63 72 65 74"));
        assert!(format_wire_frame_tx(addr, 0x0083, secret, true).contains("73 65 63 72 65 74"));

        // Non-sensitive frames still show hex.
        let rx_keep = format_wire_frame_rx(addr, 3, messages::C2S_KEEPALIVE, &[0xde, 0xad], false);
        assert!(rx_keep.contains("de ad"));

        // Opt-in switch reveals body hex and text.
        let rx_login_opt = format_wire_frame_rx(addr, 1, messages::C2S_LOGIN, secret, true);
        assert!(rx_login_opt.contains("73 65 63 72 65 74"));

        let login_line = format_wire_login_log("AdminKey", "rd=secret_tok", 64, false);
        assert!(!login_line.contains("AdminKey"));
        assert!(!login_line.contains("secret_tok"));
        assert!(login_line.contains("64 bytes"));
        assert!(login_line.contains("topic 13 bytes"));

        let login_opt = format_wire_login_log("AdminKey", "rd=secret_tok", 64, true);
        assert!(login_opt.contains("AdminKey"));
        assert!(login_opt.contains("secret_tok"));

        let topic_line = format_wire_topic_log("topic", "href_token=xyz", None, false);
        assert!(!topic_line.contains("href_token"));
        assert!(topic_line.contains("14 bytes"));

        let topic_opt = format_wire_topic_log("topic", "href_token=xyz\nforged", None, true);
        assert!(topic_opt.contains("href_token=xyz\\nforged"));
        assert!(!topic_opt.contains('\n'));
    }
}
