use super::*;
use crate::engine::recipe::doc::{Endpoint, Side};
use std::collections::{BTreeMap, VecDeque};

enum Start {
    Cell(Level, Expr, Expr),
    Site(ListId),
}
#[derive(PartialEq)]
enum Falls {
    None,
    Caught,
    Any,
}
struct Repair {
    level: Level,
    kind: Kind,
    width: u16,
    cheapest: bool,
    through: Option<Expr>,
}
struct Reach {
    start: Start,
    walk: Vec<Vec<bool>>,
    open: Vec<Vec<bool>>,
    connectors: Vec<(String, Vec<ListId>)>,
    falls: Falls,
    out: Vec<LayerId>,
    require: Vec<ListId>,
    repair: Option<Repair>,
}
fn lists(v: &Node, n: &Names) -> Result<Vec<ListId>, String> {
    v.list()?.iter().map(|v| n.site(v.text()?)).collect()
}
pub(super) fn decode(b: &Node, n: &Names) -> Result<Box<dyn Stage>, String> {
    b.keys(&[
        "stage",
        "when",
        "start",
        "walk",
        "open",
        "connectors",
        "falls",
        "out",
        "require",
        "repair",
    ])?;
    let start = b.req("start")?;
    let start = if let Some(v) = start.get("site") {
        start.keys(&["site"])?;
        Start::Site(n.site(v.text()?)?)
    } else {
        start.keys(&["level", "x", "y"])?;
        let l = n.level(start.named("level")?)?;
        Start::Cell(
            l,
            expression(start.req("x")?, n, Some(l), &[])?,
            expression(start.req("y")?, n, Some(l), &[])?,
        )
    };
    let flags = || {
        n.kinds
            .iter()
            .map(|ks| vec![false; ks.len()])
            .collect::<Vec<_>>()
    };
    let mut walk = flags();
    for (name, v) in b.req("walk")?.entries()? {
        let l = n.level(name)?;
        let set = v.text()?;
        for &(lv, k) in n
            .sets
            .get(set)
            .ok_or_else(|| format!("walk.{name}: unknown set '{set}'"))?
        {
            if lv == l {
                walk[l as usize][k as usize] = true;
            }
        }
    }
    let mut open = flags();
    if b.named("falls")? != "none" && b.get("open").is_none() {
        return Err(
            "open: resolve palette vertical classes with SolverDeclarations before dispatch".into(),
        );
    }
    if let Some(v) = b.get("open") {
        for (name, ks) in v.entries()? {
            let l = n.level(name)?;
            for k in ks.list()? {
                open[l as usize][n.kind(l, k.text()?)? as usize] = true;
            }
        }
    }
    let mut connectors = vec![];
    if let Some(c) = b.get("connectors") {
        for (name, v) in c.entries()? {
            if !n.connectors.contains_key(name) {
                return Err(format!("connectors: unknown connector '{name}'"));
            }
            connectors.push((name.clone(), lists(v, n)?));
        }
    }
    let falls = match b.named("falls")? {
        "none" => Falls::None,
        "caught_only" => Falls::Caught,
        "any" => Falls::Any,
        s => return Err(format!("falls: unknown mode '{s}'")),
    };
    let mut out = Vec::new();
    for i in 0..n.levels.len() {
        let id = mask(n, Some(i as Level), b.named("out")?)?;
        if out.contains(&id) {
            return Err("out: reach needs a separate mask on each level".into());
        }
        out.push(id);
    }
    let repair = b
        .get("repair")
        .map(|v| {
            v.keys(&["mode", "level", "kind", "width", "through"])?;
            let level = n.level(v.named("level")?)?;
            let kind = n.kind(level, v.named("kind")?)?;
            if !walk[level as usize][kind as usize] || open[level as usize][kind as usize] {
                return Err("repair.kind must be walkable solid ground".into());
            }
            let width = v.req("width")?.integer(u16::MAX.into())? as u16;
            if width == 0 {
                return Err("repair.width must be positive".into());
            }
            let cheapest = match v.named("mode")? {
                "cheapest" => true,
                "corridor" => false,
                s => return Err(format!("repair.mode: unknown mode '{s}'")),
            };
            Ok(Repair {
                level,
                kind,
                width,
                cheapest,
                through: optional_expr(v, "through", n, Some(level), &[])?,
            })
        })
        .transpose()?;
    Ok(Box::new(Reach {
        start,
        walk,
        open,
        connectors,
        falls,
        out,
        require: lists(b.req("require")?, n)?,
        repair,
    }))
}
struct Links {
    edges: BTreeMap<usize, Vec<usize>>,
    catches: Vec<bool>,
}
impl Reach {
    fn links(&self, l: &Layers, e: &Env, cx: &dyn GenCx) -> Result<Links, String> {
        let size = usize::from(e.w) * usize::from(e.h);
        let mut links = Links {
            edges: BTreeMap::new(),
            catches: vec![false; size * l.levels()],
        };
        for (name, lists) in &self.connectors {
            let def = &e.names.connectors[name];
            for &list in lists {
                for &s in l.sites(list) {
                    check(cx)?;
                    let upper = i32::from(s.level) - i32::from(def.on == Side::Lower);
                    if upper < 0 || upper + 1 >= l.levels() as i32 {
                        return Err(format!(
                            "connector '{name}' has no neighboring level at ({},{})",
                            s.x, s.y
                        ));
                    }
                    let endpoints = |ep: Endpoint| {
                        let (offsets, side) = match ep {
                            Endpoint::Adjacent(side) => {
                                (vec![(0, -1), (-1, 0), (1, 0), (0, 1)], side)
                            }
                            Endpoint::Offset(x, y, side) => {
                                (vec![(i32::from(x), i32::from(y))], side)
                            }
                        };
                        let level = (upper + i32::from(side == Side::Lower)) as usize;
                        offsets
                            .into_iter()
                            .filter_map(|(dx, dy)| {
                                index(e.w, e.h, i32::from(s.x) + dx, i32::from(s.y) + dy)
                                    .map(|i| level * size + i)
                            })
                            .collect::<Vec<_>>()
                    };
                    if def.catches_fall {
                        for i in endpoints(Endpoint::Offset(0, 0, def.on)) {
                            links.catches[i] = true;
                        }
                    }
                    for &(from, to, both) in &def.moves {
                        let starts = endpoints(from);
                        let ends = endpoints(to);
                        for &a in &starts {
                            for &b in &ends {
                                links.edges.entry(a).or_default().push(b);
                                if both {
                                    links.edges.entry(b).or_default().push(a);
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(links)
    }
    fn flood(
        &self,
        l: &Layers,
        e: &Env,
        start: usize,
        links: &Links,
        cx: &dyn GenCx,
    ) -> Result<Vec<u8>, String> {
        let size = usize::from(e.w) * usize::from(e.h);
        let total = size * l.levels();
        let mut seen = vec![0; total];
        let mut queue = VecDeque::new();
        let kind = |k: usize| l.kinds((k / size) as Level)[k % size] as usize;
        let solid = |k: usize| self.walk[k / size][kind(k)] && !self.open[k / size][kind(k)];
        if solid(start) {
            seen[start] = 1;
            queue.push_back(start);
        }
        while let Some(key) = queue.pop_front() {
            check(cx)?;
            let level = key / size;
            let mut visit = |k| {
                if seen[k] == 0 && solid(k) {
                    seen[k] = 1;
                    queue.push_back(k);
                }
            };
            for j in neighbors(e.w, e.h, key % size) {
                let mut k = level * size + j;
                if self.open[level][kind(k)] && self.falls != Falls::None {
                    // Open air is traversed vertically. It is never a standing
                    // position from which another horizontal step is possible.
                    while k + size < total && self.open[k / size][kind(k)] {
                        k += size;
                    }
                    if self.falls == Falls::Any || links.catches[k] {
                        visit(k);
                    }
                } else {
                    visit(k);
                }
            }
            if let Some(ends) = links.edges.get(&key) {
                for &k in ends {
                    visit(k);
                }
            }
        }
        Ok(seen)
    }
    fn carve(
        &self,
        r: &Repair,
        l: &mut Layers,
        e: &Env,
        target: usize,
        seen: &[u8],
        cx: &dyn GenCx,
    ) -> Result<bool, String> {
        let goal = |i: usize| seen[i] != 0;
        let (tx, ty) = xy(e.w, target);
        // Evaluate carve permissions before any changes, including widening.
        let mut allowed = Vec::new();
        if let Some(expr) = &r.through {
            allowed.reserve_exact(seen.len());
            for y in 1..=e.h {
                check(cx)?;
                for x in 1..=e.w {
                    allowed.push(
                        expr.eval(&Cell::new(l, e, r.level, i32::from(x), i32::from(y))) != 0.,
                    );
                }
            }
        }
        let may_dig = |i: usize| allowed.is_empty() || allowed[i];
        let route = if r.cheapest {
            // A floor step costs one. Digging one extra cell costs more
            // than the longest simple floor route on this footprint.
            let weight = seen.len() as u32;
            let ks = l.kinds(r.level);
            network::path(
                e.w,
                e.h,
                target,
                goal,
                |i| {
                    let k = ks[i] as usize;
                    let dig = !self.walk[r.level as usize][k] || self.open[r.level as usize][k];
                    (!dig || may_dig(i)).then_some(1 + if dig { weight } else { 0 })
                },
                cx,
            )?
        } else {
            let mut best = None;
            for (y, row) in seen.chunks(usize::from(e.w)).enumerate() {
                check(cx)?;
                for (x, &reachable) in row.iter().enumerate() {
                    if reachable != 0 {
                        let i = y * usize::from(e.w) + x;
                        let key = (squared((tx, ty), xy(e.w, i)), i);
                        if best.is_none_or(|b| key < b) {
                            best = Some(key);
                        }
                    }
                }
            }
            best.map(|(_, dest)| {
                let (gx, gy) = xy(e.w, dest);
                let mut route = vec![target];
                let (mut x, mut y) = (tx, ty);
                while x != gx {
                    x += (gx - x).signum();
                    route.push(index(e.w, e.h, x, y).unwrap());
                }
                while y != gy {
                    y += (gy - y).signum();
                    route.push(index(e.w, e.h, x, y).unwrap());
                }
                route
            })
        };
        let Some(route) = route else {
            return Ok(false);
        };
        let lo = -(i32::from(r.width) - 1) / 2;
        let hi = i32::from(r.width) / 2;
        let ks = l.kinds_mut(r.level);
        for (i, &pos) in route.iter().enumerate() {
            check(cx)?;
            let (x, y) = xy(e.w, pos);
            // Widen perpendicular to both adjoining segments at a bend.
            for &neighbor in &route[i.saturating_sub(1)..=(i + 1).min(route.len() - 1)] {
                let horizontal = xy(e.w, neighbor).1 == y;
                if neighbor == pos && route.len() > 1 {
                    continue;
                }
                let (axis, bound) = if horizontal {
                    (y, i32::from(e.h))
                } else {
                    (x, i32::from(e.w))
                };
                for d in lo.max(1 - axis)..=hi.min(bound - axis) {
                    let (nx, ny) = if horizontal { (x, y + d) } else { (x + d, y) };
                    let at = index(e.w, e.h, nx, ny).unwrap();
                    let k = ks[at] as usize;
                    if may_dig(at)
                        && (!self.walk[r.level as usize][k] || self.open[r.level as usize][k])
                    {
                        ks[at] = r.kind;
                    }
                }
            }
        }
        Ok(true)
    }
}
impl Stage for Reach {
    fn run(&self, l: &mut Layers, e: &Env, cx: &dyn GenCx) -> Result<(), String> {
        check(cx)?;
        let size = usize::from(e.w) * usize::from(e.h);
        let (lv, x, y) = match &self.start {
            Start::Cell(lv, x, y) => {
                let c = Cell::new(l, e, *lv, 1, 1);
                (*lv, x.eval(&c) as i32, y.eval(&c) as i32)
            }
            Start::Site(list) => {
                let s = l
                    .sites(*list)
                    .first()
                    .ok_or("reach: empty start site list")?;
                (s.level, s.x.into(), s.y.into())
            }
        };
        let start = usize::from(lv) * size
            + index(e.w, e.h, x, y).ok_or("reach.start outside footprint")?;
        let links = self.links(l, e, cx)?;
        let mut seen = self.flood(l, e, start, &links, cx)?;
        for &list in &self.require {
            for i in 0..l.sites(list).len() {
                check(cx)?;
                let s = l.sites(list)[i];
                let j = index(e.w, e.h, s.x.into(), s.y.into())
                    .ok_or("reach: required site outside footprint")?;
                let offset = usize::from(s.level) * size;
                if seen[offset + j] == 0 {
                    if let Some(r) = &self.repair {
                        if s.level == r.level
                            && self.carve(r, l, e, j, &seen[offset..offset + size], cx)?
                        {
                            seen = self.flood(l, e, start, &links, cx)?;
                        }
                    }
                    if seen[offset + j] == 0 {
                        return Err(format!(
                            "reach: required '{}' site ({},{}) unreachable",
                            e.names.sites[list], s.x, s.y
                        ));
                    }
                }
            }
        }
        for (&out, row) in self.out.iter().zip(seen.chunks_exact(size)) {
            l.mask_mut(out).copy_from_slice(row);
        }
        Ok(())
    }
}
