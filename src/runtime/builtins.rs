//! Built-in procedures, lists, formatting, and JSON conversion.

use super::icons::PIXELS;
use super::state::*;

/// Text as dd.exe writes it to disk (`text2file`, `file << x`): every `\n` becomes
/// `\r\n`, other bytes (a lone `\r` too) are kept, and one `\r\n` ends the write.
/// tests/probes_diff/textfilenl.
pub(crate) fn disk_text(text: &str) -> Vec<u8> {
    let text = strip_text_markers(text);
    let mut out = Vec::with_capacity(text.len() + 2);
    for &byte in text.as_bytes() {
        if byte == b'\n' {
            out.push(b'\r');
        }
        out.push(byte);
    }
    out.extend_from_slice(b"\r\n");
    out
}

/// File bytes as `file2text` returns them: every `\r` is dropped, so CRLF and LF
/// files read the same and a lone `\r` disappears.
pub(crate) fn text_from_disk(bytes: &[u8]) -> String {
    let kept: Vec<u8> = bytes.iter().copied().filter(|&b| b != b'\r').collect();
    String::from_utf8_lossy(&kept).into_owned()
}

/// Copy a directory tree, creating directories as needed (fcopy("a/", "b/")).
fn copy_tree(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

fn file_pattern_matches(mut pattern: &[u8], mut name: &[u8]) -> bool {
    let mut retry = None;
    while let Some((&byte, rest)) = name.split_first() {
        match pattern.split_first() {
            Some((&b'*', tail)) => {
                retry = Some((tail, name));
                pattern = tail;
            }
            Some((&token, tail)) if token == byte || token == b'?' && byte != b'.' => {
                pattern = tail;
                name = rest;
            }
            _ if matches!(pattern.first(), Some(b'?')) && byte == b'.' => {
                pattern = &pattern[1..];
            }
            _ => {
                let Some((tail, remaining)) = retry else { return false };
                let Some((_, remaining)) = remaining.split_first() else { return false };
                retry = Some((tail, remaining));
                pattern = tail;
                name = remaining;
            }
        }
    }
    pattern.iter().all(|&byte| matches!(byte, b'*' | b'?'))
}

impl<'a> Vm<'a> {
    pub(crate) fn next_u64(&self) -> u64 {
        let mut rng = self.rng.borrow_mut();
        (u64::from(rng.next_u32()) << 32) | u64::from(rng.next_u32())
    }

    /// One draw in [0, 1): the next 32-bit output over 2^32, as dd.exe's `rand()`.
    pub(crate) fn next_f64(&self) -> f64 {
        f64::from(self.rng.borrow_mut().next_u32()) / 4_294_967_296.0
    }

    pub(crate) fn list_to_params(&self, f: &Frame, value: Val) -> Result<Val, String> {
        if value.tag == 0 {
            return Ok(Val { tag: 0x06, data: self.alloc_string(String::new()) });
        }
        if value.tag != 0x28 {
            return Err("list2params requires a list".into());
        }
        if !f.lists().has_slot(value.data) {
            return Err("invalid list2params list".into());
        }
        let lists = f.lists();
        let items = f.list_keys(value.data);
        let mut encoded = Vec::with_capacity(items.len());
        let encode = |value: &Val| super::text::params_escape(&self.render_val(value));
        let encode_entry = |key: Val, value: Option<&Val>| {
            let mut field = encode(&key);
            if let Some(value) = value.filter(|value| value.tag != 0) {
                field.push('=');
                field.push_str(&encode(value));
            }
            field
        };
        for item in items {
            let member = lists.get(value.data, item);
            if let Some(nested) = member.filter(|v| v.tag == 0x28) {
                for child in lists.items(nested.data) {
                    encoded.push(encode_entry(item, Some(&child)));
                }
            } else {
                encoded.push(encode_entry(item, member.as_ref()));
            }
        }
        Ok(Val { tag: 0x06, data: self.alloc_string(encoded.join("&")) })
    }

    pub(crate) fn truthy(&self, v: &Val) -> bool {
        if v.tag == 0x06 {
            let index = v.data as usize;
            if let Some(text) = self.strings.get(index) {
                return !text.is_empty();
            }
            return self.world.dyn_strings.borrow().nonempty(index - self.strings.len());
        }
        // A deleted object's references read as null.
        if v.tag == 0x29 {
            return self.heap().exists(v.data);
        }
        // `del(list)` kills the list id; every surviving reference reads as null.
        if v.tag == 0x28 && v.data != u32::MAX {
            return self.lists().is_live(v.data);
        }
        v.truthy()
    }

    /// Append interned text directly to a concatenation buffer.
    pub(super) fn append_text_value(&self, out: &mut String, value: Val) {
        if value.tag != 0x06 {
            out.push_str(&self.render_val(&value));
        } else if let Some(text) = self.strings.get(value.data as usize) {
            out.push_str(text);
        } else if let Some(text) = self.world.dyn_strings.borrow().get(value.data as usize - self.strings.len()) {
            out.push_str(&text);
        }
    }

    pub(crate) fn render_val(&self, v: &Val) -> String {
        match v.tag {
            _ if is_typepath_list_default(*v) => String::new(),
            0x00 | super::appearance::APPEARANCE => String::new(),
            0x2A => format_val(v, self.strings),
            0x06 => self.string_of(v.data),
            PIXELS => "/icon".to_string(),
            0x0c => self.icon_store.resource_name(v.data)
                .unwrap_or_else(|| format!("<invalid resource {}>", v.data)),
            0x26 => self.proc_paths.get(v.data as usize).cloned().unwrap_or_default(),
            0x28 => "/list".to_string(),
            super::generator::BINOBJ => self.generator_text(*v).unwrap_or_default(),
            0x3b if v.data == 0 => "/client".to_string(),
            0x24 if builtin_type_path(v.data).is_some() => builtin_type_path(v.data).unwrap_or_default().to_string(),
            0x27 if *v != CONSOLE_LOG => self.string_of(v.data),
            0x2b => {
                let vecs = self.world.vectors.borrow();
                match vecs.get(v.data as usize) {
                    Some(vec) if vec.dim >= 3 => format!(
                        "vector({},{},{})",
                        format_val(&Val::num(vec.x), self.strings),
                        format_val(&Val::num(vec.y), self.strings),
                        format_val(&Val::num(vec.z), self.strings)
                    ),
                    Some(vec) => format!(
                        "vector({},{})",
                        format_val(&Val::num(vec.x), self.strings),
                        format_val(&Val::num(vec.y), self.strings)
                    ),
                    None => "vector(0,0)".to_string(),
                }
            }
            0x08 | 0x09 | 0x0A | 0x0B | 0x20 | 0x3F | 0x59 => self
                .class_paths
                .get(v.data as usize)
                .cloned()
                .unwrap_or_else(|| format!("type{}", v.tag)),
            // An object renders as its `name` (or its `/client` key), not as its
            // type path. Without this arm every object fell through to
            // format_val and printed `type41` (tag 0x29 as decimal), which is
            // what tgui showed in the info/doc panes.
            0x29 => self.render_interpolation(*v, 1, 0),
            _ => format_val(v, self.strings),
        }
    }

    pub(crate) fn render_interpolation(&self, value: Val, code: u8, article: u8) -> String {
        self.render_interpolation_named(value, code, article, None)
    }

    pub(crate) fn format_in(&self, f: &Frame, pat: &[u8], args: &[Val], depth: usize) -> Result<String, String> {
        let error = std::cell::RefCell::new(None);
        let out = dm_format_str(pat, args, |value, code, article| {
            if error.borrow().is_some() { return String::new(); }
            let name = match self.call_operator_args(f, value, "\"\"", &[], depth) {
                Ok(value) => value.filter(|v| v.tag == 0x06),
                Err(e) => { *error.borrow_mut() = Some(e); return String::new(); }
            };
            self.render_interpolation_named(value, code, article, name)
        }, |v| self.ref_text(v), |v| self.pronoun_gender(v));
        match error.into_inner() { Some(e) => Err(e), None => Ok(out) }
    }

    fn pronoun_gender(&self, value: Val) -> Option<u8> {
        if value.tag != 0x29 {
            return None;
        }
        let class = self.heap().allocated_class(value.data)?;
        let is_atom = matches!(self.world.class_tags.get(class as usize), Some(0x08..=0x0B));
        if !is_atom && !self.class_is_client(class) {
            return None;
        }
        let gender = self.field_by_name(value, "gender")
            .filter(|v| v.tag == 0x06)
            .map(|v| self.string_of(v.data));
        Some(match gender.as_deref() {
            Some("male") => 1,
            Some("female") => 2,
            Some("plural") => 3,
            _ => 0,
        })
    }

    fn render_interpolation_named(&self, value: Val, code: u8, article: u8, converted: Option<Val>) -> String {
        // `\a`, `\A`, `\the`, `\The` (6..=9) also apply to text, which is its own
        // name, and turn a number into "" (dd.exe, OpenDream Text/StringInterpolation).
        let articled = (6..=9).contains(&article);
        if articled && value.tag == 0x2A {
            return String::new();
        }
        if articled && value.tag == 0x06 {
            return self.article_text(value, code, article, false);
        }
        if value.tag != 0x29 {
            return self.render_val(&value);
        }
        let Some(class) = self.heap().allocated_class(value.data) else { return String::new() };
        // A built-in datum (`/sound`, `/savefile`, ...) has no DMB class, so its
        // type path comes from the built-in registry. dd.exe prints the path.
        if let Some(builtin) = self.builtin_types.borrow().get(&value.data) {
            if builtin.path == super::filters::FILTER_PATH {
                return self.filter_text(value);
            }
            return builtin.path.clone();
        }
        // A /database renders as its file path, a /database/query as its text.
        if let Some(text) = self.database_display(value) {
            return text;
        }
        let path = self.class_paths.get(class as usize).map_or("", String::as_str);
        // A /generator (or a subtype) prints the description of the generator it holds.
        if self.class_is_generator(class) {
            return self.generator_value(value).and_then(|g| self.generator_text(g)).unwrap_or_default();
        }
        let atom = matches!(self.world.class_tags.get(class as usize), Some(0x08..=0x0B));
        let is_client = self.class_is_client(class);
        if let Some(name) = converted {
            if !atom && !articled {
                return self.render_val(&name);
            }
            let plural = (atom || is_client)
                && self.field_by_name(value, "gender").is_some_and(|v| v.tag == 0x06 && self.string_of(v.data) == "plural");
            return self.article_text(name, code, article, plural);
        }
        // BYOND stringifies a `/client` as its display `key`, never its `name`
        // var or type path. TG's adminwho interpolates the client directly.
        if is_client {
            let Some(key) = self.field_by_name(value, "key").filter(|v| v.tag == 0x06) else {
                return String::new();
            };
            if !articled {
                return self.render_val(&key);
            }
            let plural = self.field_by_name(value, "gender").is_some_and(|v| v.tag == 0x06 && self.string_of(v.data) == "plural");
            return self.article_text(key, code, article, plural);
        }
        let name = self.heap().get(value.data, self.name_id).filter(|v| v.tag == 0x06);
        if atom {
            let Some(name) = name else { return String::new() };
            let plural = self.field_by_name(value, "gender").is_some_and(|v| v.tag == 0x06 && self.string_of(v.data) == "plural");
            return self.article_text(name, code, article, plural);
        }
        if self.is_image_family(class) {
            let Some(name) = name else { return String::new() };
            return if articled {
                self.article_text(name, code, article, false)
            } else {
                self.render_val(&name)
            };
        }
        // Plain `/datum`: uses `name` only when it is a text string (including "");
        // missing, null, or non-text `name` falls back to its type path (dd.exe).
        let Some(name) = name else { return path.to_owned() };
        if !articled {
            return self.render_val(&name);
        }
        // dd.exe's GetLocGendId reads gender for atoms (value types 1..=4) and
        // clients (type 5); every other datum gets gender 0. A /datum with
        // gender = PLURAL therefore still takes "a"/"A", not "some"/"Some".
        self.article_text(name, code, article, false)
    }

    /// A name with the article `article` asks for: none for a proper noun (a `\proper`
    /// marker, or a capital first letter without `\improper`).
    fn article_text(&self, name: Val, code: u8, article: u8, plural: bool) -> String {
        let original = self.render_val(&name);
        if original.is_empty() {
            return original;
        }
        let text = &original;
        let marker = (name.tag == 0x06)
            .then(|| self.string_raw.get(name.data as usize)).flatten()
            .and_then(|raw| raw.strip_prefix(&[0xFF])).and_then(|raw| raw.first());
        let marker = marker.copied().or_else(|| {
            text.strip_prefix('\u{fffd}').and_then(|s| s.as_bytes().first().copied())
                .filter(|b| matches!(b, 0x15 | 0x16))
        });
        let text = if matches!(marker, Some(0x15 | 0x16)) {
            text.trim_start_matches('\u{fffd}').trim_start_matches(['\u{15}', '\u{16}'])
        } else { text.as_str() };
        // BYOND only inserts an article before alphabetic names it reads as
        // improper. A leading digit or punctuation (the ticket statclick's
        // dynamic "0" name is the live example), and leading whitespace
        // (OpenDream Text/StringInterpolation3), are treated as proper, so even
        // an explicit `\the`/`\a` prints them bare. `\improper` still overrides.
        let first = text.chars().next();
        let proper = marker == Some(0x15)
            || marker != Some(0x16)
                && first.is_some_and(|c| c.is_uppercase() || !c.is_alphabetic());
        if proper || text.is_empty() {
            return original;
        }
        let vowel = text.starts_with(['a', 'e', 'i', 'o', 'u', 'A', 'E', 'I', 'O', 'U']);
        let prefix = match (article, code) {
            (6, _) if plural => "some ",
            (7, _) if plural => "Some ",
            (6, _) if vowel => "an ",
            (6, _) => "a ",
            (7, _) if vowel => "An ",
            (7, _) => "A ",
            (9, _) | (_, 2) => "The ",
            (8, _) | (_, 1) => "the ",
            _ => "",
        };
        // Article selection inspects the visible name; interpolation retains its controls.
        format!("{prefix}{original}")
    }

    pub(crate) fn output(&self, target: Val, text: &str) -> Result<(), String> {
        use std::io::Write;

        if target.tag == 0x27 && target != CONSOLE_LOG {
            let path = self.resolve_path(&self.string_of(target.data));
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|err| format!("output to {}: {err}", path.display()))?;
            }
            let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&path)
                .map_err(|err| format!("output to {}: {err}", path.display()))?;
            file.write_all(&disk_text(text)).map_err(|err| format!("output to {}: {err}", path.display()))?;
        } else if let Some(clients) = self.wire_targets(&target) {
            // A client/mob/world target on the wire server: stock DD sends the
            // string bytes verbatim, including text-macro pairs. The net loop
            // reconstructs 0xFF + code from rustyond's U+FFFD marker form.
            self.outbound.borrow_mut().push(Outbound::Output { clients, text: text.to_string(), control: None });
        } else if target == CONSOLE_LOG {
            // Only an explicit world.log write goes to the server console.
            println!("{}", strip_text_markers(text));
        }
        Ok(())
    }

    /// Static DMB text may be borrowed across calls into DM. Dynamic text
    /// needs an owned snapshot so the intern table can grow in the callee.
    pub(crate) fn string_text(&self, id: u32) -> std::borrow::Cow<'_, str> {
        self.strings.get(id as usize).map_or_else(
            || std::borrow::Cow::Owned(self.string_of(id)),
            |text| std::borrow::Cow::Borrowed(text.as_str()),
        )
    }

    pub(crate) fn string_of(&self, id: u32) -> String {
        if let Some(s) = self.strings.get(id as usize) {
            return s.clone();
        }
        let base = self.strings.len() as u32;
        if id >= base {
            if let Some(s) = self.world.dyn_strings.borrow().get((id - base) as usize) {
                return s.into_owned();
            }
        }
        String::new()
    }

    /// A stable ref-counted view of an interned string. Unlike `string_of`, this
    /// clones only an `Rc` pointer after the first lookup, so callers can hold the
    /// text across mutations without copying the whole string.
    pub(crate) fn string_rc(&self, id: u32) -> std::rc::Rc<String> {
        if let Some((cached, text)) = self.string_cache.borrow().as_ref() && *cached == id {
            return text.clone();
        }
        let text = if let Some(text) = self.strings.get(id as usize) {
            text.clone()
        } else if let Some(text) = self.world.dyn_strings.borrow().get(id as usize - self.strings.len()) {
            text.into_owned()
        } else {
            return Default::default();
        };
        let text = std::rc::Rc::new(text);
        self.string_cache.replace(Some((id, text.clone())));
        text
    }

    /// Only a newly issued independent spelling can relinquish its last row.
    pub(super) fn new_text_argument(&self, text: String) -> (u32, bool) {
        let next = self.strings.len() + self.world.dyn_strings.borrow().len();
        let id = self.alloc_string(text);
        (id, id as usize == next && self.world.dyn_strings.borrow().last_insert_had_no_alias)
    }

    pub(crate) fn alloc_string(&self, s: String) -> u32 {
        self.world.dyn_strings.borrow_mut().intern(self.strings, s, || self.exec.current_proc(),
            |id, text| self.string_raw.get(id as usize).is_none_or(|raw| text_bytes_match(raw, text)))
    }

    /// Intern a name native code keeps as a raw id (a field key, a cached
    /// lookup). With `RUSTYOND_STRING_RECLAIM` the row is pinned: the value
    /// scan cannot see raw ids, so the text must never be released.
    pub(crate) fn alloc_name(&self, name: impl AsRef<str>) -> u32 {
        let id = self.alloc_string(name.as_ref().to_owned());
        let mut pool = self.world.dyn_strings.borrow_mut();
        if pool.reclaiming() { pool.pin(self.strings, id); }
        id
    }

    pub(crate) fn resolve_path(&self, rel: &str) -> std::path::PathBuf {
        let direct = std::path::Path::new(rel);
        if direct.is_absolute() {
            return direct.to_path_buf();
        }
        let mut p = std::path::PathBuf::from(&self.base_dir);
        for part in rel.split('/') {
            if part.is_empty() || part == "." {
                continue;
            }
            if part == ".." {
                p.pop();
                continue;
            }
            p.push(part);
        }
        p
    }

    /// fdel(path): a path ending in `/` deletes that directory and everything in it;
    /// any other path deletes one file (a directory named without the slash stays,
    /// and the result is 0). 1 on success (dd.exe, probe `worldfix`).
    pub(crate) fn delete_path(&self, raw: &str) -> bool {
        let path = self.resolve_path(raw);
        if raw.ends_with('/') || raw.ends_with('\\') {
            path.is_dir() && std::fs::remove_dir_all(&path).is_ok()
        } else {
            std::fs::remove_file(&path).is_ok()
        }
    }

    /// fcopy(src, dst). When both names end in `/` the directory tree is copied.
    /// Otherwise `src` is one file (or resource). dd.exe opens `dst` before it
    /// reads `src`, so a failed copy still leaves an empty destination file; it
    /// also creates the directories leading to `dst` first, so `fcopy("a.txt",
    /// "dir/")` leaves `dir/` behind and fails (probes `worldfix`, `fcopyempty`).
    pub(crate) fn copy_path(&self, src: Val, dst_raw: &str) -> bool {
        let is_dir_name = |s: &str| s.ends_with('/') || s.ends_with('\\');
        let dst = self.resolve_path(dst_raw);
        if matches!(src.tag, 0x06 | 0x27) {
            let src_raw = self.string_of(src.data);
            if is_dir_name(&src_raw) {
                let from = self.resolve_path(&src_raw);
                return is_dir_name(dst_raw) && from.is_dir() && copy_tree(&from, &dst).is_ok();
            }
        }
        let dir = if is_dir_name(dst_raw) { Some(dst.as_path()) } else { dst.parent() };
        if let Some(dir) = dir
            && std::fs::create_dir_all(dir).is_err()
        {
            return false;
        }
        if is_dir_name(dst_raw) {
            return false;
        }
        let Ok(mut file) = std::fs::File::create(&dst) else {
            return false;
        };
        let Some(bytes) = self.file_bytes(src) else {
            return false;
        };
        std::io::Write::write_all(&mut file, &bytes).is_ok()
    }

    pub(crate) fn file_bytes(&self, file: Val) -> Option<std::borrow::Cow<'_, [u8]>> {
        match file.tag {
            0x0c => self.icon_store.resource(file.data),
            0x29 if self.is_savefile(file) => self.savefile_bytes(file.data).map(std::borrow::Cow::Owned),
            PIXELS | 0x29 => self.icon_file_bytes(file).map(std::borrow::Cow::Owned),
            0x06 | 0x27 => std::fs::read(self.resolve_path(&self.string_of(file.data)))
                .ok().map(std::borrow::Cow::Owned),
            _ => None,
        }
    }

    pub(crate) fn md5_text(bytes: &[u8]) -> String {
        use md5::{Digest, Md5};
        format!("{:x}", Md5::digest(bytes))
    }

    /// gradient(item, ..., index), Gradient (0x164): `args` is the argument list. The
    /// index is a named `index` or else the last item, and must be a number ("missing
    /// index"). When the first item is a list, as in gradient(G, i) with G a variable,
    /// that list is the gradient.
    pub(crate) fn gradient_args(&self, f: &Frame, args: Val) -> Result<String, String> {
        let lists = f.lists();
        let mut entries = if args.tag == 0x28 { lists.items(args.data) } else { Vec::new() };
        let named_index = entries.iter().find_map(|&e| self.gradient_named(f, args, e, "index"));
        // A list first: gradient(G, index), the index being the second item.
        if let Some(&first) = entries.first()
            && first.tag == 0x28
        {
            let index = named_index.or_else(|| entries.get(1).copied()).unwrap_or_else(Val::null);
            if index.tag != 0x2A {
                return Err("missing index".into());
            }
            return self.gradient_list(f, first, index);
        }
        let index = match named_index {
            Some(index) => index,
            None => match entries.iter().rposition(|&e| !self.gradient_is_named(f, args, e, true)) {
                Some(at) if entries[at].tag == 0x2A => entries.remove(at),
                _ => Val::null(),
            },
        };
        if index.tag != 0x2A {
            return Err("missing index".into());
        }
        self.gradient_eval(f, args, &entries, index.as_f32(), true)
    }

    /// gradient(G, index), GradientIndex (0x163): G must be a list ("bad gradient"); an
    /// index that isn't a number is 0.
    pub(crate) fn gradient_list(&self, f: &Frame, list: Val, index: Val) -> Result<String, String> {
        if list.tag != 0x28 {
            return Err("bad gradient".into());
        }
        let entries = f.lists().items(list.data);
        let index = if index.tag == 0x2A { index.as_f32() } else { 0.0 };
        self.gradient_eval(f, list, &entries, index, false)
    }

    /// The value of a `name = value` entry of `list` (the key text with a value).
    fn gradient_named(&self, f: &Frame, list: Val, entry: Val, name: &str) -> Option<Val> {
        (list.tag == 0x28 && entry.tag == 0x06 && self.string_of(entry.data) == name)
            .then(|| f.lists().get(list.data, entry))
            .flatten()
    }

    /// `space = n` is a setting in any gradient; `index = n` only in the argument form.
    fn gradient_is_named(&self, f: &Frame, list: Val, entry: Val, args_form: bool) -> bool {
        self.gradient_named(f, list, entry, "space").is_some()
            || (args_form && self.gradient_named(f, list, entry, "index").is_some())
    }

    /// Evaluate gradient items (positions, colors, "loop", "space" = n) at `index`.
    fn gradient_eval(&self, f: &Frame, list: Val, entries: &[Val], index: f32, args_form: bool) -> Result<String, String> {
        use super::colors::GradientItem;
        let mut space = 0;
        let mut items = Vec::with_capacity(entries.len());
        for &entry in entries {
            if let Some(v) = self.gradient_named(f, list, entry, "space") {
                // Truncated to a byte; anything but 1..3 is RGB.
                space = v.as_f32().clamp(0.0, 255.0) as i32;
                continue;
            }
            if self.gradient_is_named(f, list, entry, args_form) {
                continue;
            }
            match entry.tag {
                0x2A => items.push(GradientItem::Position(entry.as_f32())),
                0x06 => {
                    let text = self.string_of(entry.data);
                    if text == "loop" {
                        items.push(GradientItem::Loop);
                    } else {
                        items.push(GradientItem::Color(super::colors::parse(&text)));
                    }
                }
                _ => {}
            }
        }
        super::colors::gradient(&items, space, index).ok_or_else(|| "bad gradient".into())
    }

    pub(crate) fn sha1_text(bytes: &[u8]) -> String {
        use sha1::{Digest, Sha1};
        format!("{:x}", Sha1::digest(bytes))
    }

    pub(crate) fn flist(&self, value: Val) -> Result<Vec<Val>, String> {
        // BYOND treats a non-text argument like an omitted path.
        let path = if value.tag == 0x06 {
            self.string_of(value.data).replace('\\', "/")
        } else {
            String::new()
        };
        let (directory, pattern) = path.rsplit_once('/').unwrap_or(("", &path));
        // BYOND expands wildcards only in the final path component.
        if directory.contains(['*', '?']) {
            return Ok(Vec::new());
        }
        let directory = self.resolve_path(directory);
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(err) if matches!(err.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {
                return Ok(Vec::new());
            }
            Err(err) => return Err(format!("flist({path:?}): {err}")),
        };
        let pattern = if pattern.is_empty() { "*".to_owned() } else { pattern.to_ascii_lowercase() };
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|err| format!("flist({path:?}): {err}"))?;
            let mut name = entry.file_name().to_string_lossy().into_owned();
            if !file_pattern_matches(pattern.as_bytes(), name.to_ascii_lowercase().as_bytes()) {
                continue;
            }
            if entry.path().is_dir() {
                name.push('/');
            }
            names.push(name);
        }
        names.sort_by_cached_key(|name| (name.to_ascii_lowercase(), name.clone()));
        Ok(names.into_iter().map(|name| Val { tag: 0x06, data: self.alloc_string(name) }).collect())
    }

    pub(crate) fn next_rand(&self) -> f32 {
        self.next_f64() as f32
    }

    /// Flag the owner of a tracked `verbs` list after an actual mutation. TG's
    /// `add_verb` is a DMB proc that uses `verbs +=`, so this is what drives the
    /// runtime `0x0026` appearance refresh for admin verbs.
    pub(super) fn mark_verbs_list_dirty(&self, id: u32) {
        if let Some(&owner) = self.verb_list_owners.borrow().get(&id) {
            self.mark_verbs_dirty(owner);
        }
        if let Err(why) = self.savefile_dir_changed(id) {
            eprintln!("[rustyond] savefile dir edit not applied: {why}");
        }
    }

    pub(super) fn client_screen_owner(&self, list: u32) -> Option<u32> {
        let mut cache = self.world.screen_owners.borrow_mut();
        cache.get_or_insert_with(|| {
            let mut owners = std::collections::HashMap::new();
            for &client in self.vm_clients.borrow().iter() {
                if let Some(screen) = self.field_by_name(Val::object(client), "screen")
                    && screen.tag == 0x28
                {
                    owners.entry(screen.data).or_insert(client);
                }
            }
            owners
        }).get(&list).copied()
    }

    fn client_screen_add(&self, f: &Frame, list: Val, value: Val) -> bool {
        if list.tag != 0x28 || self.client_screen_owner(list.data).is_none() { return false; }
        let values = if value.tag == 0x28 { f.list_items(value.data) } else { vec![value] };
        for value in values {
            let movable = value.tag == 0x29 && matches!(f.heap().kind_of(value.data), 0x08 | 0x09);
            let present = f.lists().last_position(list.data, value).is_some();
            if movable && !present { f.lists().append(list.data, &[value], &[]); }
        }
        true
    }

    /// Whether a client's own screen list is already what storing it again would
    /// give: no object is on it twice.
    ///
    /// `RUSTDREAM_DISABLE=screen_edit_in_place` stores a checked copy every time.
    pub(super) fn screen_edit_stands(&self, list: Val) -> bool {
        if list.tag != 0x28 || crate::engine::rustdream_disabled("screen_edit_in_place") { return false; }
        let mut ids: Vec<u32> = self.lists().with_positions(list.data, |items|
            items.iter().filter(|v| v.tag == 0x29).map(|v| v.data).collect());
        ids.sort_unstable();
        ids.windows(2).all(|pair| pair[0] != pair[1])
    }

    /// Direct `client.screen = list(...)` is just as keyed as the add paths:
    /// a second reference to the same movable collapses to one entry (dd.exe).
    pub(crate) fn client_screen_assign(&self, f: &Frame, value: Val) -> Val {
        if value.tag != 0x28 {
            return value;
        }
        let mut kept = Vec::with_capacity(f.list_items(value.data).len());
        for item in f.list_items(value.data) {
            let movable = item.tag == 0x29 && matches!(f.heap().kind_of(item.data), 0x08 | 0x09);
            if movable && kept.iter().any(|prior| val_eq(prior, &item)) {
                continue;
            }
            kept.push(item);
        }
        Val { tag: 0x28, data: f.lists().create(kept, false) }
    }

    /// BYOND's `.verbs` list is a newest-first unique set of procpaths: each
    /// added procpath not already present is prepended at index 0.
    fn verbs_add_value(&self, f: &Frame, list: Val, value: Val) -> bool {
        if list.tag != 0x28 || !f.world.verb_lists.borrow().contains(list.data) {
            return false;
        }
        let items = if value.tag == 0x28 { f.list_keys(value.data) } else { vec![value] };
        let lists = f.lists();
        let before = lists.len(list.data);
        for item in items {
            if item.tag == 0x26 && !lists.contains(list.data, item) {
                lists.dirty(list.data);
                lists.insert_items(list.data, 0, &[item]);
            }
        }
        if lists.len(list.data) != before {
            self.mark_verbs_list_dirty(list.data);
        }
        true
    }

    /// `list += value` mutates the list in place; client.screen adds are unique.
    pub(crate) fn dm_add_inplace(&self, f: &Frame, a: Val, b: Val) -> Val {
        if self.client_screen_add(f, a, b) { return a; }
        if self.vis_add_value(a, b) {
            return a;
        }
        if self.verbs_add_value(f, a, b) {
            return a;
        }
        if a.tag == 0x28 {
            let lists = f.lists();
            let before = lists.len(a.data);
            if lists.is_alist(a.data) {
                lists.alist_merge(a.data, b, true);
            } else if b.tag == 0x28 {
                let (items, values) = (f.list_keys(b.data), lists.values_of(b.data));
                lists.append(a.data, &items, &values);
            } else {
                // `L += null` appends a null (dd.exe).
                lists.append(a.data, &[b], &[]);
            }
            if lists.len(a.data) != before {
                self.mark_verbs_list_dirty(a.data);
            }
            return a;
        }
        self.dm_add(f, a, b)
    }

    /// `list -= value` removes the last copy of each item in place, with its value.
    pub(crate) fn dm_sub_inplace(&self, f: &Frame, a: Val, b: Val) -> Val {
        let atom_view = (a.tag == 0x28).then(|| f.world.contents.borrow().atom_of_view(a.data)).flatten();
        if let Some((owner, kind)) = atom_view {
            if kind == 0x0b {
                let rm = if b.tag == 0x28 { f.list_keys(b.data) } else { vec![b] };
                for turf in rm {
                    if turf.tag == 0x29 && object_tag(f, turf.data) == 0x0A {
                        set_loc(f, turf.data, Val::null());
                    }
                }
            } else {
                self.remove_atom_contents(f, owner, b);
            }
            return a;
        }
        if self.vis_sub_value(a, b) {
            return a;
        }
        if a.tag == 0x28 {
            // `RUSTYOND_WIRE_LOG=hud_detail`: identify the list as a client's
            // `screen` before touching it, so the trace can show exactly which
            // objects DM asked to remove and which were actually found.
            let screen_client = if crate::net::trace("hud_detail") {
                self.client_screen_owner(a.data)
            } else {
                None
            };
            let lists = f.lists();
            let before = lists.len(a.data);
            let mut rm = if b.tag == 0x28 {
                f.list_keys(b.data)
            } else {
                vec![b]
            };
            if let Some(client) = screen_client {
                let rhs: Vec<u32> = rm.iter()
                    .filter(|v| v.tag == 0x29)
                    .map(|v| v.data)
                    .collect();
                eprintln!("[hud_detail] screen_sub client={client} list={} rhs={rhs:?}", a.data);
            }
            // dd.exe quirk: `AL -= AL` on an alist removes only its first key.
            if b == a && lists.is_alist(a.data) {
                rm.truncate(1);
            }
            let mut removed = Vec::new();
            if lists.is_alist(a.data) {
                for r in &rm {
                    if lists.remove_key(a.data, *r) && r.tag == 0x29 && screen_client.is_some() {
                        removed.push(r.data);
                    }
                }
            } else if screen_client.is_none() && before >= 64 && rm.len() >= 16 {
                lists.subtract_items(a.data, &rm);
            } else {
                for r in &rm {
                    if let Some(position) = lists.last_position(a.data, *r) {
                        if screen_client.is_some() && r.tag == 0x29 {
                            removed.push(r.data);
                        }
                        lists.cut(a.data, position..position + 1);
                    }
                }
            }
            if let Some(client) = screen_client {
                let rhs: Vec<u32> = rm.iter()
                    .filter(|v| v.tag == 0x29)
                    .map(|v| v.data)
                    .collect();
                let not_found: Vec<u32> = rhs.into_iter()
                    .filter(|id| !removed.contains(id))
                    .collect();
                eprintln!(
                    "[hud_detail] screen_sub done client={client} removed={removed:?} not_found={not_found:?} len {} -> {}",
                    before,
                    lists.len(a.data)
                );
            }
            if lists.len(a.data) != before {
                self.mark_verbs_list_dirty(a.data);
            }
            return a;
        }
        Val::num(a.as_f32() - b.as_f32())
    }

    /// `L &= M` keeps only the items that are present in M (list intersection, in place),
    /// with the values they had in L.
    pub(crate) fn dm_band(&self, f: &Frame, a: Val, b: Val) -> Val {
        if self.vis_keep_value(a, b) {
            return a;
        }
        if a.tag == 0x28 {
            let keep: Vec<Val> = if b.tag == 0x28 { f.list_keys(b.data) } else { vec![b] };
            let lists = f.lists();
            let before = lists.len(a.data);
            if lists.is_alist(a.data) {
                for key in lists.items(a.data) {
                    if !keep.iter().any(|k| val_eq(&key, k)) {
                        lists.remove_key(a.data, key);
                    }
                }
                if lists.len(a.data) != before {
                    self.mark_verbs_list_dirty(a.data);
                }
                return a;
            }
            let items = super::arith::multiset_and(f.list_items(a.data), keep);
            lists.replace_items(a.data, items);
            if lists.len(a.data) != before {
                self.mark_verbs_list_dirty(a.data);
            }
            return a;
        }
        Val::num(super::pure::bit_op("&", a.as_f32(), b.as_f32(), true))
    }

    /// `L |= x` on a list is BYOND's union: append the items not already present, with
    /// their values.
    pub(crate) fn dm_bor(&self, f: &Frame, a: Val, b: Val) -> Val {
        if self.vis_add_value(a, b) {
            return a;
        }
        if self.verbs_add_value(f, a, b) {
            return a;
        }
        if a.tag == 0x28 {
            let lists = f.lists();
            let target = a.data;
            let before = lists.len(target);
            if lists.is_alist(target) {
                lists.alist_merge(target, b, false);
                if lists.len(target) != before {
                    self.mark_verbs_list_dirty(target);
                }
                return a;
            }
            let (more, values) = if b.tag == 0x28 {
                (f.list_keys(b.data), lists.values_of(b.data))
            } else {
                (vec![b], Vec::new())
            };
            let mut added: Vec<Val> = Vec::new();
            for m in more {
                if !lists.contains(target, m) && !added.iter().any(|x| val_eq(x, &m)) {
                    added.push(m);
                }
            }
            lists.append(target, &added, &values);
            if !added.is_empty() {
                self.mark_verbs_list_dirty(target);
            }
            return Val { tag: 0x28, data: target };
        }
        Val::num(super::pure::bit_op("|", a.as_f32(), b.as_f32(), true))
    }

    /// `L + x`: a new list with L's items, then x's (a list's items and values).
    pub(crate) fn dm_add(&self, f: &Frame, a: Val, b: Val) -> Val {
        if a.tag == 0x28 {
            let id = if a == WORLD_CONTENTS
                || f.atom_contents_len(a.data).is_some()
                || f.world.vars_proxies.borrow().contains_key(&a.data)
            {
                f.push_list(f.list_items(a.data))
            } else {
                f.lists().copy(a.data, None)
            };
            self.dm_add_inplace(f, Val { tag: 0x28, data: id }, b);
            return Val { tag: 0x28, data: id };
        }
        if b.tag == 0x28 {
            if a.tag == 0x00 {
                let id = if b == WORLD_CONTENTS
                    || f.atom_contents_len(b.data).is_some()
                    || f.world.vars_proxies.borrow().contains_key(&b.data)
                {
                    f.push_list(f.list_items(b.data))
                } else {
                    f.lists().copy(b.data, None)
                };
                return Val { tag: 0x28, data: id };
            }
            return Val::null();
        }
        if a.tag == 0x06 || b.tag == 0x06 {
            let mut text = String::new();
            self.append_text_value(&mut text, a);
            self.append_text_value(&mut text, b);
            let id = self.alloc_string(text);
            return Val { tag: 0x06, data: id };
        }
        if a.tag == 0x00 && b.tag == 0x00 {
            return Val::null();
        }
        if a.tag == 0x00 {
            return b;
        }
        if b.tag == 0x00 {
            return a;
        }
        if a.tag == 0x2a && b.tag == 0x2a {
            return Val::num(a.as_f32() + b.as_f32());
        }
        Val::null()
    }

    pub(crate) fn builtin_call(
        &self,
        cname: &str,
        target: Val,
        argv: &[Val],
        f: &Frame,
    ) -> Option<Result<Val, String>> {
        // Native icon values are not DMB objects, but DM still calls their
        // built-in procs with ordinary method-call syntax in some contexts.
        if let Some(result) = self.icon_method_call(f, target, cname, argv) {
            return Some(result);
        }
        // A list method on a value that is not a list is a runtime error in
        // dd.exe. This covers both the typepath-list sentinel and the
        // `string_list(/datum/foo)` shape, where a bare typepath is passed to a
        // `list/...` parameter without being wrapped.
        let list_method = matches!(
            cname,
            "Join" | "Add" | "Remove" | "RemoveAll" | "Find" | "Copy" | "Cut" | "Insert"
                | "Swap" | "Splice"
        );
        if list_method && target.tag == 0x28 {
            let result = self.list_method(cname, target.data, argv, f);
            if let Err(why) = self.savefile_dir_changed(target.data) {
                return Some(Err(why));
            }
            return Some(result);
        }
        if list_method
            && (is_typepath_list_default(target)
                || matches!(target.tag, 0x08 | 0x09 | 0x0A | 0x0B | 0x20))
        {
            return Some(Err(format!(
                "Cannot execute {}.{}().",
                self.render_val(&target),
                cname
            )));
        }
        if cname == "length" || cname == "file" || cname == "file2text"
            || cname == "fexists" || cname == "text2file" || cname == "text2path"
            || cname == "fcopy" || cname == "fdel" || cname == "frename"
        {
            let a0 = argv.first().copied().unwrap_or(Val::null());
            match cname {
                "text2path" => {
                    let raw = self.string_of(a0.data);
                    let full = if raw.starts_with('/') {
                        raw.clone()
                    } else {
                        format!("/{raw}")
                    };
                    let found = self.class_by_path(&full);
                    let mut out = found.map_or_else(Val::null, |i| Val {
                        tag: class_type_tag(&self.class_paths[i]),
                        data: i as u32,
                    });
                    if out.tag == 0x00 {
                        if let Some(i) = self.proc_index.get(&full) {
                            out = Val { tag: 0x26, data: *i as u32 };
                        }
                    }
                    return Some(Ok(out));
                }
                "length" => {
                    let n = if a0 == WORLD_CONTENTS {
                        f.world_contents_len()
                    } else if a0.tag == 0x28 {
                        f.atom_contents_len(a0.data).unwrap_or_else(|| f.lists().len(a0.data))
                    } else if a0.tag == 0x06 {
                        self.string_of(a0.data).len()
                    } else if matches!(a0.tag, 0x0c | 0x27) {
                        self.file_bytes(a0).map_or(0, |bytes| {
                            if a0.tag == 0x0c {
                                self.icon_store.resource_len(a0.data).unwrap_or(bytes.len())
                            } else {
                                bytes.len()
                            }
                        })
                    } else {
                        0
                    };
                    return Some(Ok(Val::num(n as f32)));
                }
                "file" => {
                    let p = self.resolve_path(&self.string_of(a0.data));
                    let s = p.to_string_lossy().into_owned();
                    let id = self.alloc_string(s);
                    return Some(Ok(Val { tag: 0x27, data: id }));
                }
                "fexists" => {
                    let p = self.resolve_path(&self.string_of(a0.data));
                    return Some(Ok(Val::num(if p.exists() { 1.0 } else { 0.0 })));
                }
                "file2text" => {
                    let p = self.resolve_path(&self.string_of(a0.data));
                    let bytes = match std::fs::read(&p) {
                        Ok(b) => b,
                        Err(_) => return Some(Ok(Val::null())),
                    };
                    let id = self.alloc_string(text_from_disk(&bytes));
                    return Some(Ok(Val { tag: 0x06, data: id }));
                }
                "fcopy" | "fdel" | "frename" => {
                    let path_of = |v: &Val| -> String {
                        if v.tag == 0x06 || v.tag == 0x27 {
                            self.string_of(v.data)
                        } else {
                            String::new()
                        }
                    };
                    let dst_raw = argv.get(1).map(path_of).unwrap_or_default();
                    let ok = match cname {
                        "fcopy" => self.copy_path(a0, &dst_raw),
                        "fdel" => {
                            self.savefile_fdel(f, &self.resolve_path(&path_of(&a0)));
                            self.delete_path(&path_of(&a0))
                        }
                        _ => std::fs::rename(self.resolve_path(&path_of(&a0)), self.resolve_path(&dst_raw))
                            .is_ok(),
                    };
                    return Some(Ok(Val::num(if ok { 1.0 } else { 0.0 })));
                }
                "text2file" => {
                    let text = argv
                        .first()
                        .map(|v| self.string_of(v.data))
                        .unwrap_or_default();
                    let fp = self.resolve_path(
                        &argv
                            .get(1)
                            .map(|v| self.string_of(v.data))
                            .unwrap_or_default(),
                    );
                    if let Some(parent) = fp.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let ok = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&fp)
                        .and_then(|mut fh| std::io::Write::write_all(&mut fh, &disk_text(&text)))
                        .is_ok();
                    return Some(Ok(Val::num(if ok { 1.0 } else { 0.0 })));
                }
                _ => {}
            }
        }
        if target == WORLD && matches!(cname, "GetConfig" | "SetConfig") {
            let set = argv.first().map(|v| self.render_val(v)).unwrap_or_default();
            // The "env" set is the process environment: GetConfig reads it (null when
            // unset, and null with no name), SetConfig with text sets a variable and
            // any other value clears it (dd.exe, probe `worldfix`). Changes made this
            // run are kept in the set's map (null meaning cleared) instead of calling
            // the unsafe `std::env::set_var`.
            if set == "env" {
                let name = argv.get(1).filter(|v| v.tag != 0).map(|v| self.render_val(v));
                let Some(name) = name.filter(|n| !n.is_empty()) else {
                    return Some(Ok(Val::null()));
                };
                if cname == "GetConfig" {
                    // vc: bridge
                    if name == crate::engine::bridge::ENV_NAME {
                        return Some(Ok(self.engine.bridge.api_level(self)));
                    }
                    if let Some(v) = self.config_sets.borrow().get("env").and_then(|e| e.get(&name)) {
                        return Some(Ok(*v));
                    }
                    return Some(Ok(match std::env::var(&name) {
                        Ok(text) => Val { tag: 0x06, data: self.alloc_string(text) },
                        Err(_) => Val::null(),
                    }));
                }
                let value = argv.get(2).copied().unwrap_or_else(Val::null);
                let value = if value.tag == 0x06 { value } else { Val::null() };
                self.config_sets.borrow_mut().entry(set).or_default().insert(name, value);
                return Some(Ok(Val::null()));
            }
            return Some(self.disk_config(f, cname, &set, argv));
        }
        // `/client` membership query. BYOND returns the days of membership left,
        // or 0 for a non-member. A guest server has no hub identity, so every
        // client is a non-member: 0 is the exact answer, not a stub.
        if cname == "IsByondMember" {
            return Some(Ok(Val::num(0.0)));
        }
        if cname == "sound" {
            if self.debug.sound {
                let d: Vec<String> = argv
                    .iter()
                    .map(|v| format!("tag=0x{:02x},data={}", v.tag, v.data))
                    .collect();
                eprintln!("[sound] argc={} {:?}", argv.len(), d);
            }
            return Some(Ok(self.builtin_datum_new("/sound", argv, f).unwrap_or_else(Val::null)));
        }
        // `/savefile` methods: a savefile has no DMB class, so these are reached
        // through the built-in path. `ExportText` is BYOND's serialiser and is
        // what TG's icon2base64() reads its base64 out of.
        if target.tag == 0x29 && self.builtin_types.borrow().contains_key(&target.data) {
            let is_savefile = self
                .builtin_types
                .borrow()
                .get(&target.data)
                .is_some_and(|t| t.path == "/savefile");
            if is_savefile && let Some(result) = self.savefile_method(target.data, cname, argv) {
                return Some(result);
            }
        }
        if cname == "ispath" || cname == "islist" || cname == "istype" || cname == "isnum"
            || cname == "istext" || cname == "isfile" || cname == "ismob" || cname == "isobj"
            || cname == "isturf" || cname == "isarea" || cname == "isdatum"
        {
            let v = argv.first().copied().unwrap_or(Val::null());
            let type_tags = [0x20u8, 0x08, 0x09, 0x0A, 0x0B, 0x3b];
            let truth = match cname {
                "ispath" => v == LIST_TYPE || type_tags.contains(&v.tag) && (v.tag != 0x3b || v.data == 0),
                "islist" => v.tag == 0x28,
                "isnum" => v.tag == 0x2A,
                "istext" => v.tag == 0x06,
                "isfile" => matches!(v.tag, 0x0c | 0x27),
                "ismob" => v.tag == 0x08,
                "isobj" => v.tag == 0x09,
                "isturf" => v.tag == 0x0A,
                "isarea" => v.tag == 0x0B,
                "isdatum" => v.tag == 0x20,
                _ => {
                    // istype(value, type)
                    let ty = argv.get(1).copied().unwrap_or(Val::null());
                    let mut ok = false;
                    // A built-in datum (`/sound`, `/savefile`, ...) has no class
                    // id, so compare the recorded type path directly, including
                    // its ancestors (`/sound` is a `/datum`).
                    if let Some(builtin) = (v.tag == 0x29 && v.data < f.heap().arena_len())
                        .then(|| self.builtin_types.borrow().get(&v.data).cloned()).flatten()
                    {
                        let wanted = if ty.tag == 0x24 {
                            Some(self.string_of(ty.data))
                        } else if ty.tag == 0x06 {
                            Some(self.string_of(ty.data))
                        } else if ty.tag == 0x29 {
                            None
                        } else if type_tags.contains(&ty.tag) {
                            self.class_paths.get(ty.data as usize).cloned()
                        } else {
                            None
                        };
                        if let Some(wanted) = wanted {
                            ok = builtin.path == wanted
                                || builtin.path.starts_with(&format!("{wanted}/"))
                                || wanted == "/datum";
                        }
                        if !ok && type_tags.contains(&ty.tag) {
                            let target = ty.data as usize;
                            let is_datum_root = self
                                .class_paths
                                .get(target)
                                .is_some_and(|p| p == "/datum");
                            ok = is_datum_root;
                        }
                    } else if ty.tag == 0x3b {
                        // The built-in /client type path has no class id.
                        ok = ty.data == 0 && if v.tag == 0x29 {
                            f.heap().class_of(v.data).is_some_and(|class| self.class_is_client(class))
                        } else {
                            v.tag == 0x3b && v.data == 0
                        };
                    } else if let Some(matched) = self.istype_instance_or_appearance(f, v, ty) {
                        return Some(Ok(Val::num(f32::from(u8::from(matched)))));
                    } else if type_tags.contains(&ty.tag) {
                        let target = ty.data as usize;
                        let subj = if v.tag == 0x29 {
                            f.heap().allocated_class(v.data).map(|class| class as usize)
                        } else if type_tags.contains(&v.tag) {
                            Some(v.data as usize)
                        } else {
                            None
                        };
                        if let Some(mut ci) = subj {
                            for _ in 0..64 {
                                if ci == target {
                                    ok = true;
                                    break;
                                }
                                let p = *self.world.class_parents.get(ci).unwrap_or(&0xFFFF);
                                if p == 0xFFFF || p as usize >= self.class_paths.len() {
                                    break;
                                }
                                ci = p as usize;
                            }
                        }
                    } else {
                        ok = false;
                    }
                    ok
                }
            };
            return Some(Ok(Val::num(if truth { 1.0 } else { 0.0 })));
        }
        if cname == "type2top" || cname == "type2top_quiet" {
            if let Some(a) = argv.first() {
                let mut out = Val::null();
                if let Some(p) = self.class_paths.get(a.data as usize) {
                    let seg = p.rsplit('/').next().unwrap_or("").to_string();
                    let id = self.alloc_string(seg);
                    out = Val { tag: 0x06, data: id };
                }
                return Some(Ok(out));
            }
            return Some(Ok(Val::null()));
        }
        None
    }

    /// `jointext(L, Glue, Start, End)` and `L.Join(Glue, Start, End)` (an alist joins its
    /// keys). Glue that isn't text is "". Start and End that aren't numbers take their
    /// defaults (1 and 0); a position <= 0 counts from len+1, and both are clamped to
    /// 1..=len+1. The items joined are [Start, End).
    pub(crate) fn join_list(&self, f: &Frame, id: u32, glue: Val, start: Val, end: Val) -> String {
        let items = f.list_keys(id);
        let len = items.len() as i64;
        let position = |v: Val, default: i64| {
            let p = if v.tag == 0x2A { v.as_f32() as i64 } else { default };
            (if p <= 0 { len + 1 + p } else { p }).clamp(1, len + 1)
        };
        let (s0, e0) = (position(start, 1) as usize - 1, position(end, 0) as usize - 1);
        let glue = if glue.tag == 0x06 { self.string_of(glue.data) } else { String::new() };
        let parts: Vec<String> = items.get(s0..e0.max(s0)).unwrap_or(&[]).iter()
            .map(|v| if v.tag == 0x06 { self.string_of(v.data) } else { self.render_val(v) })
            .collect();
        parts.join(&glue)
    }

    pub(crate) fn list_method(&self, name: &str, id: u32, argv: &[Val], f: &Frame) -> Result<Val, String> {
        if name == "Add" && self.client_screen_owner(id).is_some() {
            for &value in argv { self.client_screen_add(f, Val { tag: 0x28, data: id }, value); }
            return Ok(Val::null());
        }
        // A list that died with its owner acts as null (lists.rs `kill`).
        if f.lists().is_dead(id) {
            return Err(format!("Cannot execute null.{name}()."));
        }
        if name == "Cut" && self.known_filter_list_owner(Val { tag: 0x28, data: id }).is_some() {
            return Err("special list may not be cut".into());
        }
        if self.client_image_list_owner(id).is_some()
            && let Some(result) = self.client_images_method(name, id, argv, f)
        {
            return result;
        }
        if let Some(result) = self.overlay_list_method(name, id, argv, f) {
            return result;
        }
        if id == WORLD_CONTENTS.data {
            match name {
                "Join" | "Find" | "Copy" => {}
                "Add" | "Insert" => return Err("cannot append to list".into()),
                "Cut" | "Remove" | "RemoveAll" => return Err("special list may not be cut".into()),
                _ => return Err(format!("{name} cannot modify world.contents")),
            }
        }
        if f.world.vars_proxies.borrow().contains_key(&id) || f.world.args_lists.borrow().contains(id) {
            match name {
                "Join" | "Find" | "Copy" => {}
                "Add" | "Insert" => return Err("cannot append to list".into()),
                "Remove" | "RemoveAll" => return Err("cannot remove from list".into()),
                "Cut" | "Splice" => return Err("special list may not be cut".into()),
                "Swap" => return Err("swap not allowed for this list".into()),
                _ => return Err(format!("{name} cannot modify special list")),
            }
        }
        if let Some(result) = self.vis_list_method(name, id, argv)? {
            return Ok(result);
        }
        let atom_view = f.world.contents.borrow().atom_of_view(id);
        if let Some((owner, kind)) = atom_view {
            match name {
                "Join" | "Find" | "Copy" => {}
                "Add" => {
                    for arg in argv {
                        if kind == 0x0b {
                            self.add_area_contents(f, owner, *arg)?;
                        } else {
                            self.add_atom_contents(f, owner, *arg)?;
                        }
                    }
                    return Ok(Val::null());
                }
                "Insert" => {
                    if argv.len() < 2 {
                        return Err("not enough arguments".into());
                    }
                    let len = f.atom_contents_len(id).unwrap_or(0);
                    let idx = argv.first().map(|v| v.as_f32()).unwrap_or(1.0) as i64;
                    if idx > len as i64 + 1 {
                        return Err("list index out of bounds".into());
                    }
                    let mut at = if idx < 1 { len } else { idx as usize - 1 };
                    for arg in argv.get(1..).unwrap_or(&[]) {
                        let count = if arg.tag == 0x28 { f.list_keys(arg.data).len() } else { 1 };
                        if kind == 0x0b {
                            self.add_area_contents(f, owner, *arg)?;
                        } else {
                            self.add_atom_contents(f, owner, *arg)?;
                        }
                        at += count;
                    }
                    return Ok(Val::num((at + 1) as f32));
                }
                "Remove" | "RemoveAll" => {
                    if kind == 0x0b {
                        let members: Vec<Val> = if name == "RemoveAll" || argv.is_empty() {
                            f.world.contents.borrow().area_items(f, owner).map(Val::object).collect()
                        } else {
                            argv.iter().copied().collect()
                        };
                        for turf in members {
                            if turf.tag == 0x29 && object_tag(f, turf.data) == 0x0A {
                                set_loc(f, turf.data, Val::null());
                            }
                        }
                        return Ok(Val::null());
                    }
                    let mut removed = 0usize;
                    for arg in argv {
                        removed += self.remove_atom_contents(f, owner, *arg);
                    }
                    // dd.exe's contents.Remove returns 0 after detaching the atom.
                    return Ok(if name == "Remove" {
                        Val::num(0.0)
                    } else {
                        Val::num(removed as f32)
                    });
                }
                "Cut" | "Splice" => {
                    let items = f.list_items(id);
                    let start = argv.first().map(|v| v.as_f32()).unwrap_or(1.0);
                    let end = argv.get(1).map(|v| v.as_f32()).unwrap_or(0.0);
                    let (s0, e0) = if name == "Splice" && argv.len() >= 3 {
                        splice_range(start, end, items.len())
                    } else {
                        list_range(start, end, items.len())?
                    };
                    for item in &items[s0..e0] {
                        if item.tag != 0x29 {
                            continue;
                        }
                        if kind == 0x0b {
                            if object_tag(f, item.data) == 0x0A {
                                set_loc(f, item.data, Val::null());
                            }
                        } else if object_loc(f, item.data) == Some(owner) {
                            set_loc(f, item.data, Val::null());
                        }
                    }
                    if name == "Splice" {
                        for arg in argv.get(2..).unwrap_or(&[]) {
                            if kind == 0x0b {
                                self.add_area_contents(f, owner, *arg)?;
                            } else {
                                self.add_atom_contents(f, owner, *arg)?;
                            }
                        }
                    }
                    return Ok(Val::null());
                }
                "Swap" => return Err("swap not allowed for this list".into()),
                _ => return Err(format!("unsupported atom.contents method {name}")),
            }
        }
        let lists = f.lists();
        let alist = lists.is_alist(id);
        // List arguments contribute their items (an alist its keys).
        let spread = |args: &[Val]| -> Vec<Val> {
            args.iter().flat_map(|a| if a.tag == 0x28 { f.list_keys(a.data) } else { vec![*a] }).collect()
        };
        let verb_owner = matches!(name, "Add" | "Remove" | "RemoveAll" | "Cut" | "Insert" | "Swap" | "Splice")
            .then(|| self.verb_list_owners.borrow().get(&id).copied())
            .flatten();
        let result = (|| -> Result<Val, String> {
        match name {
            "Join" => {
                let arg = |i: usize| argv.get(i).copied().unwrap_or_else(Val::null);
                let out = self.join_list(f, id, arg(0), arg(1), arg(2));
                let len = out.len();
                if len < 128 { return Ok(Val { tag: 6, data: self.alloc_string(out) }); }
                let (id, fresh) = self.new_text_argument(out);
                if fresh {
                    self.world.dyn_strings.borrow_mut().last_join = Some((f as *const Frame as usize, id, len, self.exec.current_proc()));
                }
                Ok(Val { tag: 6, data: id })
            }
            "Add" => {
                if f.world.verb_lists.borrow().contains(id) {
                    for &v in argv {
                        self.verbs_add_value(f, Val { tag: 0x28, data: id }, v);
                    }
                    return Ok(Val::null());
                }
                // dd.exe: a list argument adds its items and carries their values.
                for v in argv {
                    if alist {
                        lists.alist_merge(id, *v, true);
                    } else if v.tag == 0x28 {
                        let (more, values) = (f.list_keys(v.data), lists.values_of(v.data));
                        lists.append(id, &more, &values);
                    } else {
                        lists.append(id, &[*v], &[]);
                    }
                }
                Ok(Val::null())
            }
            "Remove" => {
                // The last copy of each item goes, with its value.
                let mut removed = false;
                let mut targets = spread(argv);
                // As `AL -= AL`: an alist removing itself loses only its first key.
                if alist && argv.len() == 1 && argv[0] == (Val { tag: 0x28, data: id }) {
                    targets.truncate(1);
                }
                for v in targets {
                    if alist {
                        removed |= lists.remove_key(id, v);
                        continue;
                    }
                    if let Some(position) = lists.last_position(id, v) {
                        lists.cut(id, position..position + 1);
                        removed = true;
                    }
                }
                Ok(Val::num(f32::from(u8::from(removed))))
            }
            "RemoveAll" => {
                // DM reference: list args contribute their items, and the result is the
                // number of items removed.
                let targets = spread(argv);
                if targets.is_empty() {
                    return Ok(Val::num(0.0));
                }
                let items = f.list_keys(id);
                let matches = |v: &Val| targets.iter().any(|target| val_eq(v, target));
                if alist {
                    let removed = items.iter().filter(|key| matches(key) && lists.remove_key(id, **key)).count();
                    return Ok(Val::num(removed as f32));
                }
                let removed = lists.remove_all(id, &items, matches);
                Ok(Val::num(removed as f32))
            }
            "Find" => {
                vm_count!(list_find);
                // Find(Elem, Start=1, End=0) searches [Start, End); End 0 is len+1, and an
                // End below 0 or past len+1 is out of bounds. A negative Start finds
                // nothing (dd.exe). An alist answers 1 or 0 for the key, ignoring both.
                let v = argv.first().copied().unwrap_or_else(Val::null);
                if alist {
                    return Ok(Val::num(f32::from(u8::from(lists.contains(id, v)))));
                }
                f.with_list_positions(id, |items| {
                    let len = items.len() as i64;
                    let number = |i: usize| argv.get(i).filter(|a| a.tag == 0x2A).map(|a| a.as_f32() as i64);
                    let start = number(1).unwrap_or(1);
                    let end = match number(2).unwrap_or(0) {
                        0 => len + 1,
                        e if e < 0 || e > len + 1 => return Err("list index out of bounds".into()),
                        e => e,
                    };
                    if start < 0 {
                        return Ok(Val::num(0.0));
                    }
                    let (s0, e0) = (start.max(1) as usize - 1, end as usize - 1);
                    let found = items.get(s0..e0.max(s0)).unwrap_or(&[]).iter().position(|x| find_eq(x, &v));
                    Ok(Val::num(found.map_or(0.0, |p| (s0 + p + 1) as f32)))
                })
            }
            "Copy" | "Cut" => {
                let start = argv.first().map(|v| v.as_f32()).unwrap_or(1.0);
                let end = argv.get(1).map(|v| v.as_f32()).unwrap_or(0.0);
                let view = (id == WORLD_CONTENTS.data || atom_view.is_some()).then(|| f.list_keys(id));
                let len = view.as_ref().map_or_else(|| lists.len(id), Vec::len);
                let (s0, e0) = list_range(start, end, len)?;
                if alist {
                    // Only the whole alist may be copied or cut; Start 0 means the same
                    // as Start 1 for this form (both empty the association tree).
                    if !((start as i64 == 0 || start as i64 == 1) && end as i64 == 0) {
                        return Err("list index out of bounds".into());
                    }
                    if name == "Copy" {
                        return Ok(Val { tag: 0x28, data: lists.copy(id, None) });
                    }
                    for key in &f.list_keys(id)[s0..e0] {
                        lists.remove_key(id, *key);
                    }
                    return Ok(Val::null());
                }
                if name == "Copy" && let Some(items) = view {
                    // A contents view has no storage of its own: copy what it shows.
                    Ok(Val { tag: 0x28, data: f.push_list(items[s0..e0].to_vec()) })
                } else if name == "Copy" {
                    Ok(Val { tag: 0x28, data: lists.copy(id, Some(s0..e0)) })
                } else {
                    lists.cut(id, s0..e0);
                    Ok(Val::null())
                }
            }
            "Insert" => {
                // dd.exe checks the argument count before any list-type rule.
                if argv.len() < 2 {
                    return Err("not enough arguments".into());
                }
                // dd.exe: an index of 0 or below appends; past len+1 is out of bounds. List
                // arguments insert their items, without values. Returns the index just after
                // the inserted items.
                if alist {
                    return Err("insert not allowed for this list".into());
                }
                let idx = argv.first().map(|v| v.as_f32()).unwrap_or(1.0) as i64;
                let len = lists.len(id);
                if idx > len as i64 + 1 {
                    return Err("list index out of bounds".into());
                }
                if f.world.verb_lists.borrow().contains(id) {
                    let before = lists.len(id);
                    for &v in argv.get(1..).unwrap_or(&[]) {
                        self.verbs_add_value(f, Val { tag: 0x28, data: id }, v);
                    }
                    let added = lists.len(id).saturating_sub(before);
                    return Ok(Val::num((added + 1) as f32));
                }
                let at = if idx < 1 { len } else { idx as usize - 1 };
                let inserted = spread(argv.get(1..).unwrap_or(&[]));
                lists.dirty(id);
                let n = lists.insert_items(id, at, &inserted);
                Ok(Val::num((n + 1) as f32))
            }
            "Swap" => {
                if alist || f.world.verb_lists.borrow().contains(id) {
                    return Err("swap not allowed for this list".into());
                }
                let a = argv.first().map(|v| v.as_f32()).unwrap_or(0.0) as usize;
                let b = argv.get(1).map(|v| v.as_f32()).unwrap_or(0.0) as usize;
                lists.swap_items(id, a, b)?;
                Ok(Val::null())
            }
            "Splice" => {
                // Splice(Start, End, Item1, Item2, ...): the range is replaced by the items
                // (list arguments spliced in, without values); the removed items' values go.
                let start = argv.first().map(|v| v.as_f32()).unwrap_or(1.0);
                let end = argv.get(1).map(|v| v.as_f32()).unwrap_or(0.0);
                if alist {
                    return Err("special list may not be spliced".into());
                }
                // dd.exe only takes List_Splice's clamping path when item arguments are
                // present; a two-argument Splice is List_Cut and keeps Cut's strict range.
                let (s0, e0) = if argv.len() >= 3 {
                    splice_range(start, end, lists.len(id))
                } else {
                    list_range(start, end, lists.len(id))?
                };
                let repl = spread(argv.get(2..).unwrap_or(&[]));
                lists.cut(id, s0..e0);
                lists.insert_items(id, s0, &repl);
                Ok(Val::null())
            }
            _ => Ok(Val::null()),
        }
        })();
        if result.is_ok() && let Some(owner) = verb_owner {
            self.mark_verbs_dirty(owner);
        }
        result
    }

    /// `json_encode(v)`, compact.
    pub(crate) fn json_encode_val(&self, f: &Frame, v: &Val) -> String {
        self.json_encode_with_flags(f, v, 0).unwrap_or_default()
    }

    /// `json_encode(v, flags)`: bit 0 (`1`) is `JSON_PRETTY_PRINT`, bit 1 (`2`)
    /// is `JSON_STRICT` (non-string keys in associative lists raise
    /// `"JSON encoding error"`).
    pub(crate) fn json_encode_with_flags(&self, f: &Frame, v: &Val, flags: i64) -> Result<String, String> {
        let pretty = (flags & 1) != 0;
        let strict = (flags & 2) != 0;
        let node = self.json_node(f, v, 0, strict, &mut Vec::new())?;
        Ok(if pretty { node.pretty(0) } else { node.compact() })
    }

    /// A value as BYOND's JSON. A list with associated values (and every alist) is an
    /// object with one entry per item, so duplicate keys repeat; other lists are arrays.
    /// `.vars` proxy lists always encode as JSON objects (skipping `"vars"`).
    /// Keys are text except numbers, which dd.exe writes bare (`{5:null}`) unless
    /// `JSON_STRICT` is set (which raises `"JSON encoding error"` for any non-string key).
    /// Numbers are written as `"[x]"` writes them (6 significant digits), NaN and infinities
    /// as `{"__number__":"NaN"}` objects (values only; bare float format as keys), a matrix
    /// as an inline 6-element array, filters as parameter objects, and recursion past depth
    /// 20 or back into an already-open container as `null`.
    fn json_node(
        &self,
        f: &Frame,
        v: &Val,
        depth: usize,
        strict: bool,
        open: &mut Vec<u32>,
    ) -> Result<JsonNode, String> {
        if depth >= 20 {
            return Ok(JsonNode::Raw("null".into()));
        }
        let text = |s: &str| JsonNode::Raw(json_encode_string(s));
        match v.tag {
            0x00 => Ok(JsonNode::Raw("null".into())),
            0x2A => {
                let x = v.as_f32();
                if x.is_nan() {
                    Ok(JsonNode::Special(if x.is_sign_negative() { "-NaN" } else { "NaN" }))
                } else if x.is_infinite() {
                    Ok(JsonNode::Special(if x < 0.0 { "-Infinity" } else { "Infinity" }))
                } else {
                    Ok(JsonNode::Raw(format_val(v, self.strings)))
                }
            }
            0x06 => Ok(text(&self.string_of(v.data))),
            0x28 if *v == LIST_TYPE => Ok(text("/list")),
            0x28 if open.contains(&v.data) => Ok(JsonNode::Raw("null".into())),
            0x28 => {
                let proxy_opt = f.world.vars_proxies.borrow().get(&v.data).copied();
                if let Some(proxy) = proxy_opt {
                    let items = f.list_keys(v.data);
                    open.push(v.data);
                    let mut entries = Vec::with_capacity(items.len());
                    for key in &items {
                        if key.tag == 0x06 && key.data == f.world.vars_id {
                            continue;
                        }
                        let name = match self.json_node(f, key, depth + 1, strict, open) {
                            Ok(n) => n.compact(),
                            Err(e) => {
                                open.pop();
                                return Err(e);
                            }
                        };
                        if let VarProxy::Obj(owner) = proxy {
                            let old = f.cache.get();
                            f.set_cache(Val::object(owner));
                            self.ensure_overlay_list(f, &Var::Field(key.data));
                            f.set_cache(old);
                        }
                        let value = vars_value(f, proxy, key.data);
                        let val_node = match self.json_node(f, &value, depth + 1, strict, open) {
                            Ok(n) => n,
                            Err(e) => {
                                open.pop();
                                return Err(e);
                            }
                        };
                        entries.push((name, val_node));
                    }
                    open.pop();
                    return Ok(JsonNode::Object(entries));
                }
                let lists = f.lists();
                let items = f.list_keys(v.data);
                let is_alist = lists.is_alist(v.data);
                let has_assoc = is_alist || lists.has_associations(v.data);
                let has_values = has_assoc && (is_alist || self.known_filter_list_owner(*v).is_none());
                open.push(v.data);
                let res = if !has_values {
                    let mut elems = Vec::with_capacity(items.len());
                    for x in &items {
                        elems.push(self.json_node(f, x, depth + 1, strict, open)?);
                    }
                    Ok(JsonNode::Array(elems))
                } else {
                    let mut entries = Vec::with_capacity(items.len());
                    for key in &items {
                        let name = match key.tag {
                            0x06 => self.json_node(f, key, depth + 1, strict, open)?.compact(),
                            0x2A => {
                                if strict {
                                    return Err("JSON encoding error".into());
                                }
                                format_val(key, self.strings)
                            }
                            _ => {
                                if strict {
                                    return Err("JSON encoding error".into());
                                }
                                // Non-string keys are converted to text before BYOND's
                                // JSON string writer, so consume markers here too.
                                // DD stringifies an object key as its bare name,
                                // unlike its value path (which adds an article).
                                let rendered = self.render_interpolation(*key, 0, 0);
                                json_encode_string(&rendered)
                            }
                        };
                        let value = lists.get(v.data, *key).unwrap_or_else(Val::null);
                        let val_node = self.json_node(f, &value, depth + 1, strict, open)?;
                        entries.push((name, val_node));
                    }
                    Ok(JsonNode::Object(entries))
                };
                open.pop();
                res
            }
            0x29 if self.is_filter(*v) => {
                let params = self.filter_json_entries(f, *v);
                let mut entries = Vec::with_capacity(params.len());
                for (k, val) in params {
                    let k_node = if depth + 1 >= 20 {
                        "null".to_owned()
                    } else {
                        json_encode_string(&k)
                    };
                    let val_node = self.json_node(f, &val, depth + 1, strict, open)?;
                    entries.push((k_node, val_node));
                }
                Ok(JsonNode::Object(entries))
            }
            _ => match self.matrix_components(f, *v) {
                Some(m) => {
                    let mut elems = Vec::with_capacity(6);
                    for &x in &m {
                        elems.push(self.json_node(f, &Val::num(x), depth, strict, open)?);
                    }
                    Ok(JsonNode::Inline(elems))
                }
                None => Ok(text(&self.render_interpolation(*v, 1, 0))),
            },
        }
    }

    pub(crate) fn json_to_val(&self, f: &Frame, j: &serde_json::Value) -> Val {
        match j {
            serde_json::Value::Null => Val::null(),
            serde_json::Value::Bool(b) => Val::num(if *b { 1.0 } else { 0.0 }),
            serde_json::Value::Number(n) => Val::num(n.as_f64().unwrap_or(0.0) as f32),
            serde_json::Value::String(t) => {
                let id = self.alloc_string(t.clone());
                Val { tag: 0x06, data: id }
            }
            serde_json::Value::Array(a) => {
                let items: Vec<Val> = a.iter().map(|x| self.json_to_val(f, x)).collect();
                let id = f.push_list(items);
                Val { tag: 0x28, data: id }
            }
            serde_json::Value::Object(o) => {
                // Keys become items in the object's order, each with its value.
                let id = f.push_list(Vec::new());
                for (k, v) in o.iter() {
                    let key = Val { tag: 0x06, data: self.alloc_string(k.clone()) };
                    let val = self.json_to_val(f, v);
                    f.lists().set(id, key, val);
                }
                Val { tag: 0x28, data: id }
            }
        }
    }


}

/// `Splice` bounds (only when it has item arguments): positive indices are one-based,
/// zero and negatives are offsets from the end clamped at 0, both ends clamp to len,
/// and a reversed range is swapped. This differs from `Cut`'s strict `list_range`.
pub(crate) fn splice_range(start: f32, end: f32, len: usize) -> (usize, usize) {
    let bound = |v: f32| -> usize {
        let n = v as i64;
        let at = if n > 0 { n - 1 } else { n + len as i64 };
        at.clamp(0, len as i64) as usize
    };
    let (s, e) = (bound(start), bound(end));
    if s <= e { (s, e) } else { (e, s) }
}

/// `Copy`/`Cut`/`Splice` bounds as zero-based `start..end`. dd.exe accepts 0 (the
/// default) through len+1 for both, and an end before the start is an empty range;
/// anything else, negatives included, is `list index out of bounds`.
pub(crate) fn list_range(start: f32, end: f32, len: usize) -> Result<(usize, usize), String> {
    let (start, end, limit) = (start as i64, end as i64, len as i64 + 1);
    if !(0..=limit).contains(&start) || !(0..=limit).contains(&end) {
        return Err("list index out of bounds".into());
    }
    let s0 = start.max(1) as usize - 1;
    let e0 = if end == 0 { len } else { end as usize - 1 };
    Ok((s0, e0.max(s0)))
}

impl<'a> Vm<'a> {
    /// Whether a value is a `/matrix` datum, from either the DMB class table or
    /// the built-in type record used by `matrix()` and `new /matrix`.
    pub(super) fn is_matrix_value(&self, f: &Frame, v: Val) -> bool {
        if v.tag != 0x29 {
            return false;
        }
        if self.builtin_types.borrow().get(&v.data).is_some_and(|t| t.path == "/matrix") {
            return true;
        }
        f.heap().class_of(v.data)
            .and_then(|class| self.class_paths.get(class as usize))
            .is_some_and(|path| path == "/matrix")
    }

    /// Whether an id is one of the internally shared `/matrix` values (the
    /// identity or a class's compiled transform). BYOND never hands those out
    /// from a transform read; `copy_matrix_value` materialises a fresh matrix
    /// first. This only guards a matrix proc that is still called on a shared
    /// stored value through an internal path.
    pub(crate) fn is_shared_transform(&self, id: u32) -> bool {
        id == self.shared_transform.get() || (self.shared_transform.get()..self.shared_transform_end).contains(&id)
    }

    /// BYOND materialises a fresh `/matrix` when a transform is read: the omitted
    /// default is an identity, a six-element list is converted, and an existing
    /// matrix is copied. Mutating the result (`transform.Scale()`) must not reach
    /// the atom or the interned appearance the value came from.
    pub(crate) fn copy_matrix_value(&self, f: &Frame, v: Val) -> Option<Val> {
        let m = match v.tag {
            0x00 => MATRIX_IDENTITY,
            0x2a if v.as_f32() == 0.0 => MATRIX_IDENTITY,
            0x28 => {
                let mut m = MATRIX_IDENTITY;
                let items = f.lists().items(v.data);
                for (slot, item) in m.iter_mut().zip(items.iter().take(6)) {
                    *slot = if item.tag == 0x2a { item.as_f32() } else { 0.0 };
                }
                m
            }
            0x29 => self.matrix_components(f, v)?,
            _ => return None,
        };
        self.new_matrix(f, m)
    }

    /// A matrix value's six components, or None for anything that isn't a matrix.
    pub(crate) fn matrix_components(&self, f: &Frame, v: Val) -> Option<[f32; 6]> {
        if !self.is_matrix_value(f, v) {
            return None;
        }
        if v.data >= f.heap().arena_len() { return None; }
        let mut out = [0.0f32; 6];
        for (i, id) in self.matrix_field_ids().into_iter().enumerate() {
            out[i] = f.heap().get(v.data, id)
                .unwrap_or_else(|| Val::num(if i == 0 || i == 4 { 1.0 } else { 0.0 }))
                .as_f32();
        }
        Some(out)
    }

    /// The interned ids of `a`..`f`. They are pinned names, so the ids never change.
    pub(crate) fn matrix_field_ids(&self) -> [u32; 6] {
        *self.matrix_field_ids.get_or_init(|| MATRIX_VARS.map(|name| self.alloc_name(name)))
    }

    pub(crate) fn write_matrix(&self, f: &Frame, v: Val, m: [f32; 6]) {
        for (i, id) in self.matrix_field_ids().into_iter().enumerate() {
            f.heap().set(v.data, id, Val::num(m[i]));
        }
    }

    pub(crate) fn new_matrix(&self, f: &Frame, m: [f32; 6]) -> Option<Val> {
        Some(self.alloc_matrix(f, m, &[]))
    }

    /// A new `/matrix` holding `m`, with any named-argument overrides applied after
    /// the components (the order `builtin_datum_new_named` gives them).
    pub(crate) fn alloc_matrix(&self, f: &Frame, m: [f32; 6], named: &[(String, Val)]) -> Val {
        let mut fields: Vec<(u32, Val)> = Vec::with_capacity(7 + named.len());
        fields.extend(self.matrix_field_ids().into_iter().zip(m).map(|(id, x)| (id, Val::num(x))));
        for (name, value) in named {
            let id = self.alloc_string(name.clone());
            match fields.iter_mut().find(|(k, _)| *k == id) {
                Some(slot) => slot.1 = *value,
                None => fields.push((id, *value)),
            }
        }
        let class_id = self.builtin_class("/matrix", &mut fields);
        let id = f.heap().alloc(class_id, &fields);
        self.register_builtin(id, "/matrix");
        Val::object(id)
    }

    /// One `MATRIX_*` operation (`op` without `MATRIX_MODIFY`) applied to `m` with
    /// its operands, as `matrix(M, ..., op)` and the /matrix procs run it. Every
    /// transform applies after `m` (dd.exe: Scale(2) then Translate(10) is
    /// 2|0|10|0|2|10).
    pub(crate) fn matrix_op(&self, f: &Frame, m: [f32; 6], op: u32, args: &[Val]) -> Result<[f32; 6], String> {
        const WRONG: &str = "Wrong number of arguments in matrix operation";
        let num = |v: Val| v.as_f32();
        let other = |i: usize| args.get(i).and_then(|v| self.matrix_components(f, *v));
        let [a, b, c, d, e, ft] = m;
        Ok(match (op, args.len()) {
            (0, 1) => other(0).ok_or(WRONG)?,
            // matrix(M, MATRIX_COPY) is a copy; M.Multiply(null) leaves M as it is.
            (0, 0) | (1, 0) => m,
            (1, 1) => match other(0) {
                Some(n) => matrix_multiply(m, n),
                None => {
                    let k = num(args[0]);
                    [a * k, b * k, c * k, d * k, e * k, ft * k]
                }
            },
            (2 | 3, 1) => {
                let o = other(0).ok_or(WRONG)?;
                let sign = if op == 2 { 1.0 } else { -1.0 };
                std::array::from_fn(|i| m[i] + sign * o[i])
            }
            (4, 0) => matrix_invert(m),
            (5, 1) => matrix_multiply(m, matrix_rotation(num(args[0]))),
            (6, 1 | 2) => {
                let x = num(args[0]);
                let y = args.get(1).map_or(x, |v| num(*v));
                [a * x, b * x, c * x, d * y, e * y, ft * y]
            }
            (7, 1 | 2) => {
                let x = num(args[0]);
                let y = args.get(1).map_or(x, |v| num(*v));
                [a, b, c + x, d, e, ft + y]
            }
            (8, 2) => matrix_interpolate(m, other(0).ok_or(WRONG)?, num(args[1])),
            _ => return Err(WRONG.into()),
        })
    }

    /// `matrix(...)` (MatrixNew): no arguments is the identity, six numbers are the
    /// components, `matrix(M)` copies, and a trailing `MATRIX_*` code applies that
    /// operation to the leading matrix (or the identity). `MATRIX_MODIFY` (128)
    /// changes the leading matrix in place and returns it.
    pub(crate) fn matrix_new(&self, f: &Frame, args: &[Val]) -> Result<Val, String> {
        let made = |m| self.new_matrix(f, m).ok_or_else(|| "cannot create /matrix".to_string());
        let lead = args.first().and_then(|v| self.matrix_components(f, *v));
        match (args.len(), lead) {
            (0, _) => return made(MATRIX_IDENTITY),
            (1, Some(m)) => return made(m),
            (6, None) if args.iter().all(|v| v.tag != 0x29) => {
                return made(std::array::from_fn(|i| args[i].as_f32()));
            }
            _ => {}
        }
        let code = args.last().map_or(0, |v| v.as_f32() as u32);
        let (base, operands) = match lead {
            Some(m) => (m, &args[1..args.len() - 1]),
            None => (MATRIX_IDENTITY, &args[..args.len() - 1]),
        };
        let result = self.matrix_op(f, base, code & 127, operands)?;
        if code & 128 != 0 && lead.is_some() {
            self.write_matrix(f, args[0], result);
            return Ok(args[0]);
        }
        made(result)
    }

    pub(super) fn matrix_method(name: &str) -> Option<u32> {
        Some(match name {
            "Multiply" => 1,
            "Add" => 2,
            "Subtract" => 3,
            "Invert" => 4,
            "Turn" => 5,
            "Scale" => 6,
            "Translate" => 7,
            "Interpolate" => 8,
            _ => return None,
        })
    }

    /// The `/matrix` procs the compiler emits as ordinary method calls. Every proc
    /// except `Interpolate` changes `src` in place and returns it.
    pub(crate) fn matrix_builtin(
        &self,
        f: &Frame,
        src: Val,
        name: &str,
        argv: &[Val],
    ) -> Option<Result<Val, String>> {
        let op = Self::matrix_method(name)?;
        let m = self.matrix_components(f, src)?;
        // A trailing null is an omitted argument (Scale(2) is Scale(2, null)).
        let mut args: Vec<Val> = argv.to_vec();
        while args.last().is_some_and(|v| v.tag == 0x00) {
            args.pop();
        }
        if matches!(op, 6 | 7) && args.is_empty() {
            args.push(Val::num(if op == 6 { 1.0 } else { 0.0 }));
        }
        let result = match self.matrix_op(f, m, op, &args) {
            Ok(result) => result,
            Err(error) => return Some(Err(error)),
        };
        if op == 8 {
            return self.new_matrix(f, result).map(Ok);
        }
        // A stored default or class transform can still be one shared matrix.
        // A mutating matrix proc must not change that internal value; normal DM
        // transform reads are copied earlier by `copy_matrix_value`.
        if self.is_shared_transform(src.data) {
            return self.new_matrix(f, result).map(Ok);
        }
        self.write_matrix(f, src, result);
        Some(Ok(src))
    }

    /// `M * x`, `M / x`, `M + N`, `M - N` and `~M`. None when neither operand is
    /// a matrix.
    pub(crate) fn matrix_arith(&self, f: &Frame, symbol: &str, a: Val, b: Val) -> Option<Result<Val, String>> {
        if a.tag == 0x28 && matches!(symbol, "+" | "-") {
            return None;
        }
        let (ma, mb) = (self.matrix_components(f, a), self.matrix_components(f, b));
        if ma.is_none() && mb.is_none() {
            return None;
        }
        let result = match (symbol, ma, mb) {
            ("*", Some(m), Some(n)) => matrix_multiply(m, n),
            ("*", Some(m), None) if b.tag == 0x2A => m.map(|x| x * b.as_f32()),
            ("*", None, Some(m)) if a.tag == 0x2A => m.map(|x| x * a.as_f32()),
            ("/", Some(m), Some(n)) => matrix_multiply(m, matrix_invert(n)),
            ("/", Some(m), None) if b.tag == 0x2A => m.map(|x| x / b.as_f32()),
            ("+", Some(m), Some(n)) => std::array::from_fn(|i| m[i] + n[i]),
            ("-", Some(m), Some(n)) => std::array::from_fn(|i| m[i] - n[i]),
            ("~", Some(m), _) => matrix_invert(m),
            _ => {
                return Some(Err(format!(
                    "Undefined operation: {} {symbol} {}",
                    self.operand_text(f, a),
                    self.operand_text(f, b)
                )));
            }
        };
        Some(self.new_matrix(f, result).ok_or_else(|| "cannot create /matrix".to_string()))
    }
}

const MATRIX_VARS: [&str; 6] = ["a", "b", "c", "d", "e", "f"];
pub(crate) const MATRIX_IDENTITY: [f32; 6] = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0];

/// `m` then `n`, where x' = a*x + b*y + c and y' = d*x + e*y + f.
fn matrix_multiply(m: [f32; 6], n: [f32; 6]) -> [f32; 6] {
    let [a, b, c, d, e, f] = m;
    let [a2, b2, c2, d2, e2, f2] = n;
    [
        a2 * a + b2 * d,
        a2 * b + b2 * e,
        a2 * c + b2 * f + c2,
        d2 * a + e2 * d,
        d2 * b + e2 * e,
        d2 * c + e2 * f + f2,
    ]
}

/// The inverse; a singular matrix inverts to all zeros (dd.exe).
fn matrix_invert(m: [f32; 6]) -> [f32; 6] {
    let [a, b, c, d, e, f] = m;
    let det = a * e - b * d;
    if det == 0.0 {
        return [0.0; 6];
    }
    // dd.exe multiplies by the reciprocal of the determinant (in f32), which rounds
    // differently from dividing: the inverse of a = -0.6 is -1.6666667.
    let inv = 1.0 / det;
    let (ia, ib, id, ie) = (e * inv, -b * inv, -d * inv, a * inv);
    [ia, ib, -(ia * c + ib * f), id, ie, -(id * c + ie * f)]
}

/// A clockwise turn by `angle` degrees: matrix(90, MATRIX_ROTATE) is 0|1|0|-1|0|0.
fn matrix_rotation(angle: f32) -> [f32; 6] {
    let snap = |v: f32| if v.abs() < 1e-6 { 0.0 } else { v };
    let r = angle.to_radians();
    let (cos, sin) = (snap(r.cos()), snap(r.sin()));
    [cos, sin, 0.0, -sin, cos, 0.0]
}

/// The 2x2 part as a turn applied after axis scales, `(degrees, sx, sy)`, when the
/// matrix has that shape (orthogonal columns). A half turn counts as a flip
/// (negated scales), as the reference says.
fn matrix_turn_scale(m: [f32; 6]) -> Option<(f32, f32, f32)> {
    let [a, b, _, d, e, _] = m;
    if (a * b + d * e).abs() > 1e-4 * (1.0 + a.abs() + b.abs() + d.abs() + e.abs()) {
        return None;
    }
    // Column (a, d) is the scaled x axis turned clockwise: a = sx*cos, d = -sx*sin.
    let mut angle = (-d).atan2(a);
    let mut sx = a.hypot(d);
    if sx == 0.0 {
        return None;
    }
    let mut sy = (a * e - b * d) / sx;
    // A half turn is a flip of both axes, not a turn.
    if (angle.abs() - std::f32::consts::PI).abs() < 1e-4 {
        angle = 0.0;
        sx = -sx;
        sy = -sy;
    }
    Some((angle.to_degrees(), sx, sy))
}

/// Two turns 180 degrees or more apart: the second becomes a flipped turn on the
/// first's side (dd.exe: 60 to -120 interpolates as 60 to a flipped 60, while 0 to
/// -100 and 170 to 0 stay turns). Fitted to tests/probes_diff/matrixctor T13, T23
/// and T24.
fn matrix_align_turns(t1: f32, (t2, x2, y2): (f32, f32, f32)) -> (f32, f32, f32) {
    if t2 - t1 >= 180.0 - 1e-3 {
        (t2 - 180.0, -x2, -y2)
    } else if t1 - t2 >= 180.0 - 1e-3 {
        (t2 + 180.0, -x2, -y2)
    } else {
        (t2, x2, y2)
    }
}

/// `Interpolate`: scales, then the turn, then translation (DM reference). Matrices
/// that aren't a turn of axis scales interpolate component by component; dd.exe
/// also decomposes sheared ones, which is not reproduced here.
fn matrix_interpolate(m: [f32; 6], n: [f32; 6], t: f32) -> [f32; 6] {
    let lerp = |x: f32, y: f32| x + (y - x) * t;
    let (Some((t1, x1, y1)), Some(second)) = (matrix_turn_scale(m), matrix_turn_scale(n)) else {
        return std::array::from_fn(|i| lerp(m[i], n[i]));
    };
    let (t2, x2, y2) = matrix_align_turns(t1, second);
    let turned = matrix_multiply(
        [lerp(x1, x2), 0.0, 0.0, 0.0, lerp(y1, y2), 0.0],
        matrix_rotation(lerp(t1, t2)),
    );
    [turned[0], turned[1], lerp(m[2], n[2]), turned[3], turned[4], lerp(m[5], n[5])]
}

/// Encode a string into BYOND's ASCII-only JSON string literal: consumes text-macro
/// markers, stops at NUL, escapes control characters `< 0x20` (`\b`, `\t`, `\n`, `\f`,
/// `\r`, or `\udcXX` for other controls), leaves printable ASCII `0x20..=0x7f` (except
/// `"` and `\`) literal, and escapes non-ASCII code points `>= 0x80` as lowercase
/// `\uXXXX` (with UTF-16 surrogate pairs for code points `>= 0x10000`).
pub(crate) fn json_encode_string(s: &str) -> String {
    use std::fmt::Write;
    let stripped = strip_text_markers(s);
    let mut out = String::with_capacity(stripped.len() + 2);
    out.push('"');
    for ch in stripped.chars() {
        let cp = ch as u32;
        match ch {
            '\0' => break,
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\x0c' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            _ if cp < 0x20 => {
                let _ = write!(out, "\\u{:04x}", 0xdc00 | cp);
            }
            _ if cp < 0x80 => out.push(ch),
            _ if cp < 0x10000 => {
                let _ = write!(out, "\\u{cp:04x}");
            }
            _ => {
                let u = cp - 0x10000;
                let hi = 0xd800 | ((u >> 10) & 0x3ff);
                let lo = 0xdc00 | (u & 0x3ff);
                let _ = write!(out, "\\u{hi:04x}\\u{lo:04x}");
            }
        }
    }
    out.push('"');
    out
}

/// BYOND's JSON output, which isn't always valid JSON (repeated keys, bare number keys),
/// so it is built as its own tree rather than a `serde_json::Value`.
pub(crate) enum JsonNode {
    /// An encoded scalar: `null`, a number or a quoted string.
    Raw(String),
    Array(Vec<JsonNode>),
    /// Entries in item order; each key is already encoded.
    Object(Vec<(String, JsonNode)>),
    /// A matrix: an array that pretty printing keeps on one line.
    Inline(Vec<JsonNode>),
    /// NaN or an infinity, `{"__number__":"NaN"}`. Pretty printing puts a space before
    /// the name (dd.exe: `{"__number__":" -NaN"}`).
    Special(&'static str),
}

impl JsonNode {
    pub(crate) fn compact(&self) -> String {
        match self {
            JsonNode::Raw(text) => text.clone(),
            JsonNode::Array(items) => {
                format!("[{}]", items.iter().map(JsonNode::compact).collect::<Vec<_>>().join(","))
            }
            JsonNode::Object(entries) => {
                let parts: Vec<String> = entries.iter().map(|(k, v)| format!("{k}:{}", v.compact())).collect();
                format!("{{{}}}", parts.join(","))
            }
            JsonNode::Inline(items) => {
                format!("[{}]", items.iter().map(JsonNode::compact).collect::<Vec<_>>().join(","))
            }
            JsonNode::Special(name) => format!("{{\"__number__\":\"{name}\"}}"),
        }
    }

    /// dd.exe's `JSON_PRETTY_PRINT` layout: tabs, `": "`, and `", "` before each newline.
    pub(crate) fn pretty(&self, indent: usize) -> String {
        let tabs = "\t".repeat(indent);
        let inner = "\t".repeat(indent + 1);
        let block = |open: char, close: char, parts: Vec<String>| {
            if parts.is_empty() {
                return format!("{open}{close}");
            }
            let mut out = format!("{open}\n");
            let len = parts.len();
            for (i, part) in parts.into_iter().enumerate() {
                out.push_str(&inner);
                out.push_str(&part);
                if i + 1 < len {
                    out.push_str(", ");
                }
                out.push('\n');
            }
            out.push_str(&tabs);
            out.push(close);
            out
        };
        match self {
            JsonNode::Raw(text) => text.clone(),
            JsonNode::Array(items) => block('[', ']', items.iter().map(|v| v.pretty(indent + 1)).collect()),
            JsonNode::Object(entries) => block('{', '}', entries.iter()
                .map(|(k, v)| format!("{k}: {}", v.pretty(indent + 1))).collect()),
            JsonNode::Inline(items) => {
                format!("[{}]", items.iter().map(|v| v.pretty(indent + 1)).collect::<Vec<_>>().join(", "))
            }
            JsonNode::Special(name) => format!("{{\"__number__\":\" {name}\"}}"),
        }
    }
}

#[cfg(test)]
mod json_encode_tests {
    use super::json_encode_string;

    #[test]
    fn encodes_ascii_json_with_controls_surrogates_and_macro_stripping() {
        assert_eq!(json_encode_string("a/b'c\"d\\e"), "\"a/b'c\\\"d\\\\e\"");
        assert_eq!(json_encode_string("\x01\x08\t\n\x0b\x0c\r\x1f\x7f"), "\"\\udc01\\b\\t\\n\\udc0b\\f\\r\\udc1f\x7f\"");
        assert_eq!(json_encode_string("é€中"), "\"\\u00e9\\u20ac\\u4e2d\"");
        assert_eq!(json_encode_string("😀"), "\"\\ud83d\\ude00\"");
        assert_eq!(json_encode_string("hi\0tail"), "\"hi\"");
        assert_eq!(json_encode_string("\u{fffd}\u{16}AI Upload"), "\"AI Upload\"");
    }
}
