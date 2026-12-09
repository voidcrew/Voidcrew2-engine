//! Legacy stat panels: `stat()`, `statpanel()`, `client/Stat` and the `0x006a`
//! frames DreamSeeker's info control draws from.
//!
//! Each connected client has one `StatLink`, the server-side copy of what its
//! info control shows. DD's model, in our words:
//!
//! - Every eighth server tick (staggered by link index), or on request, DD
//!   starts a *stat cycle*: it resets the panel and line cursors and the default
//!   panel, then calls `client.Stat()` with `usr = client.mob`. A Stat that sleeps
//!   keeps the cycle open; no new cycle starts until it returns.
//! - `statpanel(P)` and `stat()` register panel names in the order the cycle
//!   meets them. The tab list is that order; a different order or a missing tab
//!   marks the list changed.
//! - Only lines for the panel the player is viewing are kept. A line is found by
//!   name from the line cursor onward (an unnamed line only matches the line at
//!   the cursor) or inserted at the cursor. Setting a different value marks it
//!   dirty; every line the cycle touched survives.
//! - When the cycle ends: tabs past the cursor are dropped; if the viewed panel
//!   vanished, the view moves to the first tab and the cycle runs once more at
//!   once; then a frame goes out with the changed sections, the dirty lines
//!   (with their ordinals) and the ordinals of lines nothing touched (removed,
//!   last first).
//! - Each frame also carries the statobj's `loc` when it differs from the one
//!   last sent (section 8). DD sends `0x006a` only from the end of a cycle, so
//!   this is how a moving player's client learns its new loc.
//! - Cycles run only for links that are fully connected (DD skips links not
//!   in the logged-in state or backlogged).
//!
//! Read from DD's per-tick link update, cycle start/end, stat line set and
//! frame builder (byondcore 516.1667 FUN_101daf70, FUN_101e8250, FUN_101e8fb0,
//! FUN_101cb830, FUN_101c7670, FUN_101da3c0, value encoder FUN_101d8480,
//! `0x006b` handler FUN_101d4f60). No dd.exe oracle compares these frames yet.
//!
//! The wire encoding of atoms needs the connection's ids, so frames carry a
//! `StatValue` and the net server encodes it (`Server::send_stat_frame`).

use super::state::*;
use std::collections::HashMap;

/// The special panel name for the verb tabs.
pub(crate) const VERBS_PANEL: &str = "verbs";

/// How many ticks apart a client's stat cycles run (the `& 7` cadence).
const STAT_PERIOD: u32 = 8;

#[derive(Clone, Debug)]
struct StatLine {
    name: Option<String>,
    value: Val,
    dirty: bool,
    touched: bool,
}

/// One value as the frame carries it. Atoms keep their VM id; the net server
/// turns them into the connection's wire refs and appearance ids.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum StatValue {
    Null,
    Text(String),
    Num(f32),
    /// A turf, by its flat map cell (`(z*maxy + y)*maxx + x`, zero-based).
    Turf { cell: u32 },
    /// An obj (`kind` 2) or mob (`kind` 3).
    Movable { object: u32, kind: u8 },
    List(Vec<StatValue>),
}

/// A `0x006a` frame: `[flags][token]` then the sections `flags` names, the
/// rows and the cleared ordinals.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StatFrame {
    pub(crate) flags: u8,
    pub(crate) token: u8,
    /// Section 1: the stat object.
    pub(crate) statobj: Option<StatValue>,
    /// Section 2: the tab names.
    pub(crate) tabs: Option<Vec<String>>,
    /// Section 4: the viewed tab's index (the tab count for "verbs").
    pub(crate) selected: Option<u16>,
    /// Section 8: the statobj's loc, when it changed.
    pub(crate) loc: Option<StatValue>,
    pub(crate) rows: Vec<(String, StatValue, u16)>,
    pub(crate) clears: Vec<u16>,
    /// DD leaves the clear count at 0 (and prints "Garbage in the server stat
    /// list") when lines are cleared in a frame that also carries section 1;
    /// the ordinals still follow (FUN_101da3c0). A statobj change empties the
    /// lines, so neither DD nor rustyond reaches this in practice.
    pub(crate) clears_uncounted: bool,
}

/// What ending a cycle leads to.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CycleEnd {
    /// The viewed panel vanished; run Stat again now.
    Rerun,
    Send,
}

#[derive(Clone, Debug)]
pub(crate) struct StatLink {
    /// DD's link index, which staggers the cadence.
    pub(crate) index: u32,
    panels: Vec<Option<String>>,
    panel_cursor: usize,
    default_panel: Option<String>,
    /// The panel the player is looking at (`client.statpanel`). `None` is the
    /// null panel, which an unnamed `statpanel()` target also uses.
    viewed: Option<String>,
    lines: Vec<StatLine>,
    line_cursor: usize,
    pub(crate) in_stat: bool,
    rerun: bool,
    tabs_changed: bool,
    resend: bool,
    statobj_changed: bool,
    pub(crate) statobj: Val,
    token: u8,
    /// Set by a `client.statpanel` write: run a cycle on the next tick.
    pub(crate) requested: bool,
    /// The statobj's loc as the client last saw it (section 8).
    loc: Val,
}

impl StatLink {
    /// A link whose first frame has already gone out. The login burst carries
    /// DD's first two frames (token 0, then the statobj frame with token 1).
    pub(crate) fn new(index: u32, statobj: Val) -> Self {
        Self {
            index,
            panels: Vec::new(),
            panel_cursor: 0,
            default_panel: None,
            viewed: None,
            lines: Vec::new(),
            line_cursor: 0,
            in_stat: false,
            rerun: false,
            tabs_changed: false,
            resend: false,
            statobj_changed: false,
            statobj,
            token: 1,
            requested: false,
            loc: Val::null(),
        }
    }

    /// The loc the client already has (the login burst names it).
    pub(crate) fn set_sent_loc(&mut self, loc: Val) {
        self.loc = loc;
    }

    /// A frame was not delivered: everything it carried goes out again.
    pub(crate) fn resync(&mut self) {
        self.tabs_changed = true;
        self.resend = true;
        self.loc = Val::null();
        for line in &mut self.lines {
            line.dirty = true;
        }
        self.requested = true;
    }

    pub(crate) fn viewed(&self) -> Option<&str> {
        self.viewed.as_deref()
    }

    /// Meet a panel name during a cycle (or in `statpanel(P)` outside one).
    fn register_panel(&mut self, panel: &Option<String>) {
        if self.panels[..self.panel_cursor.min(self.panels.len())].contains(panel) {
            return;
        }
        if self.panels.get(self.panel_cursor) == Some(panel) {
            self.panel_cursor += 1;
            return;
        }
        if self.panels.is_empty() {
            self.viewed = panel.clone();
            self.resend = true;
        }
        if self.panel_cursor >= self.panels.len() {
            self.panels.push(panel.clone());
        } else {
            self.panels[self.panel_cursor] = panel.clone();
        }
        self.panel_cursor += 1;
        self.tabs_changed = true;
    }

    /// `statpanel(P)`: P becomes the default panel; true when it is the viewed one.
    pub(crate) fn set_default_panel(&mut self, panel: Option<String>) -> bool {
        self.register_panel(&panel);
        let viewed = panel == self.viewed;
        self.default_panel = panel;
        viewed
    }

    pub(crate) fn default_panel(&self) -> Option<String> {
        self.default_panel.clone()
    }

    /// Register `panel`; true when its lines are kept (it is the viewed panel).
    pub(crate) fn enter_panel(&mut self, panel: &Option<String>) -> bool {
        self.register_panel(panel);
        *panel == self.viewed
    }

    /// Set one line of the viewed panel. `same` compares two values the way DD
    /// compares a stored line value with a new one.
    pub(crate) fn set_line(&mut self, name: Option<String>, value: Val, same: impl Fn(Val, Val) -> bool) {
        let at = self.find_line(name);
        let line = &mut self.lines[at];
        line.touched = true;
        if !same(line.value, value) {
            line.value = value;
            line.dirty = true;
        }
    }

    fn find_line(&mut self, name: Option<String>) -> usize {
        let cursor = self.line_cursor;
        match &name {
            None => {
                if self.lines.get(cursor).is_some_and(|l| l.name.is_none()) {
                    self.line_cursor += 1;
                    return cursor;
                }
            }
            Some(_) => {
                if let Some(i) = (cursor..self.lines.len()).find(|&i| self.lines[i].name == name) {
                    self.line_cursor = self.line_cursor.max(i + 1);
                    return i;
                }
            }
        }
        self.lines.insert(cursor, StatLine { name, value: Val::null(), dirty: true, touched: false });
        self.line_cursor += 1;
        cursor
    }

    /// Start a cycle. False while one is still running.
    pub(crate) fn begin_cycle(&mut self) -> bool {
        if self.in_stat {
            return false;
        }
        self.in_stat = true;
        self.line_cursor = 0;
        self.panel_cursor = 0;
        self.default_panel = None;
        true
    }

    pub(crate) fn end_cycle(&mut self) -> CycleEnd {
        self.in_stat = false;
        if self.panel_cursor < self.panels.len() {
            self.tabs_changed = true;
            self.panels.truncate(self.panel_cursor);
        }
        if self.tabs_changed
            && self.viewed.as_deref() != Some(VERBS_PANEL)
            && !self.panels.contains(&self.viewed)
        {
            self.clear_lines();
            self.viewed = self.panels.first().cloned().flatten();
            if !self.rerun {
                self.rerun = true;
                return CycleEnd::Rerun;
            }
        }
        self.rerun = false;
        CycleEnd::Send
    }

    /// Drop every line (the client is told to redraw the viewed panel).
    fn clear_lines(&mut self) {
        self.lines.clear();
        self.line_cursor = 0;
        self.resend = true;
    }

    /// `client.statobj` changed: everything is rebuilt. `announce` marks the
    /// statobj section for the next frame.
    pub(crate) fn set_statobj(&mut self, value: Val, announce: bool) {
        if value == self.statobj {
            return;
        }
        self.clear_lines();
        self.panels.clear();
        self.panel_cursor = 0;
        self.default_panel = None;
        self.viewed = None;
        self.statobj = value;
        self.statobj_changed |= announce;
        if !announce {
            // The frame that names the new statobj went out elsewhere (the
            // login burst); DD drops the redraw request in that frame while
            // no panel is viewed, as `take_frame` does for an announced one.
            self.resend = false;
        }
    }

    /// A `client.statpanel` write.
    pub(crate) fn set_viewed(&mut self, panel: Option<String>) {
        if panel != self.viewed {
            self.clear_lines();
            self.viewed = panel;
            self.requested = true;
        }
    }

    /// The client picked a tab (`0x006b`). `name` wins over `index` when it
    /// names a known tab; "verbs" selects the verb tabs.
    pub(crate) fn select_tab(&mut self, index: u16, token: u8, name: Option<&str>) {
        let mut index = usize::from(index);
        if let Some(name) = name {
            if let Some(i) = self.panels.iter().position(|p| p.as_deref() == Some(name)) {
                index = i;
            }
            if name == VERBS_PANEL {
                index = self.panels.len();
            }
        }
        self.clear_lines();
        self.viewed = match self.panels.get(index) {
            Some(panel) => panel.clone(),
            None => Some(VERBS_PANEL.to_owned()),
        };
        self.token = token;
    }

    /// Build the frame for the end of a cycle, or None when nothing changed.
    /// `encode` turns a stored value into its frame form.
    /// `loc` is the statobj's current loc.
    pub(crate) fn take_frame(&mut self, mut encode: impl FnMut(Val) -> StatValue, loc: Val) -> Option<StatFrame> {
        let mut flags = u8::from(self.statobj_changed) | if self.tabs_changed { 2 } else { 0 };
        if self.resend {
            if !self.statobj_changed || self.viewed.is_some() {
                flags |= 4;
            } else {
                self.resend = false;
            }
        }
        let loc_changed = loc != self.loc;
        if loc_changed {
            flags |= 8;
            self.loc = loc;
        }
        let token = self.token;
        if self.token == 0 {
            self.token = 1;
        }
        let statobj = self.statobj_changed.then(|| {
            self.statobj_changed = false;
            encode(self.statobj)
        });
        let tabs = self.tabs_changed.then(|| {
            self.tabs_changed = false;
            self.panels.iter().map(|p| p.clone().unwrap_or_default()).collect()
        });
        let selected = self.resend.then(|| {
            self.resend = false;
            let at = self.panels.iter().position(|p| *p == self.viewed).unwrap_or(self.panels.len());
            at as u16
        });
        let loc = loc_changed.then(|| encode(loc));
        let mut rows = Vec::new();
        for (i, line) in self.lines.iter_mut().enumerate() {
            if line.dirty {
                line.dirty = false;
                rows.push((line.name.clone().unwrap_or_default(), encode(line.value), i as u16));
            }
        }
        let mut clears = Vec::new();
        for i in (0..self.lines.len()).rev() {
            if self.lines[i].touched {
                self.lines[i].touched = false;
            } else {
                clears.push(i as u16);
                self.lines.remove(i);
            }
        }
        if flags == 0 && rows.is_empty() && clears.is_empty() {
            return None;
        }
        Some(StatFrame {
            flags,
            token,
            statobj,
            tabs,
            selected,
            loc,
            rows,
            clears_uncounted: !clears.is_empty() && flags & 1 != 0,
            clears,
        })
    }
}

/// Every client's stat link, plus the tick counter that drives the cadence.
#[derive(Default)]
pub(crate) struct StatLinks {
    pub(crate) links: HashMap<u32, StatLink>,
    /// DD's network tick counter (a byte that wraps).
    pub(crate) tick: u8,
    /// The VM clients whose connections can take stat frames (DD runs cycles
    /// only for links in the logged-in state that are not backlogged).
    pub(crate) ready: Vec<u32>,
}

impl StatLinks {
    /// The lowest link index no live link uses.
    fn free_index(&self) -> u32 {
        (0..).find(|i| !self.links.values().any(|l| l.index == *i)).unwrap_or(0)
    }

    /// Stored values held by stat panels between ticks. DD keeps these as
    /// counted Values; they must be roots for refcount/collapse.
    pub(crate) fn for_each_value(&self, mut visit: impl FnMut(Val)) {
        for link in self.links.values() {
            visit(link.statobj);
            visit(link.loc);
            for line in &link.lines {
                visit(line.value);
            }
        }
    }

    pub(crate) fn contains_value(&self, target: Val) -> bool {
        let mut found = false;
        self.for_each_value(|value| {
            if value.tag == target.tag && value.data == target.data {
                found = true;
            }
        });
        found
    }
}

impl<'a> Vm<'a> {
    /// Run `f` on a client's stat link, creating it on first use.
    pub(crate) fn with_stat_link<R>(&self, client: u32, f: impl FnOnce(&mut StatLink) -> R) -> R {
        let mut stat = self.stat.borrow_mut();
        if !stat.links.contains_key(&client) {
            let index = stat.free_index();
            let statobj = self.field_by_name(Val::object(client), "statobj").unwrap_or(Val::null());
            let mut link = StatLink::new(index, statobj);
            // The login burst named the statobj and its loc.
            link.set_sent_loc(self.stat_loc_of(statobj));
            stat.links.insert(client, link);
        }
        f(stat.links.get_mut(&client).expect("stat link"))
    }

    /// The client whose stat panel `usr` addresses. A non-mob `usr` is DD's
    /// "bad usr" runtime error; a mob without a client has no panel.
    fn stat_usr_client(&self, f: &Frame) -> Result<Option<u32>, String> {
        let usr = f.usr;
        if usr.tag != 0x29 || object_tag(f, usr.data) != 0x08 {
            return Err("bad usr".into());
        }
        let client = self.field_by_name(usr, "client").filter(|v| v.tag == 0x29);
        Ok(client.map(|c| c.data).filter(|c| self.vm_clients.borrow().contains(c)))
    }

    /// A stat-panel name argument: text, else none.
    fn stat_name(&self, v: Val) -> Option<String> {
        (v.tag == 0x06).then(|| self.string_of(v.data))
    }

    /// `stat(name, value)` (opcode 0x005).
    pub(crate) fn op_stat(&self, f: &Frame, name: Val, value: Val) -> Result<(), String> {
        let Some(client) = self.stat_usr_client(f)? else { return Ok(()) };
        let panel = self.with_stat_link(client, |l| l.default_panel());
        self.stat_line(f, client, panel, self.stat_name(name), value, 0)
    }

    /// `statpanel(panel, name, value)` (opcode 0x0a1).
    pub(crate) fn op_statpanel(&self, f: &Frame, panel: Val, name: Val, value: Val) -> Result<(), String> {
        let Some(client) = self.stat_usr_client(f)? else { return Ok(()) };
        self.stat_line(f, client, self.stat_name(panel), self.stat_name(name), value, 0)
    }

    /// `statpanel(panel)` (opcode 0x0a2): the test flag says whether the player
    /// is looking at it.
    pub(crate) fn op_statpanel_check(&self, f: &Frame, panel: Val) -> Result<bool, String> {
        let Some(client) = self.stat_usr_client(f)? else { return Ok(false) };
        let panel = self.stat_name(panel);
        Ok(self.with_stat_link(client, |l| l.set_default_panel(panel)))
    }

    fn stat_line(
        &self,
        f: &Frame,
        client: u32,
        panel: Option<String>,
        name: Option<String>,
        value: Val,
        depth: usize,
    ) -> Result<(), String> {
        if !self.with_stat_link(client, |l| l.in_stat) {
            return Err("unexpected stat".into());
        }
        if !self.with_stat_link(client, |l| l.enter_panel(&panel)) {
            return Ok(());
        }
        if name.is_none() && value.tag == 0x28 && depth < 64 {
            // An unnamed list adds a line per item; an associated list names
            // each line by its key's text. Items that are lists are skipped.
            let assoc = f.lists().stat_uses_keys(value.data);
            for item in f.list_keys(value.data) {
                if item.tag == 0x28 {
                    continue;
                }
                if assoc {
                    let value = f.lists().get(value.data, item).unwrap_or(Val::null());
                    let key = self.render_val(&item);
                    self.stat_line(f, client, panel.clone(), Some(key), value, depth + 1)?;
                } else {
                    self.stat_line(f, client, panel.clone(), None, item, depth + 1)?;
                }
            }
            return Ok(());
        }
        // DD compares the stored value by type and id (lists and atoms by
        // reference) plus the atom's appearance id (FUN_101cb830). Text is
        // compared by content here because rustyond does not intern every text.
        // [rustyond] gap: the appearance part is not compared, so a row whose
        // atom only changed its look is not re-sent.
        let strings = |v: Val| (v.tag == 0x06).then(|| self.string_of(v.data));
        self.with_stat_link(client, |l| {
            l.set_line(name, value, |a, b| a == b || (strings(a).is_some() && strings(a) == strings(b)))
        });
        Ok(())
    }

    /// One frame value. Lists nest one level (DD encodes lists two deep, deeper
    /// ones as null).
    fn stat_value(&self, v: Val, depth: u8) -> StatValue {
        match v.tag {
            0x06 => StatValue::Text(self.string_of(v.data)),
            0x2a => StatValue::Num(v.as_f32()),
            0x28 if depth < 2 => StatValue::List(
                self.lists().items(v.data).into_iter().map(|item| self.stat_value(item, depth + 1)).collect(),
            ),
            0x29 => {
                let class = self.heap().class_of(v.data).map(|class| class as usize);
                match class.and_then(|c| self.world.class_tags.get(c).copied()).unwrap_or(0) {
                    0x08 => StatValue::Movable { object: v.data, kind: 3 },
                    0x09 => StatValue::Movable { object: v.data, kind: 2 },
                    0x0a => self.stat_turf_cell(v.data).map_or(StatValue::Null, |cell| StatValue::Turf { cell }),
                    // A datum goes out as its text (FUN_101d8480).
                    0x20 if self.stat_is_datum(v.data) => StatValue::Text(self.render_val(&v)),
                    // [rustyond] gap: areas (`[04][ref][appid]`), icons and
                    // resources (`[0c][id]`) go out as null.
                    _ => StatValue::Null,
                }
            }
            _ => StatValue::Null,
        }
    }

    /// A plain datum (not a client, image or other built-in kind DD encodes as null).
    fn stat_is_datum(&self, object: u32) -> bool {
        let class = self.heap().class_of(object).map(|class| class as usize);
        class.and_then(|c| self.class_paths.get(c)).is_some_and(|path| path == "/datum" || path.starts_with("/datum/"))
    }

    /// The statobj's loc, as section 8 compares it.
    fn stat_loc_of(&self, statobj: Val) -> Val {
        if statobj.tag != 0x29 {
            return Val::null();
        }
        self.field_by_name(statobj, "loc").filter(|v| v.tag == 0x29).unwrap_or(Val::null())
    }

    fn stat_turf_cell(&self, turf: u32) -> Option<u32> {
        let grid = self.world.grid.borrow();
        let (x, y, z) = grid.positions.get(&turf).copied()?;
        let (maxx, maxy, _) = grid.dimensions;
        (x >= 1 && y >= 1 && z >= 1).then(|| (((z - 1) * maxy + (y - 1)) * maxx + (x - 1)) as u32)
    }

    /// Run the stat cycles that are due this tick. Called once per server tick.
    pub(crate) fn run_stat_cycles(&self) {
        let tick = {
            let mut stat = self.stat.borrow_mut();
            let tick = stat.tick;
            stat.tick = stat.tick.wrapping_add(1);
            u32::from(tick)
        };
        let clients: Vec<u32> = self.vm_clients.borrow().clone();
        let ready = {
            let mut stat = self.stat.borrow_mut();
            stat.links.retain(|id, _| clients.contains(id));
            stat.ready.clone()
        };
        for client in clients {
            if !ready.contains(&client) {
                continue;
            }
            let logged_in = self.field_by_name(Val::object(client), "mob").is_some_and(|m| m.tag == 0x29);
            if !logged_in {
                continue;
            }
            let due = self.with_stat_link(client, |l| {
                let due = (tick + l.index) % STAT_PERIOD == 0 || l.requested;
                l.requested = false;
                due
            });
            if due {
                self.start_stat_cycle(client);
            }
        }
    }

    /// Begin a cycle and call `client.Stat()`; a Stat that returns ends it.
    pub(crate) fn start_stat_cycle(&self, client: u32) {
        if !self.with_stat_link(client, StatLink::begin_cycle) {
            return;
        }
        let client_val = Val::object(client);
        let usr = self.field_by_name(client_val, "mob").unwrap_or(Val::null());
        let class = self.heap().class_of(client).map(|class| class as usize);
        let target = match class.and_then(|c| self.class_method(c, "Stat")) {
            Some(proc) => Some((proc, client_val)),
            None => self.statobj_stat_proc(client_val),
        };
        let Some((proc, src)) = target else {
            self.finish_stat_cycle(client);
            return;
        };
        let _ = self.call_as(proc, Vec::new(), 0, src, usr);
        if self.exec.suspended.get() {
            // Stat slept: its chain carries the client, and the cycle ends when
            // that chain returns.
            self.tag_stat_chain(client);
        } else {
            self.finish_stat_cycle(client);
        }
    }

    /// The DM `Stat` proc of `client.statobj`, which the built-in `client/Stat` calls.
    fn statobj_stat_proc(&self, client: Val) -> Option<(usize, Val)> {
        let statobj = self.field_by_name(client, "statobj").filter(|v| v.tag == 0x29)?;
        let class = self.heap().class_of(statobj.data)? as usize;
        self.class_method(class, "Stat").map(|proc| (proc, statobj))
    }

    /// The built-in `client/Stat()`: `statobj.Stat()`.
    pub(crate) fn client_builtin_stat(&self, client: Val, f: &Frame, depth: usize) -> Result<Val, String> {
        match self.statobj_stat_proc(client) {
            Some((proc, src)) => self.call_as(proc, Vec::new(), depth + 1, src, f.usr),
            None => Ok(Val::null()),
        }
    }

    /// Mark the newest suspended chain (a Stat that just slept, or slept again)
    /// as `client`'s stat cycle.
    pub(crate) fn tag_stat_chain(&self, client: u32) {
        if let Some(outer) = self.pending.borrow_mut().last_frames_mut().and_then(|frames| frames.last_mut()) {
            outer.stat_cycle = Some(client);
        }
    }

    /// `client`'s sleeping Stat returned: end its cycle.
    pub(crate) fn stat_chain_done(&self, client: u32) {
        if self.stat.borrow().links.get(&client).is_some_and(|l| l.in_stat) {
            self.finish_stat_cycle(client);
        }
    }

    /// The connections that can take stat frames now (set each tick).
    pub(crate) fn set_stat_ready(&self, ready: Vec<u32>) {
        self.stat.borrow_mut().ready = ready;
    }

    /// The net layer could not deliver a frame: send its contents again.
    pub(crate) fn stat_frame_undelivered(&self, client: u32) {
        if let Some(link) = self.stat.borrow_mut().links.get_mut(&client) {
            link.resync();
        }
    }

    fn finish_stat_cycle(&self, client: u32) {
        match self.with_stat_link(client, StatLink::end_cycle) {
            CycleEnd::Rerun => {
                self.sync_statpanel_field(client);
                self.start_stat_cycle(client);
            }
            CycleEnd::Send => {
                self.sync_statpanel_field(client);
                let statobj = self.with_stat_link(client, |l| l.statobj);
                let loc = self.stat_loc_of(statobj);
                let frame = self.with_stat_link(client, |l| l.take_frame(|v| self.stat_value(v, 0), loc));
                if let Some(frame) = frame {
                    if frame.clears_uncounted {
                        eprintln!("Garbage in the server stat list ({})", frame.clears.len());
                    }
                    self.outbound.borrow_mut().push(Outbound::StatPanel { client, frame });
                }
                self.outbound.borrow_mut().push(Outbound::ClientContents { client });
            }
        }
    }

    /// Keep the stored `client.statpanel` equal to the viewed panel.
    fn sync_statpanel_field(&self, client: u32) {
        let viewed = self.with_stat_link(client, |l| l.viewed().map(str::to_owned));
        let client = Val::object(client);
        let current = self.field_by_name(client, "statpanel").unwrap_or(Val::null());
        let current_text = (current.tag == 0x06).then(|| self.string_of(current.data));
        if current_text == viewed {
            return;
        }
        let value = match viewed {
            Some(text) => Val { tag: 0x06, data: self.alloc_string(text) },
            None => Val::null(),
        };
        self.set_field_by_name(client, "statpanel", value);
    }

    /// A DM write to `client.statobj` or `client.statpanel`. Returns true when
    /// `field` was one of them; the caller still stores the value.
    pub(crate) fn stat_client_var_written(&self, client: u32, field: &str, value: Val) -> bool {
        match field {
            "statobj" => {
                self.with_stat_link(client, |l| l.set_statobj(value, true));
                true
            }
            "statpanel" => {
                let panel = self.stat_name(value);
                self.with_stat_link(client, |l| l.set_viewed(panel));
                true
            }
            _ => false,
        }
    }

    /// `client.statobj` set by the login path. The burst's stat frame already
    /// names the mob, so the statobj section is not repeated.
    pub(crate) fn stat_statobj_reset(&self, client: Val, statobj: Val) {
        if client.tag == 0x29 && self.stat.borrow().links.contains_key(&client.data) {
            let loc = self.stat_loc_of(statobj);
            self.with_stat_link(client.data, |l| {
                l.set_statobj(statobj, false);
                l.set_sent_loc(loc);
            });
        }
    }

    /// `client.statobj` changed by a mob transfer after the login burst. Keep
    /// the previously sent `loc` and mark `statobj` dirty so the next `0x006a`
    /// frame carries section 1 (`statobj`) alongside section 8 (`loc`) if it
    /// moved (flags 0x09).
    pub(crate) fn stat_statobj_announce(&self, client: Val, statobj: Val) {
        if client.tag != 0x29 {
            return;
        }
        let active = {
            let stat = self.stat.borrow();
            stat.ready.contains(&client.data) || stat.links.contains_key(&client.data)
        };
        if active {
            self.with_stat_link(client.data, |l| l.set_statobj(statobj, true));
        }
    }

    /// The client picked a tab: run a cycle at once for the new panel. DD's
    /// `0x006b` handler starts Stat itself rather than waiting for the tick
    /// (FUN_101d4f60); a cycle still running is not restarted.
    pub(crate) fn stat_tab_selected(&self, client: u32, index: u16, token: u8, name: Option<&str>) {
        self.with_stat_link(client, |l| l.select_tab(index, token, name));
        self.sync_statpanel_field(client);
        self.start_stat_cycle(client);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(id: u32) -> Val {
        Val { tag: 0x06, data: id }
    }

    fn eq(a: Val, b: Val) -> bool {
        a == b
    }

    fn num(v: Val) -> StatValue {
        StatValue::Num(v.data as f32)
    }

    fn cycle(link: &mut StatLink, body: impl FnOnce(&mut StatLink)) -> Option<StatFrame> {
        assert!(link.begin_cycle());
        body(link);
        assert_eq!(link.end_cycle(), CycleEnd::Send);
        link.take_frame(num, Val::null())
    }

    #[test]
    fn first_panel_becomes_the_view_and_rows_follow() {
        let mut link = StatLink::new(0, Val::null());
        // First cycle: the panel list appears and the view moves to it; the
        // lines of the (then unviewed) panel were dropped, so DD reruns.
        assert!(link.begin_cycle());
        link.set_default_panel(Some("Status".into()));
        assert_eq!(link.end_cycle(), CycleEnd::Send);
        let frame = link.take_frame(num, Val::null()).expect("frame");
        assert_eq!(frame.flags, 2 | 4);
        assert_eq!(frame.token, 1);
        assert_eq!(frame.tabs, Some(vec!["Status".to_string()]));
        assert_eq!(frame.selected, Some(0));
        let frame = cycle(&mut link, |l| {
            assert!(l.set_default_panel(Some("Status".into())));
            l.set_line(Some("Health".into()), Val::num(100.0), eq);
        })
        .expect("frame");
        assert_eq!(frame.flags, 0);
        assert_eq!(frame.rows.len(), 1);
        assert_eq!(frame.rows[0].0, "Health");
        assert_eq!(frame.rows[0].2, 0);
        // Same value again: nothing to send.
        assert!(cycle(&mut link, |l| {
            l.set_default_panel(Some("Status".into()));
            l.set_line(Some("Health".into()), Val::num(100.0), eq);
        })
        .is_none());
    }

    #[test]
    fn untouched_lines_are_cleared_last_first() {
        let mut link = StatLink::new(0, Val::null());
        cycle(&mut link, |l| {
            for n in 0..3 {
                l.set_line(None, Val::num(n as f32), eq);
            }
        });
        let frame = cycle(&mut link, |l| l.set_line(None, Val::num(0.0), eq)).expect("frame");
        assert_eq!(frame.clears, vec![2, 1]);
        assert!(frame.rows.is_empty());
    }

    #[test]
    fn a_named_line_inserted_before_others_shifts_them() {
        let mut link = StatLink::new(0, Val::null());
        cycle(&mut link, |l| {
            l.set_line(Some("b".into()), text(2), eq);
        });
        let frame = cycle(&mut link, |l| {
            l.set_line(Some("a".into()), text(1), eq);
            l.set_line(Some("b".into()), text(2), eq);
        })
        .expect("frame");
        // "a" is inserted at the cursor (0) and "b" keeps its value at 1.
        assert_eq!(frame.rows.len(), 1);
        assert_eq!(frame.rows[0].0, "a");
        assert_eq!(frame.rows[0].2, 0);
        assert!(frame.clears.is_empty());
    }

    #[test]
    fn lost_view_moves_to_first_tab_and_reruns_once() {
        let mut link = StatLink::new(0, Val::null());
        cycle(&mut link, |l| {
            l.set_default_panel(Some("A".into()));
            l.set_default_panel(Some("B".into()));
        });
        link.select_tab(1, 7, Some("B"));
        assert_eq!(link.viewed(), Some("B"));
        assert!(link.begin_cycle());
        link.set_default_panel(Some("A".into()));
        assert_eq!(link.end_cycle(), CycleEnd::Rerun);
        assert_eq!(link.viewed(), Some("A"));
        assert!(link.begin_cycle());
        link.set_default_panel(Some("A".into()));
        assert_eq!(link.end_cycle(), CycleEnd::Send);
        let frame = link.take_frame(num, Val::null()).expect("frame");
        assert_eq!(frame.token, 7);
        assert_eq!(frame.tabs, Some(vec!["A".to_string()]));
        assert_eq!(frame.selected, Some(0));
    }

    #[test]
    fn verbs_tab_selects_past_the_stat_tabs() {
        let mut link = StatLink::new(0, Val::null());
        cycle(&mut link, |l| {
            l.set_default_panel(Some("A".into()));
        });
        link.select_tab(0, 3, Some(VERBS_PANEL));
        assert_eq!(link.viewed(), Some(VERBS_PANEL));
        let frame = cycle(&mut link, |l| {
            assert!(!l.set_default_panel(Some("A".into())));
            assert!(!l.enter_panel(&Some("A".into())));
        })
        .expect("frame");
        assert_eq!(frame.selected, Some(1));
        assert_eq!(frame.token, 3);
    }

    #[test]
    fn cycle_does_not_restart_while_running() {
        let mut link = StatLink::new(0, Val::null());
        assert!(link.begin_cycle());
        assert!(!link.begin_cycle());
        link.end_cycle();
        assert!(link.begin_cycle());
    }

    #[test]
    fn a_loc_change_goes_out_once_as_section_8() {
        let mut link = StatLink::new(0, Val::object(1));
        link.set_sent_loc(Val::object(5));
        assert!(link.begin_cycle());
        link.end_cycle();
        assert!(link.take_frame(num, Val::object(5)).is_none());
        assert!(link.begin_cycle());
        link.end_cycle();
        let frame = link.take_frame(num, Val::object(6)).expect("frame");
        assert_eq!(frame.flags, 8);
        assert_eq!(frame.token, 1);
        assert_eq!(frame.loc, Some(StatValue::Num(6.0)));
        assert!(link.begin_cycle());
        link.end_cycle();
        assert!(link.take_frame(num, Val::object(6)).is_none());
    }

    #[test]
    fn an_undelivered_frame_is_sent_again() {
        let mut link = StatLink::new(0, Val::null());
        let body = |l: &mut StatLink| {
            l.set_default_panel(Some("A".into()));
            l.set_line(Some("x".into()), Val::num(1.0), eq);
        };
        assert_eq!(cycle(&mut link, body).expect("first frame").rows.len(), 1);
        assert!(cycle(&mut link, body).is_none());
        link.resync();
        assert!(link.requested);
        let frame = cycle(&mut link, body).expect("frame");
        assert_eq!(frame.flags, 2 | 4);
        assert_eq!(frame.tabs, Some(vec!["A".to_string()]));
        assert_eq!(frame.rows.len(), 1);
    }

    #[test]
    fn statobj_change_announces_and_suppresses_null_view_resend() {
        let mut link = StatLink::new(0, Val::object(1));
        link.set_statobj(Val::object(2), true);
        let frame = cycle(&mut link, |_| {}).expect("frame");
        assert_eq!(frame.flags, 1);
        assert_eq!(frame.statobj, Some(StatValue::Num(2.0)));
        assert_eq!(frame.selected, None);
    }

    #[test]
    fn mob_swap_announces_statobj_and_loc_before_first_cycle() {
        crate::runtime::with_world_arg_test_vm(|vm, _, _| {
            let client_cls = vm.class_paths.iter().position(|p| p == "/client").unwrap() as u32;
            let mob_cls = vm.class_paths.iter().position(|p| p == "/mob").unwrap_or(0) as u32;
            let client = Val::object(vm.heap().alloc(client_cls, &[]));
            let old_mob = Val::object(vm.heap().alloc(mob_cls, &[]));
            let new_mob = Val::object(vm.heap().alloc(mob_cls, &[]));
            let old_loc = Val::object(vm.heap().alloc(0, &[]));
            let new_loc = Val::object(vm.heap().alloc(0, &[]));
            vm.set_field_by_name(old_mob, "loc", old_loc);
            vm.set_field_by_name(new_mob, "loc", new_loc);
            vm.set_field_by_name(client, "statobj", old_mob);
            vm.set_stat_ready(vec![client.data]);

            // Swap occurs after world burst (`ready`) before any prior stat cycle.
            vm.stat_statobj_announce(client, new_mob);
            vm.set_field_by_name(client, "statobj", new_mob);
            let frame = vm.with_stat_link(client.data, |l| {
                assert!(l.begin_cycle());
                assert_eq!(l.end_cycle(), CycleEnd::Send);
                l.take_frame(num, new_loc)
            }).expect("statobj + loc frame");
            assert_eq!(frame.flags, 0x09);
            assert_eq!(frame.statobj, Some(StatValue::Num(new_mob.data as f32)));
            assert_eq!(frame.loc, Some(StatValue::Num(new_loc.data as f32)));
            assert_eq!(frame.selected, None);
        });
    }
}
