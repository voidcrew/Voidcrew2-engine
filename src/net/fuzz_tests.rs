//! Offline, deterministic fuzz test for every client-to-server wire parser.
//!
//! Feeds each c2s parser random bodies, structured-template mutations, and
//! every prefix truncation for a fixed number of rounds with a fixed seed,
//! asserting no panic occurs and that decoded account keys never contain
//! control characters.

use std::time::Instant;

use super::cipher::decrypt_body;
use super::frame::{parse_frame, C2sFrameReader, C2sMode};
use super::handshake::Handshake;
use super::messages::{
    atom_arg_ref_from_text, contains_full_word, parse_alert_reply, parse_atom_arg_resolve,
    parse_input, parse_input_expand, parse_input_reply, parse_input_resolve, parse_measure_reply,
    parse_res_declare_bounded, parse_resource_pull, parse_stat_tab, parse_verb_list_request,
    parse_winget_reply, parse_world_arg_expand, verb_list_choice_text, words_equal,
};
use super::server::{decode_account_key, parse_login, parse_world_topic, topic_href};

const SEED: u64 = 0x5750_0113_CAFE_BABE;
const ROUNDS: usize = 4096;

/// Deterministic SplitMix64 PRNG (zero external dependencies).
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn next_u32(&mut self) -> u32 {
        self.next_u64() as u32
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        if bound == 0 {
            0
        } else {
            (self.next_u64() as usize) % bound
        }
    }

    fn fill_bytes(&mut self, buf: &mut [u8]) {
        let mut i = 0;
        while i < buf.len() {
            let word = self.next_u64().to_le_bytes();
            let take = (buf.len() - i).min(8);
            buf[i..i + take].copy_from_slice(&word[..take]);
            i += take;
        }
    }
}

fn exercise_all_parsers(data: &[u8], domain_key: &[u8], cipher_key: u32) {
    // 1. Frame layer (raw and incremental, Initial and Sequenced).
    let _ = parse_frame(data);
    for mode in [C2sMode::Initial, C2sMode::Sequenced] {
        let mut reader = C2sFrameReader::new();
        reader.set_mode(mode);
        let step = (data.len() / 3).max(1);
        for chunk in data.chunks(step) {
            reader.feed(chunk);
            for _ in 0..8 {
                match reader.next() {
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => break,
                }
            }
        }
    }

    // 2. Cipher.
    let _ = decrypt_body(data, cipher_key);

    // 3. Handshake.
    let _ = Handshake::decode(data);

    // 4. Login & account key (assert decoded key never carries control chars).
    let login = parse_login(data, domain_key);
    if let Some(key) = &login.account_key {
        assert!(
            !key.chars().any(char::is_control),
            "decoded key contained disallowed character: {key:?}"
        );
    }
    if let Some(key) = decode_account_key(data, domain_key) {
        assert!(
            !key.chars().any(char::is_control),
            "decoded key contained disallowed character: {key:?}"
        );
    }

    // 5. Client Topic & world Topic.
    let _ = topic_href(data);
    let _ = parse_world_topic(data);

    // 6. All c2s message body parsers.
    let _ = parse_stat_tab(data);
    let manifest_entries = usize::from(data.first().copied().unwrap_or(0));
    let ordinals = parse_res_declare_bounded(data, manifest_entries);
    assert_eq!(ordinals.len(), manifest_entries.min(data.len() / 4));
    let _ = parse_resource_pull(data);
    let _ = parse_winget_reply(data);
    let _ = parse_alert_reply(data);
    let _ = parse_measure_reply(data);
    let _ = parse_input_reply(data);
    let _ = parse_input_expand(data);
    let _ = parse_input_resolve(data);
    if let Some((_, text)) = parse_atom_arg_resolve(data) {
        let _ = atom_arg_ref_from_text(&text);
    }
    if let Some((_, text)) = parse_world_arg_expand(data) {
        let _ = words_equal(&text, &text);
        let _ = contains_full_word(&text, &text);
    }
    if let Some(req) = parse_verb_list_request(data) {
        let _ = verb_list_choice_text(&req.text);
        let _ = atom_arg_ref_from_text(&req.text);
    }
    let _ = parse_input(data, false);
    let _ = parse_input(data, true);

    // 7. Text matching helpers on arbitrary lossy UTF-8 client strings.
    let lossy = String::from_utf8_lossy(data);
    let half = data.len() / 2;
    let other = String::from_utf8_lossy(&data[half..]);
    let _ = words_equal(&lossy, &other);
    let _ = contains_full_word(&lossy, &other);
    let _ = atom_arg_ref_from_text(&lossy);
    let _ = verb_list_choice_text(&lossy);
}

fn structured_templates() -> Vec<Vec<u8>> {
    vec![
        // Extended frame header with 0x00a0 escape.
        vec![0x00, 0xa0, 0x00, 0x06, 0x00, 0x1a, 0x00, 0x00, 0x00, 0x10, 1, 2, 3, 4],
        // Extended frame exceeding max length.
        vec![0x00, 0xa0, 0x00, 0x06, 0x00, 0x1a, 0xff, 0xff, 0xff, 0xff],
        // Extended handshake body (22 bytes).
        vec![
            0x04, 0x02, 0x00, 0x00, 0x14, 0x01, 0x00, 0x00, 0x11, 0x22, 0x33, 0x44, 0x07, 0x00,
            0x83, 0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40,
        ],
        // Recorded member login body.
        b"\x00\x00\x4d\xa1\xf9\xda\x3b\x1f\x73\x19\x57\x53\x70\x5e\xce\xaa\
          \x09\xbc\x09\x6d\x40\x46\x1b\x64\x5c\x00\x66\x79\x7b\x7e\x7f\xbb\
          \x8c\x71\xba\x1d\x07\xf9\xd4\xf0\xb1\x10\x0b\x96\x7e\x8a\x40\x16\
          \x00\x00\x00\x00\x00"
            .to_vec(),
        // World topic with flags=3 (extra words + key list).
        vec![
            3, 1, 0, 0, 0, 2, 0, 0, 0, 0x50, 0x10, 0, 0, b'?', b's', b't', b'a', b't', 0, 2, 0,
            b'k', b'1', 0, b'k', b'2', 0,
        ],
        // Resource pull (13-byte bundle form).
        vec![1, 2, 3, 4, 0xff, 0xff, 0xff, 0xff, 0, 1, 0, 0, 0],
        // Input subtype 2 (verb with 2 args: text + turf atom).
        vec![
            2, 0, 5, 0, 2, 1, 0, 0, 0, 2, 2, b'h', b'i', 0, 0, 3, 1, 0, 2, 0,
        ],
        // Input subtype 3 (mouse click with 2-byte padding).
        vec![
            3, 0, 0xff, 0xff, 0, 0, 1, 7, 0, 0, 0, 3, 0, 3, 1, 0, 2, 0, 2, b'm', 0, 2, b'p', 0,
        ],
        // Input subtype 7 (MouseDrop with args).
        vec![
            7, 0, 0x92, 0, 0, 0xff, 0xff, 0, 0, 2, 0, 2, 1, 0, 0, 0, 1, 0, 0, 0x80, 0x3f,
        ],
        // Verb list request (0x003f / 0x0039) with 1 arg and `.0x` text.
        vec![
            1, 0, 0xff, 0, 0, 0, 2, 1, 0, 0, 0, 1, 2, b'a', 0, b'x', b'.', b'0', b'x', b'2', b'0',
            b'0', b'0', b'0', b'0', b'1', 0,
        ],
        // Input reply kind 0, 1, 2.
        vec![0, 1, 2, 0, 0, 0, 9, 0, 0, 0],
        vec![1, 0, 0, 0x80, 0x3f, 9, 0, 0, 0],
        vec![2, b'a', b'\\', b'n', b'\\', 0, 9, 0, 0, 0],
        // Input expand (0x0064) and input resolve (0x0063).
        vec![0, 5, 0, 0, 0, 0, 0, 0, 0],
        vec![b'o', b'k', 0, 5, 0, 0, 0, 0, 0, 0, 0],
        // Winget reply (0x00a9) with doubled backslashes.
        vec![b'a', b'\\', b'\\', b'b', 0, 1, 0, 0, 0],
        // Backslash followed by multi-byte / invalid UTF-8 (regression for char-boundary slicing).
        vec![0xff, 0xff, 0xff, 0xff, b'\\', 0x80, b' ', b'"', b'\\', 0xc3, 0xa9, b'"'],
    ]
}

#[test]
fn c2s_parsers_fuzz_random_and_truncated_bodies() {
    let started = Instant::now();
    let mut rng = Rng(SEED);
    let domain_keys: [&[u8]; 2] = [&[], b"ace"];

    // 1. Exhaustive edge cases: empty, every single byte, and every prefix of structured templates.
    exercise_all_parsers(&[], &[], 0);
    for b in 0u8..=255 {
        exercise_all_parsers(&[b], &[], u32::from(b));
    }
    let templates = structured_templates();
    for tpl in &templates {
        for cut in 0..=tpl.len() {
            exercise_all_parsers(&tpl[..cut], domain_keys[cut & 1], rng.next_u32());
        }
    }

    // 2. Fixed-seed random and mutated-truncated rounds.
    let mut buf = Vec::with_capacity(512);
    for round in 0..ROUNDS {
        let domain = domain_keys[round & 1];
        let key = rng.next_u32();
        if round % 3 == 0 {
            // Mutate a structured template and truncate to a random prefix.
            let tpl = &templates[rng.next_usize(templates.len())];
            buf.clear();
            buf.extend_from_slice(tpl);
            let flips = 1 + rng.next_usize(4);
            for _ in 0..flips {
                if !buf.is_empty() {
                    let pos = rng.next_usize(buf.len());
                    buf[pos] = rng.next_u64() as u8;
                }
            }
            if round % 6 == 0 && !buf.is_empty() {
                let extra = rng.next_usize(32);
                let start = buf.len();
                buf.resize(start + extra, 0);
                rng.fill_bytes(&mut buf[start..]);
            }
            let cut = rng.next_usize(buf.len() + 1);
            exercise_all_parsers(&buf[..cut], domain, key);
        } else {
            // Pure random bytes (mostly short/medium, occasionally larger).
            let len = if round % 64 == 0 {
                rng.next_usize(2048)
            } else {
                rng.next_usize(192)
            };
            buf.resize(len, 0);
            rng.fill_bytes(&mut buf);
            exercise_all_parsers(&buf, domain, key);
        }
    }

    eprintln!(
        "[fuzz] c2s_parsers_fuzz_random_and_truncated_bodies: {} rounds + {} template truncations completed in {:?}",
        ROUNDS,
        templates.iter().map(|t| t.len() + 1).sum::<usize>(),
        started.elapsed()
    );
}
