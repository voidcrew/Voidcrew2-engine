use super::state::*;

const MAX_DEPTH: usize = 20;

struct Decoder<'s, 'v, 'd> {
    input: &'s str,
    at: usize,
    flags: u16,
    vm: &'v Vm<'d>,
    frame: &'v Frame,
}

impl Vm<'_> {
    pub(crate) fn decode_json(
        &self,
        frame: &Frame,
        input: &str,
        flags: u16,
    ) -> Result<Val, String> {
        let input = input.split('\0').next().unwrap_or("");
        let mut decoder = Decoder {
            input,
            at: 0,
            flags: flags & 0xFF,
            vm: self,
            frame,
        };
        decoder.space()?;
        let (value, skip_trailing_skip) = decoder.value_with_flag(0, false)?;
        if !skip_trailing_skip {
            decoder.space()?;
        }
        Ok(if decoder.at == input.len() {
            value
        } else {
            Val::null()
        })
    }
}

impl Decoder<'_, '_, '_> {
    #[inline]
    fn rest(&self) -> &str {
        &self.input[self.at..]
    }

    #[inline]
    fn peek(&self) -> Option<u8> {
        self.input.as_bytes().get(self.at).copied()
    }

    #[inline]
    fn byte_at(&self, index: usize) -> Option<u8> {
        self.input.as_bytes().get(index).copied()
    }

    #[inline]
    fn take(&mut self, byte: u8) -> bool {
        if self.peek() != Some(byte) {
            return false;
        }
        self.at += 1;
        true
    }

    fn error(&self, why: &str) -> String {
        self.error_at(self.at, why)
    }

    fn error_at(&self, pos: usize, why: &str) -> String {
        format_error(self.input, pos, why)
    }

    fn text(&self, s: String) -> Val {
        Val {
            tag: 0x06,
            data: self.vm.alloc_string(s),
        }
    }

    fn space(&mut self) -> Result<(), String> {
        loop {
            while self.peek().is_some_and(|b| matches!(b, 0x01..=0x20)) {
                self.at += 1;
            }
            if self.peek() != Some(b'/') {
                return Ok(());
            }
            if self.flags & 2 == 0 {
                return Err(self.error("Unexpected character"));
            }
            if self.rest().starts_with("//") {
                self.at += 2;
                if let Some(nl) = self.rest().as_bytes().iter().position(|&b| b == b'\n') {
                    self.at += nl + 1;
                } else {
                    self.at = self.input.len();
                }
            } else if self.rest().starts_with("/*") {
                let start = self.at;
                let Some(end) = self.rest()[2..].find("*/") else {
                    return Err(self.error_at(start, "Unterminated comment"));
                };
                self.at += 2 + end + 2;
            } else {
                return Ok(());
            }
        }
    }

    fn word(&mut self) -> &str {
        let start = self.at;
        while self
            .peek()
            .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            self.at += 1;
        }
        &self.input[start..self.at]
    }

    fn value_with_flag(&mut self, depth: usize, key_mode: bool) -> Result<(Val, bool), String> {
        if key_mode {
            return self.key(depth).map(|v| (v, false));
        }
        let strict = self.flags & 1 != 0;
        match self.peek() {
            Some(b'{') => self.collection(true, depth, false),
            Some(b'[') => self.collection(false, depth, false),
            Some(b'"') => self.quoted().map(|s| (self.text(s), false)),
            Some(b'\'') if !strict => self.quoted().map(|s| (self.text(s), false)),
            Some(b'\'') => Err(self.error("Unexpected character")),
            Some(b'-' | b'0'..=b'9') => self.number().map(|n| (Val::num(n), false)),
            Some(b'a'..=b'z' | b'A'..=b'Z') => {
                let start = self.at;
                let word = self.word();
                let value = if "null".starts_with(word) || "undefined".starts_with(word) {
                    Val::null()
                } else if "true".starts_with(word) {
                    Val::num(1.0)
                } else if "false".starts_with(word) {
                    Val::num(0.0)
                } else if !strict && "NaN".starts_with(word) {
                    Val::num(f32::from_bits(0x7FFF_FFFF))
                } else if !strict && "Infinity".starts_with(word) {
                    Val::num(f32::INFINITY)
                } else {
                    self.at = start;
                    return Err(self.error("Unknown value"));
                };
                Ok((value, false))
            }
            None => Err(self.error("Unexpected character")),
            _ => Err(self.error("Expected value")),
        }
    }

    fn number(&mut self) -> Result<f32, String> {
        let start = self.at;
        if self.take(b'-') {
            if matches!(self.peek(), Some(b'-' | b'+')) {
                self.at = start;
                return Err(self.error("Bad number"));
            }
            match self.unsigned_number() {
                Ok(n) => return Ok(f32::from_bits(n.to_bits() ^ 0x8000_0000)),
                Err(_) => {
                    self.at = start;
                    return Err(self.error("Bad number"));
                }
            }
        }
        self.unsigned_number()
    }

    fn unsigned_number(&mut self) -> Result<f32, String> {
        let start = self.at;
        if self.peek().is_some_and(|b| b.is_ascii_alphabetic()) {
            let strict = self.flags & 1 != 0;
            let word = self.word();
            if !strict {
                if "NaN".starts_with(word) {
                    return Ok(f32::from_bits(0x7FFF_FFFF));
                }
                if "Infinity".starts_with(word) {
                    return Ok(f32::INFINITY);
                }
            }
            self.at = start;
            return Err(self.error("Bad number"));
        }
        if self.rest().starts_with("0x") {
            let hex_start = self.at + 2;
            let hex_len = self.input[hex_start..]
                .bytes()
                .take_while(u8::is_ascii_hexdigit)
                .count();
            if hex_len == 0 || hex_len > 16 {
                return Err(self.error("Bad number"));
            }
            let val = u64::from_str_radix(&self.input[hex_start..hex_start + hex_len], 16)
                .map_err(|_| self.error("Bad number"))?;
            // 516.1667 lowercase `0x` leaves the cursor at the start of the hex digits.
            self.at = hex_start;
            return Ok(val as f32);
        }
        if self.rest().starts_with("0X") {
            if let Some((val, used)) = parse_c99_hex_float(self.rest()) {
                self.at += used;
                return Ok(val);
            }
            self.at += 1;
            return Ok(0.0);
        }
        if !self.peek().is_some_and(|b| b.is_ascii_digit()) {
            return Err(self.error("Bad number"));
        }
        if self.peek() == Some(b'0') && self.byte_at(self.at + 1).is_some_and(|b| b.is_ascii_digit())
        {
            return Err(self.error("Bad number"));
        }
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.at += 1;
        }
        if self.take(b'.') {
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.at += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            let mut exp = self.at + 1;
            if matches!(self.byte_at(exp), Some(b'+' | b'-')) {
                exp += 1;
            }
            if self.byte_at(exp).is_some_and(|b| b.is_ascii_digit()) {
                while self.byte_at(exp).is_some_and(|b| b.is_ascii_digit()) {
                    exp += 1;
                }
                self.at = exp;
            }
        }
        self.input[start..self.at]
            .parse::<f64>()
            .map(|n| n as f32)
            .map_err(|_| {
                self.at = start;
                self.error("Bad number")
            })
    }

    fn quoted(&mut self) -> Result<String, String> {
        Ok(decode_quoted_string(self.input, &mut self.at))
    }

    fn key(&mut self, depth: usize) -> Result<Val, String> {
        let strict = self.flags & 1 != 0;
        match self.peek() {
            Some(b'"') => self.quoted().map(|s| self.text(s)),
            Some(b'\'') if !strict => self.quoted().map(|s| self.text(s)),
            _ if strict => Err(self.error("Unexpected character")),
            Some(b'[') => self.collection(false, depth, true).map(|(v, _)| v),
            Some(b'{') => {
                let (v, _) = self.collection(true, depth, false)?;
                Ok(if v.tag == 0x2A {
                    self.text(format_json_numeric_key(v.as_f32()))
                } else {
                    v
                })
            }
            Some(_) => {
                let s = self.word().to_owned();
                Ok(self.text(s))
            }
            None => Err(self.error("Unexpected character")),
        }
    }

    fn try_special_number(&mut self) -> Option<Val> {
        let saved_at = self.at;
        if self.space().is_err() {
            self.at = saved_at;
            return None;
        }
        if self.rest().starts_with("\"__number__\"") {
            self.at += 12;
        } else if (self.flags & 1 == 0) && self.rest().starts_with("'__number__'") {
            self.at += 12;
        } else if self.rest().starts_with("__number__") {
            self.at += 10;
        } else {
            self.at = saved_at;
            return None;
        }
        if !self.take(b':') || self.space().is_err() {
            self.at = saved_at;
            return None;
        }
        let quote = match self.peek() {
            Some(b'"') => b'"',
            Some(b'\'') if self.flags & 1 == 0 => b'\'',
            _ => {
                self.at = saved_at;
                return None;
            }
        };
        self.at += 1;
        let num = self.number();
        let closed = num.is_ok() && self.take(quote);
        // 516.1667 clears JSON_STRICT after parsing the value instead of before,
        // leaving non-strict mode active for the remainder of the decode call.
        self.flags &= !1;
        if !closed || self.space().is_err() || !self.take(b'}') {
            self.at = saved_at;
            return None;
        }
        Some(Val::num(num.unwrap()))
    }

    fn collection(
        &mut self,
        object: bool,
        depth: usize,
        mut first_as_key: bool,
    ) -> Result<(Val, bool), String> {
        self.at += 1;
        if let Some(num) = self.try_special_number() {
            return Ok((num, true));
        }
        let close = if object { b'}' } else { b']' };
        self.space()?;
        if self.peek().is_none() {
            return Err(self.error(if object {
                "Unterminated object literal"
            } else {
                "Unterminated array"
            }));
        }
        if self.take(close) {
            let id = self.frame.push_list(Vec::new());
            return Ok((Val { tag: 0x28, data: id }, false));
        }
        if depth >= MAX_DEPTH {
            return Err(self.error("Maximum recursion reached"));
        }
        let mut pairs = Vec::new();
        let mut items = Vec::new();
        loop {
            if object {
                let key = self.key(depth + 1)?;
                if self.flags & 1 == 0 {
                    self.space()?;
                }
                if !self.take(b':') {
                    return Err(self.error("Expected :"));
                }
                self.space()?;
                let (val, _) = self.value_with_flag(depth + 1, false)?;
                pairs.push((key, val));
            } else {
                let (val, _) = self.value_with_flag(depth + 1, first_as_key)?;
                first_as_key = false;
                items.push(val);
            }
            self.space()?;
            if self.take(close) {
                break;
            }
            if !self.take(b',') {
                return Err(self.error(if object {
                    "Expected comma or }"
                } else {
                    "Expected comma or ]"
                }));
            }
            self.space()?;
            if self.peek().is_none() {
                return Err(self.error(if object {
                    "Unterminated object literal"
                } else {
                    "Unterminated array"
                }));
            }
            if self.peek() == Some(close) {
                return Err(self.error(if object {
                    "Expected key"
                } else {
                    "Expected value"
                }));
            }
        }
        let id = if object {
            let id = self.frame.push_list(Vec::new());
            let lists = self.frame.lists();
            for (key, value) in pairs {
                lists.set(id, key, value);
            }
            id
        } else {
            self.frame.push_list(items)
        };
        Ok((Val { tag: 0x28, data: id }, false))
    }
}

fn format_error(input: &str, pos: usize, why: &str) -> String {
    let rest = &input[pos..];
    let mut end = rest.len().min(30);
    while end > 0 && !rest.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "json_decode error: {why} at {} (character {})",
        &rest[..end],
        pos + 1
    )
}

fn decode_quoted_string(input: &str, at: &mut usize) -> String {
    let bytes = input.as_bytes();
    let quote = bytes[*at];
    *at += 1;
    let mut out = String::new();
    let mut last_high: Option<(u32, usize)> = None;
    while *at < input.len() {
        let rest = &input[*at..];
        let chunk = rest
            .as_bytes()
            .iter()
            .position(|&b| b == quote || b == b'\\')
            .unwrap_or(rest.len());
        if chunk > 0 {
            out.push_str(&rest[..chunk]);
            *at += chunk;
            last_high = None;
        }
        if bytes.get(*at) == Some(&quote) {
            *at += 1;
            break;
        }
        if bytes.get(*at) != Some(&b'\\') {
            break;
        }
        *at += 1;
        let Some(c) = input[*at..].chars().next() else {
            out.push('\\');
            break;
        };
        *at += c.len_utf8();
        match c {
            'b' => {
                out.push('\u{08}');
                last_high = None;
            }
            'f' => {
                out.push('\u{0C}');
                last_high = None;
            }
            'n' => {
                out.push('\n');
                last_high = None;
            }
            'r' => {
                out.push('\r');
                last_high = None;
            }
            't' => {
                out.push('\t');
                last_high = None;
            }
            'v' => {
                out.push('\u{0B}');
                last_high = None;
            }
            '\r' => {
                if bytes.get(*at) == Some(&b'\n') {
                    *at += 1;
                }
            }
            '\n' => {
                if bytes.get(*at) == Some(&b'\r') {
                    *at += 1;
                }
            }
            'x' | 'u' | 'U' => {
                let digits = match c {
                    'x' => 2,
                    'u' => 4,
                    _ => 6,
                };
                if let Some(hex) = input[*at..]
                    .as_bytes()
                    .get(..digits)
                    .filter(|s| s.iter().all(u8::is_ascii_hexdigit))
                    .and_then(|s| std::str::from_utf8(s).ok())
                    .and_then(|s| u32::from_str_radix(s, 16).ok())
                {
                    *at += digits;
                    if hex == 0 {
                        last_high = None;
                    } else if (0xDC00..=0xDFFF).contains(&hex)
                        && let Some((hi, end_len)) = last_high.take()
                        && out.len() == end_len
                    {
                        out.truncate(end_len - char::REPLACEMENT_CHARACTER.len_utf8());
                        let scalar = 0x10000 + ((hi & 0x3FF) << 10) + (hex & 0x3FF);
                        out.push(char::from_u32(scalar).unwrap_or(char::REPLACEMENT_CHARACTER));
                    } else if (0xD800..=0xDBFF).contains(&hex) {
                        out.push(char::REPLACEMENT_CHARACTER);
                        last_high = Some((hex, out.len()));
                    } else {
                        out.push(char::from_u32(hex).unwrap_or(char::REPLACEMENT_CHARACTER));
                        last_high = None;
                    }
                } else {
                    out.push('\\');
                    out.push(c);
                    last_high = None;
                }
            }
            other => {
                out.push(other);
                last_high = None;
            }
        }
    }
    out
}

fn format_json_numeric_key(f: f32) -> String {
    if !f.is_finite() {
        let sign = if f.to_bits() & 0x8000_0000 != 0 { "-" } else { "" };
        let kind = if f.is_nan() { "NaN" } else { "Infinity" };
        return format!("{sign}{kind}");
    }
    if f == 0.0 {
        return "0".to_owned();
    }
    if f.fract() == 0.0 && (-16_777_216.0..=16_777_216.0).contains(&f) {
        return format!("{}", f as i32);
    }
    super::execute::format_sigfigs(f, 6.0)
}

fn parse_c99_hex_float(s: &str) -> Option<(f32, usize)> {
    let bytes = s.as_bytes();
    if !bytes.starts_with(b"0X") {
        return None;
    }
    let mut i = 2usize;
    let mut mantissa: u64 = 0;
    let mut sig_digits = 0usize;
    let mut bin_exp: i32 = 0;
    let mut sticky = false;
    let mut any_digits = false;

    let mut push_hex = |byte: u8, is_frac: bool| {
        any_digits = true;
        let digit = match byte {
            b'0'..=b'9' => u64::from(byte - b'0'),
            b'a'..=b'f' => u64::from(byte - b'a' + 10),
            b'A'..=b'F' => u64::from(byte - b'A' + 10),
            _ => unreachable!(),
        };
        if sig_digits == 0 && digit == 0 {
            if is_frac {
                bin_exp = bin_exp.saturating_sub(4);
            }
            return;
        }
        if sig_digits < 15 {
            mantissa = (mantissa << 4) | digit;
            sig_digits += 1;
            if is_frac {
                bin_exp = bin_exp.saturating_sub(4);
            }
        } else {
            if digit != 0 {
                sticky = true;
            }
            if !is_frac {
                bin_exp = bin_exp.saturating_add(4);
            }
        }
    };

    while i < bytes.len() && bytes[i].is_ascii_hexdigit() {
        push_hex(bytes[i], false);
        i += 1;
    }
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_hexdigit() {
            push_hex(bytes[i], true);
            i += 1;
        }
    }
    if !any_digits {
        return None;
    }
    if matches!(bytes.get(i), Some(b'p' | b'P')) {
        let mut exp_i = i + 1;
        let neg = bytes.get(exp_i) == Some(&b'-');
        if matches!(bytes.get(exp_i), Some(b'+' | b'-')) {
            exp_i += 1;
        }
        if bytes.get(exp_i).is_some_and(u8::is_ascii_digit) {
            let mut dec: i32 = 0;
            while bytes.get(exp_i).is_some_and(u8::is_ascii_digit) {
                dec = dec
                    .saturating_mul(10)
                    .saturating_add(i32::from(bytes[exp_i] - b'0'))
                    .min(100_000);
                exp_i += 1;
            }
            bin_exp = bin_exp.saturating_add(if neg { -dec } else { dec });
            i = exp_i;
        }
    }
    if mantissa == 0 {
        return Some((0.0, i));
    }
    // Keep at most 53 bits with sticky bit in bit 0 so `mantissa as f64` never
    // overflows precision before scaling into f32.
    let bits = 64 - mantissa.leading_zeros() as i32;
    if bits > 53 {
        let shift = (bits - 53) as u32;
        let dropped = mantissa & ((1u64 << shift) - 1);
        mantissa >>= shift;
        if dropped != 0 || sticky {
            mantissa |= 1;
        }
        bin_exp = bin_exp.saturating_add(shift as i32);
    } else if sticky && bits < 53 {
        let shift = (53 - bits) as u32;
        mantissa = (mantissa << shift) | 1;
        bin_exp = bin_exp.saturating_sub(shift as i32);
    }

    if bin_exp > 1024 {
        return Some((f32::INFINITY, i));
    }
    if bin_exp < -1150 {
        return Some((0.0, i));
    }
    let mut val = mantissa as f64;
    let mut rem = bin_exp;
    while rem > 0 {
        let step = rem.min(512);
        val *= 2.0f64.powi(step);
        rem -= step;
    }
    while rem < 0 {
        let step = rem.max(-512);
        val *= 2.0f64.powi(step);
        rem -= step;
    }
    Some((val as f32, i))
}

pub(crate) fn json_flags(value: Val) -> u16 {
    if value.tag != 0x2A {
        return 0;
    }
    let f = value.as_f32();
    if f.is_nan() || f < 0.0 {
        0
    } else if f > 65535.0 {
        0xFFFF
    } else {
        (f as u16) & 0xFF
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_float_parsing_matches_c99() {
        assert_eq!(parse_c99_hex_float("0X10"), Some((16.0, 4)));
        assert_eq!(parse_c99_hex_float("0X1.8p2"), Some((6.0, 7)));
        assert_eq!(parse_c99_hex_float("0X1p2"), Some((4.0, 5)));
        assert_eq!(parse_c99_hex_float("0X.8p1"), Some((1.0, 6)));
        assert_eq!(parse_c99_hex_float("0X1.fffffep+127"), Some((f32::MAX, 15)));
        assert_eq!(parse_c99_hex_float("0X"), None);
        assert_eq!(parse_c99_hex_float("0XG"), None);
        assert_eq!(parse_c99_hex_float("0X1p"), Some((1.0, 3)));
    }

    #[test]
    fn surrogate_pairs_and_lone_surrogates_decode_safely() {
        let mut at = 0;
        assert_eq!(decode_quoted_string("\"\\uD83D\\uDE00\"", &mut at), "😀");
        assert_eq!(at, 14);

        let mut at = 0;
        assert_eq!(decode_quoted_string("\"\\uD800\"", &mut at), "\u{FFFD}");

        let mut at = 0;
        assert_eq!(decode_quoted_string("\"a\\u0000b\"", &mut at), "ab");
    }

    #[test]
    fn error_snippet_truncates_at_utf8_boundary() {
        let input = format!("{}😀", "@".repeat(29));
        let err = format_error(&input, 0, "Expected value");
        assert_eq!(
            err,
            format!("json_decode error: Expected value at {} (character 1)", "@".repeat(29))
        );
    }

    #[test]
    fn numeric_key_formatting_covers_special_and_finite_floats() {
        assert_eq!(format_json_numeric_key(1.5), "1.5");
        assert_eq!(format_json_numeric_key(-0.0), "0");
        assert_eq!(format_json_numeric_key(f32::INFINITY), "Infinity");
        assert_eq!(format_json_numeric_key(f32::NEG_INFINITY), "-Infinity");
        assert_eq!(format_json_numeric_key(f32::from_bits(0x7FFF_FFFF)), "NaN");
        assert_eq!(format_json_numeric_key(f32::from_bits(0xFFFF_FFFF)), "-NaN");
    }

    #[test]
    fn flag_conversion_matches_byond_clamping_and_mask() {
        assert_eq!(json_flags(Val::null()), 0);
        assert_eq!(json_flags(Val::num(-1.0)), 0);
        assert_eq!(json_flags(Val::num(f32::NAN)), 0);
        assert_eq!(json_flags(Val::num(1.9)), 1);
        assert_eq!(json_flags(Val::num(1e10)), 0xFFFF);
        assert_eq!(json_flags(Val::num(256.0)), 0);
        assert_eq!(json_flags(Val::num(257.0)), 1);
    }
}
