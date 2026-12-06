//! The stock door is the only issuer. Its listener and pass table are private to one engine process.
//!
//! The door proves itself per request and never sends the shared secret:
//!
//! ```text
//! GET /challenge                                   -> 64 hex digits, single use, 10 s
//! GET /issue/<challenge>/<proof>/<addr>/<key>/<ckey> -> 64 hex digits (the pass)
//! proof = sha1(secret "/" sha1(secret "/" challenge "/" addr "/" key "/" ckey))
//! ```
//!
//! `secret` is its 64 lowercase hex digits; `addr`, `key` and `ckey` are the lowercase hex of
//! printable ASCII text, hashed exactly as sent. Anything but `200` means "not now".
use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sha1::{Digest, Sha1};

const LIFETIME: Duration = Duration::from_secs(20);
const MAX_PENDING: usize = 4096;
/// Redeemed passes remembered with the address they were issued to, oldest forgotten first.
const MAX_SPENT: usize = 4096;
/// How long the door has to answer one challenge, and how many may be outstanding.
const CHALLENGE_LIFETIME: Duration = Duration::from_secs(10);
const MAX_CHALLENGES: usize = 64;
/// The gate's own flags. An argument that only resembles one stops the start: ignoring a
/// misspelling would serve the world with client-supplied names.
const FLAGS: [&str; 4] = ["--login-mode", "--door-url", "--door-issuer", "--require-hub-cert"];
pub(super) type Pass = [u8; 32];

pub(crate) fn events_enabled() -> bool {
    std::env::var_os("RUSTYOND_DOOR_EVENTS").is_some()
}

#[derive(Clone)]
pub(crate) struct Settings {
    pub(super) url: String,
    listen: SocketAddr,
    secret: Pass,
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "invalid login gate configuration or door request",
    )
}

fn decode_hex(text: &str) -> Option<Pass> {
    if text.len() != 64
        || !text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    let mut out = [0; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(super) fn login_pass(topic: &str) -> Option<Pass> {
    decode_hex(topic.strip_prefix("rd=")?)
}

fn resembles_gate_flag(arg: &str) -> bool {
    // Values (addresses, the mode word, the world's path) are not options. A pasted long dash
    // in place of the hyphens still counts as one.
    if FLAGS.contains(&arg) || !(arg.starts_with('-') || !arg.is_ascii()) {
        return false;
    }
    let squeeze = |text: &str| -> String {
        text.chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|c| c.to_ascii_lowercase())
            .collect()
    };
    let squeezed = squeeze(arg);
    FLAGS.iter().any(|flag| squeezed.starts_with(&squeeze(*flag)))
}

impl Settings {
    pub(crate) fn from_args(args: &[String]) -> io::Result<Option<Self>> {
        fn option<'a>(args: &'a [String], name: &str) -> io::Result<Option<&'a str>> {
            let mut indices = args
                .iter()
                .enumerate()
                .filter(|(_, arg)| arg.as_str() == name);
            let Some((index, _)) = indices.next() else {
                return Ok(None);
            };
            if indices.next().is_some() {
                return Err(invalid());
            }
            args.get(index + 1)
                .filter(|v| !v.starts_with('-'))
                .map(|v| Some(v.as_str()))
                .ok_or_else(invalid)
        }
        // `--login_mode`, `--loginmode`, `-login-mode`, `--login-mode=required` and the like.
        if args.iter().any(|a| resembles_gate_flag(a)) {
            return Err(invalid());
        }
        let url = option(args, "--door-url")?;
        let issuer = option(args, "--door-issuer")?;
        match option(args, "--login-mode")?.unwrap_or("off") {
            "off" if url.is_none() && issuer.is_none() => {
                // A service definition can demand the gate independently of its argument
                // list, so that a lost or mistyped flag stops the start instead of opening it.
                return if std::env::var_os("RUSTYOND_REQUIRE_DOOR").is_some() {
                    Err(invalid())
                } else {
                    Ok(None)
                };
            }
            "required"
                if args.iter().any(|a| a == "--listen")
                    && !args.iter().any(|a| a == "--require-hub-cert") => {}
            _ => return Err(invalid()),
        }
        let url = url.ok_or_else(invalid)?;
        let authority = url.strip_prefix("byond://").ok_or_else(invalid)?;
        let (host, port) = authority.rsplit_once(':').ok_or_else(invalid)?;
        if host.is_empty()
            || !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
            || port.parse::<u16>().unwrap_or(0) == 0
        {
            return Err(invalid());
        }
        let listen: SocketAddr = issuer.ok_or_else(invalid)?.parse().map_err(|_| invalid())?;
        if listen.ip() != IpAddr::from([127, 0, 0, 1])
            || listen.port() == 0
            || io::stdin().is_terminal()
        {
            return Err(invalid());
        }
        // A supervisor feeds one secret over an anonymous pipe before world initialization.
        // It never becomes an argument, environment variable, or game-readable config file.
        let mut line = String::new();
        io::stdin().lock().take(67).read_line(&mut line)?;
        let secret = decode_hex(line.trim_end_matches(['\r', '\n'])).ok_or_else(invalid)?;
        Ok(Some(Self {
            url: url.to_owned(),
            listen,
            secret,
        }))
    }
}

#[cfg(windows)]
fn random_pass() -> io::Result<Pass> {
    #[link(name = "bcrypt")]
    unsafe extern "system" {
        fn BCryptGenRandom(alg: *mut std::ffi::c_void, buf: *mut u8, len: u32, flags: u32) -> i32;
    }
    let mut bytes = [0; 32];
    // BCRYPT_USE_SYSTEM_PREFERRED_RNG, no provider handle.
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            bytes.as_mut_ptr(),
            bytes.len() as u32,
            2,
        )
    };
    if status < 0 {
        return Err(io::Error::other("OS randomness unavailable"));
    }
    Ok(bytes)
}

#[cfg(not(windows))]
fn random_pass() -> io::Result<Pass> {
    let mut bytes = [0; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn player_address(ip: IpAddr) -> bool {
    let ip = ip.to_canonical();
    !ip.is_loopback() && !ip.is_unspecified() && !ip.is_multicast()
}

struct Grant {
    key: String,
    ckey: String,
    peer: IpAddr,
    expires: Instant,
}

#[derive(Default)]
pub(super) struct Passes {
    pending: HashMap<Pass, Grant>,
    /// Passes this process admitted a player with, and the address each was issued to.
    /// A spent pass never admits anybody again: this only tells a player who comes back
    /// with the address they were last sent to from a stranger offering made-up passes.
    spent: HashMap<Pass, IpAddr>,
    spent_order: VecDeque<Pass>,
    /// Outstanding challenges, oldest first, each with its expiry.
    challenges: VecDeque<(Pass, Instant)>,
    bad_proofs: u64,
    pub(super) ready: bool,
}

impl Passes {
    pub(super) fn issue(&mut self, key: &str, peer: IpAddr, now: Instant) -> Option<String> {
        let ckey = crate::runtime::ckey(key);
        if !self.ready
            || key.is_empty()
            || key.len() > 64
            || !key.is_ascii()
            || key.bytes().any(|b| b.is_ascii_control())
            || ckey.is_empty()
            || ckey
                .strip_prefix("guest")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            || !player_address(peer)
        {
            return None;
        }
        let peer = peer.to_canonical();
        self.pending
            .retain(|_, grant| grant.expires > now && grant.ckey != ckey);
        if self.pending.len() >= MAX_PENDING || self.pending.values().filter(|g| g.peer == peer).count() >= 8 {
            return None;
        }
        let pass = random_pass().ok()?;
        if self.pending.contains_key(&pass) {
            return None;
        }
        self.pending.insert(
            pass,
            Grant {
                key: key.to_owned(),
                ckey,
                peer,
                expires: now + LIFETIME,
            },
        );
        Some(hex(&pass))
    }

    pub(super) fn redeem(&mut self, pass: &Pass, peer: IpAddr, now: Instant) -> Option<String> {
        let grant = self.pending.remove(pass)?;
        if grant.peer != peer.to_canonical() || grant.expires <= now {
            return None;
        }
        if self.spent_order.len() >= MAX_SPENT
            && let Some(oldest) = self.spent_order.pop_front()
        {
            self.spent.remove(&oldest);
        }
        self.spent.insert(*pass, grant.peer);
        self.spent_order.push_back(*pass);
        Some(grant.key)
    }

    /// True for a pass this process already admitted a player with, offered again from the
    /// address it was issued to. A stock client that reconnects returns to the address it was
    /// last sent to, pass included, so this is a player coming back and not a guess.
    pub(super) fn returning(&self, pass: &Pass, peer: IpAddr) -> bool {
        self.spent.get(pass) == Some(&peer.to_canonical())
    }

    /// A fresh value the door must fold into its next proof. None until the world can take players.
    fn challenge(&mut self, now: Instant) -> Option<String> {
        if !self.ready {
            return None;
        }
        self.challenges.retain(|(_, expires)| *expires > now);
        if self.challenges.len() >= MAX_CHALLENGES {
            self.challenges.pop_front();
        }
        let nonce = random_pass().ok()?;
        self.challenges.push_back((nonce, now + CHALLENGE_LIFETIME));
        Some(hex(&nonce))
    }

    /// Spend a challenge. True only for one this process issued, once, inside its lifetime.
    fn take_challenge(&mut self, nonce: &Pass, now: Instant) -> bool {
        let Some(at) = self.challenges.iter().position(|(value, _)| value == nonce) else {
            return false;
        };
        self.challenges
            .remove(at)
            .is_some_and(|(_, expires)| expires > now)
    }

    fn note_bad_proof(&mut self) {
        self.bad_proofs += 1;
        // The 1st, 2nd, 4th, 8th...: enough to notice two sides holding different secrets,
        // too few for a local flood to fill a log.
        if self.bad_proofs.is_power_of_two() {
            eprintln!(
                "[door] refused an issuer request with a wrong proof ({} so far); check that the door and the engine hold the same secret",
                self.bad_proofs
            );
        }
    }
}

pub(super) type SharedPasses = Arc<Mutex<Passes>>;

/// What the door must send for one challenge and one set of request fields, as lowercase hex.
/// Both sides hash the secret's hex text, which therefore never crosses the socket.
fn proof(secret: &Pass, nonce: &str, address: &str, key: &str, ckey: &str) -> String {
    let secret = hex(secret);
    let inner = format!(
        "{:x}",
        Sha1::digest(format!("{secret}/{nonce}/{address}/{key}/{ckey}").as_bytes())
    );
    format!("{:x}", Sha1::digest(format!("{secret}/{inner}").as_bytes()))
}

/// A request field: the hex of 1 to 64 printable ASCII bytes. Hex survives any HTTP client
/// unchanged, so the text the door hashed is the text that arrives.
fn decode_field(text: &str) -> Option<String> {
    if text.is_empty()
        || text.len() > 128
        || text.len() % 2 != 0
        || !text.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    let mut out = String::with_capacity(text.len() / 2);
    for pair in text.as_bytes().chunks(2) {
        let byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
        if !(0x20..=0x7e).contains(&byte) {
            return None;
        }
        out.push(char::from(byte));
    }
    Some(out)
}

#[derive(Debug, PartialEq)]
enum Answer {
    Challenge(String),
    Pass(String),
}

fn request(line: &str, secret: &Pass, passes: &SharedPasses) -> Option<Answer> {
    let (path, version) = line.strip_prefix("GET /")?.split_once(' ')?;
    if !matches!(version.trim_end(), "HTTP/1.1" | "HTTP/1.0") {
        return None;
    }
    let now = Instant::now();
    if path == "challenge" {
        return passes.lock().ok()?.challenge(now).map(Answer::Challenge);
    }
    let mut fields = path.strip_prefix("issue/")?.split('/');
    let (nonce, offered) = (fields.next()?, fields.next()?);
    let (address, key, ckey) = (fields.next()?, fields.next()?, fields.next()?);
    if fields.next().is_some() {
        return None;
    }
    // Spend the challenge first: whatever happens next, this request can never be sent again.
    let spent = passes.lock().ok()?.take_challenge(&decode_hex(nonce)?, now);
    if !spent {
        return None;
    }
    let expected = proof(secret, nonce, address, key, ckey);
    let offered = offered.as_bytes();
    let mismatch = offered.len() != expected.len()
        || expected
            .bytes()
            .zip(offered)
            .fold(0u8, |diff, (x, y)| diff | (x ^ y.to_ascii_lowercase()))
            != 0;
    if std::hint::black_box(mismatch) {
        passes.lock().ok()?.note_bad_proof();
        return None;
    }
    let peer = decode_field(address)?.parse().ok()?;
    let key = decode_field(key)?;
    // The door reports stock BYOND's own canonical form of the key. If the engine would read
    // the same key as a different ckey, one account could be taken for another: no pass.
    if crate::runtime::ckey(&key) != decode_field(ckey)? {
        return None;
    }
    passes.lock().ok()?.issue(&key, peer, now).map(Answer::Pass)
}

fn serve_request(mut stream: TcpStream, secret: &Pass, passes: &SharedPasses) -> io::Result<()> {
    // On Windows an accepted socket inherits the listener's non-blocking mode. The timeouts
    // below would then not apply, and a request arriving a moment after the accept would be
    // dropped unanswered.
    stream.set_nonblocking(false)?;
    let wait = Duration::from_millis(500);
    stream.set_read_timeout(Some(wait))?;
    stream.set_write_timeout(Some(wait))?;
    let mut request_bytes = [0u8; 4096];
    let mut used = 0;
    let deadline = Instant::now() + wait;
    while !request_bytes[..used].windows(4).any(|s| s == b"\r\n\r\n") {
        if used == request_bytes.len() || Instant::now() >= deadline {
            return Err(invalid());
        }
        let count = stream.read(&mut request_bytes[used..])?;
        if count == 0 {
            return Err(invalid());
        }
        used += count;
    }
    let first_line = request_bytes[..used]
        .split(|&b| b == b'\n')
        .next()
        .unwrap_or_default();
    let answer = std::str::from_utf8(first_line)
        .ok()
        .and_then(|line| request(line, secret, passes));
    if matches!(answer, Some(Answer::Pass(_))) && events_enabled() {
        eprintln!("[door] pass issued");
    }
    let (status, body) = match answer {
        Some(Answer::Challenge(body) | Answer::Pass(body)) => ("200 OK", body),
        None => ("403 Forbidden", String::new()),
    };
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

pub(super) fn start(settings: &Settings) -> io::Result<SharedPasses> {
    let listener = TcpListener::bind(settings.listen)?;
    listener.set_nonblocking(true)?;
    // One line a supervisor can require before it lets anyone reach the game port.
    eprintln!(
        "[net] login mode: required (door {}, issuer {})",
        settings.url,
        listener.local_addr()?
    );
    let store = SharedPasses::default();
    let weak = Arc::downgrade(&store);
    let secret = settings.secret;
    std::thread::Builder::new()
        .name("door-issuer".into())
        .spawn(move || {
            crate::crash_record::thread_role("door-issuer");
            while let Some(passes) = weak.upgrade() {
                match listener.accept() {
                    Ok((stream, peer)) if peer.ip().is_loopback() => {
                        let _ = serve_request(stream, &secret, &passes);
                    }
                    Ok(_) => {}
                    // Nothing waiting, or a connection reset before it was accepted. Neither
                    // may end issuance for the rest of the process.
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
        })?;
    Ok(store)
}

#[cfg(test)]
pub(super) fn fixture_settings() -> Settings {
    Settings {
        url: "byond://fixture.invalid:1234".into(),
        listen: "127.0.0.1:0".parse().unwrap(),
        secret: random_pass().unwrap(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(text: &str) -> String {
        hex(text.as_bytes())
    }

    fn ready_store() -> SharedPasses {
        let passes = SharedPasses::default();
        passes.lock().unwrap().ready = true;
        passes
    }

    fn challenge(secret: &Pass, passes: &SharedPasses) -> String {
        match request("GET /challenge HTTP/1.1", secret, passes) {
            Some(Answer::Challenge(nonce)) => nonce,
            other => panic!("no challenge: {other:?}"),
        }
    }

    fn issue_line(signer: &Pass, nonce: &str, ip: &str, key: &str, ckey: &str) -> String {
        let (ip, key, ckey) = (field(ip), field(key), field(ckey));
        let proof = proof(signer, nonce, &ip, &key, &ckey);
        format!("GET /issue/{nonce}/{proof}/{ip}/{key}/{ckey} HTTP/1.1")
    }

    /// The stock door's two requests, signed with `signer`.
    fn ask(passes: &SharedPasses, secret: &Pass, signer: &Pass, ip: &str, key: &str, ckey: &str) -> Option<String> {
        let nonce = challenge(secret, passes);
        match request(&issue_line(signer, &nonce, ip, key, ckey), secret, passes) {
            Some(Answer::Pass(pass)) => Some(pass),
            _ => None,
        }
    }

    #[test]
    fn only_the_door_secret_can_issue_and_local_or_guest_players_cannot_receive_grants() {
        let secret = random_pass().unwrap();
        let passes = SharedPasses::default();
        // The issuer can be listening throughout a station boot. Keep players
        // in the stock waiting room until the VM can receive their handoff.
        assert!(request("GET /challenge HTTP/1.1", &secret, &passes).is_none());
        passes.lock().unwrap().ready = true;
        let mut wrong = secret;
        wrong[31] ^= 1;
        assert!(ask(&passes, &secret, &wrong, "192.0.2.1", "fixture", "fixture").is_none());
        assert_eq!(passes.lock().unwrap().bad_proofs, 1);
        for ip in [
            "127.0.0.1",
            "127.0.0.2",
            "::ffff:127.0.0.2",
            "::1",
            "0.0.0.0",
        ] {
            assert!(ask(&passes, &secret, &secret, ip, "fixture", "fixture").is_none());
        }
        assert!(ask(&passes, &secret, &secret, "192.0.2.1", "Guest-1234", "guest1234").is_none());
        let pass = ask(&passes, &secret, &secret, "192.0.2.1", "Fixture One", "fixtureone").unwrap();
        assert_eq!(
            passes
                .lock()
                .unwrap()
                .redeem(
                    &decode_hex(&pass).unwrap(),
                    "192.0.2.1".parse().unwrap(),
                    Instant::now()
                )
                .as_deref(),
            Some("Fixture One")
        );
        assert_eq!(passes.lock().unwrap().bad_proofs, 1);
    }

    #[test]
    fn the_secret_never_crosses_the_issuer_socket_and_a_captured_request_is_worthless() {
        let secret = random_pass().unwrap();
        let passes = ready_store();
        // Whatever reads a door request (something else listening on the issuer port while
        // the engine is down, a local proxy, a URL log) sees one proof for one challenge.
        let nonce = challenge(&secret, &passes);
        let line = issue_line(&secret, &nonce, "192.0.2.9", "Replay Fixture", "replayfixture");
        assert!(!line.contains(&hex(&secret)));
        // Its proof does not fit another key or another address...
        let other_key = line.replace(&field("Replay Fixture"), &field("Other Fixture"));
        assert_ne!(other_key, line);
        assert!(request(&other_key, &secret, &passes).is_none());
        // ...and that one attempt spent the challenge, so the genuine request is dead too.
        assert!(request(&line, &secret, &passes).is_none());

        // The genuine request works exactly once.
        let nonce = challenge(&secret, &passes);
        let line = issue_line(&secret, &nonce, "192.0.2.9", "Replay Fixture", "replayfixture");
        assert!(matches!(request(&line, &secret, &passes), Some(Answer::Pass(_))));
        assert!(request(&line, &secret, &passes).is_none());

        // A challenge this process never issued (a rogue listener's own, an earlier engine
        // run's) is refused even with a correct proof for it.
        let foreign = hex(&random_pass().unwrap());
        let line = issue_line(&secret, &foreign, "192.0.2.9", "Replay Fixture", "replayfixture");
        assert!(request(&line, &secret, &passes).is_none());

        // Nothing else on the listener answers.
        for line in [
            "GET / HTTP/1.1",
            "GET /issue HTTP/1.1",
            "GET /issue/ HTTP/1.1",
            "POST /challenge HTTP/1.1",
            "GET /challenge HTTP/2",
            "GET /challenge/ HTTP/1.1",
        ] {
            assert!(request(line, &secret, &passes).is_none(), "{line}");
        }
    }

    #[test]
    fn challenges_are_single_use_expire_and_are_bounded() {
        let mut store = Passes::default();
        let now = Instant::now();
        assert!(store.challenge(now).is_none());
        store.ready = true;
        let first = decode_hex(&store.challenge(now).unwrap()).unwrap();
        let second = decode_hex(&store.challenge(now).unwrap()).unwrap();
        assert_ne!(first, second);
        assert!(store.take_challenge(&first, now));
        assert!(!store.take_challenge(&first, now));
        assert!(!store.take_challenge(&second, now + CHALLENGE_LIFETIME));
        assert!(!store.take_challenge(&second, now));
        // A local flood of challenge requests cannot grow the table. It can only push the
        // oldest outstanding challenge out, which costs the door one retry.
        let oldest = decode_hex(&store.challenge(now).unwrap()).unwrap();
        let mut newest = oldest;
        for _ in 0..MAX_CHALLENGES {
            newest = decode_hex(&store.challenge(now).unwrap()).unwrap();
        }
        assert_eq!(store.challenges.len(), MAX_CHALLENGES);
        assert!(!store.take_challenge(&oldest, now));
        assert!(store.take_challenge(&newest, now));
        // Expired entries leave on the next request.
        assert!(store.challenge(now + CHALLENGE_LIFETIME).is_some());
        assert_eq!(store.challenges.len(), 1);
    }

    #[test]
    fn the_engine_and_the_stock_door_must_agree_on_the_canonical_key() {
        let secret = random_pass().unwrap();
        let passes = ready_store();
        // The engine reads "Ad Min" as "admin". A door reporting any other canonical form
        // for that key means the two programs disagree about who this is.
        assert!(ask(&passes, &secret, &secret, "192.0.2.1", "Ad Min", "ad_min").is_none());
        assert!(ask(&passes, &secret, &secret, "192.0.2.1", "Ad Min", "ADMIN").is_none());
        assert!(ask(&passes, &secret, &secret, "192.0.2.1", "Ad Min", "admin").is_some());
        assert_eq!(passes.lock().unwrap().bad_proofs, 0);

        assert_eq!(decode_field("417a203039").as_deref(), Some("Az 09"));
        // Empty, odd, not hex, a sign `from_str_radix` would accept, control bytes, DEL, UTF-8.
        for bad in ["", "4", "zz", "+f", "00", "0a", "7f", "c3a9"] {
            assert!(decode_field(bad).is_none(), "{bad}");
        }
        assert!(decode_field(&"41".repeat(64)).is_some());
        assert!(decode_field(&"41".repeat(65)).is_none());
        // Both ends rely on this primitive. The door checks the same vector when it starts.
        assert_eq!(
            format!("{:x}", Sha1::digest(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
    }

    #[test]
    fn a_request_that_arrives_after_the_accept_is_still_answered() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let client = std::thread::spawn(move || {
            let mut stream = TcpStream::connect(addr).unwrap();
            // Stock DD connects first and writes its request afterwards.
            std::thread::sleep(Duration::from_millis(150));
            stream.write_all(b"GET /challenge HTTP/1.0\r\n\r\n").unwrap();
            let mut reply = String::new();
            stream.read_to_string(&mut reply).unwrap();
            reply
        });
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1))
                }
                Err(error) => panic!("{error}"),
            }
        };
        let passes = ready_store();
        serve_request(stream, &random_pass().unwrap(), &passes).unwrap();
        let reply = client.join().unwrap();
        assert!(reply.starts_with("HTTP/1.1 200 OK\r\n"), "{reply}");
        assert_eq!(reply.rsplit("\r\n\r\n").next().map(str::len), Some(64));
        assert_eq!(passes.lock().unwrap().challenges.len(), 1);
    }

    #[test]
    fn grants_expire_are_process_local_and_bind_the_exact_address() {
        let mut store = Passes::default();
        store.ready = true;
        let now = Instant::now();
        let peer = "192.0.2.1".parse().unwrap();
        let mut issue = |key| decode_hex(&store.issue(key, peer, now).unwrap()).unwrap();
        let first = issue("first fixture");
        let second = issue("second fixture");
        let expired = issue("expiry fixture");
        let replaced = issue("first-fixture");
        assert_ne!(first, replaced);
        assert!(store.redeem(&first, peer, now).is_none());
        assert!(
            store
                .redeem(&second, "192.0.2.2".parse().unwrap(), now)
                .is_none()
        );
        assert!(store.redeem(&second, peer, now).is_none());
        assert!(store.redeem(&expired, peer, now + LIFETIME).is_none());
        assert!(Passes::default().redeem(&replaced, peer, now).is_none());
        assert_eq!(
            store.redeem(&replaced, peer, now).as_deref(),
            Some("first-fixture")
        );
        assert!(store.redeem(&replaced, peer, now).is_none());
        // Only a pass that admitted somebody counts as a return, and only from its address.
        assert!(store.returning(&replaced, peer));
        assert!(store.returning(&replaced, "::ffff:192.0.2.1".parse().unwrap()));
        assert!(!store.returning(&replaced, "192.0.2.2".parse().unwrap()));
        for refused in [first, second, expired] {
            assert!(!store.returning(&refused, peer));
        }
        // The memory is bounded: the oldest return is forgotten first.
        for n in 0..MAX_SPENT {
            let key = format!("spent fixture {n}");
            let pass = decode_hex(&store.issue(&key, peer, now).unwrap()).unwrap();
            assert!(store.redeem(&pass, peer, now).is_some());
        }
        assert!(!store.returning(&replaced, peer));
        assert_eq!(store.spent.len(), MAX_SPENT);
        assert_eq!(store.spent_order.len(), MAX_SPENT);
    }

    #[test]
    fn ambiguous_queries_and_bad_mode_settings_fail_closed() {
        let marker = "01".repeat(32);
        assert!(login_pass(&format!("rd={marker}")).is_some());
        for query in [
            "".into(),
            marker.clone(),
            format!("rd={marker}&rd={marker}"),
            format!("rd={marker};x=1"),
            format!("rd={marker}%00"),
            format!("rd={}", &marker[..62]),
            format!("rd={}", marker.to_uppercase().replace('0', "A")),
            format!(" rd={marker}"),
        ] {
            assert!(login_pass(&query).is_none());
        }
        for args in [
            vec!["--login-mode"],
            vec!["--login-mode", "maybe"],
            vec!["--login-mode=required"],
            vec!["--door-url", "byond://example:1"],
            vec!["--login-mode", "required", "--require-hub-cert"],
            vec![
                "--login-mode",
                "required",
                "--listen",
                "1234",
                "--door-url",
                "byond://example:1",
                "--door-issuer",
                "0.0.0.0:1235",
            ],
            // A misspelt gate flag must stop the start, not start an open server.
            vec!["--login_mode", "required"],
            vec!["--loginmode", "required"],
            vec!["-login-mode", "required"],
            vec!["--Login-Mode", "required"],
            vec!["\u{2014}login-mode", "required"],
            vec!["--door_url", "byond://example:1"],
            vec!["--door-issuer=127.0.0.1:1235"],
            vec!["--require_hub_cert"],
        ] {
            assert!(
                Settings::from_args(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>())
                    .is_err(),
                "{args:?}"
            );
        }
        // Ordinary launches, and values that merely contain a flag's name, are untouched.
        for args in [
            vec![],
            vec!["--require-hub-cert"],
            vec!["--login-mode", "off"],
            vec!["engine", "login-mode.dmb", "--listen", "127.0.0.1:1234", "--ticks"],
        ] {
            assert!(
                Settings::from_args(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>())
                    .unwrap()
                    .is_none(),
                "{args:?}"
            );
        }
    }
}
