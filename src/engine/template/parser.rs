use std::{collections::HashMap, fmt};

use super::{Atom, GridBlock, Model, Template, constant, root};

#[derive(Debug, PartialEq)]
pub struct ParseError {
    pub line: usize,
    pub column: usize,
    pub message: String,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {}", self.line, self.column, self.message)
    }
}

impl std::error::Error for ParseError {}

struct Reader<'a> {
    source: &'a str,
    rest: &'a str,
}

impl<'a> Reader<'a> {
    fn error(&self, reason: impl Into<String>) -> ParseError {
        let before = &self.source[..self.source.len() - self.rest.len()];
        ParseError {
            line: before.bytes().filter(|&b| b == b'\n').count() + 1,
            column: before.rsplit('\n').next().unwrap().chars().count() + 1,
            message: reason.into(),
        }
    }

    fn space(&mut self) -> Result<(), ParseError> {
        loop {
            self.rest = self.rest.trim_start();
            if self.rest.starts_with("//") {
                self.rest = self.rest.split_once('\n').map_or("", |(_, tail)| tail);
            } else if let Some(comment) = self.rest.strip_prefix("/*") {
                self.rest = comment
                    .split_once("*/")
                    .ok_or_else(|| self.error("unterminated block comment"))?
                    .1;
            } else {
                return Ok(());
            }
        }
    }

    fn take(&mut self, token: &str) -> Result<(), ParseError> {
        self.space()?;
        self.rest = self
            .rest
            .strip_prefix(token)
            .ok_or_else(|| self.error(format!("expected {token:?}")))?;
        Ok(())
    }

    fn before(&mut self, delimiter: char) -> Result<&'a str, ParseError> {
        let (value, tail) = self
            .rest
            .split_once(delimiter)
            .ok_or_else(|| self.error(format!("missing {delimiter:?}")))?;
        self.rest = tail;
        Ok(value)
    }

    fn model(
        &mut self,
        key: String,
        resolve: &impl Fn(&str) -> Option<String>,
    ) -> Result<Model, ParseError> {
        self.take("(")?;
        let tgm = self
            .rest
            .trim_start_matches([' ', '\t', '\r'])
            .starts_with('\n');
        let mut members = Vec::new();
        loop {
            self.space()?;
            let length = self
                .rest
                .bytes()
                .take_while(|b| !b.is_ascii_whitespace() && !matches!(b, b'{' | b',' | b')'))
                .count();
            let (path, tail) = self.rest.split_at(length);
            if !path.starts_with('/') {
                return Err(self.error(format!("expected a member path in model {key}")));
            }
            self.rest = tail;
            self.space()?;
            let edits = if self.rest.starts_with('{') {
                let raw = self.edits(tgm)?;
                constant::edits(raw, tgm, resolve)
                    .map_err(|msg| self.error(format!("{key} {path}: {msg}")))?
            } else {
                Vec::new()
            };
            if let Some(path) = resolve(path)
                && matches!(root(&path), "atom" | "obj" | "mob" | "area" | "turf")
            {
                members.push(Atom { path, edits });
            }
            self.space()?;
            if self.rest.starts_with(')') {
                self.take(")")?;
                break;
            }
            self.take(",")?;
        }
        Ok(Model { key, members })
    }

    fn edits(&mut self, tgm: bool) -> Result<&'a str, ParseError> {
        self.take("{")?;
        let mut depth = 1;
        let mut quote = 0;
        let mut escaped = false;
        for (i, b) in self.rest.bytes().enumerate() {
            if quote != 0 {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == quote {
                    quote = 0;
                }
            } else {
                match b {
                    b'"' | b'\'' => quote = b,
                    b'{' => depth += 1,
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            let raw = &self.rest[..i];
                            self.rest = &self.rest[i + 1..];
                            return Ok(raw);
                        }
                    }
                    _ => {}
                }
            }
            // TGM var edits occupy separate lines. Each line is read independently.
            if tgm && b == b'\n' {
                quote = 0;
                escaped = false;
            }
        }
        Err(self.error("unterminated var edits"))
    }

    fn coordinate(&mut self) -> Result<u32, ParseError> {
        self.space()?;
        let n = self.rest.bytes().take_while(u8::is_ascii_digit).count();
        let coord = self.rest[..n]
            .parse::<u32>()
            .ok()
            .filter(|&v| v != 0)
            .ok_or_else(|| self.error("expected a positive coordinate"))?;
        self.rest = &self.rest[n..];
        Ok(coord)
    }

    fn grid(
        &mut self,
        ids: &HashMap<String, usize>,
        key_len: usize,
    ) -> Result<GridBlock, ParseError> {
        self.take("(")?;
        let x = self.coordinate()?;
        self.take(",")?;
        let y = self.coordinate()?;
        self.take(",")?;
        let z = self.coordinate()?;
        self.take(")")?;
        self.take("=")?;
        self.take("{")?;
        self.take("\"")?;
        let start = self.rest;
        let body = self.before('"')?;
        let rows = body.trim_matches(['\r', '\n']);
        let first = rows.lines().next().unwrap_or("");
        if key_len == 0 || first.is_empty() || first.len() % key_len != 0 {
            return Err(self.error("invalid grid width or no model definitions"));
        }
        let width =
            u32::try_from(first.len() / key_len).map_err(|_| self.error("grid too wide"))?;
        let height =
            u32::try_from(rows.lines().count()).map_err(|_| self.error("grid too tall"))?;
        if x.checked_add(width - 1).is_none() || y.checked_add(height - 1).is_none() {
            return Err(self.error("grid coordinates overflow"));
        }
        let mut tiles = Vec::with_capacity(rows.len() / key_len);
        for (dy, line) in rows.lines().rev().enumerate() {
            if line.len() != first.len() || !line.is_ascii() {
                return Err(self.error(format!("invalid grid row at ({x},{},{z})", y + dy as u32)));
            }
            for col in (0..line.len()).step_by(key_len) {
                let key = &line[col..col + key_len];
                let id = ids.get(key).ok_or_else(|| {
                    Reader {
                        source: self.source,
                        rest: start,
                    }
                    .error(format!(
                        "unknown model {key:?} at ({},{},{z})",
                        x + (col / key_len) as u32,
                        y + dy as u32
                    ))
                })?;
                tiles.push(*id);
            }
        }
        self.take("}")?;
        Ok(GridBlock {
            origin: [x, y, z],
            width,
            height,
            tiles,
        })
    }
}

pub(super) fn parse(
    source: &str,
    resolve: &impl Fn(&str) -> Option<String>,
) -> Result<Template, ParseError> {
    let mut reader = Reader {
        source,
        rest: source.trim_start_matches('\u{feff}'),
    };
    let mut ids = HashMap::new();
    let mut models = Vec::new();
    let mut blocks = Vec::new();
    let mut key_len = 0;
    loop {
        reader.space()?;
        match reader.rest.as_bytes().first() {
            None => break,
            Some(b'"') => {
                reader.take("\"")?;
                let key = reader.before('"')?;
                if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphabetic()) {
                    return Err(reader.error("expected an alphabetic model key"));
                }
                if key_len != 0 && key.len() != key_len {
                    return Err(reader.error("inconsistent model key length"));
                }
                key_len = key.len();
                reader.take("=")?;
                let model = reader.model(key.to_owned(), resolve)?;
                // Duplicate dictionary entries use the first definition in reader.dm.
                if !ids.contains_key(key) {
                    ids.insert(key.to_owned(), models.len());
                    models.push(model);
                }
            }
            Some(b'(') => blocks.push(reader.grid(&ids, key_len)?),
            _ => return Err(reader.error("expected a model or grid block")),
        }
    }
    if blocks.is_empty() {
        return Err(reader.error("map has no coordinates"));
    }
    Ok(Template { models, blocks })
}
