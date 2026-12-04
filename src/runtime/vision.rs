//! view()/range()/viewers()/hearers(): view sizes, line of sight, darkness and
//! invisibility.
//!
//! Every rule here is measured against dd.exe 516.1667 with map probes: `viewrules`,
//! `viewrules2`, `visibility` (line of sight, darkness, invisibility, sight flags,
//! viewers/hearers), `lighting` (when area and atom luminosity apply) and
//! `lightwalls` (light around walls):
//!
//! - Size: a number is a square radius (negative: empty list); text is a view size
//!   `"WxH"` read like `sscanf("%dx%d")`, covering `W/2` tiles left and `(W-1)/2`
//!   right (`H` likewise down and up); a size of 0 or less is an empty list and text
//!   that doesn't parse is the runtime error `invalid view size`. No size is
//!   `world.view` (or a client centre's `view`).
//! - Line of sight ([`Los`]), over the tiles of the view rectangle: a clear tile is
//!   seen when two paths of clear tiles lead to it from the viewer, one that moves a
//!   ring outward (Chebyshev) with every king move, and one of orthogonal steps that
//!   each move one step farther (Manhattan) through seen tiles. An opaque tile is
//!   seen when either path reaches it, and passes nothing on. Then an unseen opaque
//!   tile is seen when the tiles on both sides of it along a row or a column are
//!   seen, and after that when it sits in an inside corner: a seen clear tile
//!   diagonally past it, with seen opaque tiles on both sides between them.
//! - Darkness: a tile is lit when its area has luminosity, or light reaches it. Light
//!   from an atom on the map (a turf, or a movable directly on a turf) with luminosity
//!   L spreads by king moves, one weaker per step, through clear tiles only, and
//!   lights the tiles it reaches in fewer than L steps; an opaque tile takes light but
//!   passes none on. An opaque tile lit only that way shows when the tile in front of
//!   it (an orthogonal neighbour one step closer to the viewer) is the viewer's own,
//!   or is clear, seen and lit. A mob centre also sees unlit tiles fewer than
//!   `see_in_dark` tiles away; other centres see only lit tiles. An unseen tile hides
//!   its contents and does not add its area. A compiled `luminosity` applies like a
//!   runtime one. An infrared viewer (`see_infrared`) also sees, on an unlit tile in
//!   line of sight, the movables whose `infra_luminosity` exceeds their distance.
//! - Invisibility: an atom shows when its `invisibility` is at most the viewer's
//!   `see_invisible` (a mob's var; 100 for any other centre, and for range()).
//! - `sight`: BLIND sees nothing, SEE_THRU ignores opacity, and SEE_MOBS, SEE_OBJS
//!   and SEE_TURFS together see every tile of the size, through walls and darkness.
//!   Alone, those three (and SEE_SELF, SEE_INFRA, SEE_PIXELS, SEE_BLACKNESS) make no
//!   difference to view(). Not probed: BLIND together with all three (BLIND wins here).
//! - viewers()/hearers(): the mobs standing on turfs within the size around a centre
//!   that is a turf or stands on one (anything else has none), ordered by x then y.
//!   A viewer must see the centre from its own position with its own sight; a hearer
//!   only needs line of sight. A viewer whose SEE_MOBS, SEE_OBJS or SEE_TURFS matches
//!   the centre's kind sees it past walls and darkness (darkness unprobed).
//!
//! What a client is sent is decided in `net`, not here: rustyond sends the whole view
//! rectangle. Whether dd.exe culls dark, hidden or invisible atoms from the map
//! messages has not been checked against a wire capture (docs/NETWORK-TODO.md).

use super::state::*;
use std::collections::HashSet;

const BLIND: i32 = 1;
const SEE_MOBS: i32 = 4;
const SEE_OBJS: i32 = 8;
const SEE_TURFS: i32 = 16;
const SEE_THRU: i32 = 512;
/// SEE_MOBS | SEE_OBJS | SEE_TURFS together: every tile, through walls and darkness.
const SEE_ALL: i32 = SEE_MOBS | SEE_OBJS | SEE_TURFS;
/// The `see_invisible` of a centre that is not a mob, and of range().
const PLAIN_SEE_INVISIBLE: f32 = 100.0;

/// Tiles covered around a centre: `left` to the west, `right` to the east, and so on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Extent {
    left: i32,
    right: i32,
    down: i32,
    up: i32,
}

impl Extent {
    fn square(r: i32) -> Self {
        Extent { left: r, right: r, down: r, up: r }
    }

    fn size(w: i32, h: i32) -> Self {
        Extent { left: w / 2, right: (w - 1) / 2, down: h / 2, up: (h - 1) / 2 }
    }

    fn radius(&self) -> i32 {
        self.left.max(self.right).max(self.down).max(self.up)
    }

    fn contains(&self, dx: i32, dy: i32) -> bool {
        (-self.left..=self.right).contains(&dx) && (-self.down..=self.up).contains(&dy)
    }
}

/// `sscanf(text, "%dx%d")`: optional leading whitespace and sign before each number,
/// a lowercase `x` between, anything after ignored.
pub(crate) fn parse_view_size(text: &str) -> Option<(i32, i32)> {
    fn int(s: &str) -> Option<(i64, &str)> {
        let s = s.trim_start_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
        let (sign, rest) = match s.as_bytes().first() {
            Some(b'-') => (-1, &s[1..]),
            Some(b'+') => (1, &s[1..]),
            _ => (1, s),
        };
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        let value = rest[..digits].bytes().fold(0i64, |acc, d| (acc * 10 + i64::from(d - b'0')).min(1 << 40));
        Some((sign * value, &rest[digits..]))
    }
    let (w, rest) = int(text)?;
    let rest = rest.strip_prefix('x')?;
    let (h, _) = int(rest)?;
    let clamp = |v: i64| v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    Some((clamp(w), clamp(h)))
}

/// Line of sight from a viewer at (0, 0) to every tile within `r`, given which tiles
/// are opaque. See the module notes for the rule.
pub(crate) struct Los {
    r: i32,
    side: i32,
    seen: Vec<bool>,
}

impl Los {
    /// `inside` limits the tiles taking part (the view rectangle); tiles outside it
    /// are neither seen nor pass light on.
    pub(crate) fn compute(r: i32, inside: impl Fn(i32, i32) -> bool, opaque: impl Fn(i32, i32) -> bool) -> Los {
        let r = r.max(0);
        let side = 2 * r + 1;
        let cells = (side * side) as usize;
        let mut los = Los { r, side, seen: vec![false; cells] };
        let index = |x: i32, y: i32| ((y + r) * side + (x + r)) as usize;
        let within = |x: i32, y: i32| x.abs() <= r && y.abs() <= r && inside(x, y);
        let blocked: Vec<bool> = (0..cells as i32).map(|i| opaque(i % side - r, i / side - r)).collect();
        let solid = |x: i32, y: i32| blocked[index(x, y)];
        // Tiles sorted outward, once by ring and once by steps.
        let mut tiles: Vec<(i32, i32)> = Vec::with_capacity(cells);
        for y in -r..=r {
            for x in -r..=r {
                if (x, y) != (0, 0) && within(x, y) {
                    tiles.push((x, y));
                }
            }
        }
        const ROOK: [(i32, i32); 4] = [(-1, 0), (1, 0), (0, -1), (0, 1)];
        // 1. Outward reach: a tile is reached when a reached clear tile one ring closer
        //    (Chebyshev) touches it; the viewer's own tile passes light even if opaque.
        let mut reached = vec![false; cells];
        let mut passes = vec![false; cells];
        reached[index(0, 0)] = true;
        passes[index(0, 0)] = true;
        tiles.sort_by_key(|&(x, y)| x.abs().max(y.abs()));
        for &(x, y) in &tiles {
            let ring = x.abs().max(y.abs());
            let fed = KING.iter().any(|&(a, b)| {
                let (px, py) = (x + a, y + b);
                (px.abs().max(py.abs()) == ring - 1) && (px, py) != (x, y) && within_or_centre(px, py, &within) && passes[index(px, py)]
            });
            if fed {
                reached[index(x, y)] = true;
                passes[index(x, y)] = !solid(x, y);
            }
        }
        // 2. Visibility: a tile is seen when a seen clear tile one step closer
        //    (Manhattan, orthogonal neighbour) touches it and it was reached in 1;
        //    an opaque tile only needs the neighbour, and stops there.
        let mut open = vec![false; cells];
        open[index(0, 0)] = true;
        los.seen[index(0, 0)] = true;
        tiles.sort_by_key(|&(x, y)| x.abs() + y.abs());
        for &(x, y) in &tiles {
            let steps = x.abs() + y.abs();
            let fed = ROOK.iter().any(|&(a, b)| {
                let (px, py) = (x + a, y + b);
                px.abs() + py.abs() == steps - 1 && within_or_centre(px, py, &within) && open[index(px, py)]
            });
            if !fed {
                continue;
            }
            let i = index(x, y);
            if solid(x, y) {
                los.seen[i] = true;
            } else if reached[i] {
                los.seen[i] = true;
                open[i] = true;
            }
        }
        // 3. Walls between seen tiles: first an unseen opaque tile with seen tiles on
        //    both sides along a row or a column, then one in an inside corner (a seen
        //    clear tile diagonally past it with seen opaque tiles on both sides).
        let seen_at = |seen: &[bool], x: i32, y: i32| within_or_centre(x, y, &within) && seen[index(x, y)];
        let unseen_wall = |seen: &[bool], x: i32, y: i32| solid(x, y) && !seen[index(x, y)];
        let marks: Vec<(i32, i32)> = tiles
            .iter()
            .copied()
            .filter(|&(x, y)| {
                unseen_wall(&los.seen, x, y)
                    && ((seen_at(&los.seen, x - 1, y) && seen_at(&los.seen, x + 1, y))
                        || (seen_at(&los.seen, x, y - 1) && seen_at(&los.seen, x, y + 1)))
            })
            .collect();
        for (x, y) in marks {
            los.seen[index(x, y)] = true;
        }
        let marks: Vec<(i32, i32)> = tiles
            .iter()
            .copied()
            .filter(|&(x, y)| {
                unseen_wall(&los.seen, x, y)
                    && [(-1, -1), (1, -1), (-1, 1), (1, 1)].iter().any(|&(a, b)| {
                        seen_at(&los.seen, x + a, y + b)
                            && !solid(x + a, y + b)
                            && seen_at(&los.seen, x + a, y)
                            && solid(x + a, y)
                            && seen_at(&los.seen, x, y + b)
                            && solid(x, y + b)
                    })
            })
            .collect();
        for (x, y) in marks {
            los.seen[index(x, y)] = true;
        }
        los
    }

    fn index(&self, x: i32, y: i32) -> usize {
        ((y + self.r) * self.side + (x + self.r)) as usize
    }

    pub(crate) fn visible(&self, x: i32, y: i32) -> bool {
        x.abs() <= self.r && y.abs() <= self.r && self.seen[self.index(x, y)]
    }
}

fn within_or_centre(x: i32, y: i32, within: &impl Fn(i32, i32) -> bool) -> bool {
    (x, y) == (0, 0) || within(x, y)
}

const KING: [(i32, i32); 8] = [(-1, -1), (-1, 0), (-1, 1), (0, -1), (0, 1), (1, -1), (1, 0), (1, 1)];
pub(crate) const UNLIT: u8 = 0;
/// Lit by light spreading from a luminous atom.
pub(crate) const SPREAD: u8 = 1;
/// Lit by its area.
pub(crate) const AREA_LIT: u8 = 2;

/// Light at every tile within `reach` of (0, 0) from `sources` (x, y, luminosity):
/// a king move per step, one luminosity weaker each step, spreading only out of clear
/// tiles and the sources themselves. A tile is lit when its value is above 0.
pub(crate) fn spread_light(reach: i32, sources: &[(i32, i32, f32)], opaque: impl Fn(i32, i32) -> bool) -> Vec<f32> {
    let span = 2 * reach + 1;
    let at = |x: i32, y: i32| ((y + reach) * span + (x + reach)) as usize;
    let mut light = vec![0.0f32; (span * span) as usize];
    let mut queue = std::collections::VecDeque::new();
    for &(x, y, lum) in sources {
        if x.abs() <= reach && y.abs() <= reach && lum > light[at(x, y)] {
            light[at(x, y)] = lum;
            queue.push_back((x, y, true));
        }
    }
    while let Some((x, y, source)) = queue.pop_front() {
        let value = light[at(x, y)] - 1.0;
        if value <= 0.0 || (!source && opaque(x, y)) {
            continue;
        }
        for (a, b) in KING {
            let (nx, ny) = (x + a, y + b);
            if nx.abs() > reach || ny.abs() > reach {
                continue;
            }
            if value > light[at(nx, ny)] {
                light[at(nx, ny)] = value;
                queue.push_back((nx, ny, false));
            }
        }
    }
    light
}

/// Light classes for a turf-centred view. The supplied readers use offsets from
/// the centre, so a frozen caller can substitute the emitter's temporary
/// luminosity without changing a world field.
pub(crate) fn view_light(
    r: i32,
    area_lit: impl Fn(i32, i32) -> bool,
    luminosity: impl Fn(i32, i32) -> f32,
    opaque: impl Fn(i32, i32) -> bool,
) -> Vec<u8> {
    let side = 2 * r + 1;
    let mut lit = vec![UNLIT; (side * side) as usize];
    let mut all_lit = true;
    for dy in -r..=r {
        for dx in -r..=r {
            let i = ((dy + r) * side + (dx + r)) as usize;
            if area_lit(dx, dy) {
                lit[i] = AREA_LIT;
            }
            all_lit &= lit[i] == AREA_LIT;
        }
    }
    if all_lit {
        return lit;
    }
    let mut sources: Vec<(i32, i32, f32)> = Vec::new();
    let mut scanned = -1;
    let mut reach = r;
    while scanned < reach {
        for y in -reach..=reach {
            for x in -reach..=reach {
                if x.abs().max(y.abs()) <= scanned {
                    continue;
                }
                let lum = luminosity(x, y);
                if lum > 0.0 {
                    sources.push((x, y, lum));
                }
            }
        }
        scanned = reach;
        let brightest = sources.iter().map(|s| s.2).fold(0.0f32, f32::max);
        reach = reach.max(r + (brightest.ceil() as i32 - 1).max(0));
    }
    if sources.is_empty() {
        return lit;
    }
    // Light spreads a king move per step, one luminosity weaker each step, and
    // only out of clear tiles (and its source); an opaque tile takes light but
    // passes none on (probe `lightwalls`). Every path that ends within `r` in
    // fewer steps than the brightest luminosity stays inside `reach`.
    let span = 2 * reach + 1;
    let at = |x: i32, y: i32| ((y + reach) * span + x + reach) as usize;
    let blocked: Vec<_> = (0..span * span)
        .map(|i| opaque(i % span - reach, i / span - reach))
        .collect();
    let light = spread_light(reach, &sources, |x, y| blocked[at(x, y)]);
    for dy in -r..=r {
        for dx in -r..=r {
            let i = ((dy + r) * side + (dx + r)) as usize;
            if lit[i] == UNLIT && light[at(dx, dy)] > 0.0 {
                lit[i] = SPREAD;
            }
        }
    }
    lit
}

/// A mob's vision vars as DM reads them (`Vm::mob_vision_vars`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct MobVisionVars {
    pub sight: f32,
    pub see_in_dark: f32,
    pub see_invisible: f32,
    pub see_infrared: f32,
}

/// What a centre can see with.
#[derive(Clone, Copy)]
struct Sight {
    see_in_dark: f32,
    see_invisible: f32,
    thru: bool,
    blind: bool,
    flags: i32,
    infrared: bool,
}

impl Sight {
    fn plain(see_in_dark: f32, thru: bool) -> Self {
        Sight { see_in_dark, see_invisible: PLAIN_SEE_INVISIBLE, thru, blind: false, flags: 0, infrared: false }
    }

    fn sees_all(&self) -> bool {
        self.flags & SEE_ALL == SEE_ALL
    }

    /// viewers(): the flag that lets this mob see a centre of type `tag` past walls
    /// and darkness.
    fn sees_kind(&self, tag: u8) -> bool {
        let flag = match tag {
            0x08 => SEE_MOBS,
            0x09 => SEE_OBJS,
            0x0A => SEE_TURFS,
            _ => 0,
        };
        self.sees_all() || self.flags & flag != 0
    }
}

/// Opacity of the map tiles in a rectangle, read once per call.
struct Opacity {
    x0: i32,
    y0: i32,
    w: i32,
    h: i32,
    cells: Vec<bool>,
}

impl Opacity {
    fn opaque(&self, x: i32, y: i32) -> bool {
        let (i, j) = (x - self.x0, y - self.y0);
        if i < 0 || j < 0 || i >= self.w || j >= self.h {
            return true;
        }
        self.cells[(j * self.w + i) as usize]
    }
}

impl Vm<'_> {
    /// A numeric var through its field ids (resolved once per call with
    /// `string_ids`, not once per atom); anything else reads 0.
    fn num_in(&self, id: u32, ids: &[u32]) -> f32 {
        let heap = self.heap();
        ids.iter()
            .find_map(|&field| heap.get(id, field))
            .filter(|v| v.tag == 0x2A)
            .map_or(0.0, |v| v.as_f32())
    }

    fn opacity_around(&self, f: &Frame, (cx, cy, z): (i32, i32, i32), r: i32) -> Opacity {
        let (x0, y0, w, h) = (cx - r, cy - r, 2 * r + 1, 2 * r + 1);
        let mut cells = Vec::with_capacity((w * h) as usize);
        for y in y0..y0 + h {
            for x in x0..x0 + w {
                cells.push(self.turf_at(x, y, z).is_none_or(|turf| self.tile_opaque(f, turf)));
            }
        }
        Opacity { x0, y0, w, h, cells }
    }

    fn tile_opaque(&self, f: &Frame, turf: u32) -> bool {
        self.atom_flag(f, turf, self.opacity_id)
            || f.world.contents.borrow().get(turf).iter().any(|&id| self.atom_flag(f, id, self.opacity_id))
    }

    /// How each tile within `r` of the centre is lit (`UNLIT`, `SPREAD`, `AREA_LIT`).
    /// A light source farther away than the largest luminosity found near the view is
    /// not seen (none is that bright in practice); everything else follows the module
    /// notes.
    fn lit_around(&self, f: &Frame, (cx, cy, z): (i32, i32, i32), r: i32) -> Vec<u8> {
        let field = self.string_ids("luminosity");
        // Adjacent turfs usually share an area. No DM executes during this query.
        let previous_area = std::cell::Cell::new(None);
        view_light(
            r,
            |x, y| {
                self.turf_at(cx + x, cy + y, z)
                    .and_then(|turf| object_loc(f, turf))
                    .is_some_and(|area| {
                        if let Some((last, lit)) = previous_area.get() && last == area { return lit; }
                        let lit = self.num_in(area, &field) > 0.0;
                        previous_area.set(Some((area, lit)));
                        lit
                    })
            },
            |x, y| {
                let Some(turf) = self.turf_at(cx + x, cy + y, z) else { return 0.0 };
                f.world.contents.borrow().get(turf).iter().fold(self.num_in(turf, &field),
                    |lum, &id| lum.max(self.num_in(id, &field)))
            },
            |x, y| self.turf_at(cx + x, cy + y, z).is_none_or(|t| self.tile_opaque(f, t)),
        )
    }

    fn sight_of(&self, f: &Frame, id: u32) -> Sight {
        if object_tag(f, id) != 0x08 {
            return Sight::plain(0.0, false);
        }
        // A value set at run time is a field. A compiled one is in the DMB mob type
        // table (inherited); without either the engine defaults are see_in_dark 2,
        // see_invisible 0, sight 0 (dd.exe, probe `viewrules` T30).
        let vars = self.mob_vision_vars(id);
        let sight = vars.sight as i32;
        Sight {
            see_in_dark: vars.see_in_dark,
            see_invisible: vars.see_invisible,
            thru: sight & SEE_THRU != 0,
            blind: sight & BLIND != 0,
            flags: sight,
            infrared: vars.see_infrared != 0.0,
        }
    }

    /// A mob's `sight`, `see_in_dark`, `see_invisible` and `see_infrared` as DM
    /// reads them. A value set at run time is a field. A compiled one is in the
    /// DMB mob type table (inherited); without either the engine defaults are
    /// see_in_dark 2, see_invisible 0, sight 0 (dd.exe, probe `viewrules` T30).
    /// view() and the client's `0x0007` vision block both read these.
    pub(crate) fn mob_vision_vars(&self, id: u32) -> MobVisionVars {
        let table = self.mob_vision_of(id);
        let var = |name: &str, compiled: Option<u32>, default: f32| {
            self.field_by_name(Val::object(id), name)
                .filter(|v| v.tag == 0x2A)
                .map(|v| v.as_f32())
                .or(compiled.map(|c| c as f32))
                .unwrap_or(default)
        };
        MobVisionVars {
            sight: var("sight", table.map(|t| t.sight()), 0.0),
            see_in_dark: var("see_in_dark", table.map(|t| u32::from(t.see_in_dark)), 2.0),
            see_invisible: var("see_invisible", table.map(|t| u32::from(t.see_invisible)), 0.0),
            see_infrared: var("see_infrared", table.map(|t| t.see_infrared()), 0.0),
        }
    }

    fn mob_vision_of(&self, id: u32) -> Option<crate::format::MobVision> {
        let mut class = self.heap().class_of(id)?;
        for _ in 0..64 {
            if let Some(vision) = self.mob_vision.get(class as usize).copied().flatten() {
                return Some(vision);
            }
            class = self.world.class_parents.get(class as usize).copied().filter(|&p| p != 0xFFFF && p != class)?;
        }
        None
    }

    fn shows(&self, id: u32, see_invisible: f32, invisibility: &[u32]) -> bool {
        self.num_in(id, invisibility) <= see_invisible
    }

    /// The tiles a view size covers, or None for an empty list.
    fn view_extent(&self, distance: Val, default: Option<Val>) -> Result<Option<Extent>, String> {
        let distance = if distance.tag == 0 { default.unwrap_or(Val::null()) } else { distance };
        match distance.tag {
            0x00 => Ok(Some(Extent::size(self.view_size.0, self.view_size.1))),
            0x06 => {
                let (w, h) = parse_view_size(&self.string_of(distance.data)).ok_or("invalid view size")?;
                Ok((w > 0 && h > 0).then(|| Extent::size(w, h)))
            }
            _ => {
                let n = distance.as_f32();
                Ok((n >= 0.0).then(|| Extent::square(n.min(1e6) as i32)))
            }
        }
    }

    /// A new DM spatial query releases the previous search rectangle.
    pub(super) fn clear_range_members(&self) {
        let mut members = self.world.range_members.borrow_mut();
        if members.is_empty() { return; }
        let mut counts = self.world.ref_counts.borrow_mut();
        for id in members.drain(..) { counts.remove(Val::object(id)); }
    }

    pub(super) fn dm_range_items(&self, f: &Frame, a: Val, b: Val, outer: bool, visible: bool) -> Result<Vec<Val>, String> {
        self.clear_range_members();
        let mut members = self.world.range_members.borrow_mut();
        let items = self.query_range(f, a, b, outer, visible, Some(&mut members))?;
        let mut counts = self.world.ref_counts.borrow_mut();
        for &id in members.iter() { counts.add(Val::object(id)); }
        Ok(items)
    }

    /// Native visibility checks read the same geometry without becoming a DM query.
    pub(crate) fn range_items(&self, f: &Frame, a: Val, b: Val, outer: bool, visible: bool) -> Result<Vec<Val>, String> {
        self.query_range(f, a, b, outer, visible, None)
    }

    fn query_range(&self, f: &Frame, a: Val, b: Val, outer: bool, visible: bool, mut members: Option<&mut Vec<u32>>) -> Result<Vec<Val>, String> {
        let is_atom = |v: Val| v.tag == 0x29;
        let (distance, center) = if is_atom(a) { (b, a) } else { (a, b) };
        let mut center = if center.tag == 0 { f.usr } else { center };
        if center.tag != 0x29 {
            return Ok(Vec::new());
        }
        // view(client): the client's eye (or mob), and its view size by default.
        let mut default = None;
        let class = f.heap().class_of(center.data);
        if class.is_some_and(|class| self.class_is_client(class)) {
            default = self.field_by_name(center, "view");
            let eye = self.field_by_name(center, "eye").filter(|v| v.tag == 0x29);
            match eye.or_else(|| self.field_by_name(center, "mob").filter(|v| v.tag == 0x29)) {
                Some(target) => center = target,
                None => return Ok(Vec::new()),
            }
        }
        // A size that covers nothing still lists the centre's own contents (dd.exe:
        // range(-1, obj) is the obj's contents, probe `spatial`).
        let extent = self.view_extent(distance, default)?;
        let id = center.data;
        let tag = object_tag(f, id);
        let skip = outer.then_some(id);
        let sight = if visible {
            self.sight_of(f, id)
        } else {
            Sight::plain(f32::INFINITY, true)
        };
        let mut out = Vec::new();
        if sight.blind {
            return Ok(out);
        }
        let invisibility = self.string_ids("invisibility");
        let shown = |item: u32| Some(item) != skip && self.shows(item, sight.see_invisible, &invisibility);
        if tag == 0x0B {
            out.push(center);
            out.extend(f.world.contents.borrow().area_items(f, id).map(Val::object));
            return Ok(out);
        }
        if !matches!(tag, 0x08..=0x0A) {
            return Ok(out);
        }
        if !outer && tag != 0x0A {
            out.extend(f.world.contents.borrow().get(id).iter().copied().filter(|&item| shown(item)).map(Val::object));
        }
        let Some(extent) = extent else {
            return Ok(out);
        };
        let Some((cx, cy, z)) = atom_coords(f, id) else {
            // Inside a container: the container and what else is in it.
            if let Some(parent) = object_loc(f, id) {
                if self.shows(parent, sight.see_invisible, &invisibility) {
                    out.push(Val::object(parent));
                }
                let items: Vec<u32> = f.world.contents.borrow().get(parent).to_vec();
                out.extend(items.into_iter().filter(|&item| shown(item)).map(Val::object));
            } else if !outer && self.shows(id, sight.see_invisible, &invisibility) {
                out.push(center);
            }
            return Ok(out);
        };
        let (w, h, _) = self.world.grid.borrow().dimensions;
        let radius = extent.radius().min(w.max(h));
        let see_all = sight.sees_all();
        let infra_luminosity = if sight.infrared { self.string_ids("infra_luminosity") } else { Vec::new() };
        let opacity = (visible && !see_all).then(|| self.opacity_around(f, (cx, cy, z), radius));
        // In a clear rectangle every tile has both an outward and an orthogonal path.
        let los = opacity.as_ref().filter(|o| !sight.thru && o.cells.contains(&true)).map(|opacity| {
            Los::compute(radius, |dx, dy| extent.contains(dx, dy), |dx, dy| opacity.opaque(cx + dx, cy + dy))
        });
        let lit = (visible && !see_all && sight.see_in_dark <= radius as f32)
            .then(|| self.lit_around(f, (cx, cy, z), radius));
        let side = 2 * radius + 1;
        let mut areas = HashSet::new();
        let mut last_area = None;
        for r in 0..=radius {
            for x in (cx - r).max(1)..=(cx + r).min(w) {
                let edge_column = (x - cx).abs() == r;
                for y in (cy - r).max(1)..=(cy + r).min(h) {
                    if !edge_column && (y - cy).abs() != r {
                        continue;
                    }
                    let (dx, dy) = (x - cx, y - cy);
                    if !extent.contains(dx, dy) {
                        continue;
                    }
                    let Some(turf) = self.turf_at(x, y, z) else { continue };
                    if let Some(held) = members.as_mut() { held.extend_from_slice(f.world.contents.borrow().get(turf)); }
                    if los.as_ref().is_some_and(|los| !los.visible(dx, dy)) {
                        continue;
                    }
                    if let Some(lit) = &lit {
                        let dist = dx.abs().max(dy.abs());
                        let bright = |dx: i32, dy: i32| {
                            (dx.abs().max(dy.abs()) as f32) < sight.see_in_dark
                                || lit[((dy + radius) * side + (dx + radius)) as usize] != UNLIT
                        };
                        let mut shows = bright(dx, dy);
                        // An opaque tile lit only by spreading light shows when the
                        // tile in front of it (an orthogonal neighbour one step closer
                        // to the viewer) is the viewer's own, or clear, seen and lit:
                        // light on its far side alone leaves the face the viewer sees
                        // dark (probe `lightwalls`).
                        if shows
                            && (dist as f32) >= sight.see_in_dark
                            && lit[((dy + radius) * side + (dx + radius)) as usize] == SPREAD
                            && let Some(opacity) = opacity.as_ref()
                            && opacity.opaque(x, y)
                        {
                            let steps = dx.abs() + dy.abs();
                            shows = [(-1, 0), (1, 0), (0, -1), (0, 1)].iter().any(|&(a, b)| {
                                let (nx, ny) = (dx + a, dy + b);
                                if nx.abs() + ny.abs() != steps - 1 {
                                    return false;
                                }
                                (nx, ny) == (0, 0)
                                    || (extent.contains(nx, ny)
                                        && !opacity.opaque(cx + nx, cy + ny)
                                        && los.as_ref().is_none_or(|los| los.visible(nx, ny))
                                        && bright(nx, ny))
                            });
                        }
                        if !shows {
                            // An unlit tile shows only what glows in infrared to an
                            // infrared viewer (probe `visibility` T25).
                            if sight.infrared {
                                let glowing: Vec<u32> = f.world.contents.borrow().get(turf).iter().copied()
                                    .filter(|&item| self.num_in(item, &infra_luminosity) > dist as f32)
                                    .collect();
                                out.extend(glowing.into_iter().filter(|&item| shown(item)).map(Val::object));
                            }
                            continue;
                        }
                    }
                    if Some(turf) == skip {
                        continue;
                    }
                    if self.shows(turf, sight.see_invisible, &invisibility) {
                        out.push(Val::object(turf));
                    }
                    if let Some(area) = object_loc(f, turf) && Some(area) != last_area {
                        last_area = Some(area);
                        if areas.insert(area) { out.push(Val::object(area)); }
                    }
                    // A turf lists its objs before its mobs (dd.exe, probe `viewrules2`).
                    let contents = f.world.contents.borrow();
                    let items = contents.get(turf);
                    if items.len() <= 1 {
                        out.extend(items.iter().copied().filter(|&item| shown(item)).map(Val::object));
                    } else {
                        let mut mobs = smallvec::SmallVec::<[Val; 4]>::new();
                        for &item in items {
                            if !shown(item) { continue; }
                            if object_tag(f, item) == 0x08 { mobs.push(Val::object(item)); }
                            else { out.push(Val::object(item)); }
                        }
                        out.extend(mobs);
                    }
                }
            }
        }
        Ok(out)
    }

    /// viewers/oviewers/hearers/ohearers(Depth, Center).
    pub(crate) fn viewers_of(&self, f: &Frame, a: Val, b: Val, outer: bool, hearers: bool) -> Result<Vec<Val>, String> {
        let (depth, center) = if a.tag == 0x29 { (b, a) } else { (a, b) };
        let center = if center.tag == 0 { f.usr } else { center };
        if center.tag != 0x29 {
            return Ok(Vec::new());
        }
        let turf = match object_tag(f, center.data) {
            0x0A => center.data,
            0x08 | 0x09 => match object_loc(f, center.data) {
                Some(loc) if object_tag(f, loc) == 0x0A => loc,
                _ => return Ok(Vec::new()),
            },
            _ => return Ok(Vec::new()),
        };
        let Some((cx, cy, z)) = atom_coords(f, turf) else {
            return Ok(Vec::new());
        };
        let Some(extent) = self.view_extent(depth, None)? else {
            return Ok(Vec::new());
        };
        let (w, h, _) = self.world.grid.borrow().dimensions;
        let radius = extent.radius().min(w.max(h));
        let mut mobs: Vec<(i32, i32, u32)> = Vec::new();
        for y in (cy - extent.down).max(1)..=(cy + extent.up).min(h) {
            for x in (cx - extent.left).max(1)..=(cx + extent.right).min(w) {
                let Some(tile) = self.turf_at(x, y, z) else { continue };
                for &id in f.world.contents.borrow().get(tile) {
                    if object_tag(f, id) == 0x08 && !(outer && id == center.data) {
                        mobs.push((x, y, id));
                    }
                }
            }
        }
        if mobs.is_empty() {
            return Ok(Vec::new());
        }
        // Every path between a candidate and the centre stays inside this square.
        let opacity = self.opacity_around(f, (cx, cy, z), radius + 1);
        let center_invisibility = self.num_in(center.data, &self.string_ids("invisibility"));
        let center_tag = object_tag(f, center.data);
        let mut lit_center = None;
        let mut out = Vec::new();
        for (mx, my, id) in mobs {
            let (dx, dy) = (cx - mx, cy - my);
            let dist = dx.abs().max(dy.abs());
            let sight = self.sight_of(f, id);
            // A SEE_MOBS/SEE_OBJS/SEE_TURFS viewer sees a centre of that kind
            // past walls (probe `visibility` T36).
            let flagged = !hearers && sight.sees_kind(center_tag);
            if !hearers {
                if sight.blind || center_invisibility > sight.see_invisible {
                    continue;
                }
                if !flagged
                    && dist as f32 >= sight.see_in_dark
                    && *lit_center.get_or_insert_with(|| self.lit_around(f, (cx, cy, z), 0)[0]) == UNLIT
                {
                    continue;
                }
            }
            if hearers || !(sight.thru || flagged) {
                let los = Los::compute(dist, |_, _| true, |ox, oy| opacity.opaque(mx + ox, my + oy));
                if !los.visible(dx, dy) {
                    continue;
                }
            }
            out.push((mx, my, id));
        }
        out.sort_by_key(|&(x, y, _)| (x, y));
        Ok(out.into_iter().map(|(_, _, id)| Val::object(id)).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid(blockers: &[(i32, i32)]) -> Los {
        Los::compute(7, |_, _| true, |x, y| blockers.contains(&(x, y)))
    }

    #[test]
    fn view_size_parses_like_sscanf() {
        assert_eq!(parse_view_size("19x15"), Some((19, 15)));
        assert_eq!(parse_view_size(" 3x3"), Some((3, 3)));
        assert_eq!(parse_view_size("3x3x3"), Some((3, 3)));
        assert_eq!(parse_view_size("-3x3"), Some((-3, 3)));
        assert_eq!(parse_view_size("3X3"), None);
        assert_eq!(parse_view_size("x3"), None);
        assert_eq!(parse_view_size("3x"), None);
        assert_eq!(parse_view_size("3"), None);
        assert_eq!(parse_view_size(""), None);
        assert_eq!(Extent::size(4, 4), Extent { left: 2, right: 1, down: 2, up: 1 });
    }

    #[test]
    fn one_blocker_hides_the_straight_line_behind_it() {
        let los = grid(&[(1, 0)]);
        assert!(los.visible(1, 0));
        assert!((2..=7).all(|x| !los.visible(x, 0)));
        assert!(los.visible(2, 1) && los.visible(3, 1) && los.visible(7, -1));
        // A blocker off the lines through the viewer hides nothing (viewrules T4).
        let los = grid(&[(2, 1)]);
        assert!((-7..=7).all(|x| (-7..=7).all(|y| los.visible(x, y))));
    }

    #[test]
    fn diagonal_squeezes() {
        // At the viewer: the whole quadrant is dark (viewrules T6).
        let los = grid(&[(1, 0), (0, 1)]);
        assert!(!los.visible(1, 1) && !los.visible(3, 2) && !los.visible(0, 2));
        // Farther out only the tile beyond the corner is hidden (viewrules2 T3).
        let los = grid(&[(2, 1), (1, 2)]);
        assert!(!los.visible(2, 2));
        assert!(los.visible(3, 3) && los.visible(3, 2) && los.visible(2, 3));
        // An opaque tile behind another one on an axis shows (viewrules2 T1).
        let los = grid(&[(1, 0), (3, 0)]);
        assert!(los.visible(3, 0) && !los.visible(2, 0) && !los.visible(4, 0));
    }

    #[test]
    fn walls_between_seen_tiles_show() {
        // visibility T9: a scatter of walls; the corner walls fill in.
        let blockers = [(-1, 1), (1, -1), (2, 2), (-2, -2), (3, 0), (0, -3), (-3, 1), (-1, 3)];
        let los = grid(&blockers);
        assert!(blockers.iter().all(|&(x, y)| los.visible(x, y)));
        assert!(!los.visible(-2, 2) && !los.visible(-3, 3) && !los.visible(4, 0));
    }

    #[test]
    fn light_goes_around_walls_and_not_through() {
        // lightwalls T8: luminosity 3 at (3, 0) behind a wall column at x = 2.
        let wall = |x: i32, y: i32| x == 2 && (-1..=1).contains(&y);
        let light = spread_light(5, &[(3, 0, 3.0)], wall);
        let lit = |x: i32, y: i32| light[((y + 5) * 11 + (x + 5)) as usize] > 0.0;
        assert!(lit(3, 0) && lit(2, 0) && lit(2, 2) && lit(4, 2));
        assert!(!lit(1, 0) && !lit(1, 1) && !lit(1, 2) && !lit(0, 0) && lit(5, 0));
        // Without the wall a luminosity of 3 lights a 5x5 square.
        let light = spread_light(5, &[(0, 0, 3.0)], |_, _| false);
        assert_eq!(light.iter().filter(|&&v| v > 0.0).count(), 25);
    }
}
