/// Values returned by parsed_map/parse_constant. List entries are (item, associated
/// value) in DM iteration order. A positional item has a null associated value.
#[derive(Debug, Clone, PartialEq)]
pub enum Constant {
    Null,
    Number(f32),
    Text(String),
    File(String),
    Path(String),
    List(Vec<(Constant, Constant)>),
}

type Resolver<'a> = dyn Fn(&str) -> Option<String> + 'a;

pub(super) fn edits(
    raw: &str,
    tgm: bool,
    resolve: &Resolver<'_>,
) -> Result<Vec<(String, Constant)>, &'static str> {
    if !tgm {
        return read_list(raw, ';', resolve, 0)?
            .into_iter()
            .map(|(name, value)| match name {
                Constant::Text(name) => Ok((name, value)),
                _ => Err("expected a variable name"),
            })
            .collect();
    }

    let mut edits: Vec<(String, Constant)> = Vec::new();
    for line in raw.lines().map(str::trim).filter(|s| !s.is_empty()) {
        let line = line.strip_suffix(';').unwrap_or(line);
        let (name, text) = line.split_once('=').ok_or("expected name = value")?;
        let name = name.trim();
        let mut value = parse(text.trim(), resolve, 0)?;
        if let Constant::Text(s) = &mut value
            && s.contains('\\')
        {
            *s = apply_macros(s);
        }
        if let Some((_, old)) = edits.iter_mut().find(|(key, _)| key == name) {
            *old = value;
        } else {
            edits.push((name.to_owned(), value));
        }
    }
    Ok(edits)
}

fn parse(text: &str, resolve: &Resolver<'_>, depth: usize) -> Result<Constant, &'static str> {
    if let Some(n) = number(text) {
        return Ok(Constant::Number(n));
    }
    // copytext(..., start, -1) drops the last character even on a fragment from readlist.
    let interior = |start: usize| {
        let tail = &text[start..];
        tail.char_indices()
            .next_back()
            .map_or("", |(i, _)| &tail[..i])
    };
    if text.starts_with('"') {
        return Ok(Constant::Text(interior(1).to_owned()));
    }
    if text.starts_with("list(") {
        if depth >= 128 {
            return Err("list nesting exceeds 128 levels");
        }
        return Ok(Constant::List(read_list(
            interior(5),
            ',',
            resolve,
            depth + 1,
        )?));
    }
    if text.starts_with('/')
        && text[1..].split('/').all(|part| {
            !part.is_empty() && part.bytes().all(|b| b == b'_' || b.is_ascii_alphanumeric())
        })
        && let Some(path) = resolve(text)
    {
        return Ok(Constant::Path(path));
    }
    if text.starts_with('\'') {
        return Ok(Constant::File(interior(1).to_owned()));
    }
    if text == "null" {
        return Ok(Constant::Null);
    }
    Ok(Constant::Text(text.to_owned()))
}

// reader.dm's readlist skips delimiters between pairs of double quotes only.
// Parentheses don't protect commas. It searches for '=' even inside quoted keys.
fn read_list(
    text: &str,
    delimiter: char,
    resolve: &Resolver<'_>,
    depth: usize,
) -> Result<Vec<(Constant, Constant)>, &'static str> {
    let mut quoted = false;
    let fields = text.split(|ch| {
        if ch == '"' {
            quoted = !quoted;
        }
        ch == delimiter && !quoted
    });
    let mut entries: Vec<(Constant, Constant)> = Vec::new();
    for field in fields {
        let (left, right) = match field.split_once('=') {
            Some((left, right)) => (left, Some(right)),
            None => (field, None),
        };
        let key = parse(left.trim(), resolve, depth)?;
        if matches!(&key, Constant::Null | Constant::Number(0.0))
            || matches!(&key, Constant::Text(s) if s.is_empty())
        {
            continue;
        }
        // Newly parsed list keys have reference identity and never match an old key.
        let same = |other: &Constant| !matches!(key, Constant::List(_)) && other == &key;
        if let Some(rhs) = right
            && !matches!(key, Constant::Number(_))
        {
            let value = parse(rhs.trim(), resolve, depth)?;
            let mut seen = false;
            for (item, assoc) in &mut entries {
                if same(item) {
                    *assoc = value.clone();
                    seen = true;
                }
            }
            if !seen {
                entries.push((key, value));
            }
        } else {
            let assoc = entries
                .iter()
                .find(|(k, _)| same(k))
                .map(|(_, v)| v.clone());
            entries.push((key, assoc.unwrap_or(Constant::Null)));
        }
    }
    Ok(entries)
}

// text2num uses the numeric prefix and rounds it to a DM (single-precision) number.
fn number(text: &str) -> Option<f32> {
    let raw = text.strip_prefix(['+', '-']).unwrap_or(text);
    if !matches!(raw.as_bytes().first(), Some(b'0'..=b'9' | b'.')) {
        return None;
    }
    if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        let whole = hex.bytes().take_while(u8::is_ascii_hexdigit).count();
        let tail = &hex[whole..];
        let fraction = tail.strip_prefix('.').unwrap_or("");
        let length = fraction.bytes().take_while(u8::is_ascii_hexdigit).count();
        if whole + length != 0 {
            let mut n = 0.0_f64;
            for c in hex[..whole].chars() {
                n = n * 16.0 + f64::from(c.to_digit(16)?);
            }
            let mut place = 1.0 / 16.0;
            for c in fraction[..length].chars() {
                n += f64::from(c.to_digit(16)?) * place;
                place /= 16.0;
            }
            let exponent = tail.strip_prefix('.').map_or(tail, |s| &s[length..]);
            if let Some(exp) = exponent.strip_prefix(['p', 'P']) {
                let digits = exp.strip_prefix(['+', '-']).unwrap_or(exp);
                let len = digits.bytes().take_while(u8::is_ascii_digit).count();
                if len != 0 {
                    let pow = exp[..exp.len() - digits.len() + len]
                        .parse::<i32>()
                        .unwrap_or(if exp.starts_with('-') {
                            i32::MIN
                        } else {
                            i32::MAX
                        });
                    n *= 2.0_f64.powi(pow);
                }
            }
            let n = if text.starts_with('-') { -n } else { n } as f32;
            return n.is_finite().then_some(n);
        }
    }
    let whole = raw.bytes().take_while(u8::is_ascii_digit).count();
    let mut end = whole;
    if let Some(tail) = raw[whole..].strip_prefix('.') {
        let fraction = tail.bytes().take_while(u8::is_ascii_digit).count();
        if whole + fraction == 0 {
            return None;
        }
        end += 1 + fraction;
    }
    if let Some(exp) = raw[end..].strip_prefix(['e', 'E']) {
        let digits = exp.strip_prefix(['+', '-']).unwrap_or(exp);
        let len = digits.bytes().take_while(u8::is_ascii_digit).count();
        if len != 0 {
            end += 1 + exp.len() - digits.len() + len;
        }
    }
    let prefix = &text[..text.len() - raw.len() + end];
    let n = prefix.parse::<f64>().ok()? as f32;
    n.is_finite().then_some(n)
}

// apply_text_macros is only called for direct TGM text edits. Keep BYOND
// proper/improper controls in the same U+FFFD + code representation as the VM.
fn apply_macros(input: &str) -> String {
    let mut out = String::new();
    let mut text = input.to_owned();
    while let Some(slash) = text.find('\\') {
        let space = text[slash + 1..].find(' ').map_or_else(
            || text.len().checked_sub(slash + 2),
            |i| Some(slash + 1 + i),
        );
        let Some(space) = space else { break };
        let name = text
            .get(slash + 1..space)
            .unwrap_or("")
            .to_ascii_lowercase();
        let rest = text.get(space + 1..).unwrap_or("");
        let rest_start = text.len() - rest.len();
        // A prefix changes the text passed into the next apply_text_macros
        // call. A following postfix may discard that prefix along with its base.
        let prefix = match name.as_str() {
            "proper" => "\u{fffd}\u{15}",
            "improper" => "\u{fffd}\u{16}",
            "a" | "an" | "the" => {
                if !rest.chars().next().is_some_and(char::is_lowercase) {
                    ""
                } else if name == "the" {
                    "the "
                } else if rest.starts_with(['a', 'e', 'i', 'o', 'u']) {
                    "an "
                } else {
                    "a "
                }
            }
            "roman" => {
                out.push_str(&text[..slash]);
                out.push(' ');
                return out;
            }
            "th" | "s" | "he" | "she" | "his" | "himself" | "herself" | "hers" => {
                if name == "th" {
                    out.push_str("0th");
                } else {
                    out.push_str(rest);
                    if name == "s" {
                        out.push('s');
                    }
                }
                text.drain(..rest_start);
                continue;
            }
            _ => {
                out.push_str(&text[..slash]);
                return out;
            }
        };
        out.push_str(&text[..slash]);
        text.replace_range(..rest_start, prefix);
    }
    out.push_str(&text);
    out
}
