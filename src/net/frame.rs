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

/// Parse one complete frame after its header.
pub fn parse_frame(d: &[u8]) -> Result<Option<(Frame, usize)>, String> {
    let Some((typ, hdr, len)) = peek_frame_header(d)? else { return Ok(None) };
    let end = hdr.checked_add(len).ok_or_else(|| "frame too large".to_string())?;
    if d.len() < end {
        return Ok(None);
    }
    Ok(Some((Frame::new(typ, d[hdr..end].to_vec()), end)))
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
}

impl FrameReader {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn feed(&mut self, chunk: &[u8]) {
        // Compact consumed bytes when the unread tail is small relative to the buffer.
        if self.pos > 0 && self.pos * 2 >= self.buf.len() {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        self.buf.extend_from_slice(chunk);
    }
    pub fn buffered(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }
    pub fn next(&mut self) -> Result<Option<Frame>, String> {
        if self.error.is_some() {
            return Err(self.error.clone().unwrap_or_default());
        }
        match parse_frame(&self.buf[self.pos..]) {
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
    pub fn feed(&mut self, chunk: &[u8]) {
        self.inner.feed(chunk);
    }
    pub fn header(&self) -> Result<Option<(u16, usize, usize)>, String> {
        let prefix = if self.mode == C2sMode::Sequenced { 2 } else { 0 };
        peek_frame_header(self.inner.buf.get(self.inner.pos + prefix..).unwrap_or_default())
    }

    /// Returns `(seq, frame)`; `seq` is 0 for the unsequenced first handshake.
    /// `frame.payload` is still ciphered (under K_login after the handshake).
    pub fn next(&mut self) -> Result<Option<(u16, Frame)>, String> {
        if self.mode == C2sMode::Initial {
            return Ok(self.inner.next()?.map(|f| (0u16, f)));
        }
        if self.inner.buffered() < 2 {
            return Ok(None);
        }
        let start = self.inner.pos;
        let seq = be16(&self.inner.buf[start..start + 2]).unwrap();
        match parse_frame(&self.inner.buf[start + 2..])? {
            Some((f, used)) => {
                self.inner.pos = start + 2 + used;
                Ok(Some((seq, f)))
            }
            None => Ok(None),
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
}
