//! Resource ids, resource payload cipher, gzip bundles and 0x009f packets
//! (Fugue net/resource.cpp, net/respump.cpp, net/inflate.cpp).

use super::bytes::{le32, Writer};

// Table n is the remainder for one input byte followed by n zero bytes.
const XFER_TABLE: [[u32; 256]; 4] = {
    let mut tables = [[0; 256]; 4];
    let mut byte = 0;
    while byte < 256 {
        let mut crc = (byte as u32) << 24;
        let mut bit = 0;
        while bit < 8 {
            crc = (crc << 1) ^ if crc >> 31 != 0 { 0xaf } else { 0 };
            bit += 1;
        }
        tables[0][byte] = crc;
        byte += 1;
    }
    let mut n = 1;
    while n < tables.len() {
        let mut byte = 0;
        while byte < 256 {
            let crc = tables[n - 1][byte];
            tables[n][byte] = (crc << 8) ^ tables[0][(crc >> 24) as usize];
            byte += 1;
        }
        n += 1;
    }
    tables
};

/// CRC-32/XFER, poly 0xAF, init 0xFFFFFFFF, no reflection, no final XOR.
pub fn res_id(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    let (words, tail) = data.as_chunks::<4>();
    for &word in words {
        let [a, b, c, d] = (crc ^ u32::from_be_bytes(word)).to_be_bytes();
        crc = XFER_TABLE[3][a as usize] ^ XFER_TABLE[2][b as usize]
            ^ XFER_TABLE[1][c as usize] ^ XFER_TABLE[0][d as usize];
    }
    for &byte in tail {
        crc = (crc << 8) ^ XFER_TABLE[0][((crc >> 24) as u8 ^ byte) as usize];
    }
    crc
}

/// Thomas Wang 32-bit integer hash (the resource payload cipher's feedback).
#[cfg(test)]
pub fn wang_hash32(mut k: u32) -> u32 {
    k = k.wrapping_add(0x7ed55d16).wrapping_add(k << 12);
    k = (k ^ 0xc761c23c) ^ (k >> 19);
    k = k.wrapping_add(0x165667b1).wrapping_add(k << 5);
    k = k.wrapping_add(0xd3a2646c) ^ (k << 9);
    k = k.wrapping_add(0xfd7046c5).wrapping_add(k << 3);
    (k ^ 0xb55a4f09) ^ (k >> 16)
}

/// Length-preserving resource payload cipher. Both directions feed the CIPHERTEXT
/// byte back into the state, so encode/decode differ only in which buffer is XORed.
#[cfg(test)]
pub fn encode_resource(src: &[u8], id: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len());
    let mut s = id;
    for &b in src {
        let c = b ^ (s as u8);
        out.push(c);
        s = wang_hash32((c as u32).wrapping_add(s));
    }
    out
}

#[cfg(test)]
pub fn decode_resource(wire: &[u8], id: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(wire.len());
    let mut s = id;
    for &c in wire {
        out.push(c ^ (s as u8));
        s = wang_hash32((c as u32).wrapping_add(s));
    }
    out
}

/// Standard gzip CRC-32 (poly 0xEDB88320), required by Fugue's gunzip.
fn gzip_crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

/// A valid gzip stream using DEFLATE "stored" (uncompressed) blocks. Fugue's
/// inflater supports block type 0, so no compressor dependency is needed.
pub fn gzip_stored(data: &[u8]) -> Vec<u8> {
    let mut w = Writer::with_capacity(data.len() + 64);
    // gzip header: magic, deflate, no flags, mtime=0, XFL=0, OS=255 (unknown).
    w.raw(&[0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0, 0xff]);
    if data.is_empty() {
        w.raw(&[0x01, 0x00, 0x00, 0xff, 0xff]); // final empty stored block
    } else {
        let mut off = 0usize;
        while off < data.len() {
            let n = (data.len() - off).min(0xffff);
            let last = off + n == data.len();
            w.u8(if last { 1 } else { 0 }); // BFINAL=last, BTYPE=00
            w.u16le(n as u16).u16le(!(n as u16));
            w.raw(&data[off..off + n]);
            off += n;
        }
    }
    w.u32le(gzip_crc32(data)).u32le(data.len() as u32).finish()
}

/// One record inside a load_rsc gzip bundle:
///   [rl u32][0x01], then rl bytes of [1][id u32][8 pad][size u32][name\0][file bytes].
fn bundle_record(id: u32, name: &str, data: &[u8]) -> Vec<u8> {
    let mut r = Vec::with_capacity(17 + name.len() + 1 + data.len());
    r.push(1);
    r.extend_from_slice(&id.to_le_bytes());
    r.extend_from_slice(&[0u8; 8]);
    r.extend_from_slice(&(data.len() as u32).to_le_bytes());
    r.extend_from_slice(name.as_bytes());
    r.push(0);
    r.extend_from_slice(data);
    let mut w = Writer::with_capacity(5 + r.len());
    w.u32le(r.len() as u32).u8(1).raw(&r);
    w.finish()
}

#[derive(Clone, Debug)]
pub struct BundleFile {
    pub id: u32,
    pub name: String,
    pub data: Vec<u8>,
}

/// Build a gzipped bundle holding one record per declared resource.
pub fn build_bundle(files: &[BundleFile]) -> Vec<u8> {
    let mut plain = Vec::new();
    for f in files {
        plain.extend_from_slice(&bundle_record(f.id, &f.name, &f.data));
    }
    gzip_stored(&plain)
}

/// 0x009f DATA packet (packet >= 1), with the already-enciphered payload.
pub fn make_data(rid: u32, pkt: u32, total: u32, offset: u32, payload: &[u8]) -> Vec<u8> {
    let mut w = Writer::with_capacity(20 + payload.len());
    w.u32le(rid).u32le(0xffff_ffff).u32le(pkt).u32le(total).u32le(offset);
    w.raw(payload);
    w.finish()
}

/// c2s pull for the next packet of a `load_rsc` bundle.
#[cfg(test)]
pub fn make_pull(rid: u32, next_pkt: u32) -> Vec<u8> {
    let mut w = Writer::with_capacity(13);
    w.u32le(rid).u32le(0xffff_ffff).u8(0).u32le(next_pkt);
    w.finish()
}

/// Uncompressed size of a `build_bundle` payload, used by the stock bundle
/// offer's size field.
pub fn bundle_plain_size(files: &[BundleFile]) -> usize {
    // Each record is [rl u32][flag u8] + [1][id u32][8 pad][size u32][name\0][data],
    // i.e. 23 + name + data bytes. The old 22-byte count omitted the leading
    // record-type byte and made the client keep pulling past the final packet.
    files.iter().map(|f| 23 + f.name.len() + f.data.len()).sum()
}

/// Stock `load_rsc` offer. Unlike a single-file offer it has name
/// `resources`, `##action=load_rsc` params, kind 10, and a trailing
/// `[01 u8][compressed_size u32]` after the params.
pub fn make_bundle_offer(
    rid: u32,
    total: u32,
    plain_size: u32,
    compressed_size: u32,
) -> Vec<u8> {
    let mut w = Writer::with_capacity(48);
    w.u32le(rid)
        .u32le(0xffff_ffff)
        .u32le(0)
        .u32le(total)
        .u8(1)
        .u32le(plain_size)
        .u8(10);
    w.cstr("resources").cstr("##action=load_rsc");
    w.u8(1).u32le(compressed_size);
    w.finish()
}

/// One resource extracted from a DreamMaker `.rsc` archive.
#[derive(Clone, Debug)]
pub struct RscResource {
    pub id: u32,
    pub kind: u8,
    pub name: String,
    pub data: Vec<u8>,
}

/// Parse a BYOND `.rsc` archive.
///
/// Every chunk is `[rl u32][marker u8][rl inner bytes]`. Marker 1 starts a
/// named resource: `[kind u8][id u32][8 timestamp bytes][size u32][name\0][file bytes]`.
/// Marker 0 is a free/deleted chunk whose payload is stale; skip it. `rl`
/// covers only the inner bytes, so a chunk advances `5 + rl`.
pub fn parse_rsc(data: &[u8]) -> Result<Vec<RscResource>, String> {
    let mut out: Vec<RscResource> = Vec::new();
    let mut p = 0usize;
    while p < data.len() {
        if p + 5 > data.len() {
            return Err(format!("truncated rsc record header at 0x{p:x}"));
        }
        let rl = le32(&data[p..p + 4]).ok_or("bad rsc length")? as usize;
        let marker = data[p + 4];
        let inner_end = p + 5 + rl;
        if inner_end > data.len() {
            return Err(format!("truncated rsc record at 0x{p:x} (marker={marker:#04x}, rl={rl})"));
        }
        let inner = &data[p + 5..inner_end];
        match marker {
            0 => { /* free/deleted chunk: skip its stale payload */ }
            1 => {
                if rl < 18 {
                    return Err(format!("short rsc record at 0x{p:x} (rl={rl})"));
                }
                let kind = inner[0];
                let id = le32(&inner[1..5]).ok_or("bad rsc id")?;
                let size = le32(&inner[13..17]).ok_or("bad rsc size")? as usize;
                let name_len = inner[17..].iter().position(|&b| b == 0).ok_or("unterminated rsc name")?;
                let name = String::from_utf8_lossy(&inner[17..17 + name_len]).into_owned();
                let data_at = 17 + name_len + 1;
                let data_end = data_at.checked_add(size).ok_or("rsc size overflow")?;
                if data_end > inner.len() {
                    return Err(format!("rsc record {name:?} truncated"));
                }
                out.push(RscResource {
                    id,
                    kind,
                    name,
                    data: inner[data_at..data_end].to_vec(),
                });
            }
            _ => return Err(format!("unknown rsc marker {marker:#04x} at 0x{p:x}")),
        }
        p = inner_end;
    }
    // Verify after parsing so the chunk loop only has to handle framing.
    for r in &out {
        if res_id(&r.data) != r.id {
            return Err(format!("rsc record {:?} failed resID verification", r.name));
        }
    }
    Ok(out)
}

/// Heuristic resource kind for assets loaded from loose files. Kind 0 means
/// "not declared by 0x000e", so prefer a non-zero value for anything the client
/// may need to download.
pub fn kind_for_name(name: &str) -> u8 {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".dmi") || lower.ends_with(".png") || lower.ends_with(".jpg") {
        3
    } else if lower.ends_with(".ogg") || lower.ends_with(".wav") || lower.ends_with(".mid") {
        2
    } else {
        3
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_cipher_roundtrip() {
        for id in [0u32, 1, 0xdead_beef] {
            let data = b"a small icon file\x00\xff";
            let enc = encode_resource(data, id);
            assert_eq!(enc.len(), data.len());
            assert_eq!(decode_resource(&enc, id), data);
        }
    }

    #[test]
    fn res_id_matches_empty_crc() {
        // CRC-32/XFER of the empty string is 0xffffffff with this configuration.
        assert_eq!(res_id(b""), 0xffff_ffff);
    }

    #[test]
    fn resource_id_matches_bitwise_remainder_at_every_prefix() {
        let bytes: Vec<_> = (0..=255u8).rev().cycle().take(1029).collect();
        let mut expected = u32::MAX;
        for (i, &byte) in bytes.iter().enumerate() {
            expected ^= u32::from(byte) << 24;
            for _ in 0..8 {
                expected = if expected & 0x8000_0000 == 0 { expected << 1 } else { (expected << 1) ^ 0xaf };
            }
            assert_eq!(res_id(&bytes[..=i]), expected, "prefix length {}", i + 1);
        }
    }

    #[test]
    fn parse_rsc_synthetic() {
        let file_data = b"hello resource";
        let id = res_id(file_data);
        let mut inner = Vec::new();
        inner.push(6);
        inner.extend_from_slice(&id.to_le_bytes());
        inner.extend_from_slice(&[0u8; 8]);
        inner.extend_from_slice(&(file_data.len() as u32).to_le_bytes());
        inner.extend_from_slice(b"hello.txt\0");
        inner.extend_from_slice(file_data);
        let mut rsc = Vec::new();
        rsc.extend_from_slice(&(inner.len() as u32).to_le_bytes());
        rsc.push(1);
        rsc.extend_from_slice(&inner);
        let parsed = parse_rsc(&rsc).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id, id);
        assert_eq!(parsed[0].kind, 6);
        assert_eq!(parsed[0].name, "hello.txt");
        assert_eq!(parsed[0].data, file_data);
    }

    #[test]
    fn parse_rsc_skips_free_chunk() {
        let file_data = b"hello resource";
        let id = res_id(file_data);

        let mut inner = Vec::new();
        inner.push(6);
        inner.extend_from_slice(&id.to_le_bytes());
        inner.extend_from_slice(&[0u8; 8]);
        inner.extend_from_slice(&(file_data.len() as u32).to_le_bytes());
        inner.extend_from_slice(b"hello.txt\0");
        inner.extend_from_slice(file_data);

        let mut rsc = Vec::new();
        rsc.extend_from_slice(&5u32.to_le_bytes());
        rsc.push(0);
        rsc.extend_from_slice(b"stale");
        rsc.extend_from_slice(&(inner.len() as u32).to_le_bytes());
        rsc.push(1);
        rsc.extend_from_slice(&inner);

        let parsed = parse_rsc(&rsc).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "hello.txt");
        assert_eq!(parsed[0].data, file_data);
    }

    #[test]
    fn gzip_bundle_records() {
        let record = bundle_record(0x1234, "icon.dmi", b"PNGDATA");
        let files = [BundleFile {
            id: 0x1234,
            name: "icon.dmi".into(),
            data: b"PNGDATA".to_vec(),
        }];
        let bundle = build_bundle(&files);
        assert_eq!(bundle_plain_size(&files), record.len());
        assert_eq!(&bundle[0..3], &[0x1f, 0x8b, 0x08]);
        let n = bundle.len();
        assert_eq!(u32::from_le_bytes(bundle[n - 8..n - 4].try_into().unwrap()), gzip_crc32(&record));
        assert_eq!(u32::from_le_bytes(bundle[n - 4..n].try_into().unwrap()), record.len() as u32);
        // Stored-block framing: BFINAL=1, BTYPE=00, LEN, ~LEN.
        assert_eq!(bundle[10], 1);
        assert_eq!(u16::from_le_bytes([bundle[11], bundle[12]]), record.len() as u16);
    }
}
