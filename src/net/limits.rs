//! Pre-admission and unauthenticated network limits: connection counts and
//! rates, accept-error classification, connection-test throttling, proof
//! failure tracking, and per-address rejection log suppression.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::time::{Duration, Instant};

pub const DEFAULT_MAX_CONNECTIONS: usize = 512;
pub const DEFAULT_MAX_PREADMIT_TOTAL: usize = 64;
pub const DEFAULT_MAX_PREADMIT_PER_IP: usize = 16;
pub const DEFAULT_MAX_CONNECTS_PER_IP: usize = 32;
pub const DEFAULT_CONNECT_WINDOW_SECS: u64 = 10;
pub const DEFAULT_LOG_SUPPRESS_SECS: u64 = 60;
pub const DEFAULT_MAX_PREADMIT_FRAME_BYTES: usize = 4096;
pub const DEFAULT_MAX_CONN_TESTS_PER_IP: usize = 5;
pub const DEFAULT_CONN_TEST_WINDOW_SECS: u64 = 60;
pub const DEFAULT_MAX_TOPIC_QUERY_BYTES: usize = 2048;
pub const DEFAULT_MAX_TOPIC_KEYS: usize = 64;
pub const DEFAULT_TOPIC_WARN_LIMIT: usize = 20;
pub const DEFAULT_TOPIC_BURST_LIMIT: usize = 100;
pub const DEFAULT_TOPIC_BURST_SECS: u64 = 5;
pub const DEFAULT_TOPIC_WINDOW_LIMIT: usize = 200;
pub const DEFAULT_TOPIC_WINDOW_SECS: u64 = 10;
pub const DEFAULT_TOPIC_BAN_SECS: u64 = 300;
pub const DEFAULT_MAX_PROOF_FAILURES_PER_IP: usize = 10;
pub const DEFAULT_PROOF_FAILURE_WINDOW_SECS: u64 = 60;
pub const DEFAULT_PROOF_BAN_SECS: u64 = 300;
pub const DEFAULT_MAX_TRACKED_IPS: usize = 4096;

/// Normalize IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) to plain IPv4 so
/// dual-stack peers cannot bypass per-address limits or trust rules.
pub fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        v4 => v4,
    }
}

/// Resolve the set of addresses whose world Topic (`0x0083`) queries skip the
/// flood limiter. When `--topic-trust` was not passed (`configured == None`),
/// `127.0.0.1` (plus `::1` if listening on `::1`) is trusted only when the
/// listening address is loopback; otherwise nothing is trusted.
pub fn effective_topic_trust(listen: IpAddr, configured: Option<&[IpAddr]>) -> HashSet<IpAddr> {
    if let Some(list) = configured {
        return list.iter().copied().map(normalize_ip).collect();
    }
    let listen = normalize_ip(listen);
    let mut set = HashSet::new();
    if listen.is_loopback() {
        set.insert(IpAddr::V4(Ipv4Addr::LOCALHOST));
        if listen.is_ipv6() {
            set.insert(listen);
        }
    }
    set
}

/// All configurable network limits for the unauthenticated surface, plus a
/// clean slot for admitted frame caps (WP-111).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetLimits {
    /// Total concurrent links (admitted + not yet admitted).
    pub max_connections: usize,
    /// Total concurrent links not yet admitted.
    pub max_preadmit_total: usize,
    /// Concurrent links not yet admitted from one address.
    pub max_preadmit_per_ip: usize,
    /// Maximum new TCP connections accepted from one address per connect window.
    pub max_connects_per_ip: usize,
    /// Include normalized loopback peers in the two per-address TCP limits.
    pub limit_loopback: bool,
    /// Sliding window length (seconds) for `max_connects_per_ip`.
    pub connect_window_secs: u64,
    /// Minimum seconds between rejection log lines for the same address.
    pub log_suppress_secs: u64,
    /// Maximum frame payload in bytes before a link is admitted (4 KiB default).
    pub max_preadmit_frame_bytes: usize,
    /// Maximum frame payload in bytes after a link is admitted (`None` = wire
    /// protocol max; reserved for WP-111).
    pub max_admitted_frame_bytes: Option<usize>,
    /// Maximum connection tests (`0x00bf`) answered per address per window.
    pub max_conn_tests_per_ip: usize,
    /// Sliding window length (seconds) for `max_conn_tests_per_ip`.
    pub conn_test_window_secs: u64,
    /// Maximum world Topic (`0x0083`) query length in bytes.
    pub max_topic_query_bytes: usize,
    /// Maximum number of key strings in the optional World Topic list.
    pub max_topic_keys: usize,
    /// World Topic warning threshold within `topic_burst_secs`.
    pub topic_warn_limit: usize,
    /// World Topic burst ban threshold within `topic_burst_secs`.
    pub topic_burst_limit: usize,
    /// World Topic burst window (seconds).
    pub topic_burst_secs: u64,
    /// World Topic rolling-window ban threshold within `topic_window_secs`.
    pub topic_window_limit: usize,
    /// World Topic rolling window (seconds).
    pub topic_window_secs: u64,
    /// Duration (seconds) a world Topic flood ban lasts before expiring.
    pub topic_ban_secs: u64,
    /// Explicit `--topic-trust` addresses; `None` uses the loopback-only default.
    pub topic_trust: Option<Vec<IpAddr>>,
    /// Identity proof failures per address within `proof_failure_window_secs`
    /// before that address is temporarily banned.
    pub max_proof_failures_per_ip: usize,
    /// Sliding window length (seconds) for proof failures.
    pub proof_failure_window_secs: u64,
    /// Duration (seconds) an address is refused after hitting proof failures.
    pub proof_ban_secs: u64,
    /// Size cap on each per-address tracking / flood / ban map.
    pub max_tracked_ips: usize,
}

impl Default for NetLimits {
    fn default() -> Self {
        Self {
            max_connections: DEFAULT_MAX_CONNECTIONS,
            max_preadmit_total: DEFAULT_MAX_PREADMIT_TOTAL,
            max_preadmit_per_ip: DEFAULT_MAX_PREADMIT_PER_IP,
            max_connects_per_ip: DEFAULT_MAX_CONNECTS_PER_IP,
            limit_loopback: false,
            connect_window_secs: DEFAULT_CONNECT_WINDOW_SECS,
            log_suppress_secs: DEFAULT_LOG_SUPPRESS_SECS,
            max_preadmit_frame_bytes: DEFAULT_MAX_PREADMIT_FRAME_BYTES,
            max_admitted_frame_bytes: None,
            max_conn_tests_per_ip: DEFAULT_MAX_CONN_TESTS_PER_IP,
            conn_test_window_secs: DEFAULT_CONN_TEST_WINDOW_SECS,
            max_topic_query_bytes: DEFAULT_MAX_TOPIC_QUERY_BYTES,
            max_topic_keys: DEFAULT_MAX_TOPIC_KEYS,
            topic_warn_limit: DEFAULT_TOPIC_WARN_LIMIT,
            topic_burst_limit: DEFAULT_TOPIC_BURST_LIMIT,
            topic_burst_secs: DEFAULT_TOPIC_BURST_SECS,
            topic_window_limit: DEFAULT_TOPIC_WINDOW_LIMIT,
            topic_window_secs: DEFAULT_TOPIC_WINDOW_SECS,
            topic_ban_secs: DEFAULT_TOPIC_BAN_SECS,
            topic_trust: None,
            max_proof_failures_per_ip: DEFAULT_MAX_PROOF_FAILURES_PER_IP,
            proof_failure_window_secs: DEFAULT_PROOF_FAILURE_WINDOW_SECS,
            proof_ban_secs: DEFAULT_PROOF_BAN_SECS,
            max_tracked_ips: DEFAULT_MAX_TRACKED_IPS,
        }
    }
}

fn parse_pos_usize(flag: &str, value: Option<&str>) -> Result<usize, String> {
    let raw = value.ok_or_else(|| format!("{flag} requires a positive integer"))?;
    raw.parse::<usize>()
        .ok()
        .filter(|&n| n > 0)
        .ok_or_else(|| format!("invalid {flag} value {raw:?} (expected a positive integer)"))
}

fn parse_pos_u64(flag: &str, value: Option<&str>) -> Result<u64, String> {
    let raw = value.ok_or_else(|| format!("{flag} requires a positive integer"))?;
    raw.parse::<u64>()
        .ok()
        .filter(|&n| n > 0)
        .ok_or_else(|| format!("invalid {flag} value {raw:?} (expected a positive integer)"))
}

fn parse_nonneg_u64(flag: &str, value: Option<&str>) -> Result<u64, String> {
    let raw = value.ok_or_else(|| format!("{flag} requires a nonnegative integer"))?;
    raw.parse::<u64>()
        .map_err(|_| format!("invalid {flag} value {raw:?} (expected a nonnegative integer)"))
}

impl NetLimits {
    /// Parse `--limit-*` and `--topic-trust` launch options from `args`.
    /// Other option families are ignored so callers can pass the full argv.
    pub fn from_args(args: &[String]) -> Result<Self, String> {
        let mut limits = Self::default();
        let mut i = 0usize;
        while i < args.len() {
            let flag = args[i].as_str();
            let next = args.get(i + 1).map(String::as_str);
            let consumed = match flag {
                "--limit-loopback" => {
                    limits.limit_loopback = true;
                    false // switch takes no value
                }
                "--limit-max-connections" => {
                    limits.max_connections = parse_pos_usize(flag, next)?;
                    true
                }
                "--limit-max-preadmit" => {
                    limits.max_preadmit_total = parse_pos_usize(flag, next)?;
                    true
                }
                "--limit-max-preadmit-per-ip" => {
                    limits.max_preadmit_per_ip = parse_pos_usize(flag, next)?;
                    true
                }
                "--limit-connects-per-ip" => {
                    limits.max_connects_per_ip = parse_pos_usize(flag, next)?;
                    true
                }
                "--limit-connect-window-secs" => {
                    limits.connect_window_secs = parse_pos_u64(flag, next)?;
                    true
                }
                "--limit-log-suppress-secs" => {
                    limits.log_suppress_secs = parse_nonneg_u64(flag, next)?;
                    true
                }
                "--limit-preadmit-frame-bytes" => {
                    limits.max_preadmit_frame_bytes = parse_pos_usize(flag, next)?;
                    if limits.max_preadmit_frame_bytes > super::frame::K_MAX_EXT_PAYLOAD {
                        return Err(format!("{flag} exceeds the wire payload maximum"));
                    }
                    true
                }
                "--limit-conn-tests-per-ip" => {
                    limits.max_conn_tests_per_ip = parse_pos_usize(flag, next)?;
                    true
                }
                "--limit-conn-test-window-secs" => {
                    limits.conn_test_window_secs = parse_pos_u64(flag, next)?;
                    true
                }
                "--limit-topic-query-bytes" => {
                    limits.max_topic_query_bytes = parse_pos_usize(flag, next)?;
                    true
                }
                "--limit-topic-keys" => {
                    limits.max_topic_keys = parse_pos_usize(flag, next)?;
                    true
                }
                "--limit-topic-burst" => {
                    limits.topic_burst_limit = parse_pos_usize(flag, next)?;
                    true
                }
                "--limit-topic-burst-secs" => {
                    limits.topic_burst_secs = parse_pos_u64(flag, next)?;
                    true
                }
                "--limit-topic-window" => {
                    limits.topic_window_limit = parse_pos_usize(flag, next)?;
                    true
                }
                "--limit-topic-window-secs" => {
                    limits.topic_window_secs = parse_pos_u64(flag, next)?;
                    true
                }
                "--limit-topic-ban-secs" => {
                    limits.topic_ban_secs = parse_pos_u64(flag, next)?;
                    true
                }
                "--limit-proof-failures" => {
                    limits.max_proof_failures_per_ip = parse_pos_usize(flag, next)?;
                    true
                }
                "--limit-proof-window-secs" => {
                    limits.proof_failure_window_secs = parse_pos_u64(flag, next)?;
                    true
                }
                "--limit-proof-ban-secs" => {
                    limits.proof_ban_secs = parse_pos_u64(flag, next)?;
                    true
                }
                "--limit-max-tracked-ips" => {
                    limits.max_tracked_ips = parse_pos_usize(flag, next)?;
                    true
                }
                "--topic-trust" => {
                    let raw = next.ok_or_else(|| {
                        "--topic-trust requires a comma-separated list of IP addresses (or 'none')"
                            .to_string()
                    })?;
                    let list = limits.topic_trust.get_or_insert_with(Vec::new);
                    let trimmed = raw.trim();
                    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
                        list.clear();
                    } else {
                        for part in trimmed.split(',') {
                            let token = part.trim();
                            let ip: IpAddr = token.parse().map_err(|_| {
                                format!("invalid --topic-trust address {token:?}")
                            })?;
                            list.push(normalize_ip(ip));
                        }
                    }
                    true
                }
                flag if flag.starts_with("--limit-") => return Err(format!("unknown option {flag}")),
                _ => false,
            };
            i += if consumed { 2 } else { 1 };
        }
        Ok(limits)
    }
}

/// Why the accept loop rejected an incoming TCP connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcceptReject {
    TotalConnections,
    PreAdmitTotal,
    PreAdmitPerIp,
    ConnectRate,
    TrackingCapacity,
}

impl fmt::Display for AcceptReject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TotalConnections => f.write_str("total link limit reached"),
            Self::PreAdmitTotal => f.write_str("pre-admission link limit reached"),
            Self::PreAdmitPerIp => f.write_str("per-address pre-admission link limit reached"),
            Self::ConnectRate => f.write_str("new-connection rate limit exceeded"),
            Self::TrackingCapacity => f.write_str("address tracking at capacity"),
        }
    }
}

/// Counters for limit rejections and accept errors.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LimitStats {
    pub rejected_total_links: u64,
    pub rejected_preadmit_total: u64,
    pub rejected_preadmit_per_ip: u64,
    pub rejected_connect_rate: u64,
    pub rejected_tracking_capacity: u64,
    pub rejected_conn_test_rate: u64,
    pub rejected_topic_ban_login: u64,
    pub rejected_proof_ban: u64,
    pub accept_errors: u64,
}

struct LogGate {
    last_logged: Instant,
    last_seen: Instant,
    suppressed: u64,
}

enum ProofHistory {
    Failures(VecDeque<Instant>),
    BannedSince(Instant),
}

/// Runtime state for all connection, connection-test, proof-failure, and
/// rejection-log rate limits. Every per-address table expires old records and
/// enforces `config.max_tracked_ips` so memory stays bounded under address
/// rotation.
pub struct LimitTracker {
    config: NetLimits,
    connect_hits: HashMap<IpAddr, VecDeque<Instant>>,
    conn_test_hits: HashMap<IpAddr, VecDeque<Instant>>,
    proof: HashMap<IpAddr, ProofHistory>,
    limit_log_at: HashMap<IpAddr, LogGate>,
    accept_err_log_at: Option<Instant>,
    accept_err_suppressed: u64,
    last_sweep: Option<Instant>,
    stats: LimitStats,
}

impl Default for LimitTracker {
    fn default() -> Self {
        Self::new(NetLimits::default())
    }
}

fn prune_deque(deque: &mut VecDeque<Instant>, now: Instant, window: Duration) {
    while deque
        .front()
        .is_some_and(|&t| now.saturating_duration_since(t) >= window)
    {
        deque.pop_front();
    }
}

enum WindowDecision {
    Recorded,
    RateLimited,
    AtCapacity,
}

/// Never displace an unexpired history to make room for another address.
fn record_hit(
    map: &mut HashMap<IpAddr, VecDeque<Instant>>, ip: IpAddr, now: Instant,
    window: Duration, limit: usize, capacity: usize,
) -> WindowDecision {
    if !map.contains_key(&ip) && map.len() >= capacity {
        return WindowDecision::AtCapacity;
    }
    let hits = map.entry(ip).or_default();
    prune_deque(hits, now, window);
    if hits.len() >= limit {
        return WindowDecision::RateLimited;
    }
    hits.push_back(now);
    WindowDecision::Recorded
}

impl LimitTracker {
    pub fn new(config: NetLimits) -> Self {
        Self {
            config,
            connect_hits: HashMap::new(),
            conn_test_hits: HashMap::new(),
            proof: HashMap::new(),
            limit_log_at: HashMap::new(),
            accept_err_log_at: None,
            accept_err_suppressed: 0,
            last_sweep: None,
            stats: LimitStats::default(),
        }
    }

    pub fn config(&self) -> &NetLimits {
        &self.config
    }

    pub fn stats(&self) -> &LimitStats {
        &self.stats
    }

    fn maybe_sweep(&mut self, now: Instant) {
        let capacity = self.config.max_tracked_ips;
        let full = self.connect_hits.len() >= capacity || self.conn_test_hits.len() >= capacity
            || self.proof.len() >= capacity || self.limit_log_at.len() >= capacity;
        let interval = Duration::from_secs(if full { 1 } else { 60 });
        if self.last_sweep.is_some_and(|prev| now.saturating_duration_since(prev) < interval) {
            return;
        }
        self.last_sweep = Some(now);
        let conn_win = Duration::from_secs(self.config.connect_window_secs);
        self.connect_hits.retain(|_, q| {
            prune_deque(q, now, conn_win);
            !q.is_empty()
        });
        let test_win = Duration::from_secs(self.config.conn_test_window_secs);
        self.conn_test_hits.retain(|_, q| {
            prune_deque(q, now, test_win);
            !q.is_empty()
        });
        let proof_win = Duration::from_secs(self.config.proof_failure_window_secs);
        let ban_window = Duration::from_secs(self.config.proof_ban_secs);
        self.proof.retain(|_, state| match state {
            ProofHistory::Failures(q) => {
                prune_deque(q, now, proof_win);
                !q.is_empty()
            }
            ProofHistory::BannedSince(start) => now.saturating_duration_since(*start) < ban_window,
        });
        let log_win = Duration::from_secs(self.config.log_suppress_secs);
        if !log_win.is_zero() {
            self.limit_log_at
                .retain(|_, gate| now.saturating_duration_since(gate.last_seen) < log_win);
        }
    }

    /// Decide whether a newly accepted TCP connection from `ip` is permitted.
    /// When allowed, records the connection against the per-IP connect rate.
    pub fn check_accept(
        &mut self,
        ip: IpAddr,
        total_links: usize,
        preadmit_total: usize,
        preadmit_for_ip: usize,
        now: Instant,
    ) -> Result<(), AcceptReject> {
        self.maybe_sweep(now);
        if total_links >= self.config.max_connections {
            self.stats.rejected_total_links = self.stats.rejected_total_links.saturating_add(1);
            return Err(AcceptReject::TotalConnections);
        }
        if preadmit_total >= self.config.max_preadmit_total {
            self.stats.rejected_preadmit_total = self.stats.rejected_preadmit_total.saturating_add(1);
            return Err(AcceptReject::PreAdmitTotal);
        }
        let ip = normalize_ip(ip);
        if ip.is_loopback() && !self.config.limit_loopback {
            return Ok(());
        }
        if preadmit_for_ip >= self.config.max_preadmit_per_ip {
            self.stats.rejected_preadmit_per_ip = self.stats.rejected_preadmit_per_ip.saturating_add(1);
            return Err(AcceptReject::PreAdmitPerIp);
        }
        let allowed = record_hit(&mut self.connect_hits, ip, now,
            Duration::from_secs(self.config.connect_window_secs),
            self.config.max_connects_per_ip, self.config.max_tracked_ips);
        match allowed {
            WindowDecision::Recorded => Ok(()),
            WindowDecision::RateLimited => {
                self.stats.rejected_connect_rate = self.stats.rejected_connect_rate.saturating_add(1);
                Err(AcceptReject::ConnectRate)
            }
            WindowDecision::AtCapacity => {
                self.stats.rejected_tracking_capacity = self.stats.rejected_tracking_capacity.saturating_add(1);
                Err(AcceptReject::TrackingCapacity)
            }
        }
    }

    /// The hub's connection test has a separate per-address budget, including loopback.
    pub fn admit_connection_test(&mut self, ip: IpAddr, now: Instant) -> bool {
        self.maybe_sweep(now);
        let allowed = record_hit(&mut self.conn_test_hits, normalize_ip(ip), now,
            Duration::from_secs(self.config.conn_test_window_secs),
            self.config.max_conn_tests_per_ip, self.config.max_tracked_ips);
        match allowed {
            WindowDecision::Recorded => true,
            WindowDecision::RateLimited => {
                self.stats.rejected_conn_test_rate = self.stats.rejected_conn_test_rate.saturating_add(1);
                false
            }
            WindowDecision::AtCapacity => {
                self.stats.rejected_tracking_capacity = self.stats.rejected_tracking_capacity.saturating_add(1);
                false
            }
        }
    }

    /// Refuse proofs during a ban, or when an unknown address cannot be tracked.
    #[allow(dead_code)]
    pub fn is_proof_banned(&mut self, ip: IpAddr, now: Instant) -> bool {
        self.maybe_sweep(now);
        let ip = normalize_ip(ip);
        match self.proof.get(&ip) {
            Some(ProofHistory::BannedSince(start)) => {
                if now.saturating_duration_since(*start) < Duration::from_secs(self.config.proof_ban_secs) {
                    return true;
                }
                self.proof.remove(&ip);
                false
            }
            Some(ProofHistory::Failures(_)) => false,
            None => self.proof.len() >= self.config.max_tracked_ips,
        }
    }

    /// A ban replaces this address's failure history in the same slot.
    #[allow(dead_code)]
    pub fn record_proof_failure(&mut self, ip: IpAddr, now: Instant) -> bool {
        let ip = normalize_ip(ip);
        if self.is_proof_banned(ip, now) {
            return true;
        }
        let state = self.proof.entry(ip).or_insert_with(|| ProofHistory::Failures(VecDeque::new()));
        let ProofHistory::Failures(hits) = state else { return true };
        prune_deque(hits, now, Duration::from_secs(self.config.proof_failure_window_secs));
        hits.push_back(now);
        if hits.len() >= self.config.max_proof_failures_per_ip {
            *state = ProofHistory::BannedSince(now);
            return true;
        }
        false
    }

    #[allow(dead_code)]
    pub fn record_proof_ban_refusal(&mut self) {
        self.stats.rejected_proof_ban = self.stats.rejected_proof_ban.saturating_add(1);
    }

    pub fn record_topic_ban_login_refusal(&mut self) {
        self.stats.rejected_topic_ban_login = self.stats.rejected_topic_ban_login.saturating_add(1);
    }

    /// Count one accept error. Returns `Some(suppressed_count)` when a log line
    /// should be emitted (the first 5 errors log immediately; after that, at
    /// most one line per second so a sustained `EMFILE` cannot flood stderr).
    pub fn record_accept_error(&mut self, now: Instant) -> Option<u64> {
        self.stats.accept_errors = self.stats.accept_errors.saturating_add(1);
        if self.stats.accept_errors <= 5 {
            self.accept_err_log_at = Some(now);
            let suppressed = std::mem::take(&mut self.accept_err_suppressed);
            return Some(suppressed);
        }
        let allow = self
            .accept_err_log_at
            .is_none_or(|prev| now.saturating_duration_since(prev) >= Duration::from_secs(1));
        if allow {
            self.accept_err_log_at = Some(now);
            let suppressed = std::mem::take(&mut self.accept_err_suppressed);
            Some(suppressed)
        } else {
            self.accept_err_suppressed = self.accept_err_suppressed.saturating_add(1);
            None
        }
    }

    /// Rate-limit rejection logs to at most one line per address per
    /// `log_suppress_secs` (default 60 s). Returns `Some(suppressed)` when a
    /// log line should be emitted now, or `None` when suppressed.
    pub fn should_log_reject(&mut self, ip: IpAddr, now: Instant) -> Option<u64> {
        let ip = normalize_ip(ip);
        let interval = Duration::from_secs(self.config.log_suppress_secs);
        if interval.is_zero() {
            return Some(0);
        }
        if let Some(gate) = self.limit_log_at.get_mut(&ip) {
            gate.last_seen = now;
            if now.saturating_duration_since(gate.last_logged) >= interval {
                let suppressed = gate.suppressed;
                gate.last_logged = now;
                gate.suppressed = 0;
                return Some(suppressed);
            }
            gate.suppressed = gate.suppressed.saturating_add(1);
            return None;
        }
        self.maybe_sweep(now);
        if self.limit_log_at.len() >= self.config.max_tracked_ips {
            return None;
        }
        self.limit_log_at.insert(
            ip,
            LogGate {
                last_logged: now,
                last_seen: now,
                suppressed: 0,
            },
        );
        Some(0)
    }

}

/// Returns `true` only when an `accept()` error means the listening socket
/// itself is unusable and cannot accept any future connection.
pub fn is_fatal_accept_error(e: &io::Error) -> bool {
    #[cfg(windows)]
    if let Some(code) = e.raw_os_error() {
        // WSAEBADF (10009), WSAEINVAL (10022), WSAENOTSOCK (10038),
        // WSAEOPNOTSUPP (10045), WSANOTINITIALISED (10093).
        return matches!(code, 10009 | 10022 | 10038 | 10045 | 10093);
    }
    #[cfg(unix)]
    if let Some(code) = e.raw_os_error() {
        // accept can return pending peer protocol errors, including EOPNOTSUPP.
        // EBADF/ENOTSOCK identify the listener; EINVAL means it isn't listening.
        return matches!(code, libc::EBADF | libc::ENOTSOCK | libc::EINVAL);
    }
    matches!(
        e.kind(),
        io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
    )
}

/// Returns `true` when an `accept()` error is specific to one peer connection
/// that aborted before accept finished (so draining more pending connections in
/// the same poll is safe). Resource-exhaustion errors (`EMFILE`, `WSAENOBUFS`,
/// etc.) return `false` so the accept loop yields back to the serve loop.
pub fn is_per_connection_accept_error(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::TimedOut
            | io::ErrorKind::NotConnected
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(last: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, last))
    }

    #[test]
    fn connection_limits_enforce_total_preadmit_per_ip_and_rate() {
        let mut tracker = LimitTracker::new(NetLimits::default());
        let t0 = Instant::now();

        // Total link cap (512).
        assert_eq!(
            tracker.check_accept(ip(1), 512, 0, 0, t0),
            Err(AcceptReject::TotalConnections)
        );
        // Pre-admission total cap (64).
        assert_eq!(
            tracker.check_accept(ip(1), 64, 64, 0, t0),
            Err(AcceptReject::PreAdmitTotal)
        );
        // Six players sharing an address can each open two links at round start and repeat after a restart.
        for attempt in 0..24 {
            assert_eq!(tracker.check_accept(ip(2), 0, 0, attempt % 12, t0), Ok(()));
        }
        assert_eq!(tracker.check_accept(ip(1), 16, 16, 16, t0), Err(AcceptReject::PreAdmitPerIp));
        for _ in 24..32 {
            assert_eq!(tracker.check_accept(ip(2), 0, 0, 0, t0), Ok(()));
        }
        assert_eq!(tracker.check_accept(ip(2), 0, 0, 0, t0 + Duration::from_secs(9)), Err(AcceptReject::ConnectRate));
        // Another address is unaffected.
        assert_eq!(
            tracker.check_accept(ip(3), 0, 0, 0, t0 + Duration::from_secs(9)),
            Ok(())
        );
        // IPv4-mapped IPv6 shares the same bucket as its IPv4 address.
        let mapped: IpAddr = "::ffff:10.0.0.2".parse().unwrap();
        assert_eq!(
            tracker.check_accept(mapped, 0, 0, 0, t0 + Duration::from_secs(9)),
            Err(AcceptReject::ConnectRate)
        );
        // Once 10 s pass, the window slides and connections succeed again.
        assert_eq!(
            tracker.check_accept(ip(2), 0, 0, 0, t0 + Duration::from_secs(10)),
            Ok(())
        );
        assert_eq!(tracker.stats().rejected_total_links, 1);
        assert_eq!(tracker.stats().rejected_preadmit_total, 1);
        assert_eq!(tracker.stats().rejected_preadmit_per_ip, 1);
        assert_eq!(tracker.stats().rejected_connect_rate, 2);
    }

    #[test]
    fn rejection_logs_are_suppressed_to_one_per_address_per_minute() {
        let mut tracker = LimitTracker::new(NetLimits::default());
        let t0 = Instant::now();

        assert_eq!(tracker.should_log_reject(ip(1), t0), Some(0));
        assert_eq!(
            tracker.should_log_reject(ip(1), t0 + Duration::from_secs(1)),
            None
        );
        assert_eq!(
            tracker.should_log_reject(ip(1), t0 + Duration::from_secs(59)),
            None
        );
        // Another address logs independently.
        assert_eq!(
            tracker.should_log_reject(ip(2), t0 + Duration::from_secs(1)),
            Some(0)
        );
        // A real rejected accept runs the periodic sweep before the logging gate.
        let _ = tracker.check_accept(ip(1), 512, 0, 0, t0 + Duration::from_secs(60));
        // After 60 s the first address logs once and reports suppressed count.
        assert_eq!(
            tracker.should_log_reject(ip(1), t0 + Duration::from_secs(60)),
            Some(2)
        );
        assert_eq!(
            tracker.should_log_reject(ip(1), t0 + Duration::from_secs(61)),
            None
        );
    }

    #[test]
    fn connection_test_limit_is_five_per_address_per_minute() {
        let mut tracker = LimitTracker::new(NetLimits::default());
        let t0 = Instant::now();

        for i in 0..5 {
            assert!(
                tracker.admit_connection_test(ip(1), t0 + Duration::from_secs(i)),
                "attempt {i} should pass"
            );
        }
        assert!(!tracker.admit_connection_test(ip(1), t0 + Duration::from_secs(59)));
        // Different IP still passes.
        assert!(tracker.admit_connection_test(ip(2), t0 + Duration::from_secs(59)));
        // After 60 s from the first test, one slot opens up.
        assert!(tracker.admit_connection_test(ip(1), t0 + Duration::from_secs(60)));
        assert!(!tracker.admit_connection_test(ip(1), t0 + Duration::from_secs(60)));
        assert_eq!(tracker.stats().rejected_conn_test_rate, 2);
    }

    #[test]
    fn proof_failures_ban_after_ten_in_a_minute_for_five_minutes() {
        let mut tracker = LimitTracker::new(NetLimits::default());
        let t0 = Instant::now();

        // 9 failures within a minute do not ban yet.
        for i in 0..9 {
            assert!(!tracker.record_proof_failure(ip(9), t0 + Duration::from_secs(i)));
            assert!(!tracker.is_proof_banned(ip(9), t0 + Duration::from_secs(i)));
        }
        // 10th failure triggers a 5-minute ban.
        let banned_at = t0 + Duration::from_secs(30);
        assert!(tracker.record_proof_failure(ip(9), banned_at));
        assert!(tracker.is_proof_banned(ip(9), banned_at));
        assert!(tracker.is_proof_banned(ip(9), banned_at + Duration::from_secs(299)));
        // Mapped IPv6 sees the same ban.
        let mapped: IpAddr = "::ffff:10.0.0.9".parse().unwrap();
        assert!(tracker.is_proof_banned(mapped, banned_at + Duration::from_secs(10)));
        // Another address is not banned.
        assert!(!tracker.is_proof_banned(ip(10), banned_at + Duration::from_secs(10)));
        // At exactly 5 minutes the ban expires and the failure count resets.
        let after = banned_at + Duration::from_secs(300);
        assert!(!tracker.is_proof_banned(ip(9), after));
        assert!(!tracker.record_proof_failure(ip(9), after));
    }

    #[test]
    fn a_long_configured_proof_ban_uses_elapsed_time() {
        let mut tracker = LimitTracker::new(NetLimits {
            max_proof_failures_per_ip: 1, proof_ban_secs: u64::MAX, ..Default::default()
        });
        let now = Instant::now();
        assert!(tracker.record_proof_failure(ip(7), now));
        assert!(tracker.is_proof_banned(ip(7), now + Duration::from_secs(301)));
    }

    #[test]
    fn proof_failures_expire_after_one_minute_without_banning() {
        let mut tracker = LimitTracker::new(NetLimits::default());
        let t0 = Instant::now();

        for _ in 0..9 {
            assert!(!tracker.record_proof_failure(ip(11), t0));
        }
        // After 60 s the old 9 failures age out, so 9 more do not trigger a ban.
        let later = t0 + Duration::from_secs(60);
        for _ in 0..9 {
            assert!(!tracker.record_proof_failure(ip(11), later));
        }
        assert!(!tracker.is_proof_banned(ip(11), later));
    }

    #[test]
    fn full_tables_preserve_active_limits_and_recover_after_expiry() {
        let limits = NetLimits {
            max_tracked_ips: 4,
            ..NetLimits::default()
        };
        let mut tracker = LimitTracker::new(limits);
        let t0 = Instant::now();
        for n in 1..=4 {
            assert!(tracker.check_accept(ip(n), 0, 0, 0, t0).is_ok());
            assert!(tracker.admit_connection_test(ip(n), t0));
            assert_eq!(tracker.should_log_reject(ip(n), t0), Some(0));
            for _ in 0..10 { tracker.record_proof_failure(ip(n), t0); }
        }
        let now = t0;
        for _ in 1..32 { assert!(tracker.check_accept(ip(1), 0, 0, 0, now).is_ok()); }
        for _ in 1..5 { assert!(tracker.admit_connection_test(ip(1), now)); }
        assert_eq!(tracker.check_accept(ip(5), 0, 0, 0, now), Err(AcceptReject::TrackingCapacity));
        assert!(tracker.check_accept(ip(1), 0, 0, 0, now).is_err());
        assert!(!tracker.admit_connection_test(ip(1), now));
        assert!(!tracker.admit_connection_test(ip(5), t0));
        assert!(tracker.should_log_reject(ip(5), t0).is_none());
        assert!(tracker.is_proof_banned(ip(5), t0));
        assert!(tracker.is_proof_banned(ip(1), t0));
        assert!(tracker.should_log_reject(ip(1), t0).is_none());
        let later = t0 + Duration::from_secs(60);
        assert!(tracker.check_accept(ip(5), 0, 0, 0, later).is_ok());
        assert!(tracker.admit_connection_test(ip(5), later));
        assert!(tracker.should_log_reject(ip(5), later).is_some());
        assert!(!tracker.is_proof_banned(ip(5), t0 + Duration::from_secs(300)));
    }

    #[test]
    fn loopback_exemption_uses_the_normalized_peer_and_only_skips_tcp_address_limits() {
        let mut tracker = LimitTracker::default();
        let now = Instant::now();
        for peer in ["127.0.0.1", "127.0.0.2", "::1", "::ffff:127.0.0.2"] {
            let ip = peer.parse().unwrap();
            for _ in 0..100 { assert!(tracker.check_accept(ip, 63, 63, 63, now).is_ok()); }
            assert_eq!(tracker.check_accept(ip, 64, 64, 64, now), Err(AcceptReject::PreAdmitTotal));
            assert_eq!(tracker.check_accept(ip, 512, 0, 0, now), Err(AcceptReject::TotalConnections));
        }
        let args = vec![String::from("--limit-loopback")];
        let mut tracker = LimitTracker::new(NetLimits::from_args(&args).unwrap());
        assert_eq!(tracker.check_accept("::1".parse().unwrap(), 16, 16, 16, now), Err(AcceptReject::PreAdmitPerIp));
    }

    #[test]
    fn topic_trust_defaults_depend_on_listen_address() {
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        let lo6: IpAddr = "::1".parse().unwrap();
        let pub4: IpAddr = "0.0.0.0".parse().unwrap();
        let lan: IpAddr = "192.168.1.10".parse().unwrap();

        let t_lo = effective_topic_trust(lo, None);
        assert!(t_lo.contains(&lo));
        assert_eq!(t_lo.len(), 1);

        let t_lo6 = effective_topic_trust(lo6, None);
        assert!(t_lo6.contains(&lo) && t_lo6.contains(&lo6));

        assert!(effective_topic_trust(pub4, None).is_empty());
        assert!(effective_topic_trust(lan, None).is_empty());

        let explicit = effective_topic_trust(pub4, Some(&[lo, lan]));
        assert!(explicit.contains(&lo) && explicit.contains(&lan));
        assert!(effective_topic_trust(lo, Some(&[])).is_empty());
    }

    #[test]
    fn cli_options_parse_and_validate() {
        let args: Vec<String> = [
            "byond-dmb",
            "world.dmb",
            "--listen",
            "0.0.0.0:1337",
            "--limit-max-connections",
            "100",
            "--limit-max-preadmit",
            "20",
            "--limit-max-preadmit-per-ip",
            "2",
            "--limit-connects-per-ip",
            "8",
            "--limit-connect-window-secs",
            "15",
            "--limit-log-suppress-secs",
            "0",
            "--limit-preadmit-frame-bytes",
            "2048",
            "--limit-conn-tests-per-ip",
            "3",
            "--limit-conn-test-window-secs",
            "30",
            "--limit-topic-query-bytes",
            "1024",
            "--limit-topic-keys",
            "32",
            "--limit-topic-burst",
            "50",
            "--limit-topic-burst-secs",
            "4",
            "--limit-topic-window",
            "120",
            "--limit-topic-window-secs",
            "12",
            "--limit-topic-ban-secs",
            "600",
            "--limit-proof-failures",
            "5",
            "--limit-proof-window-secs",
            "45",
            "--limit-proof-ban-secs",
            "180",
            "--limit-max-tracked-ips",
            "512",
            "--topic-trust",
            "127.0.0.1,10.0.0.5",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        let limits = NetLimits::from_args(&args).unwrap();
        assert_eq!(limits.max_connections, 100);
        assert_eq!(limits.max_preadmit_total, 20);
        assert_eq!(limits.max_preadmit_per_ip, 2);
        assert_eq!(limits.max_connects_per_ip, 8);
        assert_eq!(limits.connect_window_secs, 15);
        assert_eq!(limits.log_suppress_secs, 0);
        assert_eq!(limits.max_preadmit_frame_bytes, 2048);
        assert_eq!(limits.max_conn_tests_per_ip, 3);
        assert_eq!(limits.conn_test_window_secs, 30);
        assert_eq!(limits.max_topic_query_bytes, 1024);
        assert_eq!(limits.max_topic_keys, 32);
        assert_eq!(limits.topic_burst_limit, 50);
        assert_eq!(limits.topic_burst_secs, 4);
        assert_eq!(limits.topic_window_limit, 120);
        assert_eq!(limits.topic_window_secs, 12);
        assert_eq!(limits.topic_ban_secs, 600);
        assert_eq!(limits.max_proof_failures_per_ip, 5);
        assert_eq!(limits.proof_failure_window_secs, 45);
        assert_eq!(limits.proof_ban_secs, 180);
        assert_eq!(limits.max_tracked_ips, 512);
        assert_eq!(
            limits.topic_trust,
            Some(vec![
                "127.0.0.1".parse().unwrap(),
                "10.0.0.5".parse().unwrap()
            ])
        );

        let none_trust: Vec<String> = ["--topic-trust", "127.0.0.1", "--topic-trust", "none"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(NetLimits::from_args(&none_trust).unwrap().topic_trust, Some(vec![]));

        let bad_zero: Vec<String> = ["--limit-max-connections", "0"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(NetLimits::from_args(&bad_zero).is_err());

        let bad_ip: Vec<String> = ["--topic-trust", "not-an-ip"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(NetLimits::from_args(&bad_ip).is_err());
    }

    #[test]
    fn accept_error_classification_separates_transient_from_fatal() {
        let reset = io::Error::new(io::ErrorKind::ConnectionReset, "reset");
        assert!(!is_fatal_accept_error(&reset));
        assert!(is_per_connection_accept_error(&reset));

        let aborted = io::Error::new(io::ErrorKind::ConnectionAborted, "aborted");
        assert!(!is_fatal_accept_error(&aborted));
        assert!(is_per_connection_accept_error(&aborted));

        let resource = io::Error::new(io::ErrorKind::Other, "too many open files");
        assert!(!is_fatal_accept_error(&resource));
        assert!(!is_per_connection_accept_error(&resource));

        let invalid = io::Error::new(io::ErrorKind::InvalidInput, "not listening");
        assert!(is_fatal_accept_error(&invalid));

        #[cfg(unix)]
        {
            assert!(is_fatal_accept_error(&io::Error::from_raw_os_error(libc::ENOTSOCK)));
            assert!(!is_fatal_accept_error(&io::Error::from_raw_os_error(libc::EOPNOTSUPP)));
        }

        #[cfg(windows)]
        {
            assert!(!is_fatal_accept_error(&io::Error::from_raw_os_error(10024))); // WSAEMFILE
            assert!(!is_fatal_accept_error(&io::Error::from_raw_os_error(10055))); // WSAENOBUFS
            assert!(is_fatal_accept_error(&io::Error::from_raw_os_error(10038))); // WSAENOTSOCK
            assert!(is_fatal_accept_error(&io::Error::from_raw_os_error(10022))); // WSAEINVAL
        }
    }
}
