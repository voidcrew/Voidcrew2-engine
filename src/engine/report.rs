//! One registry of the native paths that check the game's shape before they run.
//!
//! A native shortcut is written against the game as it was: compiled proc bodies,
//! proc and var names, class paths. When the loaded DMB no longer matches, the
//! shortcut declines and DM runs instead. That keeps the game correct but costs
//! speed, and before this registry nothing said so. Every such decision is
//! recorded here, printed once at boot as a table and again, one line each,
//! whenever a path switches off or falls back later in the run.
//!
//! `RUSTYOND_STRICT_GAME=1` turns every row that is off because the game changed
//! into a failure: at boot before `/world/New`, later at the moment it switches off.
use crate::runtime::Vm;
use std::collections::{BTreeMap, HashSet};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Cause {
    /// The loaded game no longer matches what the native path was written against.
    Game,
    /// An environment switch turned it off.
    Config,
    /// This run cannot use it (no tile store) or the game never calls it.
    Unused,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum State {
    On,
    /// On, but some types or calls take the DM path (a subtype's own override,
    /// a custom template). Never a strict failure: per-type declines are by design.
    Partial,
    Off(Cause),
}

impl State {
    fn label(self) -> &'static str {
        match self {
            State::On => "on",
            State::Partial => "partial",
            State::Off(Cause::Game) => "OFF (game changed)",
            State::Off(Cause::Config) => "off (switch)",
            State::Off(Cause::Unused) => "off (unused)",
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Row {
    pub(crate) feature: String,
    pub(crate) state: State,
    pub(crate) reason: String,
    pub(crate) fallbacks: u64,
}

pub(crate) struct Report {
    rows: Vec<Row>,
    seen: HashSet<(String, u64)>,
    pub(crate) strict: bool,
    pub(crate) table: bool,
}

/// At most this many distinct fallback reasons are printed per feature.
const SHOWN_REASONS: usize = 8;

impl Default for Report {
    fn default() -> Self {
        Self {
            rows: Vec::new(),
            seen: HashSet::new(),
            strict: std::env::var("RUSTYOND_STRICT_GAME").as_deref() == Ok("1"),
            table: std::env::var("RUSTYOND_BOOT_REPORT").as_deref() == Ok("1"),
        }
    }
}

pub(crate) fn strict_failure(row: &Row) -> Option<String> {
    (row.state == State::Off(Cause::Game)).then(|| {
        format!("[rustyond] strict game check failed: {}: {}", row.feature, row.reason)
    })
}

impl Report {
    #[cfg(test)]
    pub(crate) fn rows(&self) -> &[Row] {
        &self.rows
    }

    fn row(&mut self, feature: &str) -> &mut Row {
        let i = match self.rows.iter().position(|r| r.feature == feature) {
            Some(i) => i,
            None => {
                self.rows.push(Row {
                    feature: feature.into(),
                    state: State::On,
                    reason: String::new(),
                    fallbacks: 0,
                });
                self.rows.len() - 1
            }
        };
        &mut self.rows[i]
    }

    /// Records the boot rows, prints the table when asked and returns the strict
    /// failures (empty unless strict mode is on).
    pub(crate) fn boot(&mut self, rows: Vec<(String, State, String)>) -> Vec<String> {
        for (feature, state, reason) in rows {
            let row = self.row(&feature);
            row.state = state;
            row.reason = reason;
        }
        if self.table {
            eprint!("{}", self.render());
        }
        if !self.strict {
            return Vec::new();
        }
        self.rows.iter().filter_map(strict_failure).collect()
    }

    pub(crate) fn render(&self) -> String {
        let width = self.rows.iter().map(|r| r.feature.len()).max().unwrap_or(0).max(7);
        let state = self.rows.iter().map(|r| r.state.label().len()).max().unwrap_or(0).max(5);
        let mut out = format!("[rustyond] native paths at boot ({} checked):\n", self.rows.len());
        out += &format!("  {:width$}  {:state$}  reason\n", "feature", "state");
        for r in &self.rows {
            let reason = if r.reason.is_empty() { "-" } else { &r.reason };
            out += &format!("  {:width$}  {:state$}  {reason}\n", r.feature, r.state.label());
        }
        out
    }

    /// A path switched off after boot. Prints one line; strict mode ends the process
    /// when the cause is a game mismatch.
    pub(crate) fn switch_off(&mut self, feature: &str, cause: Cause, reason: impl FnOnce() -> String) {
        let state = State::Off(cause);
        if self.rows.iter().any(|r| r.feature == feature && r.state == state) {
            self.row(feature).fallbacks += 1;
            return;
        }
        let reason = reason();
        let strict = self.strict;
        let row = self.row(feature);
        row.state = state;
        row.reason = reason;
        row.fallbacks += 1;
        let row = row.clone();
        eprintln!("[rustyond] native path off: {}: {}", row.feature, row.reason);
        if strict && let Some(message) = strict_failure(&row) {
            fail(&[message]);
        }
    }

    /// One call or type took the DM path while the feature stays on. `key` names
    /// the cause (a class id, a template id) so each distinct one prints once.
    pub(crate) fn fallback(&mut self, feature: &str, key: u64, reason: impl FnOnce() -> String) {
        let row = self.row(feature);
        row.fallbacks += 1;
        if row.state == State::On {
            row.state = State::Partial;
        }
        if self.seen.contains(&(feature.to_string(), key)) {
            return;
        }
        let shown = self.seen.iter().filter(|(f, _)| f == feature).count();
        self.seen.insert((feature.to_string(), key));
        let reason = reason();
        let row = self.row(feature);
        if row.reason.is_empty() || row.reason == "-" {
            row.reason = reason.clone();
        }
        if shown < SHOWN_REASONS {
            eprintln!("[rustyond] native path fallback: {feature}: {reason}");
        } else if shown == SHOWN_REASONS {
            eprintln!("[rustyond] native path fallback: {feature}: more reasons not shown");
        }
    }

    /// The end-of-run line.
    pub(crate) fn summary(&self, underflows: u64) -> String {
        let count = |pred: &dyn Fn(State) -> bool| self.rows.iter().filter(|r| pred(r.state)).count();
        let fallbacks: u64 = self.rows.iter().map(|r| r.fallbacks).sum();
        let mut off: BTreeMap<&str, &str> = BTreeMap::new();
        for r in &self.rows {
            if matches!(r.state, State::Off(Cause::Game) | State::Partial) {
                off.insert(&r.feature, r.state.label());
            }
        }
        let list: Vec<_> = off.iter().map(|(f, s)| format!("{f}={s}")).collect();
        format!(
            "[rustyond] native paths at end: {} on, {} partial, {} off ({} game changed), {} fallbacks, refcount underflows {}{}{}",
            count(&|s| s == State::On),
            count(&|s| s == State::Partial),
            count(&|s| matches!(s, State::Off(_))),
            count(&|s| s == State::Off(Cause::Game)),
            fallbacks,
            underflows,
            if list.is_empty() { "" } else { "; " },
            list.join(", "),
        )
    }
}

pub(crate) fn fail(messages: &[String]) -> ! {
    for message in messages {
        eprintln!("{message}");
    }
    crate::crash_record::record_exit(3, "strict game check failed");
    std::process::exit(3)
}

/// Prints the end-of-run line: what is on, partial and off, and the refcount underflows.
pub(crate) fn end_of_run(vm: &Vm) {
    eprintln!("{}", vm.engine.report.borrow().summary(crate::runtime::refcount::underflows()));
}

/// Records a per-type fallback through the VM's registry.
pub(crate) fn fallback(vm: &Vm, feature: &str, key: u64, reason: impl FnOnce() -> String) {
    vm.engine.report.borrow_mut().fallback(feature, key, reason);
}

/// Records a path switching off after boot through the VM's registry.
pub(crate) fn switch_off(vm: &Vm, feature: &str, cause: Cause, reason: impl FnOnce() -> String) {
    vm.engine.report.borrow_mut().switch_off(feature, cause, reason);
}

// ---------------------------------------------------------------------------
// Boot checks: what each native path needs from the game, read from the DMB.

pub(crate) fn class(vm: &Vm, path: &str) -> Result<usize, String> {
    vm.class_paths
        .iter()
        .position(|p| p == path)
        .ok_or_else(|| format!("missing type {path}"))
}

/// `name` on `class_path` resolves to the reviewed `proc_path`, defined once.
pub(crate) fn standard(vm: &Vm, class_path: &str, name: &str, proc_path: &str) -> Result<(), String> {
    let c = class(vm, class_path)?;
    let Some(p) = vm.class_method(c, name) else {
        return Err(format!("missing proc {class_path}/{name}"));
    };
    if vm.proc_paths[p] != proc_path {
        return Err(format!("{class_path}/{name} is now {}", vm.proc_paths[p]));
    }
    if vm.previous_proc[p].is_some() {
        return Err(format!("{proc_path} is overridden in place"));
    }
    Ok(())
}

/// `class_path` declares or inherits a var called `name` (declared or built-in).
pub(crate) fn declares(vm: &Vm, class_path: &str, name: &str) -> Result<(), String> {
    let c = class(vm, class_path)?;
    let ids = vm.string_ids(name);
    let declared = vm.world.class_var_order.get(c).is_some_and(|order| ids.iter().any(|id| order.contains(id)));
    let tag = vm.world.class_tags.get(c).copied().unwrap_or(0x20);
    let builtin = vm.world.builtin_var_ids.get(&tag).is_some_and(|list| ids.iter().any(|id| list.contains(id)));
    if declared || builtin {
        Ok(())
    } else {
        Err(format!("missing var {class_path}.{name}"))
    }
}

/// The game names at least one bridge entry of `system`. DM calls them through
/// `call_ext(lib, "byond:" + name)`, which the compiler folds into one string.
pub(crate) fn uses(vm: &Vm, system: &str) -> bool {
    let names: HashSet<&str> = super::SYSTEMS
        .iter()
        .filter(|s| s.name == system)
        .flat_map(|s| (s.entries)().iter())
        .map(|e| e.name)
        .collect();
    let named = |s: &str| names.contains(s.strip_prefix("byond:").unwrap_or(s));
    vm.strings.iter().any(|s| named(s))
        || names.iter().any(|n| !vm.string_ids(n).is_empty() || !vm.string_ids(&format!("byond:{n}")).is_empty())
}

/// Every check in `checks` must pass; the first failures become the reason.
pub(crate) fn all(checks: impl IntoIterator<Item = Result<(), String>>) -> Result<(), String> {
    let failed: Vec<String> = checks.into_iter().filter_map(Result::err).collect();
    match failed.len() {
        0 => Ok(()),
        1..=3 => Err(failed.join("; ")),
        n => Err(format!("{}; and {} more", failed[..3].join("; "), n - 3)),
    }
}

/// Builds one row: off for configuration first, then unused, then the game check.
pub(crate) fn row(
    vm: &Vm,
    feature: &str,
    system: &str,
    config_off: Option<String>,
    check: impl FnOnce() -> Result<(), String>,
) -> (String, State, String) {
    let (state, reason) = if let Some(why) = config_off {
        (State::Off(Cause::Config), why)
    } else {
        match check() {
            Ok(()) => (State::On, String::new()),
            Err(why) if !uses(vm, system) => {
                (State::Off(Cause::Unused), format!("game calls no {system} entry ({why})"))
            }
            Err(why) => (State::Off(Cause::Game), why),
        }
    };
    (feature.to_string(), state, reason)
}

/// The boot audit: every native path that checks the game's shape, evaluated
/// once against the loaded DMB.
pub(crate) fn audit(vm: &Vm) -> Vec<(String, State, String)> {
    let mut rows = Vec::new();
    if !vm.engine.bridge.enabled {
        rows.push(("bridge".into(), State::Off(Cause::Config), "RUSTYOND_BRIDGE=0".into()));
        return rows;
    }
    let enabled: Vec<_> = super::system_versions().into_iter().map(|(name, _)| name).collect();
    let disabled: Vec<_> = super::SYSTEMS.iter().map(|s| s.name).filter(|n| !enabled.contains(n)).collect();
    rows.push((
        "bridge".into(),
        State::On,
        if disabled.is_empty() {
            format!("{} systems", enabled.len())
        } else {
            format!("{} systems; RUSTYOND_BRIDGE_DISABLE={}", enabled.len(), disabled.join(","))
        },
    ));
    for name in &disabled {
        rows.push((format!("bridge.{name}"), State::Off(Cause::Config), "RUSTYOND_BRIDGE_DISABLE".into()));
    }
    let off = |system: &str| (!enabled.contains(&system)).then(|| format!("bridge system {system} disabled"));
    let no_tiles = || vm.world.tiles.is_none().then(|| "no tile store (RUSTYOND_TILES unset)".to_string());
    rows.extend(super::lighting::boot_rows(vm, off("lighting").or_else(no_tiles)));
    rows.extend(super::level_path::boot_rows(vm, off("level_path")));
    rows.extend(super::level::boot_rows(vm, off("level").or_else(no_tiles)));
    rows.extend(super::hull::boot_rows(vm, off("hull_transfer")));
    rows.extend(super::hull_lighting::boot_rows(vm, off("hull_lighting")));
    rows.extend(super::template::spawn::boot_rows(vm, off("ruin")));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(strict: bool) -> Report {
        Report { rows: Vec::new(), seen: HashSet::new(), strict, table: false }
    }

    #[test]
    fn strict_mode_fails_only_rows_the_game_switched_off() {
        let rows = || {
            vec![
                ("a".to_string(), State::On, String::new()),
                ("b".to_string(), State::Off(Cause::Config), "switch".to_string()),
                ("c".to_string(), State::Off(Cause::Unused), "unused".to_string()),
                ("d".to_string(), State::Off(Cause::Game), "rd_apply compiled body changed".to_string()),
            ]
        };
        assert!(report(false).boot(rows()).is_empty());
        let failures = report(true).boot(rows());
        assert_eq!(failures, ["[rustyond] strict game check failed: d: rd_apply compiled body changed"]);
    }

    #[test]
    fn the_table_names_every_row_and_the_summary_counts_fallbacks() {
        let mut r = report(false);
        r.boot(vec![
            ("lighting.holders".into(), State::Off(Cause::Game), "missing type /datum/lighting_object".into()),
            ("level_path".into(), State::On, String::new()),
        ]);
        let table = r.render();
        assert!(table.contains("lighting.holders") && table.contains("OFF (game changed)"));
        assert!(table.contains("missing type /datum/lighting_object"));
        r.fallback("level_path", 7, || "class 7 overrides is_blocked_turf".into());
        r.fallback("level_path", 7, || unreachable!("a seen key is not formatted again"));
        assert_eq!(r.rows()[1].state, State::Partial);
        assert_eq!(r.rows()[1].fallbacks, 2);
        let line = r.summary(3);
        assert!(line.contains("0 on, 1 partial, 1 off (1 game changed), 2 fallbacks, refcount underflows 3"), "{line}");
    }

    fn find<'a>(rows: &'a [(String, State, String)], feature: &str) -> &'a (String, State, String) {
        rows.iter().find(|r| r.0 == feature).unwrap_or_else(|| panic!("no row {feature}: {rows:?}"))
    }

    #[test]
    fn the_boot_audit_lists_every_path_and_blames_the_game_only_when_it_calls_the_path() {
        crate::engine::lighting::with_lighting_fixture(0, |vm, _| {
            let rows = audit(vm);
            for feature in [
                "bridge", "lighting.holders", "lighting.terrain_batch", "lighting.ambient_neighbors",
                "lighting.publication", "lighting.var_names", "level_path", "level.game_vars", "hull_transfer", "hull_lighting",
                "ruin_templates",
            ] {
                find(&rows, feature);
            }
            // The fixture is not the game: nothing it lacks counts as a game change.
            assert!(rows.iter().all(|r| r.1 != State::Off(Cause::Game)), "{rows:?}");
            // Once the DMB names the path's bridge entry, a missing var name is a game change.
            vm.alloc_string("byond:rd_light_receiver_plan".into());
            let rows = audit(vm);
            let holders = find(&rows, "lighting.holders");
            assert_eq!(holders.1, State::Off(Cause::Game), "{holders:?}");
            assert!(holders.2.contains("var name"), "{holders:?}");
            for name in ["lighting_object", "affected_turf", "current_underlay", "underlays", "luminosity"] {
                vm.alloc_string(name.into());
            }
            assert_eq!(find(&audit(vm), "lighting.holders").1, State::On);
        });
    }

    #[test]
    fn strict_mode_turns_a_changed_game_into_a_boot_failure_naming_the_feature() {
        crate::engine::lighting::with_lighting_fixture(0, |vm, _| {
            // The fixture "game" calls lighting but lacks a holder var name: a game change.
            vm.alloc_string("rd_light_receiver_plan".into());
            let failures = report(true).boot(audit(vm));
            assert!(
                failures.iter().any(|f| f.starts_with("[rustyond] strict game check failed: lighting.holders: ")),
                "{failures:?}"
            );
            assert!(report(false).boot(audit(vm)).is_empty());
        });
    }

    #[test]
    fn a_later_switch_off_is_recorded_once() {
        let mut r = report(false);
        r.switch_off("lighting.holders", Cause::Game, || "class changed".into());
        r.switch_off("lighting.holders", Cause::Game, || unreachable!());
        assert_eq!(r.rows().len(), 1);
        assert_eq!(r.rows()[0].fallbacks, 2);
    }
}
