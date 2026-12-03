use super::state::*;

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
        let mut decoder = Decoder {
            input,
            at: 0,
            flags,
            vm: self,
            frame,
        };
        decoder.space()?;
        let value = decoder.value(0)?;
        decoder.space()?;
        Ok(if decoder.at == input.len() {
            value
        } else {
            Val::null()
        })
    }
}

impl Decoder<'_, '_, '_> {
    fn rest(&self) -> &str {
        &self.input[self.at..]
    }
    fn peek(&self) -> Option<u8> {
        self.input.as_bytes().get(self.at).copied()
    }
    fn take(&mut self, byte: u8) -> bool {
        if self.peek() != Some(byte) {
            return false;
        }
        self.at += 1;
        true
    }
    fn error(&self, why: &str) -> String {
        let near: String = self.rest().chars().take(30).collect();
        format!(
            "json_decode error: {why} at {near} (character {})",
            self.at + 1
        )
    }
    fn text(&self, s: String) -> Val {
        Val {
            tag: 0x06,
            data: self.vm.alloc_string(s),
        }
    }
    fn space(&mut self) -> Result<(), String> {
        loop {
            while self.peek().is_some_and(|b| b.is_ascii_whitespace()) {
                self.at += 1;
            }
            if self.flags & 2 == 0 {
                return Ok(());
            }
            if self.rest().starts_with("//") {
                self.at += self.rest().find('\n').unwrap_or(self.rest().len());
            } else if self.rest().starts_with("/*") {
                self.at += self.rest()[2..]
                    .find("*/")
                    .ok_or_else(|| self.error("Unterminated comment"))?
                    + 4;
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
    fn value(&mut self, depth: usize) -> Result<Val, String> {
        if depth >= 256 {
            return Err(self.error("Too many nested levels"));
        }
        let permissive = self.flags & 1 == 0;
        match self.peek() {
            Some(b'{') => self.collection(true, depth),
            Some(b'[') => self.collection(false, depth),
            Some(b'"') | Some(b'\'') if self.peek() == Some(b'"') || permissive => {
                let s = self.quoted()?;
                Ok(self.text(s))
            }
            Some(b'-') if permissive && self.rest().starts_with("-Infinity") => {
                self.at += 9;
                Ok(Val::num(f32::NEG_INFINITY))
            }
            Some(b'-') if permissive && self.rest().starts_with("-NaN") => {
                self.at += 4;
                Ok(Val::num(-f32::NAN))
            }
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(b'a'..=b'z' | b'A'..=b'Z' | b'_') => {
                let start = self.at;
                match self.word() {
                    "true" => Ok(Val::num(1.0)),
                    "false" => Ok(Val::num(0.0)),
                    "null" => Ok(Val::null()),
                    "NaN" if permissive => Ok(Val::num(f32::NAN)),
                    "Infinity" if permissive => Ok(Val::num(f32::INFINITY)),
                    _ => {
                        self.at = start;
                        Err(self.error("Unknown value"))
                    }
                }
            }
            None => Err(self.error("Unexpected character")),
            _ => Err(self.error("Expected value")),
        }
    }
    fn number(&mut self) -> Result<Val, String> {
        let start = self.at;
        self.take(b'-');
        let digits = |d: &mut Self| {
            while d.peek().is_some_and(|b| b.is_ascii_digit()) {
                d.at += 1;
            }
        };
        let leading_zero = self.peek() == Some(b'0');
        digits(self);
        let bad =
            leading_zero && self.at > start + 1 + usize::from(self.input.as_bytes()[start] == b'-');
        if self.take(b'.') {
            digits(self);
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.at += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.at += 1;
            }
            digits(self);
        }
        // Stock consumes the x after a single zero before checking the next delimiter.
        let end = self.at;
        if &self.input[start..end] == "0" {
            self.take(b'x');
        }
        if !bad && let Ok(n) = self.input[start..end].parse::<f64>() {
            return Ok(Val::num(n as f32));
        }
        self.at = start;
        Err(self.error("Bad number"))
    }
    fn quoted(&mut self) -> Result<String, String> {
        let quote = self.peek().unwrap();
        self.at += 1;
        let mut out = String::new();
        while self.at < self.input.len() {
            let chunk = self
                .rest()
                .as_bytes()
                .iter()
                .position(|&b| b == quote || b == b'\\')
                .unwrap_or(self.rest().len());
            out.push_str(&self.input[self.at..self.at + chunk]);
            self.at += chunk;
            if self.take(quote) || !self.take(b'\\') {
                break;
            }
            let Some(c) = self.rest().chars().next() else {
                break;
            };
            self.at += c.len_utf8();
            match c {
                'b' => out.push('\u{8}'),
                'f' => out.push('\u{c}'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                'u' => {
                    let hex = |s: &str| s.get(..4).and_then(|n| u16::from_str_radix(n, 16).ok());
                    let first =
                        hex(self.rest()).ok_or_else(|| self.error("Invalid Unicode escape"))?;
                    self.at += 4;
                    let second = self.rest().strip_prefix("\\u").and_then(hex);
                    if (0xd800..0xdc00).contains(&first)
                        && second.is_some_and(|x| (0xdc00..0xe000).contains(&x))
                    {
                        self.at += 6;
                        let scalar = 0x10000
                            + ((u32::from(first) - 0xd800) << 10)
                            + u32::from(second.unwrap())
                            - 0xdc00;
                        out.push(char::from_u32(scalar).unwrap());
                    } else {
                        out.push(
                            char::from_u32(u32::from(first)).unwrap_or(char::REPLACEMENT_CHARACTER),
                        );
                    }
                }
                other => out.push(other),
            }
        }
        Ok(out)
    }
    fn key(&mut self, depth: usize) -> Result<Val, String> {
        let ch = self.peek();
        if ch == Some(b'"') || (ch == Some(b'\'') && self.flags & 1 == 0) {
            let s = self.quoted()?;
            return Ok(self.text(s));
        }
        if self.flags & 1 != 0 {
            return Err(self.error("Unexpected character"));
        }
        if ch.is_some_and(|b| b.is_ascii_alphabetic() || b == b'_') {
            let key = self.word().to_owned();
            return Ok(self.text(key));
        }
        if matches!(ch, Some(b'0'..=b'9' | b'-' | b'{' | b'[')) {
            let v = self.value(depth)?;
            return Ok(if v.tag == 0x2a {
                self.text(self.vm.render_val(&v))
            } else {
                v
            });
        }
        Err(self.error("Expected key"))
    }
    fn collection(&mut self, object: bool, depth: usize) -> Result<Val, String> {
        self.at += 1;
        let close = if object { b'}' } else { b']' };
        self.space()?;
        let mut items = Vec::new();
        let special_spelling = object && self.rest().starts_with("\"__number__\":");
        if !self.take(close) {
            if self.peek().is_none() {
                return Err(self.error(if object {
                    "Unterminated object literal"
                } else {
                    "Unterminated array"
                }));
            }
            loop {
                let key = if object {
                    let key = self.key(depth + 1)?;
                    self.space()?;
                    if !self.take(b':') {
                        return Err(self.error("Expected :"));
                    }
                    self.space()?;
                    key
                } else {
                    Val::null()
                };
                items.push((key, self.value(depth + 1)?));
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
            }
        }
        if special_spelling
            && items.len() == 1
            && items[0].1.tag == 0x06
            && let Some(n) = json_number(&self.vm.string_of(items[0].1.data))
        {
            return Ok(Val::num(n));
        }
        let id = if object {
            let id = self.frame.push_list(Vec::new());
            for (key, value) in items {
                self.frame.lists().set(id, key, value);
            }
            id
        } else {
            self.frame
                .push_list(items.into_iter().map(|(_, value)| value).collect())
        };
        Ok(Val {
            tag: 0x28,
            data: id,
        })
    }
}

fn json_number(text: &str) -> Option<f32> {
    match text {
        "NaN" => Some(f32::NAN),
        "-NaN" => Some(-f32::NAN),
        "Infinity" => Some(f32::INFINITY),
        "-Infinity" => Some(f32::NEG_INFINITY),
        _ => serde_json::from_str::<f64>(text).ok().map(|x| x as f32),
    }
}
