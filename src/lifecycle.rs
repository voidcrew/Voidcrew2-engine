//! The serve loop's half of the world lifecycle: the login gate
//! (`world/IsBanned`, duplicate keys), `client/New` leaving the client
//! without a mob, inbound world Topic queries, and the shutdown.
//! `net/server_lifecycle.rs` owns the link side of each.
//!
//! DreamDaemon acts on `world/IsBanned` and `client/New` when they return,
//! however long they sleep. A call that sleeps is hooked
//! (`Vm::hook_suspended_call`) and its login parked in `PendingLogins` until
//! `poll` sees the result.

use std::collections::HashMap;

use crate::net::server::{self, ClientLogin, Server, TopicReply};
use crate::runtime::{BanVerdict, Val, Vm, WORLD};

fn text(vm: &Vm<'_>, s: &str) -> Val {
    Val { tag: 0x06, data: vm.alloc_string(s.to_owned()) }
}

/// Call a world proc for the engine and say whether it slept. The caller's
/// suspension state is left as it was.
fn call_world(vm: &Vm<'_>, proc: usize, args: Vec<Val>) -> (Result<Val, String>, bool) {
    let saved = vm.suspended.replace(false);
    let result = vm.call_as(proc, args, 0, WORLD, Val::null());
    let slept = vm.suspended.replace(saved);
    (result, slept)
}

/// What the gate decided for a login.
pub enum Gate {
    /// Admitted: go on to `client/New`.
    Admit,
    /// Refused, or the link is gone.
    Stop,
    /// `world/IsBanned` slept; `PendingLogins::poll` finishes the login.
    Wait,
}

/// Logins parked on a sleeping engine call.
#[derive(Default)]
pub struct PendingLogins {
    /// Hook id of a sleeping `world/IsBanned` -> its login.
    bans: HashMap<u32, ClientLogin>,
    /// Hook id of a sleeping `client/New` -> its login and VM client.
    news: HashMap<u32, (ClientLogin, u32)>,
    /// Hook id of a sleeping `world/Topic` -> the link its reply goes to.
    topics: HashMap<u32, u64>,
}

impl PendingLogins {
    /// A `client/New` that slept: check its mob when it returns.
    pub fn watch_new(&mut self, vm: &Vm<'_>, login: &ClientLogin, client_id: u32) {
        match vm.hook_suspended_call() {
            Some(id) => {
                self.news.insert(id, (login.clone(), client_id));
            }
            None => eprintln!("[rustyond] client/New slept but no suspended call was found to wait on"),
        }
    }

    /// Finish the logins whose `world/IsBanned` or `client/New` has returned.
    /// Returns the logins now admitted, in the order their checks finished.
    pub fn poll(&mut self, vm: &Vm<'_>, server: &mut Server) -> Vec<ClientLogin> {
        let mut admitted = Vec::new();
        for _ in 0..vm.hook_result_count() {
            let Some((id, value)) = vm.pop_hook_result() else { break };
            if let Some(login) = self.bans.remove(&id) {
                if finish_gate(vm, server, &login, vm.ban_verdict(value)) {
                    admitted.push(login);
                }
            } else if let Some((login, client_id)) = self.news.remove(&id) {
                refuse_unbound_client(vm, server, &login, client_id);
            } else if let Some(connection) = self.topics.remove(&id) {
                send_topic_reply(vm, server, connection, value);
            }
        }
        admitted
    }
}

/// The login gate for one completed login: `world/IsBanned`, then the
/// duplicate-key check.
pub fn gate_login(vm: &Vm<'_>, server: &mut Server, login: &ClientLogin, pending: &mut PendingLogins) -> Gate {
    let verdict = match vm.world_proc("IsBanned") {
        Some(proc) => {
            // (key, address, computer_id, type); usr is null.
            let args = vec![
                text(vm, &login.key),
                text(vm, &login.addr.ip().to_string()),
                text(vm, &login.computer_id),
                text(vm, "seeker"),
            ];
            match call_world(vm, proc, args) {
                (Ok(result), false) => vm.ban_verdict(result),
                (Ok(_), true) => match vm.hook_suspended_call() {
                    Some(id) => {
                        pending.bans.insert(id, login.clone());
                        return Gate::Wait;
                    }
                    None => {
                        eprintln!(
                            "[rustyond] world/IsBanned slept for {:?} but no suspended call was found to wait on; the login is refused",
                            login.key
                        );
                        BanVerdict::Deny(None)
                    }
                },
                // A runtime error in IsBanned returns null to the engine.
                (Err(error), _) => {
                    eprintln!("world/IsBanned error: {error}");
                    BanVerdict::Allow
                }
            }
        }
        // The built-in default reads the host's "ban" config file, which
        // rustyond does not have: nothing is banned.
        None => BanVerdict::Allow,
    };
    if finish_gate(vm, server, login, verdict) { Gate::Admit } else { Gate::Stop }
}

/// Act on the ban verdict, then resolve a duplicate key. An older link that
/// is ended has its `client/Del` run here, before the new `client/New`.
/// Returns true when the login goes on to `client/New`; the link has then
/// been sent its config, skin and resource frames.
fn finish_gate(vm: &Vm<'_>, server: &mut Server, login: &ClientLogin, verdict: BanVerdict) -> bool {
    if let BanVerdict::Deny(message) = verdict {
        eprintln!("Denied access to '{}' connecting from {}", login.key, login.addr.ip());
        server.refuse_banned(login.connection, message.as_deref());
        return false;
    }
    let duplicate = server.resolve_duplicate_key(login.connection);
    for client in &duplicate.ended_clients {
        vm.client_gone(*client);
    }
    if !duplicate.ended_clients.is_empty() {
        vm.drain();
    }
    duplicate.keep_new && server.admit_login(login.connection)
}

/// Once `client/New` has returned, a client with no mob carrying its key is
/// sent `0x0000` reason 0 and its link ends, which deletes the client
/// (`client/Del`). New's return value is not read: a `client/New` that
/// calls `..()` and then returns null keeps its client. Returns true when
/// the client was refused.
pub fn refuse_unbound_client(vm: &Vm<'_>, server: &mut Server, login: &ClientLogin, client_id: u32) -> bool {
    let mob = vm.field_by_name(Val::object(client_id), "mob").unwrap_or(Val::null());
    if mob.tag == 0x29 && vm.truthy(&mob) {
        return false;
    }
    eprintln!("[net] connection={} has no mob after client/New: ended", login.connection);
    server.end_with_reason(login.connection, server::quit::NO_MOB, false);
    vm.client_gone(client_id);
    true
}

/// Answer the world Topic queries since the last poll: `world/Topic(T, Addr,
/// Master, Keys)` with null usr, its number or text sent back on the link.
pub fn answer_world_topics(vm: &Vm<'_>, server: &mut Server, pending: &mut PendingLogins) {
    let topics = server.take_world_topics();
    if topics.is_empty() {
        return;
    }
    for topic in topics {
        // A disconnected caller's sleeping DM can still finish. Keep its
        // reservation until completion so reconnects cannot accumulate hooks.
        if pending.topics.len() >= server.pending_topic_limit() {
            server.close_world_topic(topic.connection);
            continue;
        }
        // The built-in world/Topic does nothing and returns null.
        let Some(proc) = vm.world_proc("Topic") else {
            server.close_world_topic(topic.connection);
            continue;
        };
        let keys = match &topic.keys {
            Some(keys) => {
                let items = keys.iter().map(|k| text(vm, k)).collect();
                let id = vm.standalone_frame(WORLD, 0).push_list(items);
                Val { tag: 0x28, data: id }
            }
            None => Val::null(),
        };
        // rustyond has no parent DreamDaemon, so no sender is Master.
        let args = vec![text(vm, &topic.query), text(vm, &topic.addr), Val::null(), keys];
        match call_world(vm, proc, args) {
            (Ok(_), true) => match vm.hook_suspended_call() {
                Some(id) => {
                    pending.topics.insert(id, topic.connection);
                }
                None => {
                    eprintln!("[rustyond] world/Topic slept but no suspended call was found to wait on; no reply is sent");
                    server.close_world_topic(topic.connection);
                }
            },
            (Err(error), _) => {
                eprintln!("world/Topic error: {error}");
                server.close_world_topic(topic.connection);
            }
            (Ok(value), false) => send_topic_reply(vm, server, topic.connection, value),
        }
    }
    vm.drain();
}

/// Send `world/Topic`'s number or text result back on its link and close it.
fn send_topic_reply(vm: &Vm<'_>, server: &mut Server, connection: u64, value: Val) {
    let reply = match value.tag {
        0x2a => TopicReply::Num(value.as_f32()),
        0x06 => TopicReply::Text(vm.string_of(value.data)),
        0x00 => {
            server.close_world_topic(connection);
            return;
        }
        tag => {
            eprintln!(
                "[rustyond] world/Topic returned a value of type 0x{tag:02x}; rustyond sends no reply for it (dd.exe's reply is not known)"
            );
            server.close_world_topic(connection);
            return;
        }
    };
    server.reply_world_topic(connection, &reply);
}

/// The serve loop's end of a shutdown: `world/Del` once, any output it
/// queued, then every link closed.
pub fn shutdown_serve(vm: &Vm<'_>, server: &mut Server) {
    eprintln!("[net] world shutdown");
    vm.run_world_del();
    crate::flush_outbound(server, vm);
    server.close_all();
}
