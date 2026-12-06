//! Resource ids, resource payload cipher, gzip bundles and 0x009f packets
//! (Fugue net/resource.cpp, net/respump.cpp, net/inflate.cpp).

use std::sync::Arc;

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

#[cfg(test)]
fn gzip_crc32(data: &[u8]) -> u32 {
    crc32fast::hash(data)
}

const GZIP_HEADER: [u8; 10] = [0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0, 0xff];
const EMPTY_STORED_BLOCK: [u8; 5] = [0x01, 0x00, 0x00, 0xff, 0xff];
const STORED_BLOCK_MAX: usize = 0xffff;
const STORED_BLOCK_STRIDE: usize = 5 + STORED_BLOCK_MAX;

/// A valid gzip stream using DEFLATE "stored" (uncompressed) blocks. Fugue's
/// inflater supports block type 0, so no compressor dependency is needed.
#[cfg(test)]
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
///   [rl u32][0x01], then rl bytes of [kind u8][id u32][8 pad][size u32][name\0][file bytes].
#[cfg(test)]
fn bundle_record(id: u32, kind: u8, name: &str, data: &[u8]) -> Vec<u8> {
    let mut r = Vec::with_capacity(17 + name.len() + 1 + data.len());
    r.push(kind);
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

#[cfg(test)]
#[derive(Clone, Debug)]
pub struct BundleFile {
    pub id: u32,
    pub kind: u8,
    pub name: String,
    pub data: Vec<u8>,
}

/// Build a gzipped bundle holding one record per declared resource.
#[cfg(test)]
pub fn build_bundle(files: &[BundleFile]) -> Vec<u8> {
    let mut plain = Vec::new();
    for f in files {
        plain.extend_from_slice(&bundle_record(f.id, f.kind, &f.name, &f.data));
    }
    gzip_stored(&plain)
}

/// Shared-buffer file entry for [`BundleStream`]: borrows the manifest's
/// `Arc<[u8]>` directly instead of copying resource bytes per client.
#[derive(Clone, Debug)]
pub struct SharedBundleFile {
    pub id: u32,
    pub kind: u8,
    pub name: String,
    pub data: Arc<[u8]>,
    pub data_crc: u32,
}

/// Write the 23 + `name.len()` byte header preceding a file's data inside a
/// `load_rsc` bundle record.
fn bundle_record_header(id: u32, kind: u8, name: &str, data_len: usize) -> Vec<u8> {
    let inner_len = 17 + name.len() + 1 + data_len;
    let mut h = Vec::with_capacity(23 + name.len());
    h.extend_from_slice(&(inner_len as u32).to_le_bytes());
    h.push(1);
    h.push(kind);
    h.extend_from_slice(&id.to_le_bytes());
    h.extend_from_slice(&[0u8; 8]);
    h.extend_from_slice(&(data_len as u32).to_le_bytes());
    h.extend_from_slice(name.as_bytes());
    h.push(0);
    h
}

/// Virtual gzip-stored `load_rsc` bundle backed by shared `Arc<[u8]>` slices.
///
/// Produces byte-for-byte identical output to [`build_bundle`], materializing
/// only the requested packet range when the client pulls it, so declaring the
/// whole `.rsc` manifest never copies file bytes per connection.
#[derive(Clone, Debug)]
pub struct BundleStream {
    files: Vec<SharedBundleFile>,
    /// Cumulative plain-stream start offset for each file (len = files.len() + 1).
    plain_offsets: Vec<usize>,
    plain_len: usize,
    compressed_len: usize,
    crc32: u32,
}

impl BundleStream {
    pub fn new(files: Vec<SharedBundleFile>) -> Self {
        let mut plain_offsets = Vec::with_capacity(files.len() + 1);
        let mut plain_len = 0usize;
        let mut crc = crc32fast::Hasher::new();
        plain_offsets.push(0);
        for f in &files {
            let hdr = bundle_record_header(f.id, f.kind, &f.name, f.data.len());
            crc.update(&hdr);
            crc.combine(&crc32fast::Hasher::new_with_initial_len(f.data_crc, f.data.len() as u64));
            plain_len += hdr.len() + f.data.len();
            plain_offsets.push(plain_len);
        }
        let num_blocks = if plain_len == 0 {
            1
        } else {
            plain_len.div_ceil(STORED_BLOCK_MAX)
        };
        let compressed_len = GZIP_HEADER.len() + plain_len + num_blocks * 5 + 8;
        Self {
            files,
            plain_offsets,
            plain_len,
            compressed_len,
            crc32: crc.finalize(),
        }
    }

    pub fn plain_len(&self) -> usize {
        self.plain_len
    }

    pub fn compressed_len(&self) -> usize {
        self.compressed_len
    }

    /// Approximate per-link heap bytes owned by this bundle (excluding the
    /// shared `Arc<[u8]>` file payloads).
    #[cfg(test)]
    pub fn owned_metadata_bytes(&self) -> usize {
        self.files.capacity() * std::mem::size_of::<SharedBundleFile>()
            + self.files.iter().map(|f| f.name.capacity()).sum::<usize>()
            + self.plain_offsets.capacity() * std::mem::size_of::<usize>()
    }

    #[cfg(test)]
    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    #[cfg(test)]
    pub fn file_ptrs(&self) -> Vec<*const u8> {
        self.files.iter().map(|f| f.data.as_ptr()).collect()
    }

    /// Materialize compressed bytes in `[start..end]` (`end <= compressed_len`).
    pub fn read_range(&self, start: usize, end: usize) -> Vec<u8> {
        let end = end.min(self.compressed_len);
        if start >= end {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(end - start);
        let mut pos = start;

        // 1. 10-byte gzip header.
        if pos < GZIP_HEADER.len() {
            let stop = end.min(GZIP_HEADER.len());
            out.extend_from_slice(&GZIP_HEADER[pos..stop]);
            pos = stop;
        }

        // 2. Stored DEFLATE blocks.
        let body_end = self.compressed_len - 8;
        if self.plain_len == 0 {
            if pos < end && pos < body_end {
                let stop = end.min(body_end);
                out.extend_from_slice(&EMPTY_STORED_BLOCK[pos - GZIP_HEADER.len()..stop - GZIP_HEADER.len()]);
                pos = stop;
            }
        } else {
            while pos < end && pos < body_end {
                let rel = pos - GZIP_HEADER.len();
                let block_idx = rel / STORED_BLOCK_STRIDE;
                let in_block = rel % STORED_BLOCK_STRIDE;
                let plain_start = block_idx * STORED_BLOCK_MAX;
                let block_data_len = (self.plain_len - plain_start).min(STORED_BLOCK_MAX);
                if in_block < 5 {
                    let last = plain_start + block_data_len == self.plain_len;
                    let n = block_data_len as u16;
                    let n_bytes = n.to_le_bytes();
                    let inv_bytes = (!n).to_le_bytes();
                    let hdr = [u8::from(last), n_bytes[0], n_bytes[1], inv_bytes[0], inv_bytes[1]];
                    let take = (5 - in_block).min(end - pos);
                    out.extend_from_slice(&hdr[in_block..in_block + take]);
                    pos += take;
                } else {
                    let data_off = in_block - 5;
                    let plain_off = plain_start + data_off;
                    let take = (block_data_len - data_off).min(end - pos);
                    self.copy_plain_range(plain_off, take, &mut out);
                    pos += take;
                }
            }
        }

        // 3. 8-byte gzip trailer (CRC32 + ISIZE).
        if pos < end {
            let mut trailer = [0u8; 8];
            trailer[0..4].copy_from_slice(&self.crc32.to_le_bytes());
            trailer[4..8].copy_from_slice(&(self.plain_len as u32).to_le_bytes());
            let tr_off = pos - body_end;
            let take = (8 - tr_off).min(end - pos);
            out.extend_from_slice(&trailer[tr_off..tr_off + take]);
        }

        out
    }

    fn copy_plain_range(&self, mut plain_off: usize, mut remaining: usize, out: &mut Vec<u8>) {
        if remaining == 0 {
            return;
        }
        let mut fi = self.plain_offsets.partition_point(|&o| o <= plain_off).saturating_sub(1);
        while remaining > 0 {
            let f = &self.files[fi];
            let file_start = self.plain_offsets[fi];
            let in_file = plain_off - file_start;
            let hdr_len = 23 + f.name.len();
            if in_file < hdr_len {
                let hdr = bundle_record_header(f.id, f.kind, &f.name, f.data.len());
                let take = (hdr_len - in_file).min(remaining);
                out.extend_from_slice(&hdr[in_file..in_file + take]);
                plain_off += take;
                remaining -= take;
            } else {
                let data_off = in_file - hdr_len;
                let take = (f.data.len() - data_off).min(remaining);
                out.extend_from_slice(&f.data[data_off..data_off + take]);
                plain_off += take;
                remaining -= take;
            }
            if plain_off == self.plain_offsets[fi + 1] {
                fi += 1;
            }
        }
    }
}

/// 0x009f DATA packet (packet >= 1), with the already-enciphered payload.
pub fn make_data(rid: u32, request: u32, pkt: u32, total: u32, offset: u32, payload: &[u8]) -> Vec<u8> {
    let mut w = Writer::with_capacity(20 + payload.len());
    w.u32le(rid).u32le(request).u32le(pkt).u32le(total).u32le(offset);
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
#[cfg(test)]
pub fn bundle_plain_size(files: &[BundleFile]) -> usize {
    // Each record is [rl u32][flag u8] + [kind u8][id u32][8 pad][size u32][name\0][data],
    // i.e. 23 + name + data bytes. The old 22-byte count omitted the leading
    // record-type byte and made the client keep pulling past the final packet.
    files.iter().map(|f| 23 + f.name.len() + f.data.len()).sum()
}

/// Stock `dd.exe` 20-byte empty gzip stream (OS=6, empty fixed-Huffman block
/// `03 00`, CRC=0, ISIZE=0) served when the client pulls packet 1 of an empty
/// `##action=load_rsc` bundle (`rid = 0xffff_ffff`).
pub const EMPTY_LOAD_RSC_GZIP: [u8; 20] = [
    0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x06,
    0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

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

/// Stock empty `load_rsc` offer sent when the client declares no resources
/// (warm cache / reconnect) before `C2S_PRODUCED`.
pub fn make_empty_bundle_offer() -> Vec<u8> {
    make_bundle_offer(u32::MAX, 2, 0, EMPTY_LOAD_RSC_GZIP.len() as u32)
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
        let record = bundle_record(0x1234, 2, "icon.dmi", b"PNGDATA");
        let files = [BundleFile {
            id: 0x1234,
            kind: 2,
            name: "icon.dmi".into(),
            data: b"PNGDATA".to_vec(),
        }];
        assert_eq!(record[5], 2, "the cache entry must match the advertised kind");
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

    #[test]
    fn bundle_stream_matches_build_bundle_across_boundaries_and_chunks() {
        let cases: Vec<Vec<(u32, &str, Vec<u8>)>> = vec![
            vec![],
            vec![(1, "empty.bin", vec![])],
            vec![(2, "small.dmi", b"PNGDATA".to_vec())],
            // Exact stored-block boundaries around 65,535 bytes.
            vec![(3, "b1.dmi", vec![0x3a; 65_535 - 29])],
            vec![(4, "b2.dmi", vec![0x4b; 65_535])],
            vec![
                (5, "first.dmi", (0..70_000).map(|i| (i * 31) as u8).collect()),
                (6, "second.ogg", (0..130_000).map(|i| (i * 17 + 5) as u8).collect()),
                (7, "tail.txt", b"end".to_vec()),
            ],
        ];
        for files in cases {
            let owned: Vec<BundleFile> = files
                .iter()
                .map(|(id, name, data)| BundleFile {
                    id: *id,
                    kind: *id as u8,
                    name: (*name).into(),
                    data: data.clone(),
                })
                .collect();
            let shared_arcs: Vec<Arc<[u8]>> = files
                .iter()
                .map(|(_, _, data)| Arc::<[u8]>::from(data.as_slice()))
                .collect();
            let shared: Vec<SharedBundleFile> = files
                .iter()
                .zip(&shared_arcs)
                .map(|((id, name, _), arc)| SharedBundleFile {
                    id: *id,
                    kind: *id as u8,
                    name: (*name).into(),
                    data: Arc::clone(arc),
                    data_crc: crc32fast::hash(arc),
                })
                .collect();

            let expected = build_bundle(&owned);
            let stream = BundleStream::new(shared);
            assert_eq!(stream.plain_len(), bundle_plain_size(&owned));
            assert_eq!(stream.compressed_len(), expected.len());
            // Verify shared backing pointers (zero copy of file payloads).
            for (ptr, arc) in stream.file_ptrs().into_iter().zip(&shared_arcs) {
                assert_eq!(ptr, arc.as_ptr());
            }
            // Full read matches byte-for-byte.
            assert_eq!(stream.read_range(0, stream.compressed_len()), expected);
            // Odd-sized chunked reads (crossing gzip header, stored block headers,
            // file boundaries and trailer) reassemble identically.
            for step in [7usize, 513, 65_537, 512 * 1024] {
                let mut reassembled = Vec::new();
                let mut off = 0;
                while off < stream.compressed_len() {
                    let end = (off + step).min(stream.compressed_len());
                    reassembled.extend_from_slice(&stream.read_range(off, end));
                    off = end;
                }
                assert_eq!(reassembled, expected, "step={step}");
            }
        }
    }
}
