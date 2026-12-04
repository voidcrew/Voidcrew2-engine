//! Public world exports. The VM parks the caller and runs bounded socket I/O on a worker.
//! Numeric HTTP endpoints outside loopback require an exact operator configuration entry.
//! World Topic calls are local, with a query only.

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

const CONNECT: Duration = Duration::from_secs(2);
const TOTAL: Duration = Duration::from_secs(5);
/// Largest reply kept. A bridge reply is a few hundred bytes of JSON.
const MAX_REPLY: usize = 16 << 20;

/// A loopback HTTP server and the request path for it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Target {
    addr: SocketAddr,
    /// The URL's own `host[:port]` text, for the `Host` header.
    host: String,
    path: String,
}

/// An HTTP reply as DM sees it: the status line without the protocol version,
/// the headers with upper-case names in the order received, and the body.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Reply {
    pub(crate) status: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) content: Vec<u8>,
}

/// The loopback HTTP target `url` names, or `None` for every other address:
/// another scheme (`byond://`, `https://`), a host name other than `localhost`,
/// a literal address that is not loopback, user info, or a path that cannot go
/// on a request line. Host names are never resolved.
#[cfg(test)]
fn local_http_target(url: &str) -> Option<Target> { http_target(url, "") }

fn http_target(url: &str, allowed: &str) -> Option<Target> {
    const SCHEME: &str = "http://";
    let scheme = url.get(..SCHEME.len())?;
    if !scheme.eq_ignore_ascii_case(SCHEME) {
        return None;
    }
    let rest = &url[SCHEME.len()..];
    let (authority, path) = match rest.find(['/', '?']) {
        Some(at) => (&rest[..at], &rest[at..]),
        None => (rest, ""),
    };
    if authority.contains('@') {
        return None;
    }
    let (host, port) = if let Some(bracketed) = authority.strip_prefix('[') {
        let (host, tail) = bracketed.split_once(']')?;
        let port = match tail {
            "" => None,
            tail => Some(tail.strip_prefix(':')?),
        };
        (host, port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    let port = match port {
        Some(text) => text.parse::<u16>().ok().filter(|&port| port != 0)?,
        None => 80,
    };
    let ip = if host.eq_ignore_ascii_case("localhost") {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    } else {
        host.parse::<IpAddr>().ok()?
    };
    let addr = SocketAddr::new(ip, port);
    if !ip.is_loopback() && !allowed.split(',').any(|s| s.trim().parse::<SocketAddr>() == Ok(addr)) {
        return None;
    }
    // A space or control character would end the request line early.
    if path.bytes().any(|b| b <= b' ' || b == 0x7f) {
        return None;
    }
    let path = if path.starts_with('/') { path.to_owned() } else { format!("/{path}") };
    Some(Target { addr, host: authority.to_owned(), path })
}

pub(crate) enum Request {
    Http(Target),
    Topic { addr: SocketAddr, query: String },
}

pub(crate) enum ResultBody {
    Http(Reply),
    Number(f32),
    Text(String),
}

impl Request {
    pub(crate) fn parse(url: &str, allowed: &str) -> Option<Self> {
        if let Some(rest) = url.strip_prefix("byond://") {
            let (authority, query) = rest.split_once('?')?;
            let target = http_target(&format!("http://{authority}"), "")?;
            if authority.contains('/') || query.len() > 2048 || query.contains('\0') {
                return None;
            }
            return Some(Self::Topic { addr: target.addr, query: query.into() });
        }
        http_target(url, allowed).map(Self::Http)
    }

    pub(crate) fn fetch(self, source_port: u16) -> Option<ResultBody> {
        match self {
            Self::Http(target) => Some(ResultBody::Http(get(&target).unwrap_or_else(|| Reply {
                status: "0 (null)".to_owned(), headers: Vec::new(), content: Vec::new(),
            }))),
            Self::Topic { addr, query } => {
                let mut body = vec![0]; // public Topic query
                body.extend_from_slice(&u32::from(source_port).to_le_bytes());
                body.extend_from_slice(query.as_bytes());
                body.push(0);
                let mut peer = TcpStream::connect_timeout(&addr, CONNECT).ok()?;
                peer.set_write_timeout(Some(CONNECT)).ok()?;
                let frame = crate::net::frame::encode_frame(0x83, &body)?;
                peer.write_all(&frame).ok()?;
                let deadline = Instant::now() + TOTAL;
                let mut read = |mut buf: &mut [u8]| -> Option<()> {
                    while !buf.is_empty() {
                        peer.set_read_timeout(Some(deadline.checked_duration_since(Instant::now())?)).ok()?;
                        let n = peer.read(buf).ok()?;
                        if n == 0 { return None; }
                        buf = &mut buf[n..];
                    }
                    Some(())
                };
                let mut header = [0; 4];
                read(&mut header)?;
                if header[..2] != [0, 0x83] { return None; }
                let mut payload = vec![0; usize::from(u16::from_be_bytes([header[2], header[3]]))];
                read(&mut payload)?;
                match payload.split_first()? {
                    (0x2a, n) => Some(ResultBody::Number(f32::from_le_bytes(n.try_into().ok()?))),
                    (6, bytes) => Some(ResultBody::Text(bytes.strip_suffix(&[0])?.iter().copied().map(char::from).collect())),
                    _ => None,
                }
            }
        }
    }
}

/// Send the GET and read the reply. `None` when the server cannot be reached,
/// does not finish in `TOTAL`, or does not answer with HTTP.
pub(crate) fn get(target: &Target) -> Option<Reply> {
    let deadline = Instant::now() + TOTAL;
    let mut stream = TcpStream::connect_timeout(&target.addr, CONNECT).ok()?;
    stream.set_write_timeout(Some(CONNECT)).ok()?;
    let request = format!(
        "GET {} HTTP/1.0\r\nHost: {}\r\nConnection: close\r\n\r\n",
        target.path, target.host
    );
    stream.write_all(request.as_bytes()).ok()?;
    let mut raw = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let left = deadline.checked_duration_since(Instant::now()).filter(|left| !left.is_zero())?;
        stream.set_read_timeout(Some(left)).ok()?;
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&chunk[..n]);
                if raw.len() > MAX_REPLY {
                    return None;
                }
                if has_whole_body(&raw) {
                    break;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    parse_reply(&raw)
}

/// Where the header block ends: `(head, body)`.
fn split_head(raw: &[u8]) -> Option<(&str, &[u8])> {
    let end = raw.windows(4).position(|window| window == b"\r\n\r\n")?;
    Some((std::str::from_utf8(&raw[..end]).ok()?, &raw[end + 4..]))
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.split("\r\n").skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

fn is_chunked(head: &str) -> bool {
    header(head, "Transfer-Encoding").is_some_and(|value| value.eq_ignore_ascii_case("chunked"))
}

fn content_length(head: &str) -> Option<usize> {
    header(head, "Content-Length")?.parse().ok()
}

/// Whether a server that keeps the connection open has already sent it all.
fn has_whole_body(raw: &[u8]) -> bool {
    let Some((head, body)) = split_head(raw) else { return false };
    if is_chunked(head) {
        // Once a final chunk (and any trailers) is present, the peer may keep the socket open.
        body.ends_with(b"\r\n\r\n") && dechunk(body).is_some()
    } else {
        content_length(head).is_some_and(|length| body.len() >= length)
    }
}

/// Parse a whole HTTP reply. A body shorter than its `Content-Length`, or a
/// chunked body without its final chunk, is not a reply.
pub(crate) fn parse_reply(raw: &[u8]) -> Option<Reply> {
    let (head, body) = split_head(raw)?;
    let status_line = head.split("\r\n").next()?;
    let code = status_line.strip_prefix("HTTP/")?.split_ascii_whitespace().nth(1)?.parse::<u16>().ok()?;
    // The stock HTTP backend reports its numeric code without a reason string.
    let status = format!("{code} (null)");
    let headers = head.split("\r\n").skip(1)
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_uppercase(), value.trim().to_owned()))
        .collect();
    let content = if is_chunked(head) {
        dechunk(body)?
    } else {
        match content_length(head) {
            Some(length) => body.get(..length)?.to_vec(),
            None => body.to_vec(),
        }
    };
    Some(Reply { status, headers, content })
}

fn dechunk(mut body: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = body.windows(2).position(|window| window == b"\r\n")?;
        let line = std::str::from_utf8(&body[..line_end]).ok()?;
        let size = usize::from_str_radix(line.split(';').next()?.trim(), 16).ok()?;
        body = &body[line_end + 2..];
        if size == 0 {
            return (body.starts_with(b"\r\n") || body.windows(4).any(|end| end == b"\r\n\r\n")).then_some(out);
        }
        let (chunk, tail) = body.split_at_checked(size)?;
        out.extend_from_slice(chunk);
        body = tail.strip_prefix(b"\r\n")?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn target(url: &str) -> Option<(String, String, String)> {
        local_http_target(url).map(|t| (t.addr.to_string(), t.host, t.path))
    }

    #[test]
    fn only_plain_http_to_this_machine_is_a_target() {
        let hit = |addr: &str, host: &str, path: &str| Some((addr.to_owned(), host.to_owned(), path.to_owned()));
        assert_eq!(target("http://127.0.0.1:5000/Bridge?data=%7b%7d"),
            hit("127.0.0.1:5000", "127.0.0.1:5000", "/Bridge?data=%7b%7d"));
        assert_eq!(target("HTTP://LocalHost:29601"), hit("127.0.0.1:29601", "LocalHost:29601", "/"));
        assert_eq!(target("http://127.9.9.9?x=1"), hit("127.9.9.9:80", "127.9.9.9", "/?x=1"));
        assert_eq!(target("http://[::1]:8080/a"), hit("[::1]:8080", "[::1]:8080", "/a"));
        let configured = "192.0.2.4:8080";
        assert!(http_target("http://192.0.2.4:8080/bridge", configured).is_some());
        assert!(http_target("http://192.0.2.4/bridge", configured).is_none());
        assert!(Request::parse("byond://192.0.2.4:8080?ping", configured).is_none());
        // Names are never resolved, including when an IP is configured.
        for url in [
            "http://byond.com/members/somebody?format=text",
            "http://www.byond.com/games/hub?format=text&command=view_medals",
            "http://hub.byond.com/",
            "http://192.168.1.10:5000/Bridge",
            "http://8.8.8.8/",
            "http://example.org/",
            "http://localhost.example.org/",
            "http://127.0.0.1.example.org/",
            "http://user@127.0.0.1/",
            "http://127.0.0.1@example.org/",
            "https://127.0.0.1/",
            "byond://127.0.0.1:1337?ping",
            "127.0.0.1:5000/Bridge",
            "http://127.0.0.1:0/",
            "http://127.0.0.1:99999/",
            "http://[::1]x/",
            "http://127.0.0.1/a b",
            "http://127.0.0.1/a\r\nHost: example.org",
            "http://",
            "",
        ] {
            assert_eq!(target(url), None, "{url:?}");
        }
    }

    #[test]
    fn a_reply_becomes_status_upper_case_headers_and_content() {
        let reply = parse_reply(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\ncontent-length: 2\r\n\r\n{}extra").unwrap();
        assert_eq!(reply.status, "200 (null)");
        assert_eq!(reply.headers, vec![
            ("CONTENT-TYPE".to_owned(), "application/json".to_owned()),
            ("CONTENT-LENGTH".to_owned(), "2".to_owned()),
        ]);
        assert_eq!(reply.content, b"{}");
        // No length: the body is everything up to the close.
        let open = parse_reply(b"HTTP/1.0 404 Not Found\r\n\r\ngone").unwrap();
        assert_eq!((open.status.as_str(), open.content.as_slice()), ("404 (null)", &b"gone"[..]));
        let chunked = parse_reply(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x=y\r\nde\r\n0\r\n\r\n").unwrap();
        assert_eq!(chunked.content, b"abcde");
        // Cut short, or not HTTP at all.
        assert_eq!(parse_reply(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nabc"), None);
        assert_eq!(parse_reply(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n"), None);
        assert_eq!(parse_reply(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n"), None);
        assert_eq!(parse_reply(b"hello\r\n\r\n"), None);
    }

    /// A loopback listener on the first free port of `ports`. The two tests
    /// below take separate halves of 29620-29639 so neither can meet the other.
    fn listener(ports: std::ops::Range<u16>) -> TcpListener {
        ports.clone()
            .find_map(|port| TcpListener::bind((Ipv4Addr::LOCALHOST, port)).ok())
            .unwrap_or_else(|| panic!("no free loopback port in {ports:?}"))
    }

    #[test]
    fn get_sends_one_request_and_reads_the_reply_from_a_local_server() {
        let listener = listener(29620..29630);
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut peer, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                assert_eq!(peer.read(&mut byte).unwrap(), 1);
                request.push(byte[0]);
            }
            // The connection stays open: the length alone ends the reply.
            peer.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 5\r\n\r\nhello").unwrap();
            let mut rest = Vec::new();
            let _ = peer.read_to_end(&mut rest);
            String::from_utf8(request).unwrap()
        });
        let target = local_http_target(&format!("http://127.0.0.1:{port}/Bridge?data=1")).unwrap();
        let reply = get(&target).unwrap();
        assert_eq!(reply.status, "200 (null)");
        assert_eq!(reply.content, b"hello");
        assert_eq!(
            server.join().unwrap(),
            format!("GET /Bridge?data=1 HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n")
        );
    }

    #[test]
    fn get_is_none_when_nothing_listens() {
        // Bind, note the port, and close it again: nothing listens there now.
        let port = listener(29630..29640).local_addr().unwrap().port();
        let target = local_http_target(&format!("http://127.0.0.1:{port}/")).unwrap();
        match Request::Http(target).fetch(0) {
            Some(ResultBody::Http(reply)) => {
                assert_eq!(reply.status, "0 (null)");
                assert!(reply.headers.is_empty() && reply.content.is_empty());
            }
            _ => panic!("a refused HTTP connection still returns an HTTP result to DM"),
        }
    }
}
