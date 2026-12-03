//! One uninterrupted JPS expansion. A success has the same (goal to source)
//! walk that unwind_path would produce. A second heap pop crosses a DM budget
//! check, so its partially explored search is left entirely to the VM.
use std::collections::HashSet;

pub(super) type Point = (i32, i32);
const EAST: Point = (1, 0);
const WEST: Point = (-1, 0);
const NORTH: Point = (0, 1);
const SOUTH: Point = (0, -1);

fn plus(p: Point, d: Point) -> Point {
    (p.0 + d.0, p.1 + d.1)
}
fn distance(p: Point, q: Point) -> i32 {
    (p.0.abs_diff(q.0).max(p.1.abs_diff(q.1))) as i32
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Cell {
    pub id: u32,
    pub dense: bool,
    pub space: bool,
    pub method: i32,
    // Unknown means entering this cell (or leaving across a border) could
    // invoke an arbitrary CanAStarPass proc. Never simulate that callback.
    pub destination: Option<bool>,
    pub source: Option<bool>,
    pub blocked_for_diagonal_goal: bool,
}

pub(super) trait Grid {
    fn cell(&mut self, at: Point) -> Result<Option<Cell>, ()>;
}

pub(super) struct Search<'a, G> {
    grid: &'a mut G,
    start: Point,
    goal: Point,
    max: i32,
    near: i32,
    simulated: bool,
    avoid: Option<u32>,
    seen: HashSet<Point>,
    pub(super) visited: Vec<u32>,
    /// Parent jump point and optional lateral child, in original insert order.
    pub(super) insertions: Vec<(u32, Option<u32>)>,
}

impl<'a, G: Grid> Search<'a, G> {
    pub(super) fn new(
        grid: &'a mut G,
        start: Point,
        goal: Point,
        max: i32,
        near: i32,
        simulated: bool,
        avoid: Option<u32>,
    ) -> Self {
        Self {
            grid,
            start,
            goal,
            max,
            near,
            simulated,
            avoid,
            seen: HashSet::from([start]),
            visited: Vec::new(),
            insertions: Vec::new(),
        }
    }

    fn visit(&mut self, p: Point) -> Result<bool, ()> {
        if !self.seen.insert(p) {
            return Ok(false);
        }
        self.visited.push(self.grid.cell(p)?.ok_or(())?.id);
        Ok(true)
    }

    fn enqueue(&mut self, p: Point, child: Option<Point>) -> Result<(), ()> {
        let id = self.grid.cell(p)?.ok_or(())?.id;
        let child = match child {
            Some(at) => Some(self.grid.cell(at)?.ok_or(())?.id),
            None => None,
        };
        self.insertions.push((id, child));
        Ok(())
    }

    fn link(&mut self, from: Point, dest: Cell) -> Result<bool, ()> {
        match dest.method {
            2 => return Ok(false),
            0 => {}
            _ => return Err(()),
        }
        let src = self.grid.cell(from)?.ok_or(())?;
        Ok(src.source.ok_or(())? && dest.destination.ok_or(())?)
    }

    fn step(&mut self, from: Point, to: Point) -> Result<bool, ()> {
        // get_step(null, dir) is null. This matters to the look-ahead from
        // a lateral neighbor at the edge of the map.
        if self.grid.cell(from)?.is_none() {
            return Ok(false);
        }
        let Some(dest) = self.grid.cell(to)? else {
            return Ok(false);
        };
        if dest.dense || (self.simulated && dest.space) || Some(dest.id) == self.avoid {
            return Ok(false);
        }
        if from.0 == to.0 || from.1 == to.1 {
            return self.link(from, dest);
        }
        // LinkBlockedWithAccess checks from the destination in vertical,
        // horizontal order. Its intermediate check deliberately ignores
        // simulated_only and avoid.
        for middle in [(to.0, from.1), (from.0, to.1)] {
            let mid = self.grid.cell(middle)?.ok_or(())?;
            if !mid.dense && self.link(from, mid)? && self.link(middle, dest)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn reached(&mut self, p: Point) -> Result<bool, ()> {
        if p == self.goal {
            return Ok(true);
        }
        let dist = distance(p, self.goal);
        if self.near == 0 || dist > self.near {
            return Ok(false);
        }
        if dist != 1 || p.0 == self.goal.0 || p.1 == self.goal.1 {
            return Ok(true);
        }
        for middle in [(p.0, self.goal.1), (self.goal.0, p.1)] {
            if self
                .grid
                .cell(middle)?
                .is_some_and(|cell| !cell.blocked_for_diagonal_goal)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn blocked_here_open_there(
        &mut self,
        p: Point,
        side: Point,
        forward: Point,
    ) -> Result<bool, ()> {
        Ok(!self.step(p, plus(p, side))? && self.step(p, plus(p, plus(side, forward)))?)
    }

    fn border(
        &mut self,
        neighbor: Point,
        direction: Point,
        here: Point,
        alternative: Point,
    ) -> Result<bool, ()> {
        Ok(!self.step(neighbor, plus(neighbor, direction))?
            && self.step(here, plus(here, alternative))?)
    }

    // A subscan returns its first interesting point as well as a possible
    // goal. Short-circuiting on that first point affects the next subscan.
    fn lateral(
        &mut self,
        origin: Point,
        dir: Point,
        direct: bool,
    ) -> Result<Option<(Point, bool)>, ()> {
        let mut p = origin;
        for steps in 1.. {
            let next = plus(p, dir);
            if !self.step(p, next)? {
                return Ok(None);
            }
            p = next;
            if self.reached(p)? {
                self.visit(p)?;
                return Ok(Some((p, true)));
            }
            if !self.visit(p)? || (direct && steps > self.max) {
                return Ok(None);
            }
            let (a, b) = if dir.0 == 0 {
                (WEST, EAST)
            } else {
                (NORTH, SOUTH)
            };
            if self.blocked_here_open_there(p, a, dir)?
                || self.blocked_here_open_there(p, b, dir)?
                || self.border(plus(p, b), dir, p, plus(dir, b))?
                || self.border(plus(p, a), dir, p, plus(dir, a))?
            {
                if direct {
                    self.enqueue(p, None)?;
                }
                return Ok(Some((p, false)));
            }
        }
        unreachable!()
    }

    fn diagonal(&mut self, dir: Point) -> Result<Option<(Point, Point)>, ()> {
        let mut p = self.start;
        let x = (dir.0, 0);
        let y = (0, dir.1);
        let back_x = (-dir.0, 0);
        let back_y = (0, -dir.1);
        for steps in 1.. {
            let prev = p;
            p = plus(prev, dir);
            if !self.step(prev, p)? {
                return Ok(None);
            }
            if self.reached(p)? {
                self.visit(p)?;
                return Ok(Some((p, p)));
            }
            if !self.visit(p)? || steps > self.max {
                return Ok(None);
            }
            if self.blocked_here_open_there(p, back_x, y)?
                || self.blocked_here_open_there(p, back_y, x)?
                || self.border(prev, y, p, back_x)?
                || self.border(prev, x, p, back_y)?
            {
                self.enqueue(p, None)?;
                return Ok(None);
            }
            let order = if dir.1 > 0 { [x, y] } else { [y, x] };
            for side in order {
                if let Some((child, _)) = self.lateral(p, side, false)? {
                    self.enqueue(p, Some(child))?;
                    // The parent tests distance again even if the subscan
                    // found a forced neighbor rather than an accessible goal.
                    return Ok((child == self.goal
                        || (self.near != 0 && distance(child, self.goal) <= self.near))
                        .then_some((p, child)));
                }
            }
        }
        unreachable!()
    }

    pub(super) fn solve(&mut self) -> Result<Option<Vec<u32>>, ()> {
        for dir in [EAST, WEST, NORTH, SOUTH] {
            if let Some((goal, true)) = self.lateral(self.start, dir, true)? {
                return self.unwind(self.start, goal).map(Some);
            }
        }
        for dir in [(1, 1), (1, -1), (-1, 1), (-1, -1)] {
            if let Some((turn, goal)) = self.diagonal(dir)? {
                return self.unwind(turn, goal).map(Some);
            }
        }
        Ok(None)
    }

    fn unwind(&mut self, turn: Point, mut p: Point) -> Result<Vec<u32>, ()> {
        let mut path = vec![self.grid.cell(p)?.ok_or(())?.id];
        for dest in [turn, self.start] {
            while p != dest {
                p = plus(p, ((dest.0 - p.0).signum(), (dest.1 - p.1).signum()));
                path.push(self.grid.cell(p)?.ok_or(())?.id);
            }
        }
        Ok(path)
    }
}
