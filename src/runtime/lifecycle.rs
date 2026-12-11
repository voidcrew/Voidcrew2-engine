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
    /// `world/Del` returned (or had no override).
    del_complete: Cell<bool>,
    /// Hook id for a sleeping `world/Del`.
    del_hook: Cell<Option<u32>>,
    /// Shutdown gives a sleeping `world/Del` up to 30 seconds; reboot waits for it.
    del_deadline: Cell<Option<std::time::Instant>>,
    /// The network serve loop ends the world itself (it closes links first).
    serve_loop: Cell<bool>,
    next_hook: Cell<u32>,
    exports: RefCell<Vec<(u32, std::thread::JoinHandle<Option<super::export::ResultBody>>)>>,
    /// Engine calls that slept and have since returned: (hook id, result).
    hook_results: RefCell<std::collections::VecDeque<(u32, Val, Option<String>)>>,
}

impl WorldLifecycle {
    pub(crate) fn set_port(&self, vm: &Vm<'_>, port: crate::net::hosted_port::HostedPort) {
        let _ = self.port.set(port);
        self.publish_port(vm);
    }

    pub(super) fn scrub_hook_results(&self, dead: &[Val]) {
        self.scrub_hook_results_matching(|v| dead.contains(&v));
    }

    pub(super) fn scrub_hook_results_matching(&self, pred: impl Fn(Val) -> bool) {
        if let Ok(mut hooks) = self.hook_results.try_borrow_mut() {
            for (_, val, _) in hooks.iter_mut() {
                if pred(*val) {
                    *val = Val::null();
                }
            }
        }
    }

    fn publish_port(&self, vm: &Vm<'_>) {
        let value = self.port.get().and_then(|p| p.local_addr().ok()).map_or(Val::num(0.0), |a| Val::num(a.port() as f32));
        vm.world.set(vm.alloc_name("port"), value);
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

    pub(crate) fn request_reboot(&self) {
        if !self.lifecycle.shutdown.replace(true) {
            self.lifecycle.reboot.set(true);
            self.run_world_del();
        }
    }

    pub(crate) fn reboot_pending(&self) -> bool { self.lifecycle.reboot.get() }

    /// Start `world/Del` once. A sleeping `world/Del` is hooked and tracked
    /// asynchronously by `shutdown_ready()` instead of blocking the serve loop.
    pub(crate) fn run_world_del(&self) {
        if self.lifecycle.del_ran.replace(true) { return; }
        self.lifecycle.del_deadline.set(Some(std::time::Instant::now()
            + std::time::Duration::from_secs(30)));
        let Some(proc) = self.world_proc("Del") else {
            self.lifecycle.del_complete.set(true);
            return;
        };
        let suspended = self.exec.suspended.replace(false);
        if let Err(error) = self.call_as(proc, Vec::new(), 0, WORLD, Val::null()) {
            eprintln!("world/Del error: {error}");
        }
        if self.exec.suspended.get() {
            let hook = self.hook_suspended_call();
            self.lifecycle.del_hook.set(hook);
            self.lifecycle.del_complete.set(hook.is_none());
        } else {
            self.lifecycle.del_complete.set(true);
        }
        self.exec.suspended.set(suspended);
    }

    pub(crate) fn shutdown_ready(&self) -> bool {
        if !self.shutdown_pending() {
            return false;
        }
        self.run_world_del();
        self.lifecycle.del_complete.get() || (!self.reboot_pending() && self.lifecycle.del_deadline.get()
            .is_some_and(|deadline| std::time::Instant::now() >= deadline))
    }

    pub(crate) fn serving_clients(&self) -> bool {
        self.lifecycle.serve_loop.get()
    }

    /// The network serve loop takes over shutting down (`shutdown_pending`).
    pub(crate) fn hand_shutdown_to_serve_loop(&self) {
        self.lifecycle.serve_loop.set(true);
    }

    /// Headless runs end the process once the shutdown's `world/Del` finishes.
    /// The serve loop handles its own shutdown (it closes the links first).
    pub(crate) fn finish_headless_shutdown(&self) {
        if !self.shutdown_pending() || self.reboot_pending() || self.lifecycle.serve_loop.get() {
            return;
        }
        if !self.shutdown_ready() {
            return;
        }
        // A builder world shares its process with the world that started it.
        if crate::engine::handover::is_builder() {
            return;
        }
        crate::engine::report::end_of_run(self); // vc: engine::report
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
        if self.lifecycle.del_hook.get() == Some(id) {
            self.lifecycle.del_complete.set(true);
        } else {
            self.lifecycle.hook_results.borrow_mut().push_back((id, value, error));
        }
    }

    pub(crate) fn open_port_after_load(&self) {
        let Some(port) = self.lifecycle.port.get() else { return };
        let Some(proc) = self.world_proc("OpenPort") else { return };
        let port = port.local_addr().map_or(0, |address| address.port());
        let saved = self.exec.suspended.replace(false);
        let _ = self.call_as(proc, vec![Val::num(f32::from(port))], 0, WORLD, Val::null());
        self.exec.suspended.set(saved);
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
            "Export" => Some(Ok(self.world_export(args))),
            "Profile" => Some(Ok(self.world_profile(f, args))),
            // Default action: shut the world down.
            "Del" => {
                self.request_shutdown();
                Some(Ok(Val::null()))
            }
            "Reboot" => {
                self.request_reboot();
                Some(Ok(Val::null()))
            }
            "IsBanned" => {
                let arg = |i| args.get(i).filter(|v: &&Val| v.tag == 6)
                    .map(|v| self.string_of(v.data)).unwrap_or_default();
                Some(self.config_ban(&arg(0), &arg(1), &arg(2)))
            }
            _ => None,
        }
    }

    /// The verdict for a `world/IsBanned` result (`decide_ban`).
    pub(crate) fn ban_verdict(&self, result: Val) -> BanVerdict {
        let entry = |key: &str| {
            let key = Val { tag: 0x06, data: self.alloc_name(key) };
            let value = self.lists().get(result.data, key).unwrap_or(Val::null());
            BanEntry {
                truthy: self.truthy(&value),
                text: (value.tag == 0x06).then(|| self.string_of(value.data)),
            }
        };
        let list = (result.tag == 0x28).then_some(&entry as &dyn Fn(&str) -> BanEntry);
        decide_ban(self.truthy(&result), list)
    }

    /// Park the calling chain while a worker handles an allowed HTTP GET or local Topic.
    fn world_export(&self, args: &[Val]) -> Val {
        let Some(url) = args.first().filter(|v| v.tag == 0x06).map(|v| self.string_of(v.data)) else {
            return Val::null();
        };
        if args.iter().skip(1).any(|v| v.tag != 0) {
            return Val::null();
        }
        let allowed = std::env::var("RUSTYOND_EXPORT_HTTP_ENDPOINTS").unwrap_or_default();
        let Some(target) = super::export::Request::parse(&url, &allowed) else { return Val::null() };
        let mut exports = self.lifecycle.exports.borrow_mut();
        if exports.len() >= 8 { return Val::null(); }
        let port = self.lifecycle.port.get().and_then(|p| p.local_addr().ok()).map_or(0, |a| a.port());
        let Ok(worker) = std::thread::Builder::new().name("world-export".into())
            .spawn(move || target.fetch(port)) else { return Val::null() };
        let id = self.park_native_query();
        exports.push((id, worker));
        Val::null()
    }

    /// Waits up to `limit` while an export worker is still running and none has
    /// finished. The `--exec-seq` harness calls this once per tick, standing in for
    /// the wall time a tick takes on a served world.
    pub(crate) fn wait_for_export_progress(&self, limit: std::time::Duration) {
        let end = std::time::Instant::now() + limit;
        loop {
            let exports = self.lifecycle.exports.borrow();
            if exports.is_empty() || exports.iter().any(|(_, w)| w.is_finished()) || std::time::Instant::now() >= end {
                return;
            }
            drop(exports);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    pub(super) fn finish_exports(&self) {
        let completed: Vec<_> = self.lifecycle.exports.borrow_mut()
            .extract_if(.., |(_, worker)| worker.is_finished()).collect();
        for (id, worker) in completed {
            let pos = self.pending.borrow().iter().position(|task|
                task.prompt.as_ref().is_some_and(|p| p.id == id));
            let Some(pos) = pos else { continue };
            let task = self.pending.borrow_mut().remove(pos);
            use super::export::ResultBody;
            let result = match worker.join().ok().flatten() {
                Some(ResultBody::Http(reply)) => self.export_list(reply),
                Some(ResultBody::Number(n)) => Val::num(n),
                Some(ResultBody::Text(s)) => Val { tag: 6, data: self.alloc_string(s) },
                None => Val::null(),
            };
            self.resume_chain_return(task.frames, Some(result));
        }
    }

    /// The list DM gets from `world.Export()`: `"STATUS"`, each header under
    /// its upper-case name, and `"CONTENT"` as a cache file `file2text()` reads.
    /// `CONTENT` is set last, so a header of that name cannot replace the body.
    fn export_list(&self, reply: super::export::Reply) -> Val {
        let lists = self.lists();
        let text = |t: &str| Val { tag: 0x06, data: self.alloc_string(t.to_owned()) };
        let id = lists.create(Vec::new(), false);
        lists.set(id, text("STATUS"), text(&reply.status));
        for (name, value) in &reply.headers {
            lists.set(id, text(name), text(value));
        }
        let content = if reply.content.is_empty() { Val::null() } else {
            self.icon_store.cache_file_resource("export".to_owned(), reply.content)
        };
        lists.set(id, text("CONTENT"), content);
        Val { tag: 0x28, data: id }
    }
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
    fn local_world_status_and_game_state_follow_assignment_coercions() {
        crate::runtime::with_test_vm(|vm| {
            let text = Val { tag: 6, data: vm.alloc_name("fixture") };
            for name in ["status", "hub"] {
                let id = vm.string_ids(name)[0];
                vm.world.set(id, text);
                assert_eq!(vm.world.get(id), text);
                vm.world.set(id, Val::num(1.));
                assert_eq!(vm.world.get(id), Val::null());
            }
            let id = vm.string_ids("game_state")[0];
            for (v, expected) in [(Val::num(2.), 0.), (Val::num(-1.), 1.), (text, 0.)] {
                vm.world.set(id, v);
                assert_eq!(vm.world.get(id), Val::num(expected));
            }
        });
    }

    #[test]
    fn world_export_is_null_for_every_address_that_is_not_local_http() {
        crate::runtime::with_test_vm(|vm| {
            let f = vm.standalone_frame(WORLD, 0);
            // None of these opens a socket: BYOND's member pages, another
            // world's topic port, a remote host, no address.
            for url in [
                "http://byond.com/members/somebody?format=text",
                "byond://192.0.2.1:1234?ping",
                "http://192.168.1.10/Bridge",
                "",
            ] {
                let arg = Val { tag: 0x06, data: vm.alloc_string(url.to_owned()) };
                assert_eq!(vm.world_builtin("Export", WORLD, &[arg], &f), Some(Ok(Val::null())), "{url:?}");
            }
            assert_eq!(vm.world_builtin("Export", WORLD, &[], &f), Some(Ok(Val::null())));
            assert_eq!(vm.world_builtin("Export", WORLD, &[Val::num(1.0)], &f), Some(Ok(Val::null())));
        });
    }

    #[test]
    fn export_list_holds_status_headers_and_a_readable_content_file() {
        crate::runtime::with_test_vm(|vm| {
            let list = vm.export_list(crate::runtime::export::Reply {
                status: "200 OK".to_owned(),
                headers: vec![
                    ("CONTENT-TYPE".to_owned(), "application/json".to_owned()),
                    ("CONTENT".to_owned(), "not the body".to_owned()),
                ],
                content: b"{\"a\":1}".to_vec(),
            });
            assert_eq!(list.tag, 0x28);
            let get = |key: &str| {
                let key = Val { tag: 0x06, data: vm.alloc_name(key) };
                vm.lists().get(list.data, key)
            };
            let text = |value: Option<Val>| value.filter(|v| v.tag == 0x06).map(|v| vm.string_of(v.data));
            assert_eq!(text(get("STATUS")).as_deref(), Some("200 OK"));
            assert_eq!(text(get("CONTENT-TYPE")).as_deref(), Some("application/json"));
            let content = get("CONTENT").unwrap();
            assert_eq!(content.tag, 0x0c);
            assert_eq!(vm.file_bytes(content).as_deref(), Some(&b"{\"a\":1}"[..]));
        });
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

    #[test]
    fn world_reboot_does_not_suspend_caller_and_waits_for_del_hook() {
        crate::runtime::with_test_vm(|vm| {
            let f = vm.standalone_frame(WORLD, 0);
            assert_eq!(vm.world_builtin("Reboot", WORLD, &[], &f), Some(Ok(Val::null())));
            assert!(!vm.exec.suspended.get());
            assert!(vm.reboot_pending());
            assert!(vm.shutdown_pending());
            // Without a /world/Del override, shutdown_ready is immediately true.
            assert!(vm.shutdown_ready());
            // Simulate a hooked sleeping world/Del: shutdown_ready stays false until delivered.
            vm.lifecycle.del_complete.set(false);
            vm.lifecycle.del_hook.set(Some(42));
            vm.lifecycle.del_deadline.set(Some(std::time::Instant::now() - std::time::Duration::from_secs(1)));
            // Reboot waits past the 30s shutdown deadline until Del actually finishes.
            assert!(!vm.shutdown_ready());
            vm.deliver_hook(42, Val::null(), None);
            assert!(vm.shutdown_ready());
            // Hook delivery for world/Del does not pollute ordinary hook_results.
            assert_eq!(vm.hook_result_count(), 0);
        });
    }
}
