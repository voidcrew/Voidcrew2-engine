//! Game-local config storage. APP admin entries use DD's cfg/admin.txt line
//! format. Keep host-account configuration outside the world's write path.
use super::state::*;
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

fn read(path: &Path) -> io::Result<String> {
    match fs::read_to_string(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        result => result,
    }
}

fn record(line: &str) -> Option<(&str, &str)> {
    let line = line.trim_end_matches(['\r', '\n']).trim_start();
    if line.starts_with(['#', ';']) {
        return None;
    }
    let (key, value) = line.split_once(char::is_whitespace)?;
    Some((key, value.trim_start()))
}

fn write(path: &Path, key: &str, value: Option<&str>) -> io::Result<()> {
    let dir = path.parent().unwrap();
    if value.is_none() && !dir.exists() {
        return Ok(());
    }
    fs::create_dir_all(dir)?;
    // A stable lock file serializes read-modify-replace across game processes.
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(".rustyond-config.lock"))?;
    lock.lock()?;
    let old = read(path)?;
    let mut next = String::new();
    let mut inserted = false;
    for line in old.split_inclusive('\n') {
        if record(line).is_some_and(|(name, _)| name.eq_ignore_ascii_case(key)) {
            if !inserted && let Some(value) = value {
                next.push_str(&format!("{key} {value}\n"));
                inserted = true;
            }
        } else {
            next.push_str(line);
        }
    }
    if !inserted && let Some(value) = value {
        if !next.is_empty() && !next.ends_with('\n') {
            next.push('\n');
        }
        next.push_str(&format!("{key} {value}\n"));
    }
    if next != old {
        let temp = path.with_extension("rustyond-tmp");
        let mut file = fs::File::create(&temp)?;
        file.write_all(next.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(temp, path)?;
    }
    Ok(())
}

impl Vm<'_> {
    fn config_file(&self, set: &str, scope: &str) -> std::path::PathBuf {
        let mut dir = self.resolve_path("cfg");
        if scope != "APP" {
            dir = dir.join("rustyond").join(scope);
        }
        if set == "ban" {
            let hub = self.world.get(self.alloc_string("hub".into()));
            let hub = if hub.tag == 6 {
                self.string_of(hub.data)
            } else {
                String::new()
            };
            // Hex avoids treating a hub path as a filesystem path.
            let group: String = hub
                .to_ascii_lowercase()
                .bytes()
                .map(|b| format!("{b:02x}"))
                .collect();
            dir = dir.join("rustyond-bans").join(group);
        }
        dir.join(format!("{set}.txt"))
    }

    fn config_entries(&self, set: &str, enumerate: bool) -> io::Result<BTreeMap<String, String>> {
        let mut entries = BTreeMap::new();
        for scope in ["SYSTEM", "USER", "HOME", "APP"] {
            // APP admin records are individually readable. DD omits them from the name list.
            if enumerate && set == "admin" && scope == "APP" { continue; }
            for (key, value) in read(&self.config_file(set, scope))?
                .lines()
                .filter_map(record)
            {
                entries.insert(key.to_ascii_lowercase(), value.to_owned());
            }
        }
        Ok(entries)
    }

    pub(super) fn disk_config(
        &self,
        f: &Frame,
        method: &str,
        raw_set: &str,
        args: &[Val],
    ) -> Result<Val, String> {
        let writing = method == "SetConfig";
        let (scope, name) = raw_set.split_once('/').unwrap_or((
            if super::security::trusted() {
                "USER"
            } else {
                "HOME"
            },
            raw_set,
        ));
        let scope = scope.to_ascii_uppercase();
        if (!writing && raw_set.contains('/'))
            || !matches!(scope.as_str(), "APP" | "HOME" | "USER" | "SYSTEM")
        {
            return Err("bad config set".into());
        }
        let set = match name.to_ascii_lowercase().as_str() {
            "admin" => "admin",
            "ban" | "keyban" | "ipban" => "ban",
            _ => return Err("bad config set".into()),
        };
        let wrap = |e: io::Error| format!("world.{method}: {e}");
        let name = args
            .get(1)
            .filter(|v| v.tag == 6)
            .map(|v| self.string_of(v.data))
            .unwrap_or_default();
        if writing {
            let value = args
                .get(2)
                .filter(|v| v.tag == 6)
                .map(|v| self.string_of(v.data));
            if name.is_empty()
                || name.chars().any(char::is_whitespace)
                || value.as_deref().is_some_and(|v| v.contains(['\n', '\r']))
            {
                return Err("bad config parameter".into());
            }
            write(&self.config_file(set, &scope), &name, value.as_deref()).map_err(wrap)?;
            return Ok(Val::null());
        }
        let entries = self.config_entries(set, name.is_empty()).map_err(wrap)?;
        let text = |s: String| Val {
            tag: 6,
            data: self.alloc_string(s),
        };
        if name.is_empty() {
            return Ok(Val {
                tag: 0x28,
                data: f.push_list(entries.into_keys().map(text).collect()),
            });
        }
        Ok(entries
            .get(&name.to_ascii_lowercase())
            .cloned()
            .map_or_else(Val::null, text))
    }
}
