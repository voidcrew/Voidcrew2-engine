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

/// DreamDaemon's per-IP limiter for world Topic messages. Each accepted
/// message from a non-exempt IP is recorded with its time in whole seconds;
/// records more than 10 s old are forgotten. A message that would make 100
/// recent messages within 5 s of the oldest, or 200 within the 10 s window,
/// bans the IP for the rest of the session and is dropped; reaching exactly
/// 20 within 5 s only logs a warning.
#[derive(Default)]
pub struct TopicFlood {
    hits: VecDeque<(IpAddr, u64)>,
    banned: HashSet<IpAddr>,
}

impl TopicFlood {
    /// Record one message from `ip` at `now` (seconds). Returns false when the
    /// message is dropped (the IP is banned for the session).
    pub fn admit(&mut self, ip: IpAddr, now: u64) -> bool {
        if self.banned.contains(&ip) {
            return false;
        }
        self.hits.retain(|&(_, t)| now.saturating_sub(t) <= 10);
        let mut count = 1usize;
        let mut oldest = None;
        for &(hit, t) in &self.hits {
            if hit == ip {
                count += 1;
                oldest.get_or_insert(t);
            }
        }
        let burst = oldest.is_some_and(|t| now.saturating_sub(t) < 5);
        if count == 20 {
            if burst {
                eprintln!("Possible denial of service attempt from {ip}");
            }
        } else if (count >= 100 && burst) || count >= 200 {
            eprintln!("Banned IP address {ip} for this session");
            self.banned.insert(ip);
            return false;
        }
        self.hits.push_back((ip, now));
        true
    }

    pub fn is_banned(&self, ip: IpAddr) -> bool {
        self.banned.contains(&ip)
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
    pub(super) flood: TopicFlood,
    /// The engine's tick counter, as the VM reports it (`set_tick`).
    pub(super) tick: u64,
    /// Per connection: the tick it connected, then the tick of its latest
    /// in-game input. On a duplicate key the link with the older value ends.
    pub(super) last_input: HashMap<u64, u64>,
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

/// Parse a `0x0083` body: `[u8 flags]`, flag 1 adds two u32s, `[u32 port]`,
/// `[cstring query]`, flag 2 adds `[u16 n]` key strings. Bytes after that
/// (an encrypted key) are not read. `Keys` is None unless flag 2 named at
/// least one key.
pub fn parse_world_topic(body: &[u8]) -> Option<(u32, String, Option<Vec<String>>)> {
    let mut pos = 0usize;
    let flags = *body.first()?;
    pos += 1;
    if flags & 1 != 0 {
        pos += 8;
    }
    let port = le32(body.get(pos..pos + 4)?)?;
    pos += 4;
    let cstr = |pos: &mut usize| -> Option<String> {
        let rest = body.get(*pos..)?;
        let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
        let text: String = rest[..end].iter().map(|&b| b as char).collect();
        *pos += (end + 1).min(rest.len());
        Some(text)
    };
    let query = cstr(&mut pos)?;
    let mut keys = None;
    if flags & 2 != 0 {
        let n = body.get(pos..pos + 2).map_or(0, |b| u16::from_le_bytes([b[0], b[1]]));
        pos += 2;
        if n != 0 {
            let mut list = Vec::new();
            for _ in 0..n {
                if pos >= body.len() {
                    break;
                }
                list.push(cstr(&mut pos)?);
            }
            keys = Some(list);
        }
    }
    Some((port, query, keys))
}

/// The limiter does not count messages from loopback or from the world's own
/// address.
fn topic_exempt(peer: IpAddr, own: Option<IpAddr>) -> bool {
    let v4 = match peer {
        IpAddr::V4(v4) => Some(v4),
        IpAddr::V6(v6) => v6.to_ipv4_mapped(),
    };
    v4.is_some_and(|v4| v4 == std::net::Ipv4Addr::LOCALHOST) || own == Some(peer)
}

fn unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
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

    pub(super) fn note_input(&mut self, conn: u64, typ: u16) {
        if stamps_input(typ) {
            self.lifecycle.last_input.insert(conn, self.lifecycle.tick);
        }
    }

    /// `on_login` with the gate on: hold the init burst for the VM.
    pub(super) fn hold_login(&mut self, idx: usize) -> bool {
        if !self.lifecycle.gate {
            return false;
        }
        let c = &self.clients[idx];
        if self.lifecycle.flood.is_banned(c.addr.ip()) {
            eprintln!(
                "[rustyond] {} logged in from an IP banned for this session by the topic limiter; dd.exe refuses it as a host ban, rustyond does not yet",
                c.addr
            );
        }
        self.lifecycle.held.insert(c.conn_id);
        true
    }

    fn index_of(&self, conn: u64) -> Option<usize> {
        self.clients.iter().position(|c| c.conn_id == conn)
    }

    /// A disconnected or unverified strict login must never run world/IsBanned.
    pub fn login_ready_for_vm(&self, conn: u64) -> bool {
        !self.config.strict_login() || self.index_of(conn)
            .is_some_and(|idx| self.clients[idx].phase == Phase::AwaitingAdmission)
    }

    /// The login passed the ban and duplicate-key checks: send the config,
    /// skin and resource frames. False when the link is gone.
    pub fn admit_login(&mut self, conn: u64) -> bool {
        let Some(idx) = self.index_of(conn) else { return false };
        if self.config.strict_login() {
            if self.clients[idx].phase != Phase::AwaitingAdmission { return false }
            self.clients[idx].phase = Phase::Active;
        }
        if self.lifecycle.held.remove(&conn) {
            self.send_init_burst(idx);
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
        let _ = c.flush();
        let _ = c.stream.shutdown(std::net::Shutdown::Both);
        self.lifecycle.held.remove(&conn);
        self.lifecycle.last_input.remove(&conn);
        if report && let Some(object) = c.vm_client {
            self.closed_clients.push(object);
        }
        eprintln!("[net] ended link {} ({:?})", c.addr, c.connected.elapsed());
        Some(c.vm_client)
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
        let ckey = crate::runtime::ckey(&self.clients[idx].display_key);
        if ckey.is_empty() {
            outcome.keep_new = true;
            return outcome;
        }
        let others: Vec<u64> = self.clients.iter()
            .filter(|c| c.conn_id != conn && c.phase == Phase::Active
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
                eprintln!("[net] duplicate key {ckey:?}: dropping the new connection={conn}");
                self.end_with_reason(conn, quit::DUPLICATE_KEY, true);
                return outcome;
            }
            eprintln!("[net] duplicate key {ckey:?}: dropping connection={other}");
            let ended = self.end_link(other, &[(S2C_QUIT, quit::DUPLICATE_KEY.to_le_bytes().to_vec())], false);
            if let Some(Some(client)) = ended {
                outcome.ended_clients.push(client);
            }
        }
        outcome.keep_new = true;
        outcome
    }

    /// c2s `0x0083` on a link that has not handshaken: queue the query for
    /// `world/Topic`. A message the flood limiter drops closes the link.
    pub(super) fn on_world_topic(&mut self, idx: usize, body: &[u8]) -> Result<(), String> {
        let c = &self.clients[idx];
        let peer = c.addr.ip();
        let own = c.stream.local_addr().ok().map(|a| a.ip());
        if self.lifecycle.flood.is_banned(peer)
            || (!topic_exempt(peer, own) && !self.lifecycle.flood.admit(peer, unix_seconds()))
        {
            return Err(format!("world topic from {peer} dropped (banned for this session)"));
        }
        let (port, query, keys) = parse_world_topic(body).ok_or("malformed world topic")?;
        // `Keys` is whatever names the sender wrote, on a link that never logs in. Nothing
        // here can check them, so a world that gates its logins is not handed them.
        let keys = if self.config.strict_login() { None } else { keys };
        let c = &self.clients[idx];
        let ip = peer.to_string();
        let addr = if port == 0 { ip } else { format!("{ip}:{port}") };
        let query = query.strip_prefix(['?', '#']).map(str::to_owned).unwrap_or(query);
        c.log(format!("world topic {query:?} from {addr}"));
        self.lifecycle.world_topics.push(WorldTopic { connection: c.conn_id, query, addr, keys });
        Ok(())
    }

    /// World Topic queries since the previous call.
    pub fn take_world_topics(&mut self) -> Vec<WorldTopic> {
        std::mem::take(&mut self.lifecycle.world_topics)
    }

    /// Send `world/Topic`'s result back on its link.
    pub fn reply_world_topic(&mut self, conn: u64, reply: &TopicReply) -> bool {
        let Some(idx) = self.index_of(conn) else { return false };
        let c = &mut self.clients[idx];
        c.send_raw_frame(WORLD_TOPIC, world_topic_reply_body(reply));
        let _ = c.flush();
        true
    }

    /// The world is shutting down: flush and close every link.
    pub fn close_all(&mut self) {
        for mut c in self.clients.drain(..) {
            let _ = c.flush();
            let _ = c.stream.shutdown(std::net::Shutdown::Both);
        }
        self.lifecycle = LinkGate::default();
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
    fn world_topic_reply_encodes_number_and_text() {
        assert_eq!(world_topic_reply_body(&TopicReply::Num(1.5)), [0x2a, 0, 0, 0xc0, 0x3f]);
        assert_eq!(world_topic_reply_body(&TopicReply::Text("ok".into())), b"\x06ok\0");
    }

    #[test]
    fn topic_flood_warns_at_twenty_and_bans_at_a_hundred_in_five_seconds() {
        let ip: IpAddr = "10.0.0.5".parse().unwrap();
        let other: IpAddr = "10.0.0.6".parse().unwrap();
        let mut flood = TopicFlood::default();
        for _ in 0..99 {
            assert!(flood.admit(ip, 1000));
        }
        // Another IP is counted on its own.
        assert!(flood.admit(other, 1000));
        // The hundredth within 5 s bans the IP; later messages are dropped.
        assert!(!flood.admit(ip, 1004));
        assert!(flood.is_banned(ip));
        assert!(!flood.admit(ip, 2000));
        assert!(!flood.is_banned(other));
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
        for _ in 0..100 {
            assert!(flood.admit(ip, 1005));
        }
        assert!(!flood.admit(ip, 1005));
    }

    #[test]
    fn loopback_and_own_address_are_exempt_from_the_limiter() {
        let own: IpAddr = "192.168.1.2".parse().unwrap();
        assert!(topic_exempt("127.0.0.1".parse().unwrap(), Some(own)));
        assert!(topic_exempt("::ffff:127.0.0.1".parse().unwrap(), None));
        assert!(topic_exempt(own, Some(own)));
        assert!(!topic_exempt("192.168.1.3".parse().unwrap(), Some(own)));
    }

    #[test]
    fn world_topic_query_is_queued_and_answered_unencrypted() {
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
        let mut buf = [0u8; 9];
        peer.read_exact(&mut buf).unwrap();
        assert_eq!(buf, [0x00, 0x83, 0x00, 0x05, 0x2a, 0, 0, 0x40, 0x40]);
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
}
