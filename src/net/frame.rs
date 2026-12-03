//! Wire framing (see Fugue net/frame.cpp).

use super::bytes::{be16, be32, Writer};

pub const K_EXT_TYPE: u16 = 0x00a0;
pub const K_MAX_SHORT_PAYLOAD: usize = 0xffff;
pub const K_MAX_EXT_PAYLOAD: usize = 0xffffff;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub typ: u16,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn new(typ: u16, payload: Vec<u8>) -> Self {
        Self { typ, payload }
    }
}

/// Inspect the frame header at the front of `d` without allocating or waiting
/// for the payload.
/// - `Ok(None)`: not enough bytes yet to read the full header (4, or 10 for
///   extended frames).
/// - `Ok(Some((typ, hdr_len, payload_len)))`: complete header parsed.
/// - `Err(_)`: invalid header (e.g. extended length above `K_MAX_EXT_PAYLOAD`).
pub fn peek_frame_header(d: &[u8]) -> Result<Option<(u16, usize, usize)>, String> {
    if d.len() < 4 {
        return Ok(None);
    }
    let mut typ = be16(&d[0..2]).unwrap();
    let mut len = be16(&d[2..4]).unwrap() as usize;
    let mut hdr = 4usize;
    if typ == K_EXT_TYPE && len >= 6 {
        if d.len() < 10 {
            return Ok(None);
        }
        typ = be16(&d[4..6]).unwrap();
        len = be32(&d[6..10]).unwrap() as usize;
        if len > K_MAX_EXT_PAYLOAD {
            return Err("extended payload exceeds 0xffffff".into());
        }
        hdr = 10;
    }
    hdr.checked_add(len).ok_or_else(|| "frame too large".to_string())?;
    Ok(Some((typ, hdr, len)))
}

/// Parse one frame from the front of `d`, rejecting any header announcing a
/// payload larger than `max_payload` before waiting for the body.
/// `Ok(None)` means more bytes are needed; an error means the stream is unusable.
pub fn parse_frame_with_limit(
    d: &[u8],
    max_payload: Option<usize>,
) -> Result<Option<(Frame, usize)>, String> {
    let Some((typ, hdr, len)) = peek_frame_header(d)? else {
        return Ok(None);
    };
    if let Some(limit) = max_payload
        && len > limit
    {
        return Err(format!("frame payload {len} exceeds limit {limit}"));
    }
    let end = hdr + len;
    if d.len() < end {
        return Ok(None);
    }
    Ok(Some((Frame::new(typ, d[hdr..end].to_vec()), end)))
}

/// Parse one frame from the front of `d` with only the wire protocol maximum.
/// `Ok(None)` means more bytes are needed; an error means the stream is unusable.
#[allow(dead_code)]
pub fn parse_frame(d: &[u8]) -> Result<Option<(Frame, usize)>, String> {
    parse_frame_with_limit(d, None)
}

/// Encode one frame (short form, or the 0x00a0 escape above 0xffff bytes).
pub fn encode_frame(typ: u16, payload: &[u8]) -> Option<Vec<u8>> {
    if payload.len() > K_MAX_EXT_PAYLOAD {
        return None;
    }
    let mut w = Writer::new();
    if payload.len() > K_MAX_SHORT_PAYLOAD {
        w.u16be(K_EXT_TYPE).u16be(6).u16be(typ).u32be(payload.len() as u32);
    } else {
        w.u16be(typ).u16be(payload.len() as u16);
    }
    w.raw(payload);
    Some(w.finish())
}

/// c2s: seq(2 BE) ++ encodeFrame(type, encryptBody(plainBody, key)).
#[cfg(test)]
pub fn encode_c2s(seq: u16, typ: u16, plain: &[u8], key: u32) -> Option<Vec<u8>> {
    use super::cipher::encrypt_body;
    let body = encrypt_body(plain, key);
    let frame = encode_frame(typ, &body)?;
    let mut out = Vec::with_capacity(2 + frame.len());
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&frame);
    Some(out)
}

/// Incremental stream reader: feed arbitrary chunks, pull whole frames.
#[derive(Default)]
pub struct FrameReader {
    pub buf: Vec<u8>,
    pub pos: usize,
    pub error: Option<String>,
    /// Optional cap on a frame's declared payload length. Checked against the
    /// header before buffering or waiting for the body.
    pub max_payload: Option<usize>,
}

impl FrameReader {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn set_max_payload(&mut self, max_payload: Option<usize>) {
        self.max_payload = max_payload;
    }
    pub fn max_payload(&self) -> Option<usize> {
        self.max_payload
    }
    pub fn feed(&mut self, chunk: &[u8]) {
        // Compact consumed bytes when the unread tail is small relative to the buffer.
        if self.pos > 0 && self.pos * 2 >= self.buf.len() {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        self.buf.extend_from_slice(chunk);
    }
    /// Check the incoming header against `max_payload` before copying `chunk`
    /// into `self.buf`. Rejects oversized headers immediately with nothing
    /// buffered.
    #[allow(dead_code)]
    pub fn feed_checked(&mut self, chunk: &[u8]) -> Result<(), String> {
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        let existing = &self.buf[self.pos..];
        let mut hdr = [0u8; 10];
        let take_existing = existing.len().min(hdr.len());
        hdr[..take_existing].copy_from_slice(&existing[..take_existing]);
        let take_chunk = chunk.len().min(hdr.len() - take_existing);
        hdr[take_existing..take_existing + take_chunk].copy_from_slice(&chunk[..take_chunk]);
        let total = take_existing + take_chunk;
        match peek_frame_header(&hdr[..total]) {
            Ok(Some((_, _, len)))
                if self.max_payload.is_some_and(|limit| len > limit) =>
            {
                let limit = self.max_payload.unwrap();
                let e = format!("frame payload {len} exceeds limit {limit}");
                self.error = Some(e.clone());
                self.buf.clear();
                self.pos = 0;
                return Err(e);
            }
            Ok(_) => {}
            Err(e) => {
                self.error = Some(e.clone());
                self.buf.clear();
                self.pos = 0;
                return Err(e);
            }
        }
        self.feed(chunk);
        Ok(())
    }
    pub fn buffered(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }
    pub fn next(&mut self) -> Result<Option<Frame>, String> {
        if self.error.is_some() {
            return Err(self.error.clone().unwrap_or_default());
        }
        match parse_frame_with_limit(&self.buf[self.pos..], self.max_payload) {
            Ok(Some((f, used))) => {
                self.pos += used;
                Ok(Some(f))
            }
            Ok(None) => Ok(None),
            Err(e) => {
                self.error = Some(e.clone());
                Err(e)
            }
        }
    }
}

/// How to interpret the next c2s frame. The very first handshake is an ordinary
/// frame; after that every client frame is prefixed with a 2-byte big-endian seq.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum C2sMode {
    #[default]
    Initial,
    Sequenced,
}

/// Incremental reader for client-to-server frames.
#[derive(Default)]
pub struct C2sFrameReader {
    pub inner: FrameReader,
    pub mode: C2sMode,
}

impl C2sFrameReader {
    pub fn new() -> Self {
        Self { inner: FrameReader::new(), mode: C2sMode::Initial }
    }
    pub fn set_mode(&mut self, mode: C2sMode) {
        self.mode = mode;
    }
    pub fn set_max_payload(&mut self, max_payload: Option<usize>) {
        self.inner.set_max_payload(max_payload);
    }
    pub fn max_payload(&self) -> Option<usize> {
        self.inner.max_payload()
    }
    pub fn buffered(&self) -> usize {
        self.inner.buffered()
    }
    #[allow(dead_code)]
    pub fn feed(&mut self, chunk: &[u8]) {
        self.inner.feed(chunk);
    }
    /// Check the next c2s frame header (accounting for the 2-byte sequence
    /// prefix in `Sequenced` mode) before copying `chunk` into the buffer.
    pub fn feed_checked(&mut self, chunk: &[u8]) -> Result<(), String> {
        if let Some(e) = &self.inner.error {
            return Err(e.clone());
        }
        let prefix = match self.mode {
            C2sMode::Initial => 0usize,
            C2sMode::Sequenced => 2usize,
        };
        let existing = &self.inner.buf[self.inner.pos..];
        let mut hdr = [0u8; 12];
        let need = prefix + 10;
        let take_existing = existing.len().min(need);
        hdr[..take_existing].copy_from_slice(&existing[..take_existing]);
        let take_chunk = chunk.len().min(need - take_existing);
        hdr[take_existing..take_existing + take_chunk].copy_from_slice(&chunk[..take_chunk]);
        let total = take_existing + take_chunk;
        if total >= prefix {
            match peek_frame_header(&hdr[prefix..total]) {
                Ok(Some((_, _, len)))
                    if self.inner.max_payload.is_some_and(|limit| len > limit) =>
                {
                    let limit = self.inner.max_payload.unwrap();
                    let e = format!("frame payload {len} exceeds limit {limit}");
                    self.inner.error = Some(e.clone());
                    self.inner.buf.clear();
                    self.inner.pos = 0;
                    return Err(e);
                }
                Ok(_) => {}
                Err(e) => {
                    self.inner.error = Some(e.clone());
                    self.inner.buf.clear();
                    self.inner.pos = 0;
                    return Err(e);
                }
            }
        }
        self.inner.feed(chunk);
        Ok(())
    }
    /// Returns `(seq, frame)`; `seq` is 0 for the unsequenced first handshake.
    /// `frame.payload` is still ciphered (under K_login after the handshake).
    pub fn next(&mut self) -> Result<Option<(u16, Frame)>, String> {
        if self.mode == C2sMode::Initial {
            return Ok(self.inner.next()?.map(|f| (0u16, f)));
        }
        if self.inner.error.is_some() {
            return Err(self.inner.error.clone().unwrap_or_default());
        }
        if self.inner.buffered() < 2 {
            return Ok(None);
        }
        let start = self.inner.pos;
        let seq = be16(&self.inner.buf[start..start + 2]).unwrap();
        match parse_frame_with_limit(&self.inner.buf[start + 2..], self.inner.max_payload) {
            Ok(Some((f, used))) => {
                self.inner.pos = start + 2 + used;
                Ok(Some((seq, f)))
            }
            Ok(None) => Ok(None),
            Err(e) => {
                self.inner.error = Some(e.clone());
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_frame_roundtrip() {
        let f = encode_frame(0x00a7, b"abc").unwrap();
        assert_eq!(f, vec![0x00, 0xa7, 0x00, 0x03, b'a', b'b', b'c']);
        let (parsed, used) = parse_frame(&f).unwrap().unwrap();
        assert_eq!(parsed.typ, 0x00a7);
        assert_eq!(parsed.payload, b"abc");
        assert_eq!(used, f.len());
    }

    #[test]
    fn extended_frame_roundtrip() {
        let payload = vec![0x5a; 0x10000];
        let f = encode_frame(0x009f, &payload).unwrap();
        assert_eq!(&f[0..10], &[0x00, 0xa0, 0x00, 0x06, 0x00, 0x9f, 0x00, 0x01, 0x00, 0x00]);
        let (parsed, used) = parse_frame(&f).unwrap().unwrap();
        assert_eq!(parsed.typ, 0x009f);
        assert_eq!(parsed.payload, payload);
        assert_eq!(used, f.len());
    }

    #[test]
    fn incomplete_then_complete() {
        let mut r = FrameReader::new();
        r.feed(&[0x00, 0x01]);
        assert!(r.next().unwrap().is_none());
        r.feed(&[0x00, 0x02, 0xaa, 0xbb]);
        let f = r.next().unwrap().unwrap();
        assert_eq!(f.typ, 1);
        assert_eq!(f.payload, vec![0xaa, 0xbb]);
        assert!(r.next().unwrap().is_none());
    }

    #[test]
    fn c2s_reader_strips_sequence() {
        let bytes = encode_c2s(7, 0x001a, b"abc", 0x1234).unwrap();
        let mut r = C2sFrameReader::new();
        r.set_mode(C2sMode::Sequenced);
        r.feed(&bytes);
        let (seq, f) = r.next().unwrap().unwrap();
        assert_eq!(seq, 7);
        assert_eq!(f.typ, 0x001a);
        assert_eq!(f.payload.len(), b"abc".len() + 1);
        assert!(super::super::cipher::decrypt_body(&f.payload, 0x1234).unwrap() == b"abc");
        assert!(r.next().unwrap().is_none());
    }

    #[test]
    fn c2s_reader_handles_extended_and_split_frames() {
        let plain = vec![0x5a; 0x10000];
        let bytes = encode_c2s(9, 0x009f, &plain, 0).unwrap();
        let mut r = C2sFrameReader::new();
        r.set_mode(C2sMode::Sequenced);
        for chunk in bytes.chunks(1000) {
            r.feed(chunk);
            if let Some((seq, f)) = r.next().unwrap() {
                assert_eq!(seq, 9);
                assert_eq!(f.typ, 0x009f);
                assert_eq!(super::super::cipher::decrypt_body(&f.payload, 0).unwrap(), plain);
                break;
            }
        }
    }

    #[test]
    fn c2s_reader_rejects_oversized_header_before_buffering_payload() {
        // Short header announcing 4097 bytes (1 byte over 4 KiB), no body sent yet.
        let mut r = C2sFrameReader::new();
        r.set_max_payload(Some(4096));
        assert!(r.feed_checked(&[0x00, 0x01, 0x10, 0x01]).is_err());
        assert_eq!(r.buffered(), 0, "oversized header must not buffer anything");
        assert!(r.next().is_err());

        // Short header + trailing payload in one chunk: still buffers nothing.
        let mut r = C2sFrameReader::new();
        r.set_max_payload(Some(4096));
        let mut burst = vec![0x00, 0x01, 0x10, 0x01];
        burst.extend(vec![0xaa; 2000]);
        assert!(r.feed_checked(&burst).is_err());
        assert_eq!(r.buffered(), 0);

        // Extended header announcing 16 MiB (0xffffff): rejected as soon as byte 10 arrives.
        let mut r = C2sFrameReader::new();
        r.set_max_payload(Some(4096));
        let ext_hdr = [0x00, 0xa0, 0x00, 0x06, 0x00, 0x01, 0x00, 0xff, 0xff, 0xff];
        assert!(r.feed_checked(&ext_hdr[..6]).is_ok());
        assert!(r.feed_checked(&ext_hdr[6..]).is_err());
        assert_eq!(r.buffered(), 0);

        // Sequenced mode (post-handshake, pre-admission) rejects oversized header too.
        let mut r = C2sFrameReader::new();
        r.set_mode(C2sMode::Sequenced);
        r.set_max_payload(Some(4096));
        assert!(r.feed_checked(&[0x00, 0x07, 0x00, 0x1a, 0x10, 0x01]).is_err());
        assert_eq!(r.buffered(), 0);

        // Exact 4096-byte payload succeeds; lifting the limit (WP-111 hook) allows larger frames.
        let mut r = C2sFrameReader::new();
        r.set_max_payload(Some(4096));
        let exact = encode_frame(0x0001, &vec![0x42; 4096]).unwrap();
        assert!(r.feed_checked(&exact).is_ok());
        let (_, f) = r.next().unwrap().unwrap();
        assert_eq!(f.payload.len(), 4096);

        r.set_max_payload(None);
        let big = encode_frame(0x003c, &vec![0x5a; 8192]).unwrap();
        assert!(r.feed_checked(&big).is_ok());
        let (_, f) = r.next().unwrap().unwrap();
        assert_eq!(f.payload.len(), 8192);
    }
}
