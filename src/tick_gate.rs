//! When the serve loop may start a tick.
//!
//! The network is read once per pass of the serve loop, and commands a poll
//! reads normally run before that pass ends. A tick that overruns its interval
//! leaves the next one already due, so the pass that reads the commands sent
//! while it ran would start the next tick first: a player's step then waited
//! for the rest of one tick and for all of the next. After every tick the gate
//! holds the next one back for a single pass, so an overrunning tick answers
//! its commands exactly as a tick that finished on time does.
//!
//! `RUSTDREAM_DISABLE=serve_between_ticks` restores back-to-back ticks.

/// True unless `name` or `all` is in the comma-separated `RUSTDREAM_DISABLE`,
/// the list the game reads through `world.GetConfig`.
fn feature_enabled(list: &str, name: &str) -> bool {
    !list.split(',').map(str::trim).any(|part| {
        part.eq_ignore_ascii_case(name) || part.eq_ignore_ascii_case("all")
    })
}

pub(crate) struct TickGate {
    enabled: bool,
    /// The previous pass ran a tick, so nothing has answered its commands yet.
    ticked: bool,
}

impl TickGate {
    pub(crate) fn from_env() -> Self {
        Self::new(feature_enabled(
            &std::env::var("RUSTDREAM_DISABLE").unwrap_or_default(),
            "serve_between_ticks",
        ))
    }

    fn new(enabled: bool) -> Self { Self { enabled, ticked: false } }

    /// Whether this pass starts a tick. `due` is the timer's answer.
    pub(crate) fn start(&mut self, due: bool) -> bool {
        self.ticked = due && !(self.enabled && self.ticked);
        self.ticked
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(mut gate: TickGate, due: &[bool]) -> Vec<bool> {
        due.iter().map(|&due| gate.start(due)).collect()
    }

    #[test]
    fn an_overdue_tick_waits_for_one_pass() {
        assert_eq!(run(TickGate::new(true), &[true; 6]), [true, false, true, false, true, false]);
    }

    #[test]
    fn ticks_on_time_are_not_delayed() {
        let due = [false, true, false, false, true, false, true];
        assert_eq!(run(TickGate::new(true), &due), due);
    }

    #[test]
    fn switched_off_runs_ticks_back_to_back() {
        assert_eq!(run(TickGate::new(false), &[true; 4]), [true; 4]);
    }

    #[test]
    fn the_switch_list_names_one_feature_or_all() {
        assert!(feature_enabled("", "serve_between_ticks"));
        assert!(feature_enabled("planet_populate_native, serve", "serve_between_ticks"));
        assert!(!feature_enabled("planet_populate_native, Serve_Between_Ticks", "serve_between_ticks"));
        assert!(!feature_enabled("all", "serve_between_ticks"));
    }
}
