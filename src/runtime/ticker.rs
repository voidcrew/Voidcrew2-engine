//! The server tick's engine-side pieces: `world/Tick`, `world.cpu`/`map_cpu`,
//! the per-frame loop budget (`set background`, `world.loop_checks`), and the
//! checks dd.exe makes before it runs a verb a client sent.
//!
//! Proc settings come from the DMB proc header (pinned with dm.exe 516 output):
//! the flags byte, or the extended word when that byte has 0x80, carries
//! `proc_flags`. The `src` setting is two bytes: the range (`0xff` none given,
//! `0x7d` default view size, `0x7f` not a range) and the kind below. A verb
//! argument descriptor is four words: the `as` type mask, the `in` clause
//! (kind in the low byte, range in the high byte), the name, and an extra input
//! type (1 `command_text`, 2 `color`).

use super::state::*;

/// `set src` kinds in the proc header and the low byte of an argument's `in` clause.
pub(crate) mod src_kind {
    pub(crate) const DEFAULT: u8 = 0x00;
    pub(crate) const VIEW: u8 = 0x01;
    pub(crate) const OVIEW: u8 = 0x02;
    pub(crate) const USR_LOC: u8 = 0x03;
    pub(crate) const USR_GROUP: u8 = 0x04;
    pub(crate) const RANGE: u8 = 0x05;
    pub(crate) const ORANGE: u8 = 0x06;
    pub(crate) const USR_CONTENTS: u8 = 0x08;
    pub(crate) const WORLD: u8 = 0x10;
    pub(crate) const USR: u8 = 0x20;
    /// `in list(...)`: an expression proc the compiler generates.
    pub(crate) const LIST_EXPR: u8 = 0x40;
}

/// `as` type bits of a verb argument descriptor's first word.
#[allow(dead_code)] // the full bit set documents the DMB encoding
pub(crate) mod arg_type {
    pub(crate) const MOB: u32 = 0x01;
    pub(crate) const OBJ: u32 = 0x02;
    pub(crate) const TEXT: u32 = 0x04;
    pub(crate) const NUM: u32 = 0x08;
    pub(crate) const FILE: u32 = 0x10;
    pub(crate) const TURF: u32 = 0x20;
    pub(crate) const KEY: u32 = 0x40;
    pub(crate) const NULL: u32 = 0x80;
    pub(crate) const AREA: u32 = 0x100;
    pub(crate) const ICON: u32 = 0x200;
    pub(crate) const SOUND: u32 = 0x400;
    pub(crate) const MESSAGE: u32 = 0x800;
    pub(crate) const ANYTHING: u32 = 0x1000;
    pub(crate) const PASSWORD: u32 = 0x8000;
    /// Fourth descriptor word.
    pub(crate) const EXTRA_COMMAND_TEXT: u32 = 1;
    pub(crate) const EXTRA_COLOR: u32 = 2;
}

/// A source range clause: `set src in view(1)`, `arg as mob in oview()`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct RangeClause {
    pub(crate) kind: u8,
    /// `None` for the default (`view()`, the world's view size).
    pub(crate) distance: Option<u8>,
}

impl RangeClause {
    pub(crate) fn new(kind: u8, range: u8) -> Self {
        let distance = match range {
            0x7d | 0x7f | 0xff => None,
            n => Some(n),
        };
        Self { kind, distance }
    }

    pub(crate) const fn usr() -> Self {
        Self { kind: src_kind::USR, distance: None }
    }

    pub(crate) const fn usr_contents() -> Self {
        Self { kind: src_kind::USR_CONTENTS, distance: None }
    }
}

/// The `set src` a verb has when it sets none, by the runtime atom tag of
/// its src: mob `src = usr`, obj `src in usr` (usr's contents), turf and area
/// `src = view(0)`. Returns `(equals, clause)`; `None` for a non-atom.
pub(crate) fn default_src_setting(tag: u8) -> Option<(bool, RangeClause)> {
    match tag {
        0x08 => Some((true, RangeClause::usr())),
        0x09 => Some((false, RangeClause::usr_contents())),
        0x0A | 0x0B => Some((true, RangeClause { kind: src_kind::VIEW, distance: Some(0) })),
        _ => None,
    }
}

/// What a verb argument the client sent was, once its wire ref is resolved.
#[derive(Clone, Copy, Debug)]
pub(crate) enum SentArg {
    Text(Val),
    Number(f32),
    /// An atom (or null when the ref did not resolve).
    Atom(Val),
}

impl<'a> Vm<'a> {
    /// Store `world.cpu` and `world.map_cpu` for the tick period that just
    /// ended: the share of `period` spent running procs plus sending map data,
    /// and the map-sending share alone.
    pub(crate) fn record_tick_cpu(&self, busy: std::time::Duration, map: std::time::Duration, period: std::time::Duration) {
        self.world.ticker.busy.set(busy);
        let period = period.as_secs_f64().max(1e-6);
        self.world.ticker.cpu.set((busy.as_secs_f64() / period * 100.0) as f32);
        self.world.ticker.map_cpu.set((map.as_secs_f64() / period * 100.0) as f32);
    }

    /// One back-jump of a loop (`JmpLoop`, `JnzLoop`, `JzLoop`, `TRY_JMP`):
    /// count down the frame's loop budget. When it runs out a foreground proc
    /// prints dd.exe's warning, becomes a background proc and parks; a
    /// background proc refills its slice until its 50 ms deadline passes and
    /// then parks. A proc's first park in a tick resumes at `resume_pc` after
    /// the other events already due this tick; a second park in the same tick
    /// waits for the next tick, so a loop that never ends cannot keep the tick
    /// (and the serve loop's network polling) from moving on. Returns true
    /// when the frame parked.
    pub(crate) fn loop_back_jump(&self, words: &[u32], f: &mut Frame, stack: &[Val], resume_pc: usize) -> bool {
        // dd.exe parks on the back-jump that leaves one unit of budget: a
        // spinning `for` loop stops after 1048575 increments (loopbudget t1).
        let slice = &mut f.loop_slice;
        slice.left = slice.left.saturating_sub(1);
        if slice.left > 1 {
            return false;
        }
        if !slice.background && self.world.ticker.loop_budget == u32::MAX {
            slice.left = u32::MAX;
            return false;
        }
        if slice.background {
            if slice.deadline.is_some_and(|d| std::time::Instant::now() < d) {
                slice.left = LoopSlice::BACKGROUND_SLICE;
                return false;
            }
        } else {
            slice.background = true;
            self.print_loop_warning(f);
        }
        let now = self.now.get();
        let wake = if f.loop_slice.parked_tick == Some(now) { now + 1 } else { now };
        f.loop_slice = LoopSlice { parked_tick: Some(now), ..LoopSlice::background_now() };
        self.pending.borrow_mut().push(TaskState {
            frames: vec![Cont {
                code: CodeRef::capture(self, f.proc_index, words),
                pc: resume_pc,
                stack: stack.to_vec(),
                f: f.parked(),
                proc: self.exec.cur_proc.get(),
                action: ResumeAction::None,
                hook: None,
                stat_cycle: None,
            }],
            wake,
            winget: None,
            prompt: None,
        });
        true
    }

    /// The class a verb proc belongs to.
    fn verb_class(&self, proc: usize) -> Option<u32> {
        self.proc_class.get(proc).copied()
    }

    fn class_inherits(&self, mut class: u32, ancestor: u32) -> bool {
        for _ in 0..4096 {
            if class == ancestor {
                return true;
            }
            match self.world.class_parents.get(class as usize).copied() {
                Some(p) if p != 0xFFFF && p as u32 != class => class = p as u32,
                _ => return false,
            }
        }
        false
    }

    fn verb_name(&self, proc: usize) -> &str {
        self.proc_paths.get(proc).and_then(|p| p.rsplit('/').next()).unwrap_or("")
    }

    /// Whether `src` has a verb named like `proc` in its `verbs` list.
    pub(crate) fn object_has_verb(&self, src: Val, proc: usize) -> bool {
        self.verb_to_run(src, proc).is_some()
    }

    /// The proc a client's call of verb `proc` on `src` runs. The engine keeps
    /// only the sent proc's name and runs the first entry of that name in src's
    /// own `verbs` list (MobCommand, Value_FindProcByName), whatever its class;
    /// new verbs go to the front there, so the most recently added one wins, and
    /// with no such entry nothing runs. rustyond appends, so the newest is the
    /// last. rustyond's compiled class `verbs` lists also omit override entries
    /// dd.exe lists (verbaccess probe), so the entry's override on src's type,
    /// if there is one, is what dd.exe's list would hold and what runs.
    pub(crate) fn verb_to_run(&self, src: Val, proc: usize) -> Option<usize> {
        let list = self.field_by_name(src, "verbs").filter(|v| v.tag == 0x28)?;
        let name = self.verb_name(proc);
        let entry = self.lists().items(list.data).into_iter().rev()
            .filter(|v| v.tag == 0x26)
            .map(|v| v.data as usize)
            .find(|&other| self.verb_name(other) == name)?;
        let overrider = (src.tag == 0x29)
            .then(|| self.dispatch_classes(src))
            .flatten()
            .and_then(|class| self.class_method(class, name))
            .filter(|&found| match (self.verb_class(found), self.verb_class(entry)) {
                (Some(a), Some(b)) => a != b && self.class_inherits(a, b),
                _ => false,
            });
        Some(overrider.unwrap_or(entry))
    }

    /// The atoms a range clause covers for `usr`. `None` means every atom
    /// (`world`).
    pub(crate) fn range_clause_items(&self, clause: RangeClause, usr: Val) -> Option<Vec<Val>> {
        if usr.tag != 0x29 {
            return Some(Vec::new());
        }
        let f = self.standalone_frame(usr, 0);
        let dist = clause.distance.map_or_else(Val::null, |d| Val::num(f32::from(d)));
        let items = match clause.kind {
            src_kind::VIEW => self.range_items(&f, dist, usr, false, true).unwrap_or_default(),
            src_kind::OVIEW => self.range_items(&f, dist, usr, true, true).unwrap_or_default(),
            src_kind::RANGE => self.range_items(&f, dist, usr, false, false).unwrap_or_default(),
            src_kind::ORANGE => self.range_items(&f, dist, usr, true, false).unwrap_or_default(),
            src_kind::USR_LOC => match object_loc(&f, usr.data) {
                Some(loc) => {
                    let mut out = vec![Val::object(loc)];
                    out.extend(f.world.contents.borrow().get(loc).iter().copied().map(Val::object));
                    out
                }
                None => Vec::new(),
            },
            src_kind::USR_CONTENTS => f.world.contents.borrow().get(usr.data).iter().copied().map(Val::object).collect(),
            src_kind::USR => vec![usr],
            src_kind::USR_GROUP => self
                .field_by_name(usr, "group")
                .filter(|v| v.tag == 0x28)
                .map(|l| f.lists().positional_items(l.data))
                .unwrap_or_default(),
            src_kind::WORLD => return None,
            _ => Vec::new(),
        };
        Some(items)
    }

    /// The `src` a verb runs on, or why dd.exe would not run it. `sent` is the
    /// object the client named; `client` is the invoking client and `usr` its mob.
    ///
    /// A `set src = List` verb takes its src from the list, not from the
    /// command; `set src in List` needs the named src to be in the list.
    pub(crate) fn resolve_verb_src(&self, proc: usize, sent: Val, client: Val, usr: Val) -> Result<Val, String> {
        let Some(info) = self.procs.get(proc) else { return Err("unknown proc".into()) };
        let class_path = self.verb_class(proc)
            .and_then(|c| self.class_paths.get(c as usize))
            .map_or("", String::as_str);
        let setting = verb_src_setting(
            class_path,
            info.settings() & proc_flags::SRC_EQUALS != 0,
            RangeClause::new(info.src, info.head),
            self.atom_tag(sent),
        );
        match setting {
            VerbSrc::Client => {
                if self.object_has_verb(client, proc) {
                    Ok(client)
                } else {
                    Err("not in client.verbs".into())
                }
            }
            VerbSrc::Setting(equals, clause) => self.src_in_setting(proc, equals, clause, sent, usr),
            VerbSrc::NotAtom => Err(format!("verb on {class_path} named a src that is not an atom")),
            VerbSrc::Unnamed => {
                // Nothing named: the `src = ...` defaults supply one. usr itself
                // (the mob default), then a turf or area at usr's position
                // (`src = view(0)`).
                let (equals, clause) = (true, RangeClause::usr());
                if let Ok(src) = self.src_in_setting(proc, equals, clause, usr, usr) {
                    return Ok(src);
                }
                let here = RangeClause { kind: src_kind::VIEW, distance: Some(0) };
                self.range_clause_items(here, usr)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|&v| matches!(self.atom_tag(v), 0x0A | 0x0B))
                    .find_map(|v| self.src_in_setting(proc, false, here, v, usr).ok())
                    .ok_or_else(|| format!("verb on {class_path}: no default src for usr"))
            }
        }
    }

    /// The runtime atom tag of an object value (0x08 mob, 0x09 obj, 0x0A
    /// turf, 0x0B area), or 0.
    fn atom_tag(&self, v: Val) -> u8 {
        if v.tag != 0x29 {
            return 0;
        }
        let f = self.standalone_frame(v, 0);
        object_tag(&f, v.data)
    }

    /// `resolve_verb_src` for one `set src` setting: `equals` is `src =`
    /// rather than `src in`.
    fn src_in_setting(&self, proc: usize, equals: bool, clause: RangeClause, sent: Val, usr: Val) -> Result<Val, String> {
        // `in usr` and `in world` mean their contents.
        let clause = if !equals && clause.kind == src_kind::USR { RangeClause::usr_contents() } else { clause };
        let candidates = self.range_clause_items(clause, usr);
        // The engine tests src against the sent proc's src setting and then
        // looks the verb up by name in src's verbs; src's type plays no part.
        let usable = |v: Val| v.tag == 0x29 && self.object_has_verb(v, proc);
        pick_src(equals, candidates.as_deref(), sent, usable)
    }

    /// Check and convert one verb argument against its descriptor, as dd.exe
    /// does before it calls the verb. `Err` refuses the whole command.
    pub(crate) fn convert_verb_arg(&self, desc: &[u32], sent: SentArg, usr: Val) -> Result<Val, String> {
        let mask = desc.first().copied().unwrap_or(0);
        let clause = desc.get(1).map(|&w| RangeClause::new((w & 0xff) as u8, ((w >> 8) & 0xff) as u8));
        let extra = desc.get(3).copied().unwrap_or(0);
        let (kind, value) = match sent {
            SentArg::Number(n) => (ArgKind::Number, Val::num(n)),
            SentArg::Text(v) => (ArgKind::Text, v),
            SentArg::Atom(v) if v.tag == 0 => (ArgKind::Null, Val::null()),
            SentArg::Atom(v) => (ArgKind::Atom(self.atom_tag(v)), v),
        };
        arg_type_accepts(mask, extra, kind)?;
        if let ArgKind::Atom(_) = kind
            && let Some(pool) = atom_arg_pool(clause)
            && self.range_clause_items(pool, usr).is_some_and(|items| !items.contains(&value))
        {
            return Err("argument out of range".into());
        }
        Ok(value)
    }
}

/// How a verb gets its src, from the class that defines it and its `set src`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum VerbSrc {
    /// A `/client` verb: src is the invoking client.
    Client,
    /// One `set src` setting to check the command against: `(equals, clause)`.
    Setting(bool, RangeClause),
    /// No `set src` on a verb defined above the atom kinds (`/atom`,
    /// `/atom/movable`), and the command named something that is not an atom.
    NotAtom,
    /// As `NotAtom`, but the command named nothing.
    Unnamed,
}

/// The `set src` a verb is checked under. `sent_tag` is the runtime atom tag
/// of the src the command named (0 when it named none).
pub(crate) fn verb_src_setting(class_path: &str, equals: bool, clause: RangeClause, sent_tag: u8) -> VerbSrc {
    let under = |p: &str| class_path.strip_prefix(p).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
    if under("/client") {
        return VerbSrc::Client;
    }
    if clause.kind != src_kind::DEFAULT {
        return VerbSrc::Setting(equals, clause);
    }
    // The default depends on the type of src (DM reference, `src setting`).
    // A verb on a mob, obj, turf or area type has that type's default; one
    // defined higher up takes the default of the object it runs on.
    for (prefix, tag) in [("/mob", 0x08), ("/obj", 0x09), ("/turf", 0x0A), ("/area", 0x0B)] {
        if under(prefix) {
            return default_src_setting(tag).map_or(VerbSrc::NotAtom, |(e, c)| VerbSrc::Setting(e, c));
        }
    }
    match default_src_setting(sent_tag) {
        Some((e, c)) => VerbSrc::Setting(e, c),
        None if sent_tag == 0 => VerbSrc::Unnamed,
        None => VerbSrc::NotAtom,
    }
}

/// Choose the src under one setting. `candidates` is the setting's range
/// (`None` for `world`); `usable` says whether an object has the verb.
pub(crate) fn pick_src(equals: bool, candidates: Option<&[Val]>, sent: Val, usable: impl Fn(Val) -> bool) -> Result<Val, String> {
    if equals {
        if usable(sent) && candidates.is_none_or(|c| c.contains(&sent)) {
            return Ok(sent);
        }
        // dd.exe picks the src from the list. When several qualify it picks
        // one at random; rustyond takes the first (a known difference).
        return match candidates {
            Some(items) => items.iter().copied().find(|&v| usable(v)).ok_or_else(|| "no src in range".to_string()),
            None => Err("no src named".into()),
        };
    }
    if !usable(sent) {
        return Err("src does not have this verb".into());
    }
    if candidates.is_some_and(|c| !c.contains(&sent)) {
        return Err("src out of range".into());
    }
    Ok(sent)
}

/// What kind of value a verb argument the client sent is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ArgKind {
    Number,
    Text,
    Null,
    /// An object, by runtime atom tag (0 for a non-atom).
    Atom(u8),
}

/// Whether an argument's `as` types (`mask`, plus the fourth descriptor word
/// `extra`) take a value of `kind`.
pub(crate) fn arg_type_accepts(mask: u32, extra: u32, kind: ArgKind) -> Result<(), String> {
    // An argument with no `as` type takes anything. rustyond assumption: the
    // compiler writes the variable's type into the mask when it has one (DM
    // reference: "the variable type will be used"), and what dd.exe does with
    // a mask of 0 is not pinned.
    if mask == 0 && extra == 0 {
        return Ok(());
    }
    let any = mask & arg_type::ANYTHING != 0;
    let ok = match kind {
        ArgKind::Number => any || mask & arg_type::NUM != 0,
        ArgKind::Text => {
            any || mask & (arg_type::TEXT | arg_type::MESSAGE | arg_type::KEY | arg_type::PASSWORD) != 0
                || extra == arg_type::EXTRA_COMMAND_TEXT
                || extra == arg_type::EXTRA_COLOR
        }
        ArgKind::Null => any || mask & arg_type::NULL != 0,
        ArgKind::Atom(tag) => {
            let bit = match tag {
                0x08 => arg_type::MOB,
                0x09 => arg_type::OBJ,
                0x0A => arg_type::TURF,
                0x0B => arg_type::AREA,
                _ => 0,
            };
            bit != 0 && (any || mask & bit != 0)
        }
    };
    if ok { Ok(()) } else { Err(format!("{kind:?} for an argument of type {mask:#x}")) }
}

/// The range an atom argument must be in: its `in` clause, `view()` when it
/// has none (DM reference, verb arguments), `None` for `in list(...)` (not
/// checked yet) or a descriptor without the word.
pub(crate) fn atom_arg_pool(clause: Option<RangeClause>) -> Option<RangeClause> {
    let clause = clause?;
    match clause.kind {
        src_kind::LIST_EXPR => None,
        src_kind::DEFAULT => Some(RangeClause { kind: src_kind::VIEW, distance: None }),
        // `in usr` means usr's contents.
        src_kind::USR => Some(RangeClause::usr_contents()),
        _ => Some(clause),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOB: u8 = 0x08;
    const OBJ: u8 = 0x09;
    const TURF: u8 = 0x0A;
    const NONE: RangeClause = RangeClause { kind: src_kind::DEFAULT, distance: None };

    #[test]
    fn client_verbs_run_on_the_client() {
        assert_eq!(verb_src_setting("/client", false, NONE, 0), VerbSrc::Client);
        assert_eq!(verb_src_setting("/client/verb_holder", false, NONE, MOB), VerbSrc::Client);
        // A class that merely starts with the same letters is not a client.
        assert_ne!(verb_src_setting("/clientele", false, NONE, MOB), VerbSrc::Client);
    }

    #[test]
    fn explicit_src_setting_is_kept() {
        let view = RangeClause::new(src_kind::VIEW, 0x7d);
        assert_eq!(verb_src_setting("/obj/item", false, view, OBJ), VerbSrc::Setting(false, view));
        let oview1 = RangeClause::new(src_kind::OVIEW, 1);
        assert_eq!(verb_src_setting("/mob", true, oview1, MOB), VerbSrc::Setting(true, oview1));
    }

    #[test]
    fn default_src_by_defining_type() {
        assert_eq!(verb_src_setting("/mob/living", false, NONE, OBJ), VerbSrc::Setting(true, RangeClause::usr()));
        assert_eq!(verb_src_setting("/obj", false, NONE, 0), VerbSrc::Setting(false, RangeClause::usr_contents()));
        let here = RangeClause { kind: src_kind::VIEW, distance: Some(0) };
        assert_eq!(verb_src_setting("/turf/open", false, NONE, 0), VerbSrc::Setting(true, here));
        assert_eq!(verb_src_setting("/area", false, NONE, 0), VerbSrc::Setting(true, here));
    }

    #[test]
    fn default_src_above_atom_kinds_follows_the_src() {
        // `/atom/verb/x()` run on a mob is a mob verb, on an obj an obj verb.
        assert_eq!(verb_src_setting("/atom", false, NONE, MOB), VerbSrc::Setting(true, RangeClause::usr()));
        assert_eq!(verb_src_setting("/atom/movable", false, NONE, MOB), VerbSrc::Setting(true, RangeClause::usr()));
        assert_eq!(verb_src_setting("/atom/movable", false, NONE, OBJ), VerbSrc::Setting(false, RangeClause::usr_contents()));
        assert_eq!(
            verb_src_setting("/atom", false, NONE, TURF),
            VerbSrc::Setting(true, RangeClause { kind: src_kind::VIEW, distance: Some(0) })
        );
        assert_eq!(verb_src_setting("/atom", false, NONE, 0), VerbSrc::Unnamed);
        assert_eq!(verb_src_setting("/datum", false, NONE, 0x20), VerbSrc::NotAtom);
    }

    #[test]
    fn src_in_list_needs_the_named_src_in_range() {
        let a = Val::object(1);
        let b = Val::object(2);
        let range = [a];
        assert_eq!(pick_src(false, Some(&range[..]), a, |_| true), Ok(a));
        assert!(pick_src(false, Some(&range[..]), b, |_| true).is_err());
        assert!(pick_src(false, Some(&range[..]), a, |_| false).is_err());
        // `in world`: any src with the verb.
        assert_eq!(pick_src(false, None, b, |_| true), Ok(b));
    }

    #[test]
    fn src_equals_list_takes_its_src_from_the_list() {
        let usr = Val::object(1);
        let lobby = Val::object(9);
        // `src = usr`: the stale ref the client sent is replaced by usr.
        assert_eq!(pick_src(true, Some(&[usr][..]), lobby, |v| v == usr), Ok(usr));
        assert_eq!(pick_src(true, Some(&[usr][..]), usr, |_| true), Ok(usr));
        assert!(pick_src(true, Some(&[usr][..]), lobby, |_| false).is_err());
        assert!(pick_src(true, Some(&[][..]), Val::null(), |_| true).is_err());
    }

    #[test]
    fn argument_types_are_checked() {
        use arg_type::{ANYTHING, EXTRA_COLOR, MESSAGE, NULL, NUM, TEXT};
        assert!(arg_type_accepts(NUM, 0, ArgKind::Number).is_ok());
        assert!(arg_type_accepts(NUM, 0, ArgKind::Text).is_err());
        assert!(arg_type_accepts(TEXT, 0, ArgKind::Number).is_err());
        assert!(arg_type_accepts(TEXT | NULL, 0, ArgKind::Null).is_ok());
        assert!(arg_type_accepts(TEXT, 0, ArgKind::Null).is_err());
        assert!(arg_type_accepts(MESSAGE, 0, ArgKind::Text).is_ok());
        assert!(arg_type_accepts(0, EXTRA_COLOR, ArgKind::Text).is_ok());
        assert!(arg_type_accepts(arg_type::MOB | arg_type::OBJ, 0, ArgKind::Atom(MOB)).is_ok());
        assert!(arg_type_accepts(arg_type::OBJ, 0, ArgKind::Atom(MOB)).is_err());
        assert!(arg_type_accepts(ANYTHING, 0, ArgKind::Atom(TURF)).is_ok());
        assert!(arg_type_accepts(ANYTHING, 0, ArgKind::Atom(0x20)).is_err());
        // No `as` type: anything goes (see arg_type_accepts).
        assert!(arg_type_accepts(0, 0, ArgKind::Number).is_ok());
        assert!(arg_type_accepts(0, 0, ArgKind::Atom(OBJ)).is_ok());
    }

    #[test]
    fn atom_argument_pool_defaults_to_view() {
        assert_eq!(atom_arg_pool(Some(NONE)), Some(RangeClause { kind: src_kind::VIEW, distance: None }));
        assert_eq!(atom_arg_pool(Some(RangeClause::new(src_kind::USR, 0xff))), Some(RangeClause::usr_contents()));
        assert_eq!(atom_arg_pool(Some(RangeClause::new(src_kind::LIST_EXPR, 0xff))), None);
        let oview2 = RangeClause::new(src_kind::OVIEW, 2);
        assert_eq!(atom_arg_pool(Some(oview2)), Some(oview2));
        assert_eq!(atom_arg_pool(None), None);
    }

    #[test]
    fn a_loop_park_keeps_its_tick_across_resumes() {
        let parked = LoopSlice { parked_tick: Some(7), ..LoopSlice::background_now() };
        let resumed = parked.resumed(LOOP_BUDGET);
        assert_eq!(resumed.parked_tick, Some(7));
        assert_eq!(resumed.left, LoopSlice::BACKGROUND_SLICE);
        assert!(resumed.background);
    }

    #[test]
    fn settings_word_uses_extended_flags() {
        // dm.exe 516: `set instant = 1` -> flags 0x80, ext 0x284;
        // `set background = 1` -> 0x80 / 0x184; plain -> 0x04; hidden -> 0x05.
        assert_eq!(ProcInfo::settings_of(0x80, 0x284) & proc_flags::INSTANT, proc_flags::INSTANT);
        assert_eq!(ProcInfo::settings_of(0x80, 0x184) & proc_flags::BACKGROUND, proc_flags::BACKGROUND);
        assert_eq!(ProcInfo::settings_of(0x80, 0x184) & proc_flags::WAITFOR, proc_flags::WAITFOR);
        assert_eq!(ProcInfo::settings_of(0x80, 0x180) & proc_flags::WAITFOR, 0);
        assert_eq!(ProcInfo::settings_of(0x05, 0) & proc_flags::HIDDEN, proc_flags::HIDDEN);
        assert_eq!(ProcInfo::settings_of(0x04, 0) & (proc_flags::INSTANT | proc_flags::BACKGROUND), 0);
    }

    #[test]
    fn range_clause_decodes_default_and_explicit_ranges() {
        assert_eq!(RangeClause::new(src_kind::VIEW, 0x7d).distance, None);
        assert_eq!(RangeClause::new(src_kind::VIEW, 0x01).distance, Some(1));
        assert_eq!(RangeClause::new(src_kind::RANGE, 0x03).distance, Some(3));
        assert_eq!(RangeClause::new(src_kind::WORLD, 0x7f).distance, None);
    }

    #[test]
    fn background_slice_refills_ten() {
        let s = LoopSlice::new(true, LOOP_BUDGET);
        assert!(s.background);
        assert_eq!(s.left, LoopSlice::BACKGROUND_SLICE);
        let s = LoopSlice::new(false, LOOP_BUDGET);
        assert_eq!(s.left, LOOP_BUDGET);
        assert!(s.deadline.is_none());
    }
}
