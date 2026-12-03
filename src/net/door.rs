//! The stock door is the only issuer. Its listener and pass table are private to one engine process.
use std::collections::HashMap;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const LIFETIME: Duration = Duration::from_secs(20);
const MAX_PENDING: usize = 4096;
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
        Some(pass.iter().map(|byte| format!("{byte:02x}")).collect())
    }

    pub(super) fn redeem(&mut self, pass: &Pass, peer: IpAddr, now: Instant) -> Option<String> {
        let grant = self.pending.remove(pass)?;
        (grant.peer == peer.to_canonical() && grant.expires > now).then_some(grant.key)
    }
}

pub(super) type SharedPasses = Arc<Mutex<Passes>>;

fn issue_request(line: &str, secret: &Pass, passes: &SharedPasses) -> Option<String> {
    let path = line.strip_prefix("GET /issue/")?.split_once(' ')?;
    if !matches!(path.1.trim_end(), "HTTP/1.1" | "HTTP/1.0") {
        return None;
    }
    let mut fields = path.0.split('/');
    let proof = decode_hex(fields.next()?)?;
    let mismatch = proof
        .iter()
        .zip(secret)
        .fold(0u8, |diff, (x, y)| diff | (x ^ y));
    if std::hint::black_box(mismatch) != 0 {
        return None;
    }
    let peer = crate::runtime::params_decode(fields.next()?).parse().ok()?;
    let key = crate::runtime::params_decode(fields.next()?);
    if fields.next().is_some() {
        return None;
    }
    passes.lock().ok()?.issue(&key, peer, Instant::now())
}

fn serve_request(mut stream: TcpStream, secret: &Pass, passes: &SharedPasses) -> io::Result<()> {
    let wait = Duration::from_millis(500);
    stream.set_read_timeout(Some(wait))?;
    stream.set_write_timeout(Some(wait))?;
    let mut request = [0u8; 4096];
    let mut used = 0;
    let deadline = Instant::now() + wait;
    while !request[..used].windows(4).any(|s| s == b"\r\n\r\n") {
        if used == request.len() || Instant::now() >= deadline {
            return Err(invalid());
        }
        let count = stream.read(&mut request[used..])?;
        if count == 0 {
            return Err(invalid());
        }
        used += count;
    }
    let first_line = request[..used]
        .split(|&b| b == b'\n')
        .next()
        .unwrap_or_default();
    let pass = std::str::from_utf8(first_line)
        .ok()
        .and_then(|line| issue_request(line, secret, passes));
    if pass.is_some() && events_enabled() {
        eprintln!("[door] pass issued");
    }
    let status = if pass.is_some() {
        "200 OK"
    } else {
        "403 Forbidden"
    };
    let body = pass.unwrap_or_default();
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
            while let Some(passes) = weak.upgrade() {
                match listener.accept() {
                    Ok((stream, peer)) if peer.ip().is_loopback() => {
                        let _ = serve_request(stream, &secret, &passes);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10))
                    }
                    Err(_) => break,
                    _ => {}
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

    #[test]
    fn only_the_door_secret_can_issue_and_local_or_guest_players_cannot_receive_grants() {
        let secret = random_pass().unwrap();
        let encoded: String = secret.iter().map(|byte| format!("{byte:02x}")).collect();
        let passes = SharedPasses::default();
        let request =
            |proof: &str, ip: &str, key: &str| format!("GET /issue/{proof}/{ip}/{key} HTTP/1.1");
        // The issuer can be listening throughout a station boot. Keep players
        // in the stock waiting room until the VM can receive their handoff.
        assert!(issue_request(&request(&encoded, "192.0.2.1", "fixture"), &secret, &passes).is_none());
        passes.lock().unwrap().ready = true;
        assert!(issue_request(&request("", "192.0.2.1", "fixture"), &secret, &passes).is_none());
        let mut wrong = secret;
        wrong[31] ^= 1;
        let wrong: String = wrong.iter().map(|byte| format!("{byte:02x}")).collect();
        assert!(
            issue_request(&request(&wrong, "192.0.2.1", "fixture"), &secret, &passes).is_none()
        );
        for ip in [
            "127.0.0.1",
            "127.0.0.2",
            "::ffff:127.0.0.2",
            "::1",
            "0.0.0.0",
        ] {
            assert!(issue_request(&request(&encoded, ip, "fixture"), &secret, &passes).is_none());
        }
        assert!(
            issue_request(
                &request(&encoded, "192.0.2.1", "Guest-1234"),
                &secret,
                &passes
            )
            .is_none()
        );
        let pass = issue_request(
            &request(&encoded, "192.0.2.1", "Fixture+One"),
            &secret,
            &passes,
        )
        .unwrap();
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
