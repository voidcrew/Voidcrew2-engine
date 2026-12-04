//! World shutdown, engine calls that may sleep, and the login verdicts the
//! engine takes from DM procs.
//!
//! `del world`, `shutdown()` (opcode 0x05d, or 0x0b6 with a null address) and
//! the built-in `world/Del` behind `..()` all ask for a shutdown. As on
//! DreamDaemon the request is recorded and the calling proc carries on; the
//! shutdown itself runs at the next scheduler pass: `world/Del` is called once,
//! then the process ends (the serve loop closes its links first).
//!
//! The engine calls some procs and acts on their result (`world/IsBanned`,
//! `client/New`). When such a proc sleeps, DreamDaemon waits for it and acts
//! when it returns. `hook_suspended_call` tags the sleeping call; when the
//! scheduler finishes it, the result is queued for `pop_hook_result`.

use super::state::*;
use std::cell::{Cell, RefCell};

#[derive(Default)]
pub(crate) struct WorldLifecycle {
    pub(crate) walks: RefCell<std::collections::BTreeMap<u32, super::walk::Walk>>,
    pub(crate) port: std::cell::OnceCell<crate::net::hosted_port::HostedPort>,
    pub(crate) removed_bans: RefCell<std::collections::HashSet<String>>,
    shutdown: Cell<bool>,
    reboot: Cell<bool>,
    /// `world/Del` already ran for this shutdown.
    del_ran: Cell<bool>,
    /// The network serve loop ends the world itself (it closes links first).
    serve_loop: Cell<bool>,
    next_hook: Cell<u32>,
    /// Engine calls that slept and have since returned: (hook id, result).
    hook_results: RefCell<std::collections::VecDeque<(u32, Val, Option<String>)>>,
}

impl WorldLifecycle {
    pub(crate) fn set_port(&self, vm: &Vm<'_>, port: crate::net::hosted_port::HostedPort) {
        let _ = self.port.set(port);
        self.publish_port(vm);
    }

    fn publish_port(&self, vm: &Vm<'_>) {
        let value = self.port.get().and_then(|p| p.local_addr().ok()).map_or(Val::num(0.0), |a| Val::num(a.port() as f32));
        vm.world.set(vm.alloc_string("port".into()), value);
    }

    // vc: roots
    pub(crate) fn try_hook_roots(&self, mut visit: impl FnMut(Val)) -> Option<()> {
        for &(_, value, _) in self.hook_results.try_borrow().ok()?.iter() { visit(value); }
        Some(())
    }
}

/// What `world/IsBanned` decided for a login.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BanVerdict {
    Allow,
    /// Refuse; the text, when present, follows "Banned by host: ".
    Deny(Option<String>),
}

/// One entry of an `IsBanned` result list, as the verdict reads it.
#[derive(Clone, Debug, Default)]
pub(crate) struct BanEntry {
    pub(crate) truthy: bool,
    /// The entry's text, when it is a string.
    pub(crate) text: Option<String>,
}

/// The verdict for an `IsBanned` result: `truthy` is the result's truth and
/// `entry` reads one entry of it when it is a list (None when it is not).
/// A false result allows the login. A true one refuses it, unless it is a
/// list whose `"Login"` entry is true. A refusing list's `"message"` entry
/// (or, when that is false, its `"desc"` entry) is the text shown, when it
/// is non-empty text.
pub(crate) fn decide_ban(truthy: bool, entry: Option<&dyn Fn(&str) -> BanEntry>) -> BanVerdict {
    if !truthy {
        return BanVerdict::Allow;
    }
    let Some(entry) = entry else { return BanVerdict::Deny(None) };
    if entry("Login").truthy {
        return BanVerdict::Allow;
    }
    let mut message = entry("message");
    if !message.truthy {
        message = entry("desc");
    }
    BanVerdict::Deny(message.text.filter(|text| !text.is_empty()))
}

impl Vm<'_> {
    /// Ask for a shutdown: idempotent, deferred to the next scheduler pass.
    pub(crate) fn request_shutdown(&self) {
        self.lifecycle.shutdown.set(true);
    }

    pub(crate) fn shutdown_pending(&self) -> bool {
        self.lifecycle.shutdown.get()
    }

    pub(crate) fn reboot_pending(&self) -> bool { self.lifecycle.reboot.get() }

    /// Shutdown gives a sleeping Del up to thirty seconds to finish. Track its
    /// outermost continuation so a second sleep, or a sleep in a callee, counts
    /// against the same deadline.
    pub(crate) fn run_world_del(&self) {
        if self.lifecycle.del_ran.replace(true) { return; }
        let Some(proc) = self.world_proc("Del") else { return };
        let suspended = self.exec.suspended.replace(false);
        if let Err(error) = self.call_as(proc, Vec::new(), 0, WORLD, Val::null()) {
            eprintln!("world/Del error: {error}");
        }
        if self.exec.suspended.get() && let Some(hook) = self.hook_suspended_call() {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            loop {
                self.byondapi_pump();
                self.engine.jobs.pump(self);
                let next = self.pending.borrow().iter().enumerate().find_map(|(i, task)| {
                    (task.frames.last().and_then(|f| f.hook) == Some(hook)).then_some((i, task.wake))
                });
                let Some((index, wake)) = next else { break };
                if std::time::Instant::now() >= deadline { break; }
                if wake <= self.now.get() {
                    let task = self.pending.borrow_mut().remove(index);
                    self.resume_chain(task.frames);
                } else {
                    let tick = std::time::Duration::from_secs_f64((f64::from(self.world.tick_lag.get()) / 10.0).clamp(0.001, 30.0));
                    std::thread::sleep(tick.min(deadline.saturating_duration_since(std::time::Instant::now())));
                    self.advance_clock();
                }
            }
            self.lifecycle.hook_results.borrow_mut().retain(|(id, _, _)| *id != hook);
        }
        self.exec.suspended.set(suspended);
    }

    pub(crate) fn serving_clients(&self) -> bool {
        self.lifecycle.serve_loop.get()
    }

    /// The network serve loop takes over shutting down (`shutdown_pending`).
    pub(crate) fn hand_shutdown_to_serve_loop(&self) {
        self.lifecycle.serve_loop.set(true);
    }

    /// Headless runs end the process once the shutdown's `world/Del` ran.
    /// The serve loop handles its own shutdown (it closes the links first).
    pub(crate) fn finish_headless_shutdown(&self) {
        if !self.shutdown_pending() || self.reboot_pending() || self.lifecycle.serve_loop.get() {
            return;
        }
        self.run_world_del();
        // process::exit skips destructors: close the databases first.
        if let Some(profile) = &self.round_profile { profile.finish(self); }
        self.database_store.close_all();
        use std::io::Write;
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        crate::exit_world(0, "headless DM world shutdown requested");
    }

    /// Tag the call that just slept (the newest pending task's outermost
    /// frame) so its return value is reported by `pop_hook_result`.
    pub(crate) fn hook_suspended_call(&self) -> Option<u32> {
        let id = self.lifecycle.next_hook.get().wrapping_add(1);
        self.lifecycle.next_hook.set(id);
        let mut pending = self.pending.borrow_mut();
        let frame = pending.last_frames_mut().and_then(|frames| frames.last_mut())?;
        frame.hook = Some(id);
        Some(id)
    }

    /// A hooked call slept again while resuming: its outermost frame is now the
    /// newest task's last frame.
    pub(crate) fn rehook_newest_task(&self, id: u32) {
        let mut pending = self.pending.borrow_mut();
        if let Some(frame) = pending.last_frames_mut().and_then(|frames| frames.last_mut()) {
            frame.hook = Some(id);
        }
    }

    pub(crate) fn deliver_hook(&self, id: u32, value: Val, error: Option<String>) {
        self.lifecycle.hook_results.borrow_mut().push_back((id, value, error));
    }

    /// Hooked calls that returned since the previous call.
    pub(crate) fn hook_result_count(&self) -> usize {
        self.lifecycle.hook_results.borrow().len()
    }

    pub(crate) fn pop_hook_result(&self) -> Option<(u32, Val, Option<String>)> {
        self.lifecycle.hook_results.borrow_mut().pop_front()
    }

    /// The built-in `/world` procs reached through `..()` or a call with no
    /// DM override, where rustyond implements them.
    pub(crate) fn world_builtin(&self, name: &str, src: Val, args: &[Val], f: &Frame) -> Option<Result<Val, String>> {
        if src != WORLD {
            return None;
        }
        match name {
            // There is no hub connection in this runtime. Invalid players and
            // guests have no membership. A member identity needs a hub result.
            "IsSubscribed" => {
                let player = args.first().copied().unwrap_or_else(Val::null);
                let key = match player.tag {
                    6 => self.string_of(player.data),
                    0x29 => self.field_by_name(player, "key").filter(|v| v.tag == 6)
                        .map(|v| self.string_of(v.data)).unwrap_or_default(),
                    _ => String::new(),
                };
                let normalized = super::ckey(&key);
                let guest = normalized.strip_prefix("guest")
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
                let result = if key.is_empty() || guest {
                    Val::num(0.0)
                } else { Val::null() };
                Some(Ok(result))
            }
            "OpenPort" => {
                let value = args.first().copied().unwrap_or_else(Val::null);
                let requested = match value.tag {
                    0 => Some(0),
                    0x2a if (0.0..=65535.0).contains(&value.as_f32()) => Some(value.as_f32() as u16),
                    6 => match self.string_of(value.data).to_ascii_lowercase().as_str() {
                        "any" => Some(0),
                        "none" => None,
                        s => match s.parse::<u16>() { Ok(n) => Some(n), Err(_) => return Some(Ok(Val::num(0.0))) },
                    },
                    _ => return Some(Ok(Val::num(0.0))),
                };
                let result = self.lifecycle.port.get().and_then(|port| {
                    port.open(requested).ok()?;
                    self.lifecycle.publish_port(self);
                    port.local_addr().ok()
                });
                Some(Ok(Val::num(result.map_or(0, |addr| addr.port()) as f32)))
            }
            "GetConfig" | "SetConfig" => self.builtin_call(name, src, args, f),
            "Profile" => Some(Ok(self.world_profile(f, args))),
            // Default action: shut the world down.
            "Del" => {
                self.request_shutdown();
                Some(Ok(Val::null()))
            }
            "Reboot" => {
                self.lifecycle.reboot.set(true);
                self.request_shutdown();
                // The proc invoking native Reboot never returns to its caller.
                self.pending.borrow_mut().push(TaskState {
                    frames: Vec::new(), wake: u64::MAX, winget: None, prompt: None,
                });
                self.exec.suspended.set(true);
                Some(Ok(Val::null()))
            }
            "IsBanned" => {
                let arg = |i| args.get(i).filter(|v: &&Val| v.tag == 6)
                    .map(|v| self.string_of(v.data)).unwrap_or_default();
                Some(self.config_ban(&arg(0), &arg(1), &arg(2)))
            }
            "Export" => Some(Ok(self.world_export(f, args))),
            _ => None,
        }
    }

    /// Built-in `world.Export(Addr, File, Persist, Clients, Method)`.
    /// For `http://` / `https://` URLs, DD returns an assoc list with at least
    /// `"STATUS"` and `"CONTENT"` (on connection error: `"STATUS" = "0 (null)"`,
    /// `"CONTENT" = ""`). For `byond://` or invalid addresses, returns `null`.
    fn world_export(&self, f: &Frame, args: &[Val]) -> Val {
        let addr = match args.first().copied().unwrap_or_else(Val::null) {
            Val { tag: 0x06, data } => self.string_of(data),
            _ => return Val::null(),
        };
        let lower = addr.to_ascii_lowercase();
        let is_http = lower.starts_with("http://");
        let is_https = lower.starts_with("https://");
        if !is_http && !is_https {
            return Val::null();
        }
        let method = args
            .get(4)
            .filter(|v| v.tag == 0x06)
            .map(|v| self.string_of(v.data))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "GET".to_owned());
        let list_id = f.lists().create(Vec::new(), false);
        let set_entry = |k: &str, v: &str| {
            let kv = Val { tag: 0x06, data: self.alloc_string(k.to_owned()) };
            let vv = Val { tag: 0x06, data: self.alloc_string(v.to_owned()) };
            f.lists().index_set(list_id, kv, vv);
        };
        if is_http
            && let Some((status, headers, body)) = http_get_raw(&addr[7..], &method)
        {
            set_entry("STATUS", &status);
            for (k, v) in headers {
                set_entry(&k, &v);
            }
            set_entry("CONTENT", &body);
        } else {
            set_entry("STATUS", "0 (null)");
            set_entry("CONTENT", "");
        }
        Val { tag: 0x28, data: list_id }
    }

    /// The verdict for a `world/IsBanned` result (`decide_ban`).
    pub(crate) fn ban_verdict(&self, result: Val) -> BanVerdict {
        let entry = |key: &str| {
            let key = Val { tag: 0x06, data: self.alloc_string(key.to_owned()) };
            let value = self.lists().get(result.data, key).unwrap_or(Val::null());
            BanEntry {
                truthy: self.truthy(&value),
                text: (value.tag == 0x06).then(|| self.string_of(value.data)),
            }
        };
        let list = (result.tag == 0x28).then_some(&entry as &dyn Fn(&str) -> BanEntry);
        decide_ban(self.truthy(&result), list)
    }
}

fn http_get_raw(rest: &str, method: &str) -> Option<(String, Vec<(String, String)>, String)> {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::time::Duration;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty() => (h, p.parse::<u16>().ok()?),
        _ => (authority, 80),
    };
    // Only this machine. The engine never contacts BYOND or any other outside host: a remote
    // address is not even resolved, and the call fails the way an unreachable server does.
    let ip: std::net::IpAddr = if host.eq_ignore_ascii_case("localhost") {
        std::net::Ipv4Addr::LOCALHOST.into()
    } else {
        host.trim_start_matches('[').trim_end_matches(']').parse().ok()?
    };
    if !ip.is_loopback() {
        return None;
    }
    let addr = std::net::SocketAddr::new(ip, port);
    let timeout = Duration::from_millis(500);
    let mut stream = TcpStream::connect_timeout(&addr, timeout).ok()?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let req = format!("{method} {path} HTTP/1.0\r\nHost: {authority}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).ok()?;
    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf);
    if buf.is_empty() {
        return None;
    }
    let sep = buf.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&buf[..sep]);
    let body = String::from_utf8_lossy(&buf[sep + 4..]).into_owned();
    let mut lines = head.split("\r\n");
    let status_line = lines.next()?;
    let status = status_line.split_once(' ').map_or("0 (null)", |(_, s)| s).to_owned();
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
        }
    }
    Some((status, headers, body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn verdict(entries: &[(&str, BanEntry)]) -> BanVerdict {
        let map: HashMap<&str, BanEntry> = entries.iter().cloned().collect();
        let entry = move |key: &str| map.get(key).cloned().unwrap_or_default();
        decide_ban(true, Some(&entry))
    }

    fn text(s: &str) -> BanEntry {
        BanEntry { truthy: !s.is_empty(), text: Some(s.to_owned()) }
    }

    fn num(n: f32) -> BanEntry {
        BanEntry { truthy: n != 0.0, text: None }
    }

    #[test]
    fn false_results_allow_and_true_non_lists_refuse_silently() {
        // null, 0 and "" are false.
        assert_eq!(decide_ban(false, None), BanVerdict::Allow);
        // 1, "yes", an object: refused with no text.
        assert_eq!(decide_ban(true, None), BanVerdict::Deny(None));
    }

    #[test]
    fn list_login_entry_admits_a_banned_key() {
        assert_eq!(verdict(&[("Login", num(1.0)), ("message", text("x"))]), BanVerdict::Allow);
        // A false Login entry does not.
        assert_eq!(verdict(&[("Login", num(0.0)), ("message", text("x"))]), BanVerdict::Deny(Some("x".into())));
    }

    #[test]
    fn list_message_then_desc_is_the_shown_text() {
        assert_eq!(verdict(&[("message", text("go away"))]), BanVerdict::Deny(Some("go away".into())));
        assert_eq!(
            verdict(&[("message", text("")), ("desc", text("from desc"))]),
            BanVerdict::Deny(Some("from desc".into()))
        );
        // A non-text message shows nothing; an empty list refuses silently.
        assert_eq!(verdict(&[("message", num(5.0))]), BanVerdict::Deny(None));
        assert_eq!(verdict(&[]), BanVerdict::Deny(None));
    }
}
