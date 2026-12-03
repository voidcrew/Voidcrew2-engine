//! Hold at most one admitted frame at the head of a link. Later input stays
//! in the frame reader and TCP until the next service opportunity.
use super::*;

#[derive(Clone, Copy)]
enum Budget {
    Topic,
    Mouse,
    List,
    World,
    Stat,
    Command,
}

#[derive(Default)]
pub(super) struct Intake {
    used: [u32; 6],
    admitted_this_poll: [u32; 6],
    pending: Option<Pending>,
    command_room: Option<usize>,
}

struct Pending {
    typ: u16,
    body: Vec<u8>,
    offset: usize,
    budget: Option<Budget>,
}

impl Pending {
    fn new(typ: u16, mut body: Vec<u8>) -> Self {
        let budget = match typ {
            C2S_TOPIC => Some(Budget::Topic),
            C2S_INPUT => match body.first() {
                Some(0 | 2) => Some(Budget::Command),
                Some(3..=8) => Some(Budget::Mouse),
                _ => None,
            },
            C2S_INPUT_EXPAND | C2S_INPUT_RESOLVE | C2S_VERB_EXPAND | C2S_LIST_RESOLVE
            | C2S_VERB_REQUEST => Some(Budget::List),
            C2S_ATOM_ARG_RESOLVE => {
                let text = body
                    .get(4..)
                    .unwrap_or_default()
                    .split(|&b| b == 0)
                    .next()
                    .unwrap_or_default();
                if atom_arg_ref_from_text(&String::from_utf8_lossy(text)).is_some() {
                    Some(Budget::List)
                } else {
                    Some(Budget::World)
                }
            }
            C2S_WORLD_ARG_EXPAND => Some(Budget::World),
            C2S_STAT_TAB => Some(Budget::Stat),
            _ => None,
        };
        if matches!(
            typ,
            C2S_APPEARANCE_REQUEST
                | C2S_VERB_REQUEST
                | C2S_AREA_QUERY
                | C2S_POLL_MOBS
                | C2S_POLL_OBJS
        ) {
            // Compact in wire order once, even if a batch spans several ticks.
            let mut seen = HashSet::new();
            let mut end = 0;
            for pos in (0..body.len() / 4).map(|i| i * 4) {
                if seen.insert(le32(&body[pos..pos + 4]).unwrap()) {
                    body.copy_within(pos..pos + 4, end);
                    end += 4;
                }
            }
            body.truncate(end);
        }
        Self {
            typ,
            body,
            offset: 0,
            budget,
        }
    }
}

impl Intake {
    pub(super) fn pending_type(&self) -> Option<u16> {
        self.pending.as_ref().map(|frame| frame.typ)
    }

    pub(super) fn blocked(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) fn begin_poll(&mut self) {
        self.admitted_this_poll.fill(0);
    }

    pub(super) fn advance_tick_after_poll(&mut self) {
        // The VM dispatches this poll's events after advancing its clock.
        self.used = self.admitted_this_poll;
    }

    #[cfg(test)]
    pub(super) fn new_tick(&mut self) {
        self.begin_poll();
        self.advance_tick_after_poll();
    }

    fn take(&mut self, budget: Budget, limits: &ClientLimits) -> bool {
        let max = match budget {
            Budget::Topic => limits.topics_per_tick,
            Budget::Mouse => limits.mouse_per_tick,
            Budget::List => limits.list_requests_per_tick,
            Budget::World => limits.world_args_per_tick,
            Budget::Stat => limits.stat_tabs_per_tick,
            Budget::Command => limits.commands_per_tick,
        };
        let used = &mut self.used[budget as usize];
        if *used >= max {
            return false;
        }
        if let Budget::Command = budget
            && let Some(room) = &mut self.command_room
        {
            if *room == 0 {
                return false;
            }
            *room -= 1;
        }
        *used += 1;
        self.admitted_this_poll[budget as usize] += 1;
        true
    }
}

impl Server {
    pub(crate) fn set_command_room(&mut self, waiting: &crate::commands::CommandQueue) {
        for link in &mut self.clients {
            link.intake.command_room = Some(waiting.remaining(link.conn_id));
        }
    }

    pub(super) fn receive_command(
        &mut self,
        idx: usize,
        typ: u16,
        plain: Vec<u8>,
    ) -> Result<(), String> {
        debug_assert!(!self.clients[idx].intake.blocked());
        self.clients[idx].intake.pending = Some(Pending::new(typ, plain));
        self.service_pending(idx)
    }

    pub(super) fn service_pending(&mut self, idx: usize) -> Result<(), String> {
        let c = &mut self.clients[idx];
        let Some(mut frame) = c.intake.pending.take() else {
            return Ok(());
        };
        let limits = &self.config.client_limits;
        if let Some(budget) = frame.budget
            && !c.intake.take(budget, limits)
        {
            c.intake.pending = Some(frame);
            return Ok(());
        }
        let body = &frame.body[frame.offset..];
        let mut take = body.len();
        match frame.typ {
            C2S_APPEARANCE_REQUEST | C2S_APPEARANCE_REQUEST_ONE => {
                let count = if frame.typ == C2S_APPEARANCE_REQUEST_ONE {
                    1
                } else {
                    limits.max_ids_per_message
                };
                let wanted = count.min(body.len() / 4);
                let granted = c
                    .appearance_resend_bucket
                    .take_up_to(Instant::now(), wanted);
                take = if granted == wanted && frame.typ == C2S_APPEARANCE_REQUEST_ONE {
                    body.len()
                } else {
                    granted * 4
                };
            }
            C2S_AREA_QUERY | C2S_POLL_MOBS | C2S_POLL_OBJS | C2S_VERB_REQUEST => {
                take = take.min(limits.max_ids_per_message.saturating_mul(4));
            }
            C2S_RESOURCE if c.pull_waits_for_output(body) => {
                c.intake.pending = Some(frame);
                return Ok(());
            }
            _ => {}
        }
        if take > 0 || body.is_empty() {
            self.on_command(idx, frame.typ, &body[..take])?;
        }
        frame.offset += take;
        if frame.offset < frame.body.len() {
            self.clients[idx].intake.pending = Some(frame);
        }
        Ok(())
    }
}
