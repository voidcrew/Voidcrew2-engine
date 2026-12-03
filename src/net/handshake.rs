//! Type-0x01 version handshake, base session key and K_login (Fugue net/handshake.cpp).

use super::bytes::{le32, Writer};

/// Stock 516 client sends the extended form: proto=516, field2=276,
/// field3=<client nonce>, extra1=(build << 16) | first seq, extra2=0, then a
/// u16 tail. The server only needs the four fields kept here.
#[derive(Clone, Debug)]
pub struct Handshake {
    pub proto: u32,
    pub field2: u32,
    pub field3: u32,
    pub extra1: u32,
}

impl Handshake {
    pub fn decode(body: &[u8]) -> Option<Self> {
        if body.len() < 14 {
            return None;
        }
        let extended = body.len() >= 22;
        // encodeHandshake: proto, field2, field3, [extra1, extra2], tail (LE).
        let extra1 = if extended { le32(&body[12..16])? } else { 0 };
        Some(Self {
            proto: le32(&body[0..4])?,
            field2: le32(&body[4..8])?,
            field3: le32(&body[8..12])?,
            extra1,
        })
    }

    pub fn build(&self) -> u32 {
        self.extra1 >> 16
    }

    pub fn first_seq(&self) -> u16 {
        self.extra1 as u16
    }

    /// The stock client's extended form (extra2 = 0, tail = 0x4000).
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.u32le(self.proto).u32le(self.field2).u32le(self.field3);
        w.u32le(self.extra1).u32le(0);
        w.u16le(0x4000).finish()
    }
}

/// Base key = field3 + (field2 << 16) + proto (mod 2^32). Keys the handshake reply.
pub fn session_key(h: &Handshake) -> u32 {
    h.field3
        .wrapping_add(h.field2.wrapping_shl(16))
        .wrapping_add(h.proto)
}

/// Reply plaintext: [u32 major][u32 field2][3 flag bytes][nonce...].
pub fn make_reply_plain(major: u32, field2: u32, flags: [u8; 3], nonce: &[u8]) -> Vec<u8> {
    let mut w = Writer::with_capacity(11 + nonce.len());
    w.u32le(major).u32le(field2);
    for f in flags {
        w.u8(f);
    }
    w.raw(nonce).finish()
}

/// K_login = base + delta(nonce), where delta is the nonce word after the first
/// terminator word. No terminator, or one in the last word, gives K_login = base.
pub fn login_key(base: u32, nonce: &[u8]) -> u32 {
    let n = nonce.len() / 4;
    let mut i = 0usize;
    while i < n {
        let w = le32(&nonce[i * 4..i * 4 + 4]).unwrap_or(0);
        if (((w.wrapping_add(0x71bd632f)) >> 1) & 0x02004000) == 0 {
            break;
        }
        i += 1;
    }
    let j = i + 1;
    if j >= n {
        return base;
    }
    base.wrapping_add(le32(&nonce[j * 4..j * 4 + 4]).unwrap_or(0))
}

/// Construct a stock-shaped 36-byte nonce such that `login_key(base, nonce) == target`.
///
/// A captured 516.1667 DreamDaemon reply uses a 36-byte nonce: word 0 is not a
/// terminator, word 1 is the first terminator, and word 2 is the delta added to
/// the base key. Keeping that shape (with our own delta in word 2) is what the
/// stock client expects; Fugue's shorter test nonces are not sufficient.
pub fn nonce_for_key(base: u32, target: u32) -> Vec<u8> {
    let mut w = Writer::with_capacity(36);
    w.u32le(0x6aa2_5d88) // captured word 0 (not a terminator)
        .u32le(0x5f12_fb8b) // captured word 1 (first terminator)
        .u32le(target.wrapping_sub(base)) // word 2: K_login delta
        .u32le(0x373e_2aa6) // captured words 3..8
        .u32le(0x8116_8c55)
        .u32le(0xd2d4_7960)
        .u32le(0x497d_6f1a)
        .u32le(0x5ed9_6b5b)
        .u32le(0x8d35_8d4d)
        .finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshake_decode_extended() {
        let hs = Handshake {
            proto: 516,
            field2: 276,
            field3: 0x11223344,
            extra1: (0x0694 << 16) | 7,
        };
        let b = hs.encode();
        assert_eq!(b.len(), 22);
        let d = Handshake::decode(&b).unwrap();
        assert_eq!(d.proto, 516);
        assert_eq!(d.field2, 276);
        assert_eq!(d.field3, 0x11223344);
        assert_eq!(d.build(), 0x0694);
        assert_eq!(d.first_seq(), 7);
        assert_eq!(session_key(&hs), 0x11223344u32.wrapping_add((276u32) << 16).wrapping_add(516));
    }

    #[test]
    fn nonce_produces_target_key() {
        for base in [0u32, 1, 0x71bd632f, 0xdead_beef, u32::MAX] {
            for target in [0u32, 1, 0x1234_5678, u32::MAX] {
                let nonce = nonce_for_key(base, target);
                assert_eq!(nonce.len(), 36);
                assert_eq!(login_key(base, &nonce), target);
            }
        }
    }
}
