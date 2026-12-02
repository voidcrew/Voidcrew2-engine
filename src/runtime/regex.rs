use super::state::{alloc_creation_seq, object_field, Frame, ObjSlot, Val, Vm};

// Indexes into `RegexStore::fields`.
const NAME: usize = 0;
const MATCH: usize = 1;
const GROUP: usize = 2;
const INDEX: usize = 3;
const NEXT: usize = 4;
const TEXT: usize = 5;
const FLAGS: usize = 6;
use fancy_regex::{Regex, RegexBuilder};
use std::cell::RefCell;
use std::collections::HashMap;

pub(crate) struct RegexStore {
    states: RefCell<HashMap<u32, RegexState>>,
    fields: [Option<u32>; 7],
}

struct RegexState {
    engine: Regex,
    global: bool,
    cursor: Option<(Val, usize)>,
}

impl RegexStore {
    pub(crate) fn new(strings: &[String]) -> Self {
        Self {
            states: RefCell::new(HashMap::new()),
            fields: ["name", "match", "group", "index", "next", "text", "flags"]
                .map(|name| strings.iter().position(|s| s == name).map(|id| id as u32)),
        }
    }

    pub(crate) fn contains(&self, value: Val) -> bool {
        value.tag == 0x29 && self.states.borrow().contains_key(&value.data)
    }

    /// Cursor values kept outside the object heap. `try_borrow` keeps a nested
    /// `refcount()` from panicking when a caller is already updating this store.
    // vc: roots
    pub(crate) fn try_for_each_value(&self, mut visit: impl FnMut(Val)) -> Option<()> {
        for state in self.states.try_borrow().ok()?.values() {
            if let Some((value, _)) = state.cursor { visit(value); }
        }
        Some(())
    }

    pub(crate) fn remove(&self, id: u32) {
        if let Some(state) = self.states.borrow_mut().remove(&id)
            && let Some((value, _)) = state.cursor
        {
            crate::runtime::refcount::candidate(value);
        }
    }

    fn set(&self, f: &Frame, subject: Val, field: usize, value: Val) {
        if let Some(id) = self.fields[field] {
            f.objects.borrow_mut()[subject.data as usize]
                .fields
                .insert(id, value);
        }
    }
}

impl Vm<'_> {
    fn regex_text(&self, text: impl Into<String>) -> Val {
        Val {
            tag: 0x06,
            data: self.alloc_string(text.into()),
        }
    }

    pub(crate) fn regex_new(
        &self,
        f: &Frame,
        src: Option<Val>,
        pattern: Val,
        flags: Val,
    ) -> Result<Val, String> {
        let pattern = self.render_val(&pattern);
        if src.is_none() && flags.tag == 0x2a && matches!(flags.as_f32(), 1.0 | 2.0) {
            let mut quoted = String::with_capacity(pattern.len());
            for c in pattern.chars() {
                match flags.as_f32() {
                    1.0 if r"\.^$|?*+()[]{}".contains(c) => quoted.push('\\'),
                    2.0 if c == '$' => quoted.push('$'),
                    _ => {}
                }
                quoted.push(c);
            }
            return Ok(self.regex_text(quoted));
        }
        let flags_value = flags;
        let flags = self.render_val(&flags);
        let engine_pattern = translate_pattern(&pattern);
        let engine = RegexBuilder::new(&engine_pattern)
            .case_insensitive(flags.contains('i'))
            .multi_line(flags.contains('m'))
            .build()
            .map_err(|error| {
                if self.boot_progress.is_some() {
                    eprintln!("BOOT-REGEX-ERROR pattern={pattern:?} flags={flags:?}");
                }
                format!("Regex fail: {error}")
            })?;
        // DM 516 rejects named capture extensions and exposes the pattern as name.
        if engine.capture_names().flatten().next().is_some() {
            return Err("Regex fail: ? + * or { follows nothing".into());
        }
        let obj = match src {
            Some(src) if src.tag == 0x29 => src,
            Some(_) => return Err("invalid regex receiver".into()),
            None => {
                if !self.class_paths.iter().any(|p| p == "/regex") {
                    return Err("missing /regex class".into());
                }
                // The same class and `type` setup as every other built-in datum.
                let mut fields = super::state::Fields::default();
                let class_id = self.builtin_class("/regex", &mut fields);
                let mut objects = f.objects.borrow_mut();
                let id = objects.len() as u32;
                objects.push(ObjSlot {
                    class_id,
                    fields,
                    created: alloc_creation_seq(&f.world),
                });
                objects[id as usize].fields.set_owner(id);
                super::refcount::candidate(Val::object(id));
                Val::object(id)
            }
        };
        self.regex_store.states.borrow_mut().insert(
            obj.data,
            RegexState {
                engine,
                global: flags.contains('g'),
                cursor: None,
            },
        );
        self.regex_store.set(f, obj, NAME, self.regex_text(pattern));
        // A fresh regex has null state, including `group`. Find() reuses the
        // first group list it allocates so TG's map parser does not grow the
        // list table on every match.
        for field in [MATCH, GROUP, INDEX, NEXT, TEXT] {
            self.regex_store.set(f, obj, field, Val::null());
        }
        // `flags` is the flags text it was made with (null when none was given).
        let flags_var = if flags_value.tag == 0x00 { Val::null() } else { self.regex_text(flags) };
        self.regex_store.set(f, obj, FLAGS, flags_var);
        Ok(obj)
    }

    pub(crate) fn regex_find(
        &self,
        f: &Frame,
        subject: Val,
        hay: Val,
        start: Val,
        end: Val,
        chars: bool,
    ) -> Result<Val, String> {
        // The same haystack is passed hundreds of times while TG parses a DMM.
        // `render_val` clones the whole 190 KiB string on every call; a cached Rc
        // turns that into a pointer copy and keeps the parser off the allocator.
        let text = if hay.tag == 0x06 {
            self.string_rc(hay.data)
        } else {
            std::rc::Rc::new(self.render_val(&hay))
        };
        let text = text.as_str();
        let mut states = self.regex_store.states.borrow_mut();
        let state = states.get_mut(&subject.data).ok_or("invalid regex")?;
        let (mut start_byte, end_byte) = bounds(text, start, end, chars);
        if state.global
            && let Some((last, next)) = state.cursor
            && (last == hay || (last.tag == 0x06 && self.string_rc(last.data).as_str() == text))
        {
            start_byte = start_byte.max(next);
        }
        let captures = if start_byte <= end_byte {
            state
                .engine
                .captures_from_pos(&text[..end_byte], start_byte)
                .map_err(|error| format!("Regex fail: {error}"))?
        } else {
            None
        };
        let Some(captures) = captures else {
            if let Some((value, _)) = state.cursor.take() {
                crate::runtime::refcount::candidate(value);
            }
            self.regex_store.set(f, subject, NEXT, Val::null());
            return Ok(Val::num(0.0));
        };
        let matched = captures.get(0).ok_or("missing whole regex match")?;
        let offset = |byte: usize| {
            if chars {
                text[..byte.min(text.len())].chars().count() + byte.saturating_sub(text.len())
            } else {
                byte
            }
        };
        let next = if matched.start() == matched.end() {
            advance(text, matched.end())
        } else {
            matched.end()
        };
        let index = Val::num((offset(matched.start()) + 1) as f32);
        let group = if captures.len() > 1 {
            let entries: Vec<Val> = (1..captures.len())
                .map(|i| {
                    captures
                        .get(i)
                        .filter(|capture| !capture.as_str().is_empty())
                        .map_or_else(Val::null, |capture| self.regex_text(capture.as_str()))
                })
                .collect();
            let existing = self.regex_store.fields[2]
                .and_then(|id| {
                    let objects = f.objects.borrow();
                    object_field(f, objects.get(subject.data as usize)?, id)
                })
                .unwrap_or(Val::null());
            if existing.tag == 0x28 {
                f.lists().dirty(existing.data);
                let old = f.dmlists.borrow().get(existing.data as usize).cloned().unwrap_or_default();
                for &value in &old {
                    crate::runtime::refcount::track_remove(value);
                }
                for &value in &entries {
                    crate::runtime::refcount::track_add(value);
                }
                if let Some(list) = f.dmlists.borrow_mut().get_mut(existing.data as usize) {
                    *list = entries;
                }
                existing
            } else {
                Val { tag: 0x28, data: f.push_list(entries) }
            }
        } else {
            Val::null()
        };
        let cursor = state.global.then_some((hay, next));
        if let Some((old, _)) = std::mem::replace(&mut state.cursor, cursor) {
            crate::runtime::refcount::candidate(old);
        }
        // A global Find keeps the text it searched in `text`.
        if state.global {
            let searched = if hay.tag == 0x06 { hay } else { self.regex_text(text) };
            self.regex_store.set(f, subject, TEXT, searched);
        }
        self.regex_store
            .set(f, subject, 1, self.regex_text(matched.as_str()));
        self.regex_store.set(f, subject, 2, group);
        self.regex_store.set(f, subject, 3, index);
        self.regex_store.set(
            f,
            subject,
            4,
            if state.global {
                Val::num((offset(next) + 1) as f32)
            } else {
                Val::null()
            },
        );
        Ok(index)
    }

    /// The matches `splittext(text, R, ...)` splits on, as byte spans of the whole match
    /// and each group: matches that start at `from` or later in `text[..limit]`. An empty
    /// match where the current piece starts is skipped (dd.exe: `"\d*"` splits "a12b"
    /// into "a", "b", "").
    pub(crate) fn regex_split(
        &self,
        subject: Val,
        text: &str,
        from: usize,
        limit: usize,
    ) -> Result<Vec<Vec<Option<(usize, usize)>>>, String> {
        let states = self.regex_store.states.borrow();
        let state = states.get(&subject.data).ok_or("invalid regex")?;
        let limit = limit.min(text.len());
        let (mut pos, mut piece_start) = (from, 0);
        let mut out = Vec::new();
        while pos <= limit {
            let Some(captures) = state
                .engine
                .captures_from_pos(&text[..limit], pos)
                .map_err(|error| format!("Regex fail: {error}"))?
            else {
                break;
            };
            let spans: Vec<Option<(usize, usize)>> =
                (0..captures.len()).map(|i| captures.get(i).map(|m| (m.start(), m.end()))).collect();
            let (m_start, m_end) = spans[0].ok_or("missing whole regex match")?;
            if m_start == m_end && m_start == piece_start {
                if m_start >= limit {
                    break;
                }
                pos = advance(text, m_start);
                continue;
            }
            out.push(spans);
            piece_start = m_end;
            pos = if m_start == m_end { advance(text, m_end) } else { m_end };
        }
        Ok(out)
    }

    /// `R.Replace(hay, replacement, Start, End)` and `replacetext(hay, R, ...)`. The
    /// replacement is text (with `$1`..`$9`, `$0`/`$&`, `` $` ``, `$'` and `$$`) or a proc,
    /// called with the match and its groups (trailing unmatched groups left off), whose
    /// return value is inserted. A non-global regex replaces the first match and then
    /// holds the result in `text`, the match position in `index` and the position just
    /// past the replacement in `next`; `match` and `group` keep what they held (dd.exe).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn regex_replace(
        &self,
        f: &Frame,
        subject: Val,
        hay: Val,
        replacement: Val,
        start: Val,
        end: Val,
        chars: bool,
        depth: usize,
    ) -> Result<Val, String> {
        let text = self.render_val(&hay);
        let proc_index = (replacement.tag == 0x26).then_some(replacement.data as usize);
        let replacement = if proc_index.is_some() { String::new() } else { self.render_val(&replacement) };
        // Collect the matches first: a replacement proc may use regexes itself.
        let (global, matches) = {
            let states = self.regex_store.states.borrow();
            let state = states.get(&subject.data).ok_or("invalid regex")?;
            let (mut search, end) = bounds(&text, start, end, chars);
            let mut matches: Vec<Vec<Option<(usize, usize)>>> = Vec::new();
            while search <= end {
                let Some(captures) = state
                    .engine
                    .captures_from_pos(&text[..end], search)
                    .map_err(|error| format!("Regex fail: {error}"))?
                else {
                    break;
                };
                let spans: Vec<Option<(usize, usize)>> =
                    (0..captures.len()).map(|i| captures.get(i).map(|m| (m.start(), m.end()))).collect();
                let (m_start, m_end) = spans[0].ok_or("missing whole regex match")?;
                matches.push(spans);
                if !state.global {
                    break;
                }
                search = if m_start == m_end { advance(&text, m_end) } else { m_end };
            }
            (state.global, matches)
        };
        let mut out = String::with_capacity(text.len());
        let mut copied = 0;
        let mut first_index = None;
        for spans in &matches {
            let (m_start, m_end) = spans[0].unwrap_or((copied, copied));
            out.push_str(&text[copied..m_start]);
            first_index.get_or_insert(m_start);
            if let Some(index) = proc_index {
                let mut args: Vec<Val> = spans.iter().map(|span| match span {
                    Some((a, b)) => self.regex_text(&text[*a..*b]),
                    None => Val::null(),
                }).collect();
                while args.len() > 1 && args.last().is_some_and(|v| v.tag == 0x00) {
                    args.pop();
                }
                let result = self.call_frame_nowait(index, args, depth + 1, Val::null(), f)?;
                out.push_str(&self.render_val(&result));
            } else {
                expand(&mut out, &text, spans, &replacement);
            }
            copied = m_end;
        }
        let next_out = out.len();
        out.push_str(&text[copied..]);
        let result = self.regex_text(out);
        if !global && let Some(index) = first_index {
            let position = |byte: usize, within: &str| {
                if chars { within[..byte.min(within.len())].chars().count() } else { byte }
            };
            let result_text = self.render_val(&result);
            self.regex_store.set(f, subject, TEXT, result);
            self.regex_store.set(f, subject, INDEX, Val::num((position(index, &text) + 1) as f32));
            self.regex_store.set(f, subject, NEXT, Val::num((position(next_out, &result_text) + 1) as f32));
        }
        Ok(result)
    }
}

/// Rewrite a DM pattern into the Rust regex dialect.
///
/// BYOND's class parser (the `[` case of its regex atom parser) differs from Rust's:
/// a `]` or `-` right after `[` or `[^` is a literal member; `[`, `&` and `~` are plain
/// characters, never a nested class or a set operation; a `-` is a range only between
/// a member and a following character other than `]`, and a range ends the run, so the
/// next `-` is literal. `\l`/`\L` use ASCII letters, inside classes too. A reversed
/// range is a compile error in both dialects.
fn translate_pattern(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len() + 8);
    let mut chars = pattern.chars().peekable();
    // Inside a class: whether the previous member can start a range.
    let mut in_class = false;
    let mut pending = false;
    let escape = |out: &mut String, c: char| {
        out.push('\\');
        out.push(c);
    };
    while let Some(c) = chars.next() {
        if c == '\\' {
            let next = chars.next();
            match next {
                Some('l') => out.push_str("[A-Za-z]"),
                Some('L') => out.push_str("[^A-Za-z]"),
                Some(e) => escape(&mut out, e),
                None => out.push('\\'),
            }
            // A shorthand set cannot start a range; an escaped character can.
            pending = in_class && !matches!(next, Some('d' | 'D' | 's' | 'S' | 'w' | 'W' | 'l' | 'L'));
            continue;
        }
        if !in_class {
            out.push(c);
            if c == '[' {
                in_class = true;
                if chars.peek() == Some(&'^') {
                    out.push(chars.next().unwrap_or('^'));
                }
                if let Some(&first @ (']' | '-')) = chars.peek() {
                    chars.next();
                    escape(&mut out, first);
                }
                pending = out.ends_with("\\]") || out.ends_with("\\-");
            }
            continue;
        }
        match c {
            ']' => {
                in_class = false;
                out.push(']');
            }
            '-' if pending && !matches!(chars.peek(), None | Some(']')) => {
                out.push('-');
                // The range end is one character (or an escape); it closes the run.
                match chars.next() {
                    Some('\\') => {
                        out.push('\\');
                        if let Some(e) = chars.next() {
                            out.push(e);
                        }
                    }
                    Some(e @ ('[' | '-' | '&' | '~')) => escape(&mut out, e),
                    Some(e) => out.push(e),
                    None => {}
                }
                pending = false;
            }
            '[' | '-' | '&' | '~' => {
                escape(&mut out, c);
                pending = true;
            }
            _ => {
                out.push(c);
                pending = true;
            }
        }
    }
    out
}

fn advance(text: &str, byte: usize) -> usize {
    byte + text[byte..].chars().next().map_or(1, char::len_utf8)
}

fn bounds(text: &str, start: Val, end: Val, chars: bool) -> (usize, usize) {
    let convert = |index: usize, is_end: bool| {
        if chars {
            return text
                .char_indices()
                .map(|(byte, _)| byte)
                .chain(std::iter::once(text.len()))
                .nth(index)
                .unwrap_or(if is_end { text.len() } else { text.len() + 1 });
        }
        let mut byte = index.min(text.len());
        while !text.is_char_boundary(byte) {
            byte += 1;
        }
        if !is_end && index > text.len() {
            text.len() + 1
        } else {
            byte
        }
    };
    let start = start.as_f32() as i64;
    let end = end.as_f32() as i64;
    let start = convert(start.saturating_sub(1).max(0) as usize, false);
    let end = if end <= 0 {
        text.len()
    } else {
        convert(end as usize - 1, true)
    };
    (start, end)
}

/// A text replacement for one match: `$1`..`$9` groups, `$0` and `$&` the whole match,
/// `` $` `` the text before it, `$'` the text after it, and `$$` a dollar sign.
fn expand(out: &mut String, text: &str, spans: &[Option<(usize, usize)>], replacement: &str) {
    let (m_start, m_end) = spans.first().copied().flatten().unwrap_or((0, 0));
    let group = |i: usize| spans.get(i).copied().flatten().map_or("", |(a, b)| &text[a..b]);
    let mut chars = replacement.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '$' {
            match chars.peek().copied() {
                Some('$') => {
                    chars.next();
                }
                Some(d @ '0'..='9') => {
                    chars.next();
                    out.push_str(group((d as u8 - b'0') as usize));
                    continue;
                }
                Some('&') => {
                    chars.next();
                    out.push_str(&text[m_start..m_end]);
                    continue;
                }
                Some('`') => {
                    chars.next();
                    out.push_str(&text[..m_start]);
                    continue;
                }
                Some('\'') => {
                    chars.next();
                    out.push_str(&text[m_end..]);
                    continue;
                }
                _ => {}
            }
        }
        out.push(c);
    }
}
