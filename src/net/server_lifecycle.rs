//! Link lifecycle the VM decides: the login gate (`world/IsBanned`, duplicate
//! keys, `client/New` refusing), world Topic links (c2s `0x0083`), and
//! closing every link when the world shuts down.
//!
//! DreamDaemon's order on a login: the 0x001a credential arrives,
//! `world/IsBanned(key, address, computer_id, type)` runs (and is waited for
//! when it sleeps), a duplicate key is resolved, and only then does the link
//! get its config, skin and resource frames. With the gate on
//! (`set_login_gate`), `on_login` queues the login and holds those frames
//! until the VM calls `admit_login`. docs/audit/lifecycle.md lists the
//! byond-re sources.

use super::super::limits::{normalize_ip, NetLimits};
use super::*;
use std::collections::VecDeque;
use std::net::IpAddr;

/// s2c `0x00b6`: text DreamSeeker prints for the host ("Banned by host: ...").
pub const S2C_HOST_TEXT: u16 = 0x00b6;
/// c2s/s2c `0x0083`: a world Topic query on a link that never handshook, and
/// its reply.
pub const WORLD_TOPIC: u16 = 0x0083;

/// `0x0000` quit reasons the lifecycle sends (the reason word DreamSeeker
/// reads to explain why the link ended).
pub mod quit {
    /// No mob carries the client's key once `client/New` has returned.
    pub const NO_MOB: u16 = 0;
    /// Another link logged in with the same key.
    pub const DUPLICATE_KEY: u16 = 3;
    /// Banned by the host (`world/IsBanned` or a host ban).
    pub const BANNED: u16 = 10;
}

/// A world Topic query from another server, TGS or a status tool.
#[derive(Clone, Debug)]
pub struct WorldTopic {
    pub connection: u64,
    /// The query with one leading `?` or `#` dropped (`T`).
    pub query: String,
    /// `Addr`: the peer's IP, then `:port` when the message named a port.
    pub addr: String,
    /// `Keys`: a list only when the sender set flag 2 and named at least one
    /// key; null otherwise.
    pub keys: Option<Vec<String>>,
}

/// What `world/Topic` returned, as the reply frame carries it.
#[derive(Clone, Debug, PartialEq)]
pub enum TopicReply {
    Num(f32),
    Text(String),
}

/// The outcome of a duplicate-key check for a new login.
#[derive(Debug, Default, PartialEq)]
pub struct DuplicateKey {
    /// The new link survived (it may have ended older ones).
    pub keep_new: bool,
    /// VM clients of the older links that were ended. Their `client/Del`
    /// must run before the new client's `client/New`.
    pub ended_clients: Vec<u32>,
}

/// Per-IP limiter for world Topic (`0x0083`) messages. Each accepted message
/// from a non-trusted IP is recorded under that IP with its monotonic time in
/// whole seconds; records older than `window_secs` (10 s) expire, bans expire
/// after `ban_secs` (300 s), and the per-address map enforces `max_entries`
/// so address rotation cannot grow memory without bound.
///
/// Defaults mirror DreamDaemon's thresholds: warning at 20 within 5 s, ban at
/// 100 within the last 5 s or 200 within 10 s.
pub struct TopicFlood {
    warn_limit: usize,
    burst_limit: usize,
    burst_secs: u64,
    window_limit: usize,
    window_secs: u64,
    ban_secs: u64,
    max_entries: usize,
    history: HashMap<IpAddr, TopicHistory>,
    next_sweep: u64,
}

enum TopicHistory {
    Hits { times: VecDeque<u64>, last_warning: Option<u64> },
    BannedUntil(u64),
}

impl Default for TopicFlood {
    fn default() -> Self {
        Self::from_limits(&NetLimits::default())
    }
}

impl TopicFlood {
    pub fn from_limits(limits: &NetLimits) -> Self {
        Self {
            warn_limit: limits.topic_warn_limit,
            burst_limit: limits.topic_burst_limit,
            burst_secs: limits.topic_burst_secs,
            window_limit: limits.topic_window_limit,
            window_secs: limits.topic_window_secs,
            ban_secs: limits.topic_ban_secs,
            max_entries: limits.max_tracked_ips.max(1),
            history: HashMap::new(),
            next_sweep: 0,
        }
    }

    /// Count each window independently. The burst interval excludes its oldest
    /// boundary second, while DD's longer history includes it.
    pub fn admit(&mut self, ip: IpAddr, now: u64) -> bool {
        let ip = normalize_ip(ip);
        let retention = self.window_secs.max(self.burst_secs);
        if now >= self.next_sweep {
            self.history.retain(|_, state| match state {
                TopicHistory::Hits { times, .. } => times.back().is_some_and(|&t| now.saturating_sub(t) <= retention),
                TopicHistory::BannedUntil(until) => now < *until,
            });
            self.next_sweep = now.saturating_add(1);
        }
        if !self.history.contains_key(&ip) && self.history.len() >= self.max_entries {
            return false;
        }
        let empty = || TopicHistory::Hits { times: VecDeque::new(), last_warning: None };
        let state = self.history.entry(ip).or_insert_with(empty);
        if let TopicHistory::BannedUntil(until) = state {
            if now < *until { return false; }
            *state = empty();
        }
        let TopicHistory::Hits { times: q, last_warning } = state else { unreachable!() };
        while q.front().is_some_and(|&t| now.saturating_sub(t) > retention) {
            q.pop_front();
        }
        let burst = 1 + q.len() - q.partition_point(|&t| now.saturating_sub(t) >= self.burst_secs);
        let rolling = 1 + q.len() - q.partition_point(|&t| now.saturating_sub(t) > self.window_secs);
        if burst >= self.burst_limit || rolling >= self.window_limit {
            *state = TopicHistory::BannedUntil(now.saturating_add(self.ban_secs));
            return false;
        }
        if burst == self.warn_limit && last_warning.is_none_or(|t| now.saturating_sub(t) >= 60) {
            *last_warning = Some(now);
            eprintln!("Possible denial of service attempt from {ip}");
        }
        q.push_back(now);
        true
    }

    pub fn is_banned(&self, ip: IpAddr, now: u64) -> bool {
        matches!(self.history.get(&normalize_ip(ip)), Some(TopicHistory::BannedUntil(until)) if now < *until)
    }
}

/// Lifecycle state the server keeps beside its links.
#[derive(Default)]
pub struct LinkGate {
    /// Hold the post-login frames until the VM admits the login.
    pub(super) gate: bool,
    /// Connections whose login waits for `admit_login`/`refuse_login`.
    pub(super) held: HashSet<u64>,
    pub(super) world_topics: Vec<WorldTopic>,
    /// Connections currently waiting for a single `world/Topic` reply.
    pub(super) topic_pending: HashSet<u64>,
    pub(super) flood: TopicFlood,
    /// Addresses exempt from the world Topic flood limiter (`--topic-trust`).
    pub(super) topic_trust: HashSet<IpAddr>,
    /// The engine's tick counter, as the VM reports it (`set_tick`).
    pub(super) tick: u64,
    /// Per connection: the tick it connected, then the tick of its latest
    /// in-game input. On a duplicate key the link with the older value ends.
    pub(super) last_input: HashMap<u64, u64>,
    active_inputs: HashSet<u32>,
}

impl LinkGate {
    pub(super) fn new(flood: TopicFlood, topic_trust: HashSet<IpAddr>) -> Self {
        Self {
            flood,
            topic_trust,
            ..Self::default()
        }
    }

    pub(super) fn admitted(&self, client: &Client) -> bool {
        client.phase == Phase::Active && !self.held.contains(&client.conn_id)
    }
}

/// c2s ids that count as the player's input for duplicate-key resolution
/// (moves, verbs, clicks, topics, uploads).
fn stamps_input(typ: u16) -> bool {
    matches!(typ, 0x0002 | 0x003a | 0x007c | 0x0081 | 0x0082 | 0x00d1)
}

/// Body of a `0x0083` reply: `[0x2a][f32 LE]` for a number, `[0x06][cstring]`
/// for text (the format status tools and OpenDream use).
pub fn world_topic_reply_body(reply: &TopicReply) -> Vec<u8> {
    match reply {
        TopicReply::Num(n) => {
            let mut out = vec![0x2a];
            out.extend_from_slice(&n.to_le_bytes());
            out
        }
        TopicReply::Text(text) => {
            let mut out = vec![0x06];
            out.extend(text.bytes().filter(|&b| b != 0));
            out.push(0);
            out
        }
    }
}

/// Parse a `0x0083` body with a query length cap (`max_query_bytes`, checked
/// after stripping an optional leading `?`/`#` before allocating).
/// Layout: `[u8 flags]`, flag 1 adds two u32s, `[u32 port]`, `[cstring query]`,
/// flag 2 adds `[u16 n]` key strings. Bytes after that (an encrypted key) are
/// not read. `Keys` is None unless flag 2 named at least one key.
pub fn parse_world_topic_checked(
    body: &[u8],
    max_query_bytes: usize,
    max_keys: usize,
) -> Result<(u32, String, Option<Vec<String>>), &'static str> {
    let mut pos = 0usize;
    let flags = *body.first().ok_or("malformed world topic")?;
    pos += 1;
    if flags & 1 != 0 {
        pos += 8;
    }
    let port = body
        .get(pos..pos + 4)
        .and_then(le32)
        .ok_or("malformed world topic")?;
    pos += 4;
    let rest = body.get(pos..).ok_or("malformed world topic")?;
    let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
    let raw_query = &rest[..end];
    let effective = raw_query
        .strip_prefix(b"?")
        .or_else(|| raw_query.strip_prefix(b"#"))
        .unwrap_or(raw_query);
    if effective.len() > max_query_bytes {
        return Err("world topic query exceeds limit");
    }
    let query: String = raw_query.iter().map(|&b| b as char).collect();
    pos += (end + 1).min(rest.len());

    let cstr = |pos: &mut usize| -> Option<String> {
        let rest = body.get(*pos..)?;
        let end = rest.iter().position(|&b| b == 0)?;
        let text: String = rest[..end].iter().map(|&b| b as char).collect();
        *pos += end + 1;
        Some(text)
    };
    let mut keys = None;
    if flags & 2 != 0 {
        let count = body.get(pos..pos + 2).ok_or("missing world topic key count")?;
        let n = u16::from_le_bytes([count[0], count[1]]);
        if usize::from(n) > max_keys {
            return Err("too many world topic keys");
        }
        pos += 2;
        if n != 0 {
            let mut list = Vec::new();
            for _ in 0..n {
                if pos >= body.len() {
                    return Err("missing world topic key");
                }
                list.push(cstr(&mut pos).ok_or("malformed world topic")?);
            }
            keys = Some(list);
        }
    }
    Ok((port, query, keys))
}

/// Parse a `0x0083` body with the default query length cap (2 KiB).
#[allow(dead_code)]
pub fn parse_world_topic(body: &[u8]) -> Option<(u32, String, Option<Vec<String>>)> {
    use super::super::limits::{DEFAULT_MAX_TOPIC_KEYS, DEFAULT_MAX_TOPIC_QUERY_BYTES};
    parse_world_topic_checked(body, DEFAULT_MAX_TOPIC_QUERY_BYTES, DEFAULT_MAX_TOPIC_KEYS).ok()
}

/// Only addresses configured in `trusted` (`--topic-trust`, defaulting to
/// `127.0.0.1` only when listening on loopback) skip the Topic flood limiter.
fn topic_exempt(peer: IpAddr, trusted: &HashSet<IpAddr>) -> bool {
    trusted.contains(&normalize_ip(peer))
}

impl Server {
    pub(crate) fn open_door(&self) {
        if let Some(store) = &self.door_passes {
            if let Ok(mut passes) = store.lock() {
                passes.ready = true;
            }
        }
    }

    /// Hold each login's config/skin/resource frames until the VM has run
    /// `world/IsBanned` and admitted it. The no-VM server leaves this off.
    pub fn set_login_gate(&mut self, on: bool) {
        self.lifecycle.gate = on;
    }

    /// The engine's tick counter, for duplicate-key resolution.
    pub fn set_tick(&mut self, tick: u64) {
        self.lifecycle.tick = tick;
    }

    pub(super) fn note_connect(&mut self, conn: u64) {
        self.lifecycle.last_input.insert(conn, self.lifecycle.tick);
    }

    pub fn drain_active_inputs(&mut self) -> impl Iterator<Item = u32> + '_ {
        self.lifecycle.active_inputs.drain()
    }

    pub(super) fn note_input(&mut self, idx: usize, typ: u16) {
        if stamps_input(typ) {
            let conn = self.clients[idx].conn_id;
            if let Some(id) = self.clients[idx].vm_client {
                self.lifecycle.active_inputs.insert(id);
            }
            self.lifecycle.last_input.insert(conn, self.lifecycle.tick);
        }
    }

    /// `on_login` with the gate on: hold the init burst for the VM.
    pub(super) fn hold_login(&mut self, idx: usize) -> bool {
        if !self.lifecycle.gate {
            return false;
        }
        let c = &self.clients[idx];
        self.lifecycle.held.insert(c.conn_id);
        true
    }

    /// Refuse a login from an IP currently banned by the world Topic flood
    /// limiter. Sends `0x00b6` + `0x0000` reason 10 (host ban, matching
    /// DreamDaemon) and returns `Err` so `handle_frame` ends the link before
    /// `on_login` or `world/IsBanned` runs.
    pub(super) fn refuse_if_topic_banned(&mut self, idx: usize) -> Result<(), String> {
        let peer = self.clients[idx].addr.ip();
        let now_secs = self.monotonic_secs();
        if !self.lifecycle.flood.is_banned(peer, now_secs) {
            return Ok(());
        }
        self.limits.record_topic_ban_login_refusal();
        let addr = self.clients[idx].addr;
        self.log_reject(addr, "login refused (topic flood ban)");
        let c = &mut self.clients[idx];
        let mut msg = b"Banned by host: Flood limit exceeded\n".to_vec();
        msg.push(0);
        c.send(S2C_HOST_TEXT, &msg);
        c.send(S2C_QUIT, &quit::BANNED.to_le_bytes());
        Err(format!("login from {peer} refused (topic limiter ban)"))
    }

    fn index_of(&self, conn: u64) -> Option<usize> {
        self.clients.iter().position(|c| c.conn_id == conn)
    }

    /// A disconnected or unverified strict login must never run world/IsBanned.
    pub fn login_ready_for_vm(&self, conn: u64) -> bool {
        !self.config.strict_login() || self.index_of(conn)
            .is_some_and(|idx| self.clients[idx].phase == Phase::AwaitingAdmission)
    }

    /// Keep a door connection in the pending budget while client/New runs.
    pub fn begin_client_new(&mut self, conn: u64) -> bool {
        if !self.config.waits_for_client_new() {
            return self.admit_login(conn);
        }
        let Some(idx) = self.index_of(conn) else { return false };
        if self.clients[idx].phase != Phase::AwaitingAdmission { return false }
        self.clients[idx].phase = Phase::StartingClient;
        true
    }

    /// A sleeping constructor may attach or change its mob after the blank
    /// viewport was delivered. Stage its current state before releasing the
    /// pending world request, just as the next active map tick would.
    pub fn finish_vm_client_new(&mut self, vm: &Vm<'_>, conn: u64, client: u32) {
        if self.index_of(conn).is_some_and(|i| self.clients[i].phase == Phase::StartingClient
            && self.clients[i].vm_client == Some(client)) {
            let config = Arc::clone(&self.config);
            self.declare_vm_resources(vm);
            self.refresh_client_hud(vm, &config.resources, conn, client);
            if let Some(target) = crate::client_view_target(vm, client) {
                self.bind_vm_mob(vm, conn, target);
            }
            crate::sync_player_identity(vm, self, &config.resources, conn, client);
        }
        self.finish_client_new(conn);
    }

    pub fn finish_client_new(&mut self, conn: u64) {
        if self.config.waits_for_client_new()
            && self.index_of(conn).is_some_and(|idx| self.clients[idx].phase == Phase::StartingClient)
            && self.admit_login(conn)
        {
            self.send_initial_timing(conn);
        }
    }

    /// The login passed the ban and duplicate-key checks: send the config,
    /// skin and resource frames. False when the link is gone.
    pub fn admit_login(&mut self, conn: u64) -> bool {
        let Some(idx) = self.index_of(conn) else { return false };
        if self.config.strict_login() || self.config.waits_for_client_new() {
            if !matches!(self.clients[idx].phase, Phase::AwaitingAdmission | Phase::StartingClient) { return false }
            self.clients[idx].phase = Phase::Active;
            self.clients[idx].door_check_deadline = None;
        }
        if self.lifecycle.held.remove(&conn) {
            if self.clients[idx].res_listed {
                // The constructor used the skin already. Retain the client's
                // manifest ordinals and finish the original world request once.
                self.clients[idx].reader.set_max_payload(self.limits.config().max_admitted_frame_bytes);
                if self.clients[idx].pending_world { self.send_world_burst(idx); }
            } else {
                self.send_init_burst(idx);
            }
        }
        true
    }

    /// End one link after a refusal: queue `frames`, flush, close the socket.
    /// A link that already has a VM `/client` is reported through
    /// `take_closed_clients` so its `/client/Del` runs, unless `report` is
    /// false (the caller ends the VM client itself). Returns the link's VM
    /// client, or None when the link was already gone.
    fn end_link(&mut self, conn: u64, frames: &[(u16, Vec<u8>)], report: bool) -> Option<Option<u32>> {
        let idx = self.index_of(conn)?;
        let mut c = self.clients.remove(idx);
        for (typ, body) in frames {
            if c.key.is_some() {
                c.send(*typ, body);
            } else {
                c.send_raw_frame(*typ, body.clone());
            }
        }
        let client = c.vm_client;
        self.finish_link(c, LinkEnd::Refusal, report);
        Some(client)
    }

    /// Refuse a login with a plain host-text message (no "Banned by host:" prefix)
    /// and quit reason 10, ending the link cleanly.
    pub fn refuse_with_text(&mut self, conn: u64, message: &str) -> bool {
        let mut frames = Vec::new();
        if !message.is_empty() {
            let mut body = format!("{message}\n").into_bytes();
            body.push(0);
            frames.push((S2C_HOST_TEXT, body));
        }
        frames.push((S2C_QUIT, quit::BANNED.to_le_bytes().to_vec()));
        self.end_link(conn, &frames, false).is_some()
    }

    /// `world/IsBanned` said no: `0x00b6` "Banned by host: <message>\n" when
    /// the result carried a message, then `0x0000` reason 10.
    pub fn refuse_banned(&mut self, conn: u64, message: Option<&str>) -> bool {
        let mut frames = Vec::new();
        if let Some(message) = message.filter(|m| !m.is_empty()) {
            let mut body = format!("Banned by host: {message}\n").into_bytes();
            body.push(0);
            frames.push((S2C_HOST_TEXT, body));
        }
        frames.push((S2C_QUIT, quit::BANNED.to_le_bytes().to_vec()));
        self.end_link(conn, &frames, false).is_some()
    }

    /// Applies a negative verdict from the server side. Client input cannot
    /// select the clock-skew reason. Late results for closed links are ignored.
    pub fn refuse_certification(&mut self, conn: u64, reason: QuitReason) -> bool {
        if !matches!(reason, QuitReason::ClockSkew | QuitReason::CertificateFailed)
            || !self.index_of(conn).is_some_and(|idx| matches!(self.clients[idx].phase, Phase::AwaitingCertificate { .. }))
        {
            return false;
        }
        self.end_with_reason(conn, reason as u16, false)
    }

    /// End a link with a bare `0x0000 [reason]`. `report` passes its VM client
    /// to `take_closed_clients`.
    pub fn end_with_reason(&mut self, conn: u64, reason: u16, report: bool) -> bool {
        self.end_link(conn, &[(S2C_QUIT, reason.to_le_bytes().to_vec())], report).is_some()
    }

    /// Resolve a new login whose ckey another logged-in link already has.
    /// Each such link is compared with the new one: rustyond's keys are all
    /// guests, whose login priority is equal, so the link whose latest input
    /// tick is not later ends (a tie ends the newcomer). The ended link gets
    /// `0x0000` reason 3. An ended older link's VM client is returned for the
    /// caller to delete before it runs the new `client/New`.
    ///
    /// Behind the stock door every login carries a fresh stock sign-in, so the
    /// newcomer always replaces the older link. With `--require-hub-cert` the
    /// newcomer is an unverified guest and the incumbent always stays.
    pub fn resolve_duplicate_key(&mut self, conn: u64) -> DuplicateKey {
        let mut outcome = DuplicateKey::default();
        let Some(idx) = self.index_of(conn) else { return outcome };
        if self.config.strict_login() && self.clients[idx].phase != Phase::AwaitingAdmission {
            return outcome;
        }
        let addr = self.clients[idx].addr;
        let ckey = crate::runtime::ckey(&self.clients[idx].display_key);
        if ckey.is_empty() {
            outcome.keep_new = true;
            return outcome;
        }
        let others: Vec<u64> = self.clients.iter()
            .filter(|c| c.conn_id != conn && matches!(c.phase, Phase::Active | Phase::StartingClient)
                && crate::runtime::ckey(&c.display_key) == ckey)
            .map(|c| c.conn_id)
            .collect();
        for other in others {
            if self.config.require_hub_cert {
                // A checked guest is still uncertified. Never evict its incumbent.
                self.end_with_reason(conn, quit::DUPLICATE_KEY, true);
                return outcome;
            }
            if self.config.door.is_some() {
                // Both links hold a pass from the stock door, and this one is the more
                // recent stock sign-in for the key. As on DreamDaemon it replaces the older
                // link. Keeping the incumbent would lock a player out behind their own dead
                // connection, and would protect whoever had won a race for an earlier pass.
                let ended = self.end_link(other, &[(S2C_QUIT, quit::DUPLICATE_KEY.to_le_bytes().to_vec())], false);
                if let Some(Some(client)) = ended {
                    outcome.ended_clients.push(client);
                }
                continue;
            }
            let mine = self.lifecycle.last_input.get(&conn).copied().unwrap_or(0);
            let theirs = self.lifecycle.last_input.get(&other).copied().unwrap_or(0);
            if mine <= theirs {
                self.log_peer_event(addr, "duplicate_key", || format!("[net] duplicate key {ckey:?}: dropping the new connection={conn}"));
                self.end_with_reason(conn, quit::DUPLICATE_KEY, true);
                return outcome;
            }
            self.log_peer_event(addr, "duplicate_key", || format!("[net] duplicate key {ckey:?}: dropping connection={other}"));
            let ended = self.end_link(other, &[(S2C_QUIT, quit::DUPLICATE_KEY.to_le_bytes().to_vec())], false);
            if let Some(Some(client)) = ended {
                outcome.ended_clients.push(client);
            }
        }
        outcome.keep_new = true;
        outcome
    }

    /// c2s `0x0083` on a link that has not handshaken: queue at most one query
    /// for `world/Topic`. A message the flood limiter or query cap drops closes
    /// the link immediately.
    pub(super) fn on_world_topic(&mut self, idx: usize, body: &[u8]) -> Result<(), String> {
        let (conn_id, addr) = {
            let c = &self.clients[idx];
            (c.conn_id, c.addr)
        };
        if self.lifecycle.topic_pending.contains(&conn_id) {
            return Err("world topic link already has a pending query".into());
        }
        let peer = addr.ip();
        let now_secs = self.monotonic_secs();
        if self.lifecycle.flood.is_banned(peer, now_secs)
            || (!topic_exempt(peer, &self.lifecycle.topic_trust)
                && !self.lifecycle.flood.admit(peer, now_secs))
        {
            self.log_reject(addr, "world topic refused by flood limiter");
            return Err("world topic refused".into());
        }
        let limits = self.limits.config();
        let (port, query, keys) =
            parse_world_topic_checked(body, limits.max_topic_query_bytes, limits.max_topic_keys)
                .map_err(|reason| {
                    self.log_reject(addr, reason);
                    reason.to_owned()
                })?;
        // `Keys` is whatever names the sender wrote, on a link that never logs in. Nothing
        // here can check them, so a world that gates its logins is not handed them.
        let keys = if self.config.strict_login() { None } else { keys };
        let c = &self.clients[idx];
        let ip = peer.to_string();
        let peer_addr = if port == 0 { ip } else { format!("{ip}:{port}") };
        let query = query
            .strip_prefix(['?', '#'])
            .map(str::to_owned)
            .unwrap_or(query);
        if wire_log_enabled() {
            c.log(super::super::format_wire_topic_log(
                "world topic",
                &query,
                Some(&format!("from {peer_addr}")),
                super::super::wire_log_secrets(),
            ));
        }
        self.lifecycle.topic_pending.insert(conn_id);
        self.lifecycle.world_topics.push(WorldTopic {
            connection: conn_id,
            query,
            addr: peer_addr,
            keys,
        });
        Ok(())
    }

    /// World Topic queries since the previous call.
    pub fn take_world_topics(&mut self) -> Vec<WorldTopic> {
        std::mem::take(&mut self.lifecycle.world_topics)
    }

    /// Send `world/Topic`'s result back on its link and close the link.
    pub fn reply_world_topic(&mut self, conn: u64, reply: &TopicReply) -> bool {
        let Some(idx) = self.index_of(conn) else { return false };
        if !self.lifecycle.topic_pending.contains(&conn) || matches!(self.clients[idx].topic_io, TopicIo::Writing(_)) {
            return false;
        }
        let now = self.now_instant();
        let c = &mut self.clients[idx];
        c.send_raw_frame(WORLD_TOPIC, world_topic_reply_body(reply));
        let end = match c.flush_socket(&mut self.conn_log) {
            Ok(()) if !c.out.is_empty() => {
                c.topic_io = TopicIo::Writing(now);
                return true;
            }
            Ok(()) => LinkEnd::Transport,
            Err(reason) => reason,
        };
        let c = self.clients.remove(idx);
        self.finish_link(c, end, false);
        true
    }

    pub fn pending_topic_limit(&self) -> usize {
        self.limits.config().max_preadmit_total
    }

    /// Close a world Topic link that finished with no wire reply (e.g. `null`,
    /// runtime error, or no `/world/Topic` proc).
    pub fn close_world_topic(&mut self, conn: u64) -> bool {
        self.lifecycle.topic_pending.contains(&conn) && self.end_link(conn, &[], false).is_some()
    }

    /// The world is shutting down: flush and close every link.
    pub fn close_all(&mut self) {
        for c in std::mem::take(&mut self.clients) {
            self.finish_link(c, LinkEnd::Shutdown, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn world_topic_body_parses_like_status_tools_send_it() {
        // `00 83 <len> 00 00000000 "?status" 00`: flags 0, port 0.
        let mut body = vec![0u8, 0, 0, 0, 0];
        body.extend_from_slice(b"?status\0");
        let (port, query, keys) = parse_world_topic(&body).unwrap();
        assert_eq!((port, query.as_str(), keys), (0, "?status", None));

        // Flag 1 skips two words; flag 2 adds a key list.
        let mut body = vec![3u8];
        body.extend_from_slice(&[1, 0, 0, 0, 2, 0, 0, 0]);
        body.extend_from_slice(&4321u32.to_le_bytes());
        body.extend_from_slice(b"ping\0");
        body.extend_from_slice(&2u16.to_le_bytes());
        body.extend_from_slice(b"a\0bb\0");
        let (port, query, keys) = parse_world_topic(&body).unwrap();
        assert_eq!(port, 4321);
        assert_eq!(query, "ping");
        assert_eq!(keys, Some(vec!["a".to_owned(), "bb".to_owned()]));
        assert!(parse_world_topic(&[0, 1]).is_none());

        // Flag 2 with no keys leaves Keys null.
        let mut body = vec![2u8, 0, 0, 0, 0];
        body.extend_from_slice(b"x\0");
        body.extend_from_slice(&0u16.to_le_bytes());
        assert_eq!(parse_world_topic(&body).unwrap().2, None);
    }

    #[test]
    fn optional_topic_keys_are_bounded_before_vm_dispatch() {
        let mut body = vec![2, 0, 0, 0, 0, b'x', 0, 64, 0];
        body.extend_from_slice(&[0; 64]);
        assert_eq!(parse_world_topic(&body).unwrap().2.unwrap().len(), 64);
        body.pop();
        assert!(parse_world_topic(&body).is_none());
        body[7] = 65;
        assert!(parse_world_topic(&body).is_none());
    }

    #[test]
    fn world_topic_reply_encodes_number_and_text() {
        assert_eq!(world_topic_reply_body(&TopicReply::Num(1.5)), [0x2a, 0, 0, 0xc0, 0x3f]);
        assert_eq!(world_topic_reply_body(&TopicReply::Text("ok".into())), b"\x06ok\0");
    }

    #[test]
    fn topic_flood_warns_at_twenty_and_bans_at_a_hundred_in_five_seconds_with_expiry() {
        let ip: IpAddr = "10.0.0.5".parse().unwrap();
        let other: IpAddr = "10.0.0.6".parse().unwrap();
        let mut flood = TopicFlood::default();
        for _ in 0..99 {
            assert!(flood.admit(ip, 1000));
        }
        // Another IP is counted on its own.
        assert!(flood.admit(other, 1000));
        // The hundredth within 5 s bans the IP for 300 s; messages during the ban are dropped.
        assert!(!flood.admit(ip, 1004));
        assert!(flood.is_banned(ip, 1004));
        assert!(flood.is_banned(ip, 1303));
        assert!(!flood.admit(ip, 1303));
        assert!(!flood.is_banned(other, 1004));
        // Once the 300 s ban expires, the address is admitted again.
        assert!(!flood.is_banned(ip, 1304));
        assert!(flood.admit(ip, 1304));
    }

    #[test]
    fn topic_flood_window_is_ten_seconds() {
        let ip: IpAddr = "10.0.0.7".parse().unwrap();
        let mut flood = TopicFlood::default();
        // 150 messages spread so no 5 s burst reaches 100: allowed.
        for i in 0..150u64 {
            assert!(flood.admit(ip, 1000 + i / 10), "message {i}");
        }
        // Records older than 10 s are forgotten.
        let mut flood = TopicFlood::default();
        for _ in 0..90 {
            assert!(flood.admit(ip, 1000));
        }
        for _ in 0..90 {
            assert!(flood.admit(ip, 1011));
        }
        // 200 inside 10 s bans even without a 5 s burst.
        let mut flood = TopicFlood::default();
        for _ in 0..99 {
            assert!(flood.admit(ip, 1000));
        }
        for _ in 0..99 {
            assert!(flood.admit(ip, 1005));
        }
        assert!(flood.admit(ip, 1010));
        assert!(!flood.admit(ip, 1010));
    }

    #[test]
    fn topic_flood_map_expires_old_ips_and_enforces_size_cap() {
        let limits = NetLimits {
            topic_burst_limit: 2,
            topic_window_limit: 4,
            topic_ban_secs: 60,
            max_tracked_ips: 4,
            ..NetLimits::default()
        };
        let mut flood = TopicFlood::from_limits(&limits);
        let addr = |n| IpAddr::V4(std::net::Ipv4Addr::new(10, 1, 0, n));
        for n in 1..=4 { assert!(flood.admit(addr(n), 100)); }
        assert!(!flood.admit(addr(5), 100));
        assert!(!flood.is_banned(addr(5), 100));
        for n in 1..=4 {
            assert!(!flood.admit(addr(n), 101));
            assert!(flood.is_banned(addr(n), 101));
        }
        assert!(!flood.admit(addr(5), 160));
        assert!(flood.is_banned(addr(1), 160));
        assert!(flood.admit(addr(5), 161));
        assert!(!flood.is_banned(addr(1), 161));
    }

    #[test]
    fn recent_topic_burst_is_counted_even_with_older_history() {
        let ip = "192.0.2.7".parse().unwrap();
        let mut flood = TopicFlood::from_limits(&NetLimits {
            topic_warn_limit: 3, topic_burst_limit: 3, ..NetLimits::default()
        });
        assert!(flood.admit(ip, 1));
        assert!(flood.admit(ip, 8));
        assert!(flood.admit(ip, 8));
        assert!(!flood.admit(ip, 9));
        let mut single = TopicFlood::from_limits(&NetLimits { topic_burst_limit: 1, ..NetLimits::default() });
        assert!(!single.admit(ip, 0));
    }

    #[test]
    fn topic_trust_replaces_built_in_loopback_exemption() {
        let lo_trust = crate::net::limits::effective_topic_trust(
            "127.0.0.1".parse().unwrap(),
            None,
        );
        assert!(topic_exempt("127.0.0.1".parse().unwrap(), &lo_trust));
        assert!(topic_exempt("::ffff:127.0.0.1".parse().unwrap(), &lo_trust));
        assert!(!topic_exempt("192.168.1.2".parse().unwrap(), &lo_trust));

        // Non-loopback listener has no default exemption, even for loopback or own IP.
        let pub_trust = crate::net::limits::effective_topic_trust(
            "0.0.0.0".parse().unwrap(),
            None,
        );
        assert!(!topic_exempt("127.0.0.1".parse().unwrap(), &pub_trust));
        assert!(!topic_exempt("192.168.1.2".parse().unwrap(), &pub_trust));

        // Explicit --topic-trust overrides for any listener.
        let explicit = crate::net::limits::effective_topic_trust(
            "0.0.0.0".parse().unwrap(),
            Some(&["127.0.0.1".parse().unwrap(), "192.168.1.2".parse().unwrap()]),
        );
        assert!(topic_exempt("127.0.0.1".parse().unwrap(), &explicit));
        assert!(topic_exempt("192.168.1.2".parse().unwrap(), &explicit));
        assert!(!topic_exempt("192.168.1.3".parse().unwrap(), &explicit));
    }

    #[test]
    fn world_topic_query_is_queued_answered_and_link_closed() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let addr = server.local_addr().unwrap();
        let mut peer = TcpStream::connect(addr).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut body = vec![0u8];
        body.extend_from_slice(&5000u32.to_le_bytes());
        body.extend_from_slice(b"?players\0");
        peer.write_all(&encode_frame(WORLD_TOPIC, &body).unwrap()).unwrap();
        let mut topics = Vec::new();
        for _ in 0..50 {
            server.poll(Duration::from_millis(5)).unwrap();
            topics = server.take_world_topics();
            if !topics.is_empty() {
                break;
            }
        }
        assert_eq!(topics.len(), 1);
        assert_eq!(topics[0].query, "players");
        assert_eq!(topics[0].addr, "127.0.0.1:5000");
        assert!(server.reply_world_topic(topics[0].connection, &TopicReply::Num(3.0)));
        assert!(server.clients.is_empty(), "world topic link must close after reply");
        let mut buf = [0u8; 9];
        peer.read_exact(&mut buf).unwrap();
        assert_eq!(buf, [0x00, 0x83, 0x00, 0x05, 0x2a, 0, 0, 0x40, 0x40]);
        let mut eof = [0u8; 1];
        assert_eq!(peer.read(&mut eof).unwrap(), 0, "peer must observe EOF after reply");
    }

    #[test]
    fn half_closed_status_client_receives_the_entire_large_reply_then_eof() {
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(), ..Default::default()
        }).unwrap();
        let mut peer = TcpStream::connect(server.local_addr().unwrap()).unwrap();
        let request = encode_frame(WORLD_TOPIC, b"\0\0\0\0\0?status\0").unwrap();
        peer.write_all(&request).unwrap();
        peer.shutdown(std::net::Shutdown::Write).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let topic = loop {
            server.poll(Duration::from_millis(1)).unwrap();
            if let Some(topic) = server.take_world_topics().pop() { break topic; }
            assert!(Instant::now() < deadline);
        };
        let reply = TopicReply::Text("x".repeat(2 * 1024 * 1024));
        let expected = encode_frame(WORLD_TOPIC, &world_topic_reply_body(&reply)).unwrap();
        assert!(server.reply_world_topic(topic.connection, &reply));
        peer.set_nonblocking(true).unwrap();
        let mut received = Vec::new();
        let mut chunk = [0u8; 32768];
        loop {
            server.poll(Duration::ZERO).unwrap();
            match peer.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => received.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("status reply read: {e}"),
            }
            assert!(Instant::now() < deadline);
        }
        assert!(received == expected, "received {} of {} bytes", received.len(), expected.len());
    }

    #[test]
    fn world_topic_rejects_query_over_two_kib_and_pipelined_second_query() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let addr = server.local_addr().unwrap();

        // Exact 2048-byte query (plus leading '?') is accepted.
        let mut ok_body = vec![0u8, 0, 0, 0, 0, b'?'];
        ok_body.extend(vec![b'a'; 2048]);
        ok_body.push(0);
        let mut p1 = TcpStream::connect(addr).unwrap();
        p1.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        p1.write_all(&encode_frame(WORLD_TOPIC, &ok_body).unwrap()).unwrap();
        let mut topics = Vec::new();
        for _ in 0..50 {
            server.poll(Duration::from_millis(5)).unwrap();
            topics = server.take_world_topics();
            if !topics.is_empty() {
                break;
            }
        }
        assert_eq!(topics.len(), 1);
        assert_eq!(topics[0].query.len(), 2048);
        assert!(server.close_world_topic(topics[0].connection));
        assert!(server.clients.is_empty());
        let mut b = [0u8; 1];
        assert_eq!(p1.read(&mut b).unwrap(), 0);

        // 2049-byte query (still under the 4 KiB frame cap) is rejected and closes the link.
        let mut big_body = vec![0u8, 0, 0, 0, 0, b'?'];
        big_body.extend(vec![b'b'; 2049]);
        big_body.push(0);
        let mut p2 = TcpStream::connect(addr).unwrap();
        p2.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        p2.write_all(&encode_frame(WORLD_TOPIC, &big_body).unwrap()).unwrap();
        for _ in 0..50 {
            server.poll(Duration::from_millis(5)).unwrap();
            if server.clients.is_empty() && p2.read(&mut b).ok() == Some(0) {
                break;
            }
        }
        assert!(server.take_world_topics().is_empty());
        assert!(server.clients.is_empty());

        // Pipelining two world topics on one TCP link queues at most one and closes the link.
        let mut small = vec![0u8, 0, 0, 0, 0];
        small.extend_from_slice(b"?ping\0");
        let frame = encode_frame(WORLD_TOPIC, &small).unwrap();
        let mut p3 = TcpStream::connect(addr).unwrap();
        p3.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut two = frame.clone();
        two.extend_from_slice(&frame);
        p3.write_all(&two).unwrap();
        let mut got = Vec::new();
        for _ in 0..50 {
            server.poll(Duration::from_millis(5)).unwrap();
            got.extend(server.take_world_topics());
            if server.clients.is_empty() {
                break;
            }
        }
        assert!(got.is_empty(), "a rejected link must not dispatch a queued Topic");
        assert!(server.clients.is_empty());
    }

    #[test]
    fn topic_banned_address_is_refused_at_login_until_ban_expires() {
        let mut limits = NetLimits::default();
        limits.topic_trust = Some(Vec::new()); // untrusted, like a public listener
        limits.topic_burst_limit = 3;
        limits.topic_window_limit = 5;
        limits.topic_ban_secs = 300;
        limits.max_connects_per_ip = 20;
        let config = ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            limits,
            ..ServerConfig::default()
        };
        let mut server = Server::bind(config).unwrap();
        server.set_login_gate(true);
        let addr = server.local_addr().unwrap();

        // Send 3 topics; the 3rd triggers the flood ban.
        let mut body = vec![0u8, 0, 0, 0, 0];
        body.extend_from_slice(b"?ping\0");
        let frame = encode_frame(WORLD_TOPIC, &body).unwrap();
        for i in 0..3 {
            let mut peer = TcpStream::connect(addr).unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            peer.write_all(&frame).unwrap();
            for _ in 0..50 {
                server.poll(Duration::from_millis(5)).unwrap();
                let topics = server.take_world_topics();
                if !topics.is_empty() {
                    server.reply_world_topic(topics[0].connection, &TopicReply::Num(1.0));
                    break;
                }
                if i == 2 && server.clients.is_empty() {
                    let mut b = [0u8; 1];
                    if peer.read(&mut b).ok() == Some(0) {
                        break;
                    }
                }
            }
        }
        assert!(server.lifecycle.flood.is_banned("127.0.0.1".parse().unwrap(), server.monotonic_secs()));

        // A login from this banned address is refused before on_login / IsBanned.
        let mut banned_client = super::super::tests::MockClient::login(&mut server, addr);
        assert!(
            server.take_logins().is_empty(),
            "a topic-banned login must not reach on_login or world/IsBanned"
        );
        let frames = banned_client.read_until(S2C_QUIT);
        assert_eq!(frames[0].0, S2C_HOST_TEXT);
        assert_eq!(frames[1], (S2C_QUIT, quit::BANNED.to_le_bytes().to_vec()));
        assert_eq!(server.limit_stats().rejected_topic_ban_login, 1);
        assert!(server.clients.is_empty());

        // Once the ban expires, the same address can log in again.
        server.advance_clock(Duration::from_secs(300));
        let _ok_client = super::super::tests::MockClient::login(&mut server, addr);
        assert_eq!(server.take_logins().len(), 1);
    }

    #[test]
    fn loopback_topic_tooling_works_with_defaults() {
        // Default ServerConfig listens on loopback -> 127.0.0.1 is trusted for Topic flood.
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        let addr = server.local_addr().unwrap();
        assert!(server.lifecycle.topic_trust.contains(&"127.0.0.1".parse().unwrap()));

        for (query, expected) in [("?ping", "ping"), ("?status", "status"), ("?playing", "playing")].into_iter().cycle().take(120) {
            let mut body = vec![0u8, 0, 0, 0, 0];
            body.extend_from_slice(query.as_bytes());
            body.push(0);
            let mut peer = TcpStream::connect(addr).unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            peer.write_all(&encode_frame(WORLD_TOPIC, &body).unwrap()).unwrap();
            let mut topics = Vec::new();
            for _ in 0..50 {
                server.poll(Duration::from_millis(5)).unwrap();
                topics = server.take_world_topics();
                if !topics.is_empty() {
                    break;
                }
            }
            assert_eq!(topics.len(), 1);
            assert_eq!(topics[0].query, expected);
            assert!(server.reply_world_topic(topics[0].connection, &TopicReply::Text("ok".into())));
            let mut buf = [0u8; 8];
            peer.read_exact(&mut buf).unwrap();
            assert_eq!(&buf[..4], &[0x00, 0x83, 0x00, 0x04]);
            assert_eq!(&buf[4..], b"\x06ok\0");
            let mut eof = [0u8; 1];
            assert_eq!(peer.read(&mut eof).unwrap(), 0);
        }
        assert!(!server.lifecycle.flood.is_banned("127.0.0.1".parse().unwrap(), server.monotonic_secs()));
    }

    #[test]
    fn a_gated_world_is_not_handed_the_key_names_a_topic_sender_claims() {
        for (door, expected) in [(false, Some(vec!["Claimed Fixture".to_owned()])), (true, None)] {
            let config = ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                door: door.then(crate::net::door::fixture_settings),
                ..ServerConfig::default()
            };
            let mut server = Server::bind(config).unwrap();
            let addr = server.local_addr().unwrap();
            let mut peer = TcpStream::connect(addr).unwrap();
            // Flag 2: the sender lists the keys it says it speaks for.
            let mut body = vec![2u8];
            body.extend_from_slice(&0u32.to_le_bytes());
            body.extend_from_slice(b"?status\0");
            body.extend_from_slice(&1u16.to_le_bytes());
            body.extend_from_slice(b"Claimed Fixture\0");
            peer.write_all(&encode_frame(WORLD_TOPIC, &body).unwrap()).unwrap();
            let mut topics = Vec::new();
            for _ in 0..50 {
                server.poll(Duration::from_millis(5)).unwrap();
                topics = server.take_world_topics();
                if !topics.is_empty() {
                    break;
                }
            }
            assert_eq!(topics.len(), 1, "door={door}");
            assert_eq!(topics[0].query, "status");
            assert_eq!(topics[0].keys, expected, "door={door}");
        }
    }

    #[test]
    fn duplicate_key_drops_the_link_with_the_older_input() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        server.set_login_gate(true);
        let addr = server.local_addr().unwrap();
        server.set_tick(10);
        let _a = super::super::tests::MockClient::login(&mut server, addr);
        server.set_tick(20);
        let _b = super::super::tests::MockClient::login(&mut server, addr);
        let logins = server.take_logins();
        assert_eq!(logins.len(), 2);
        assert_eq!(logins[0].key, logins[1].key, "the same guest credential is the same key");
        // Both are held: nothing was sent past the 0x0001 reply.
        assert_eq!(server.lifecycle.held.len(), 2);
        // Give the older link a VM client: it is handed back, not queued.
        let old = server.clients.iter_mut().find(|c| c.conn_id == logins[0].connection).unwrap();
        old.vm_client = Some(77);
        // The newer link connected later than the old one's last input: the
        // old one is dropped.
        let outcome = server.resolve_duplicate_key(logins[1].connection);
        assert_eq!(outcome, DuplicateKey { keep_new: true, ended_clients: vec![77] });
        assert!(server.take_closed_clients().is_empty());
        assert!(server.clients.iter().all(|c| c.conn_id != logins[0].connection));
        // A tie drops the newcomer.
        let _c = super::super::tests::MockClient::login(&mut server, addr);
        let third = server.take_logins().pop().unwrap();
        assert!(!server.resolve_duplicate_key(third.connection).keep_new);
        assert!(server.clients.iter().any(|c| c.conn_id == logins[1].connection));
    }

    #[test]
    fn duplicate_key_matches_on_ckey() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        server.set_login_gate(true);
        let addr = server.local_addr().unwrap();
        server.set_tick(10);
        let _a = super::super::tests::MockClient::login(&mut server, addr);
        server.set_tick(20);
        let _b = super::super::tests::MockClient::login(&mut server, addr);
        let logins = server.take_logins();
        // "Foo Bar" and "foobar" are one ckey.
        for (c, key) in server.clients.iter_mut().zip(["Foo Bar", "foobar"]) {
            c.display_key = key.to_owned();
        }
        assert!(server.resolve_duplicate_key(logins[1].connection).keep_new);
        assert_eq!(server.clients.len(), 1);
    }

    #[test]
    fn banned_login_gets_host_text_then_reason_ten() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        server.set_login_gate(true);
        let addr = server.local_addr().unwrap();
        let mut a = super::super::tests::MockClient::login(&mut server, addr);
        let login = server.take_logins().pop().unwrap();
        assert!(server.refuse_banned(login.connection, Some("go away")));
        let frames = a.read_until(S2C_QUIT);
        assert_eq!(frames[0].0, S2C_HOST_TEXT);
        assert_eq!(frames[0].1, b"Banned by host: go away\n\0");
        assert_eq!(frames[1], (S2C_QUIT, vec![10, 0]));
        assert!(server.clients.is_empty());
    }

    #[test]
    fn refuse_with_text_sends_plain_host_text_and_ends_link() {
        let config = ServerConfig { listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() };
        let mut server = Server::bind(config).unwrap();
        server.set_login_gate(true);
        let addr = server.local_addr().unwrap();
        let mut a = super::super::tests::MockClient::login(&mut server, addr);
        let login = server.take_logins().pop().unwrap();
        assert!(server.refuse_with_text(login.connection, "Login check failed; please try again."));
        let frames = a.read_until(S2C_QUIT);
        assert_eq!(frames[0].0, S2C_HOST_TEXT);
        assert_eq!(frames[0].1, b"Login check failed; please try again.\n\0");
        assert_eq!(frames[1], (S2C_QUIT, vec![10, 0]));
        assert!(server.clients.is_empty());
    }
}
