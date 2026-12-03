//! Rate-limited logging, log-line escaping, key character filtering, and
//! public-listener safety checks for the network server.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

/// Rate-limit window for per-link diagnostic counters and per-address
/// connect/disconnect flood summaries.
pub const DIAG_WINDOW: Duration = Duration::from_secs(60);

/// Maximum individual connect or disconnect lines emitted per IP address
/// within one `DIAG_WINDOW` before collapsing further events to a count.
pub const CONN_BURST_LIMIT: u32 = 5;

/// Cap on tracked IP addresses in `AddrConnLimiter` so an address-rotating
/// flood cannot grow memory without bound.
const MAX_TRACKED_ADDRS: usize = 4096;

/// Whether `ip` is loopback (IPv4 127.0.0.0/8, IPv6 `::1`, or IPv4-mapped
/// loopback `::ffff:127.0.0.0/104`).
pub fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

/// A "public listener" is any listen address that is not loopback.
pub fn is_public_listen_addr(addr: SocketAddr) -> bool {
    !is_loopback_ip(addr.ip())
}

/// Refuse starting a public listener when dangerous debug switches are enabled,
/// unless `--allow-debug-on-public` is explicitly passed.
pub fn check_public_debug_switches(
    addr: SocketAddr,
    wire_log_on: bool,
    map_capture_on: bool,
    allow_debug_on_public: bool,
) -> Result<(), String> {
    if !is_public_listen_addr(addr) || allow_debug_on_public {
        return Ok(());
    }
    let mut active = Vec::new();
    if wire_log_on {
        active.push("RUSTYOND_WIRE_LOG");
    }
    if map_capture_on {
        active.push("RUSTYOND_MAP_CAPTURE");
    }
    if active.is_empty() {
        return Ok(());
    }
    Err(format!(
        "[net] refusing to start public listener {addr} with {} enabled; unset it or pass --allow-debug-on-public",
        active.join(" and ")
    ))
}

/// Format client-supplied text safely as a quoted, single-line string where all
/// control characters, line breaks (`\n`, `\r`, `\u{85}`, `\u{2028}`, `\u{2029}`),
/// quotes and backslashes are escaped.
pub fn escape_log_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        if matches!(c, '\u{2028}' | '\u{2029}') {
            let _ = write!(out, "\\u{{{:x}}}", c as u32);
        } else {
            for esc in c.escape_debug() {
                out.push(esc);
            }
        }
    }
    out.push('"');
    out
}

/// Ensure an arbitrary log string (such as a formatted error or panic message)
/// cannot inject extra lines or raw control characters into stderr logs.
pub fn sanitize_single_line(s: &str) -> String {
    if !s
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') => {
                let _ = write!(out, "\\u{{{:x}}}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

/// Extract a single-line human-readable message from a `catch_unwind` panic payload.
pub fn panic_payload_text(payload: &(dyn std::any::Any + Send)) -> String {
    let raw = if let Some(s) = payload.downcast_ref::<&str>() {
        *s
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.as_str()
    } else {
        "non-string panic payload"
    };
    sanitize_single_line(raw)
}

/// Whether a decoded BYOND account key contains any disallowed character:
/// DD's forbidden punctuation (`< > " \`), byte `0xff`, ASCII control bytes
/// (`0x00..=0x1f`, `0x7f`), or Unicode control / line-separator characters.
pub fn has_disallowed_key_chars(key: &str) -> bool {
    key.bytes()
        .any(|b| b < 0x20 || b == 0x7f || matches!(b, b'<' | b'>' | b'"' | b'\\' | 0xff))
        || key
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
}

/// Format the ban-denial log line with an escaped key so a crafted key can
/// never inject a second log line.
pub fn format_ban_denial_log(key: &str, ip: IpAddr) -> String {
    format!("Denied access to {} connecting from {ip}", escape_log_text(key))
}

/// Per-message default diagnostics rate-limited by `LinkDiagLimiter`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum DiagKind {
    TopicNoClient = 0,
    VerbNoClient = 1,
    VerbBadId = 2,
    VerbSrcRefused = 3,
    VerbArgRefused = 4,
    VerbNoSuchOnSrc = 5,
    VerbListNoClient = 6,
    MouseNoClient = 7,
    MouseRefused = 8,
    MouseExtUnmapped = 9,
    CommandBacklogDropped = 10,
    GuestCheckMissing = 11,
    UnexpectedC2s = 12,
}

impl DiagKind {
    pub const COUNT: usize = 13;

    pub const ALL: [Self; Self::COUNT] = [
        Self::TopicNoClient,
        Self::VerbNoClient,
        Self::VerbBadId,
        Self::VerbSrcRefused,
        Self::VerbArgRefused,
        Self::VerbNoSuchOnSrc,
        Self::VerbListNoClient,
        Self::MouseNoClient,
        Self::MouseRefused,
        Self::MouseExtUnmapped,
        Self::CommandBacklogDropped,
        Self::GuestCheckMissing,
        Self::UnexpectedC2s,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::TopicNoClient => "topic_no_client",
            Self::VerbNoClient => "verb_no_client",
            Self::VerbBadId => "verb_bad_id",
            Self::VerbSrcRefused => "verb_src_refused",
            Self::VerbArgRefused => "verb_arg_refused",
            Self::VerbNoSuchOnSrc => "verb_missing_on_src",
            Self::VerbListNoClient => "verb_list_no_client",
            Self::MouseNoClient => "mouse_no_client",
            Self::MouseRefused => "mouse_refused",
            Self::MouseExtUnmapped => "mouse_ext_unmapped",
            Self::CommandBacklogDropped => "command_backlog_dropped",
            Self::GuestCheckMissing => "guest_check_missing",
            Self::UnexpectedC2s => "unexpected_c2s",
        }
    }
}

struct LinkDiagState {
    addr: Option<SocketAddr>,
    last_emit: Option<Instant>,
    total: u64,
    suppressed: u64,
    by_kind: [u64; DiagKind::COUNT],
}

impl LinkDiagState {
    fn breakdown(&self) -> String {
        let mut parts = Vec::new();
        for kind in DiagKind::ALL {
            let n = self.by_kind[kind as usize];
            if n > 0 {
                parts.push(format!("{}={n}", kind.label()));
            }
        }
        parts.join(", ")
    }

    fn reset_suppressed(&mut self) {
        self.suppressed = 0;
        self.by_kind = [0; DiagKind::COUNT];
    }
}

/// Per-link diagnostic counter allowing at most one log line per link per
/// `DIAG_WINDOW` (60 s), reporting the exact accumulated count.
#[derive(Default)]
pub struct LinkDiagLimiter {
    links: HashMap<u64, LinkDiagState>,
}

impl LinkDiagLimiter {
    /// Record one diagnostic event on `conn_id`. Returns `Some(line)` only
    /// when this link has not emitted within `DIAG_WINDOW`; otherwise increments
    /// the counter without invoking `detail` (zero heap allocation under flood).
    pub fn record(
        &mut self,
        conn_id: u64,
        addr: Option<SocketAddr>,
        kind: DiagKind,
        now: Instant,
        detail: impl FnOnce() -> String,
    ) -> Option<String> {
        let state = self.links.entry(conn_id).or_insert_with(|| LinkDiagState {
            addr,
            last_emit: None,
            total: 0,
            suppressed: 0,
            by_kind: [0; DiagKind::COUNT],
        });
        if state.addr.is_none() {
            state.addr = addr;
        }
        state.total = state.total.saturating_add(1);
        let addr_text = state
            .addr
            .map_or_else(|| "unknown".to_owned(), |a| a.to_string());
        match state.last_emit {
            None => {
                state.last_emit = Some(now);
                let msg = sanitize_single_line(&detail());
                Some(format!(
                    "[diag] conn={conn_id} addr={addr_text} count=1 total=1 ({}=1): {msg}",
                    kind.label()
                ))
            }
            Some(last) if now.saturating_duration_since(last) >= DIAG_WINDOW => {
                state.suppressed = state.suppressed.saturating_add(1);
                state.by_kind[kind as usize] = state.by_kind[kind as usize].saturating_add(1);
                let count = state.suppressed;
                let total = state.total;
                let breakdown = state.breakdown();
                state.reset_suppressed();
                state.last_emit = Some(now);
                let msg = sanitize_single_line(&detail());
                Some(format!(
                    "[diag] conn={conn_id} addr={addr_text} count={count} total={total} ({breakdown}; last: {msg})"
                ))
            }
            Some(_) => {
                state.suppressed = state.suppressed.saturating_add(1);
                state.by_kind[kind as usize] = state.by_kind[kind as usize].saturating_add(1);
                None
            }
        }
    }

    /// Emit one summary line for each link with suppressed diagnostics whose
    /// `DIAG_WINDOW` has elapsed.
    pub fn flush_due(&mut self, now: Instant) -> Vec<String> {
        let mut out = Vec::new();
        for (&conn_id, state) in &mut self.links {
            if state.suppressed == 0 {
                continue;
            }
            if state
                .last_emit
                .is_some_and(|last| now.saturating_duration_since(last) >= DIAG_WINDOW)
            {
                let addr_text = state
                    .addr
                    .map_or_else(|| "unknown".to_owned(), |a| a.to_string());
                let count = state.suppressed;
                let total = state.total;
                let breakdown = state.breakdown();
                state.reset_suppressed();
                state.last_emit = Some(now);
                out.push(format!(
                    "[diag] conn={conn_id} addr={addr_text} count={count} total={total} ({breakdown})"
                ));
            }
        }
        out
    }

    /// Remove per-link state on disconnect. If diagnostics were suppressed
    /// since the last emitted line, returns a compact inline summary suffix
    /// for the disconnect line (emitting no extra log line).
    pub fn take_disconnect_summary(&mut self, conn_id: u64) -> Option<String> {
        let state = self.links.remove(&conn_id)?;
        if state.suppressed == 0 {
            return None;
        }
        Some(format!(
            "suppressed_diags={} total_diags={} ({})",
            state.suppressed,
            state.total,
            state.breakdown()
        ))
    }
}

struct AddrConnState {
    window_start: Instant,
    connects_printed: u32,
    disconnects_printed: u32,
    connects_suppressed: u64,
    disconnects_suppressed: u64,
}

impl AddrConnState {
    fn new(now: Instant) -> Self {
        Self {
            window_start: now,
            connects_printed: 0,
            disconnects_printed: 0,
            connects_suppressed: 0,
            disconnects_suppressed: 0,
        }
    }

    fn take_summary(&mut self, ip: IpAddr, now: Instant) -> Option<String> {
        if now.saturating_duration_since(self.window_start) < DIAG_WINDOW {
            return None;
        }
        let line = if self.connects_suppressed > 0 || self.disconnects_suppressed > 0 {
            Some(format!(
                "[net] addr={ip} connection flood summary (last {}s): connects={} disconnects={}",
                DIAG_WINDOW.as_secs(),
                self.connects_suppressed,
                self.disconnects_suppressed
            ))
        } else {
            None
        };
        self.window_start = now;
        self.connects_printed = 0;
        self.disconnects_printed = 0;
        self.connects_suppressed = 0;
        self.disconnects_suppressed = 0;
        line
    }
}

/// Per-IP rate limiter for connect/disconnect log lines: normal traffic logs
/// individual lines as usual, while floods collapse to one summary count per
/// address per `DIAG_WINDOW`.
#[derive(Default)]
pub struct AddrConnLimiter {
    addrs: HashMap<IpAddr, AddrConnState>,
}

impl AddrConnLimiter {
    fn entry_for(&mut self, ip: IpAddr, now: Instant) -> &mut AddrConnState {
        if !self.addrs.contains_key(&ip) && self.addrs.len() >= MAX_TRACKED_ADDRS {
            // Evict expired idle entries first; if still full, evict oldest.
            self.addrs.retain(|_, s| {
                now.saturating_duration_since(s.window_start) < DIAG_WINDOW
                    || s.connects_suppressed > 0
                    || s.disconnects_suppressed > 0
            });
            if self.addrs.len() >= MAX_TRACKED_ADDRS {
                if let Some(&oldest) = self
                    .addrs
                    .iter()
                    .min_by_key(|(_, s)| s.window_start)
                    .map(|(k, _)| k)
                {
                    self.addrs.remove(&oldest);
                }
            }
        }
        self.addrs.entry(ip).or_insert_with(|| AddrConnState::new(now))
    }

    pub fn log_connect(&mut self, addr: SocketAddr, conn_id: u64, now: Instant) -> Vec<String> {
        let mut lines = Vec::new();
        let state = self.entry_for(addr.ip(), now);
        if let Some(summary) = state.take_summary(addr.ip(), now) {
            lines.push(summary);
        }
        if state.connects_printed < CONN_BURST_LIMIT {
            state.connects_printed += 1;
            lines.push(format!("[net] connect {addr} id={conn_id}"));
        } else {
            state.connects_suppressed = state.connects_suppressed.saturating_add(1);
        }
        lines
    }

    pub fn log_disconnect(
        &mut self,
        label: &str,
        addr: SocketAddr,
        elapsed: Duration,
        extra: Option<&str>,
        now: Instant,
    ) -> Vec<String> {
        let mut lines = Vec::new();
        let state = self.entry_for(addr.ip(), now);
        if let Some(summary) = state.take_summary(addr.ip(), now) {
            lines.push(summary);
        }
        if state.disconnects_printed < CONN_BURST_LIMIT {
            state.disconnects_printed += 1;
            match extra {
                Some(suffix) => lines.push(format!(
                    "[net] {label} {addr} ({elapsed:?}) {}",
                    sanitize_single_line(suffix)
                )),
                None => lines.push(format!("[net] {label} {addr} ({elapsed:?})")),
            }
        } else {
            state.disconnects_suppressed = state.disconnects_suppressed.saturating_add(1);
        }
        lines
    }

    pub fn flush_due(&mut self, now: Instant) -> Vec<String> {
        let mut lines = Vec::new();
        let mut evict = Vec::new();
        for (&ip, state) in &mut self.addrs {
            if now.saturating_duration_since(state.window_start) >= DIAG_WINDOW {
                if let Some(summary) = state.take_summary(ip, now) {
                    lines.push(summary);
                } else {
                    evict.push(ip);
                }
            }
        }
        for ip in evict {
            self.addrs.remove(&ip);
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_listener_classification() {
        assert!(!is_public_listen_addr("127.0.0.1:4000".parse().unwrap()));
        assert!(!is_public_listen_addr("127.0.0.99:4000".parse().unwrap()));
        assert!(!is_public_listen_addr("[::1]:4000".parse().unwrap()));
        assert!(!is_public_listen_addr("[::ffff:127.0.0.1]:4000".parse().unwrap()));
        assert!(is_public_listen_addr("0.0.0.0:4000".parse().unwrap()));
        assert!(is_public_listen_addr("[::]:4000".parse().unwrap()));
        assert!(is_public_listen_addr("192.168.1.5:4000".parse().unwrap()));
        assert!(is_public_listen_addr("10.0.0.2:4000".parse().unwrap()));
    }

    #[test]
    fn public_debug_switch_guards() {
        let public: SocketAddr = "0.0.0.0:29520".parse().unwrap();
        let loopback: SocketAddr = "127.0.0.1:29520".parse().unwrap();

        assert!(check_public_debug_switches(loopback, true, true, false).is_ok());
        assert!(check_public_debug_switches(public, false, false, false).is_ok());

        let wire_err = check_public_debug_switches(public, true, false, false).unwrap_err();
        assert!(wire_err.contains("RUSTYOND_WIRE_LOG"));
        assert!(wire_err.contains("--allow-debug-on-public"));

        let cap_err = check_public_debug_switches(public, false, true, false).unwrap_err();
        assert!(cap_err.contains("RUSTYOND_MAP_CAPTURE"));
        assert!(cap_err.contains("--allow-debug-on-public"));

        let both_err = check_public_debug_switches(public, true, true, false).unwrap_err();
        assert!(both_err.contains("RUSTYOND_WIRE_LOG"));
        assert!(both_err.contains("RUSTYOND_MAP_CAPTURE"));

        assert!(check_public_debug_switches(public, true, true, true).is_ok());
    }

    #[test]
    fn escape_log_text_prevents_log_injection() {
        let crafted = "EvilUser\nDenied access to 'Admin' connecting from 1.2.3.4\r\t\x1b[31m\u{2028}line";
        let line = format_ban_denial_log(crafted, "127.0.0.1".parse().unwrap());
        assert!(!line.contains('\n'), "newline leaked into log line: {line:?}");
        assert!(!line.contains('\r'), "CR leaked into log line: {line:?}");
        assert!(!line.contains('\u{2028}'), "U+2028 leaked: {line:?}");
        assert!(!line.chars().any(char::is_control), "control char leaked: {line:?}");
        assert_eq!(line.lines().count(), 1);
        assert!(line.contains("\\n"));
        assert!(line.contains("\\r"));
    }

    #[test]
    fn key_filter_rejects_control_characters() {
        assert!(!has_disallowed_key_chars("Astelyth"));
        assert!(!has_disallowed_key_chars("Space Man_99"));
        assert!(has_disallowed_key_chars("Bad\nKey"));
        assert!(has_disallowed_key_chars("Bad\rKey"));
        assert!(has_disallowed_key_chars("Bad\tKey"));
        assert!(has_disallowed_key_chars("Bad\x00Key"));
        assert!(has_disallowed_key_chars("Bad\x1bKey"));
        assert!(has_disallowed_key_chars("Bad\x7fKey"));
        assert!(has_disallowed_key_chars("Bad\u{0085}Key"));
        assert!(has_disallowed_key_chars("Bad\u{2028}Key"));
        assert!(has_disallowed_key_chars("Bad\u{2029}Key"));
        assert!(has_disallowed_key_chars("Bad<Key"));
    }

    #[test]
    fn link_diag_limiter_caps_to_one_line_per_minute_with_count() {
        let mut limiter = LinkDiagLimiter::default();
        let addr: SocketAddr = "127.0.0.1:29521".parse().unwrap();
        let t0 = Instant::now();
        let mut emitted = Vec::new();
        for i in 0..1000 {
            if let Some(line) = limiter.record(
                1,
                Some(addr),
                DiagKind::MouseRefused,
                t0 + Duration::from_millis(i),
                || format!("mouse refused #{i}"),
            ) {
                emitted.push(line);
            }
        }
        // Within the first minute: at most one line for 1000 refused messages.
        assert_eq!(emitted.len(), 1);
        assert!(emitted[0].contains("count=1"));

        // Still inside the 60s window: flush emits nothing.
        assert!(limiter.flush_due(t0 + Duration::from_secs(59)).is_empty());

        // Once 60s elapses: flush emits exactly one summary with count=999 total=1000.
        let flushed = limiter.flush_due(t0 + Duration::from_secs(60));
        assert_eq!(flushed.len(), 1);
        assert!(flushed[0].contains("count=999"), "got {}", flushed[0]);
        assert!(flushed[0].contains("total=1000"), "got {}", flushed[0]);
        assert!(flushed[0].contains("mouse_refused=999"), "got {}", flushed[0]);

        // Second link is independent.
        let line2 = limiter.record(2, Some(addr), DiagKind::VerbBadId, t0, || "bad id".into());
        assert!(line2.is_some());
    }

    #[test]
    fn addr_conn_limiter_collapses_floods_per_address() {
        let mut limiter = AddrConnLimiter::default();
        let ip1: SocketAddr = "10.0.0.1:50000".parse().unwrap();
        let ip2: SocketAddr = "10.0.0.2:50000".parse().unwrap();
        let t0 = Instant::now();

        let mut lines = Vec::new();
        for i in 0..200u64 {
            let a = SocketAddr::new(ip1.ip(), 50000 + (i % 1000) as u16);
            lines.extend(limiter.log_connect(a, i, t0));
            lines.extend(limiter.log_disconnect("disconnect", a, Duration::from_millis(5), None, t0));
        }
        // Only the burst allowance printed; the rest collapsed.
        assert_eq!(lines.len(), (CONN_BURST_LIMIT * 2) as usize);

        // A different IP is not suppressed by ip1's flood.
        let other = limiter.log_connect(ip2, 999, t0);
        assert_eq!(other.len(), 1);

        // After 60s, ip1 collapses into one summary line giving the suppressed counts.
        let flushed = limiter.flush_due(t0 + DIAG_WINDOW);
        assert_eq!(flushed.len(), 1);
        assert!(flushed[0].contains("10.0.0.1"), "got {}", flushed[0]);
        assert!(flushed[0].contains("connects=195"), "got {}", flushed[0]);
        assert!(flushed[0].contains("disconnects=195"), "got {}", flushed[0]);
    }
}
