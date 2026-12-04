use super::state::strip_text_markers;

/// The findtext family's search over bytes or characters (`hay`, `needle`), returning
/// the 1-based match position or 0. Positions are 1-based; a negative one counts back
/// from the end (`len + 1 + p`). dd.exe (tests/probes_diff/textpos):
/// - forward (`findtext`): Start 0 is past the end, so nothing is found; End 0 is the
///   end; the match must lie inside [Start, End).
/// - backward (`findlasttext`): Start is the rightmost position a match may begin
///   (0 or past the end: the end), End the leftmost (0 or 1: the start). The match may
///   run past Start.
pub(crate) fn find_units<T: PartialEq>(hay: &[T], needle: &[T], start: i64, end: i64, last: bool) -> usize {
    let len = hay.len() as i64;
    let n = needle.len() as i64;
    if n == 0 || n > len {
        return 0;
    }
    let matches_at = |p: i64| hay[(p - 1) as usize..(p - 1 + n) as usize] == *needle;
    if last {
        let hi = if start == 0 { len } else if start < 0 { len + 1 + start } else { start.min(len) };
        let lo = if end == 0 { 1 } else if end < 0 { len + 1 + end } else { end }.max(1);
        let hi = hi.min(len + 1 - n);
        (lo..=hi).rev().find(|&p| matches_at(p)).map_or(0, |p| p as usize)
    } else {
        let lo = if start <= 0 { len + 1 + start } else { start }.max(1);
        let hi = if end == 0 { len + 1 } else if end < 0 { len + 1 + end } else { end.min(len + 1) };
        // The match must end by hi (exclusive): p + n <= hi.
        (lo..=hi - n).find(|&p| matches_at(p)).map_or(0, |p| p as usize)
    }
}

/// BYOND's `ckey()` normalization: lowercase ASCII alphanumerics and `@`.
pub(crate) fn ckey(input: &str) -> String {
    input
        .bytes()
        .filter(|b| b.is_ascii_alphanumeric() || *b == b'@')
        .map(|byte| char::from(byte.to_ascii_lowercase()))
        .collect()
}

/// `url_encode()`. In query mode (format 0) a space becomes `+`, LF becomes
/// `%0d%0a`, and everything outside the unreserved set is escaped. Any non-zero
/// format is DD's full-URL mode: a space becomes `%20`, URL punctuation stays
/// literal, and an existing `%XX` triplet is copied through so a URL is not
/// double-escaped.
pub(crate) fn url_encode(input: &str, full_url: bool) -> String {
    // dd.exe's URL encoder consumes BYOND text-macro pairs instead of escaping
    // them. This matters for tgui messages, which url_encode(json_encode(...)).
    let input = strip_text_markers(input);
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        if full_url && byte == b'%' && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_hexdigit() && bytes[i + 2].is_ascii_hexdigit()
        {
            out.push('%');
            out.push(char::from(bytes[i + 1]));
            out.push(char::from(bytes[i + 2]));
            i += 3;
            continue;
        }
        let literal = byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'_' | b'.' | b'~')
            || (full_url
                && matches!(
                    byte,
                    b':' | b'/' | b'?' | b'#' | b'[' | b']' | b'@' | b'!'
                        | b'$' | b'\'' | b'(' | b')' | b'*' | b',' | b';' | b'='
                ));
        if literal {
            out.push(char::from(byte));
        } else if byte == b' ' && !full_url {
            out.push('+');
        } else if byte == b'\n' && !full_url {
            out.push_str("%0d%0a");
        } else {
            out.push('%');
            out.push(char::from_digit(u32::from(byte) >> 4, 16).unwrap_or('0'));
            out.push(char::from_digit(u32::from(byte) & 0xf, 16).unwrap_or('0'));
        }
        i += 1;
    }
    out
}

/// One key or value of `list2params()`: a space becomes `+`, ASCII letters,
/// digits, `-`, `_` and `.` stay, and every other byte is `%xx` in lower case.
pub(crate) fn params_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in strip_text_markers(text).bytes() {
        match byte {
            b' ' => out.push('+'),
            b'\n' => out.push_str("%0d%0a"),
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => out.push(char::from(byte)),
            _ => {
                out.push('%');
                out.push(char::from_digit(u32::from(byte) >> 4, 16).unwrap_or('0'));
                out.push(char::from_digit(u32::from(byte) & 0xf, 16).unwrap_or('0'));
            }
        }
    }
    out
}

/// `url_decode()`. `+` is a space and `%XX` is one byte; a malformed escape is
/// left as written rather than dropped.
pub(crate) fn url_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                match (hi, lo) {
                    (Some(hi), Some(lo)) => {
                        out.push((hi * 16 + lo) as u8);
                        i += 3;
                    }
                    _ => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn html_decode(input: &str) -> String {    let mut output = String::with_capacity(input.len());
    let mut remaining = input;
    while let Some(amp) = remaining.find('&') {
        output.push_str(&remaining[..amp]);
        remaining = &remaining[amp + 1..];
        // Entity names and numeric byte references are short and ASCII.
        let end = remaining
            .bytes()
            .take(12)
            .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'#' | b';'))
            .position(|byte| byte == b';');
        if let Some(end) = end {
            if let Some(value) = decode_entity(&remaining[..end]) {
                output.push(value);
                remaining = &remaining[end + 1..];
                continue;
            }
        }
        output.push('&');
    }
    output.push_str(remaining);
    output
}

fn decode_entity(entity: &str) -> Option<char> {
    let byte = match entity {
        "apos" => return Some('\''),
        "nbsp" => return Some(' '),
        "yuml" => return Some(char::REPLACEMENT_CHARACTER),
        "AElig" => 198,
        "Aacute" => 193,
        "Acirc" => 194,
        "Agrave" => 192,
        "Aring" => 197,
        "Atilde" => 195,
        "Auml" => 196,
        "Ccedil" => 199,
        "Eacute" => 201,
        "Ecirc" => 202,
        "Egrave" => 200,
        "Euml" => 203,
        "Iacute" => 205,
        "Icirc" => 206,
        "Igrave" => 204,
        "Iuml" => 207,
        "Ntilde" => 209,
        "Oacute" => 211,
        "Ocirc" => 212,
        "Ograve" => 210,
        "Oslash" => 216,
        "Otilde" => 213,
        "Ouml" => 214,
        "THORN" => 222,
        "Uacute" => 218,
        "Ucirc" => 219,
        "Ugrave" => 217,
        "Uuml" => 220,
        "Yacute" => 221,
        "aacute" => 225,
        "acirc" => 226,
        "agrave" => 224,
        "amp" => 38,
        "aring" => 229,
        "atilde" => 227,
        "auml" => 230,
        "ccedil" => 231,
        "cent" => 162,
        "copy" => 169,
        "curren" => 164,
        "deg" => 176,
        "divide" => 247,
        "eacute" => 233,
        "ecirc" => 234,
        "egrave" => 232,
        "eth" => 240,
        "euml" => 235,
        "gt" => 62,
        "iacute" => 237,
        "icirc" => 238,
        "iexcl" => 161,
        "igrave" => 236,
        "iquest" => 191,
        "iuml" => 239,
        "laquo" => 171,
        "lt" => 60,
        "micro" => 181,
        "middot" => 183,
        "ntilde" => 241,
        "oacute" => 243,
        "ocirc" => 244,
        "ograve" => 242,
        "oslash" => 248,
        "otilde" => 245,
        "ouml" => 246,
        "para" => 182,
        "plusmn" => 177,
        "pound" => 163,
        "quot" => 34,
        "raquo" => 187,
        "reg" => 174,
        "sect" => 167,
        "szlig" => 223,
        "thorn" => 254,
        "times" => 215,
        "uacute" => 250,
        "ucirc" => 251,
        "ugrave" => 249,
        "uuml" => 252,
        "yacute" => 253,
        "yen" => 165,
        _ => {
            let digits = entity.strip_prefix('#')?;
            let (radix, digits) = match digits.strip_prefix(['x', 'X']) {
                Some(hex) => (16, hex),
                None => (10, digits),
            };
            u8::from_str_radix(digits, radix).ok()?
        }
    };
    match byte {
        32..=126 => Some(char::from(byte)),
        160 => Some(' '),
        161..=255 => Some(ansi_character(byte)),
        _ => None,
    }
}

#[cfg(windows)]
pub(crate) fn ansi_character(byte: u8) -> char {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MultiByteToWideChar(
            code_page: u32,
            flags: u32,
            bytes: *const u8,
            byte_count: i32,
            dest: *mut u16,
            dest_count: i32,
        ) -> i32;
    }
    let mut unit = 0;
    // Both buffers contain one code unit. Code page zero selects the system ANSI page.
    let len = unsafe { MultiByteToWideChar(0, 0, &byte, 1, &mut unit, 1) };
    if len == 1 {
        char::from_u32(u32::from(unit)).unwrap_or(char::REPLACEMENT_CHARACTER)
    } else {
        char::REPLACEMENT_CHARACTER
    }
}

#[cfg(not(windows))]
pub(crate) fn ansi_character(byte: u8) -> char {
    char::from(byte)
}

#[cfg(test)]
mod tests {
    use super::{ckey, url_encode};

    #[test]
    fn guest_ckey_is_lowercase() {
        assert_eq!(ckey("Guest"), "guest");
    }

    #[test]
    fn ckey_filters_nonalphanumeric() {
        assert_eq!(ckey("A_B-1"), "ab1");
    }

    #[test]
    fn url_encode_consumes_text_macro_pairs() {
        assert_eq!(url_encode("\u{fffd}\u{16}AI Upload Area", false), "AI+Upload+Area");
        assert_eq!(url_encode("x\u{fffd}\u{15}y", true), "xy");
        // A real replacement character without a code byte is not a marker.
        assert_eq!(url_encode("x\u{fffd}A", true), "x%ef%bf%bdA");
    }
}
