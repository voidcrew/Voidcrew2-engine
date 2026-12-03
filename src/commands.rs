//! Per-client command queue for the serve loop.
//!
//! dd.exe lets a player run one regular command per tick; `set instant` verbs
//! (and the built-in mouse commands) may run any number of times and jump
//! ahead of queued regular commands. A command that arrives between ticks runs
//! at once when its client still has this tick's regular command free;
//! otherwise it waits in order and runs in a later tick after the sleepers
//! (DM reference: `instant` verb setting, `world/Tick`, `world.tick_usage`).
//! Movement keys are regular commands. The server hands over each poll's
//! verbs and steps in arrival order (`Server::take_commands`).
//!
//! A client's backlog is capped at `MAX_BACKLOG` waiting commands; further
//! commands are dropped with a `[rustyond]` diagnostic. dd.exe's own limit (if
//! any) is not pinned.

use std::collections::{HashSet, VecDeque};

pub(crate) use crate::net::server::ClientCommand as Command;

/// Most commands one client may have waiting (rustyond's limit).
pub(crate) const MAX_BACKLOG: usize = 64;

impl Command {
    pub(crate) fn trace(&self) -> Option<crate::input_trace::CommandTrace> {
        match self {
            Command::Move(m) => m.trace,
            Command::Verb(v) => v.trace,
        }
    }

    pub(crate) fn connection(&self) -> u64 {
        match self {
            Command::Move(m) => m.connection,
            Command::Verb(v) => v.connection,
        }
    }

    pub(crate) fn received_at(&self) -> Option<std::time::Instant> {
        match self {
            Command::Move(m) => m.received_at,
            Command::Verb(v) => v.received_at,
        }
    }
}

#[derive(Default)]
pub(crate) struct CommandQueue {
    /// Connections in arrival order, each with its waiting commands.
    queues: Vec<(u64, VecDeque<(Command, bool, Option<std::time::Instant>, Option<std::time::Instant>)>)>,
    timing: bool,
    /// Connections that already ran their regular command this tick.
    used: HashSet<u64>,
}

impl CommandQueue {
    pub(crate) fn len(&self) -> usize {
        self.queues.iter().map(|(_, queue)| queue.len()).sum()
    }

    pub(crate) fn enable_timing(&mut self, enabled: bool) { self.timing = enabled; }

    /// Queue a command; `instant` marks a `set instant` verb. Returns false
    /// (and drops the command) when its client already has `MAX_BACKLOG`
    /// commands waiting.
    pub(crate) fn push(&mut self, command: Command, instant: bool) -> bool {
        let conn = command.connection();
        let received = command
            .received_at()
            .or_else(|| (self.timing || crate::profiler::active()).then(std::time::Instant::now));
        let enqueued = std::time::Instant::now();
        if let Some(received) = received {
            crate::latency::record("input -> enqueue", received.elapsed());
        }
        if let Some(trace) = command.trace() {
            let backlog = self.queues.iter().find(|(c, _)| *c == conn).map_or(0, |(_, q)| q.len());
            trace.record(if backlog >= MAX_BACKLOG { "dropped" } else { "enqueued" }, None, backlog, None, None);
        }
        match self.queues.iter_mut().find(|(c, _)| *c == conn) {
            Some((_, q)) if q.len() >= MAX_BACKLOG => return false,
            Some((_, q)) => q.push_back((command, instant, received, Some(enqueued))),
            None => self.queues.push((conn, VecDeque::from([(command, instant, received, Some(enqueued))]))),
        }
        true
    }

    pub(crate) fn remaining(&self, conn: u64) -> usize {
        self.queues.iter().find(|(c, _)| *c == conn)
            .map_or(MAX_BACKLOG, |(_, q)| MAX_BACKLOG.saturating_sub(q.len()))
    }

    /// A new tick: every client gets one regular command again.
    pub(crate) fn new_tick(&mut self) {
        self.used.clear();
    }

    /// Drop any queued commands and tick state for a disconnected link.
    pub(crate) fn remove_connection(&mut self, conn: u64) {
        self.queues.retain(|(c, _)| *c != conn);
        self.used.remove(&conn);
    }

    /// The commands that may run now, in order: each client's instant commands,
    /// then its next regular command if it has not used this tick's one.
    pub(crate) fn take_ready(&mut self) -> Vec<Command> {
        let mut out = Vec::new();
        for (conn, queue) in &mut self.queues {
            let mut rest = VecDeque::with_capacity(queue.len());
            let mut regular_taken = self.used.contains(conn);
            for (command, instant, received, enqueued) in queue.drain(..) {
                if (instant || !regular_taken) && let Some(enqueued) = enqueued {
                    let wait = enqueued.elapsed();
                    crate::latency::record("command queue wait", wait);
                    if let Some(trace) = command.trace() { trace.record("dequeued", Some(wait), 0, None, None); }
                    if crate::profiler::active() {
                        crate::profiler::record("command queue wait", wait);
                    }
                    if self.timing {
                        eprintln!("[command-wait] connection={conn} queued_us={}", wait.as_micros());
                    }
                }
                if instant {
                    out.push(command);
                } else if !regular_taken {
                    regular_taken = true;
                    self.used.insert(*conn);
                    out.push(command);
                } else {
                    rest.push_back((command, instant, received, enqueued));
                }
            }
            *queue = rest;
        }
        self.queues.retain(|(_, q)| !q.is_empty());
        out
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.queues.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::server::MoveIntent;

    fn step(connection: u64, dir: u8) -> Command {
        Command::Move(MoveIntent { connection, dir, received_at: None, trace: None })
    }

    fn dirs(cmds: &[Command]) -> Vec<(u64, u8)> {
        cmds.iter()
            .map(|c| match c {
                Command::Move(m) => (m.connection, m.dir),
                Command::Verb(_) => (0, 0),
            })
            .collect()
    }

    #[test]
    fn one_regular_command_per_client_per_tick() {
        let mut q = CommandQueue::default();
        q.push(step(1, 1), false);
        q.push(step(1, 2), false);
        q.push(step(2, 4), false);
        assert_eq!(dirs(&q.take_ready()), vec![(1, 1), (2, 4)]);
        // Same tick: client 1's second step waits.
        assert!(q.take_ready().is_empty());
        q.new_tick();
        assert_eq!(dirs(&q.take_ready()), vec![(1, 2)]);
        assert!(q.is_empty());
    }

    #[test]
    fn instant_commands_jump_the_queue() {
        let mut q = CommandQueue::default();
        q.push(step(1, 1), false);
        q.push(step(1, 2), false);
        assert_eq!(dirs(&q.take_ready()), vec![(1, 1)]);
        q.push(step(1, 8), true);
        q.push(step(1, 4), true);
        // Both instants run now, ahead of the waiting regular step.
        assert_eq!(dirs(&q.take_ready()), vec![(1, 8), (1, 4)]);
        q.new_tick();
        assert_eq!(dirs(&q.take_ready()), vec![(1, 2)]);
    }

    #[test]
    fn used_slot_survives_until_next_tick() {
        let mut q = CommandQueue::default();
        q.push(step(1, 1), false);
        assert_eq!(q.take_ready().len(), 1);
        q.push(step(1, 2), false);
        assert!(q.take_ready().is_empty());
        assert!(!q.is_empty());
    }

    #[test]
    fn backlog_is_capped_per_client() {
        let mut q = CommandQueue::default();
        for _ in 0..MAX_BACKLOG {
            assert!(q.push(step(1, 1), false));
        }
        assert!(!q.push(step(1, 2), false));
        // Another client's queue is separate.
        assert!(q.push(step(2, 1), false));
        // Running one frees a slot.
        assert_eq!(q.take_ready().len(), 2);
        assert!(q.push(step(1, 4), false));
    }

    #[test]
    fn remove_connection_clears_queued_commands_and_used_slot() {
        let mut q = CommandQueue::default();
        q.push(step(1, 1), false);
        q.push(step(1, 2), false);
        q.push(step(2, 4), false);
        assert_eq!(q.take_ready().len(), 2);
        q.remove_connection(1);
        assert!(!q.used.contains(&1));
        assert!(q.queues.iter().all(|(c, _)| *c != 1));
        assert!(q.used.contains(&2));
    }
}
