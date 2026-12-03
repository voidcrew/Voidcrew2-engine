use super::*;
use std::{cmp::Reverse, collections::BinaryHeap};

struct Network {
    level: Level,
    out: LayerId,
    nodes: Vec<ListId>,
    passable: Expr,
    cost: Expr,
    cheap: Option<u32>,
    no_square: bool,
}
// Fixed point keeps fractional terrain costs while heap ties are exact.
fn cost_units(n: f32) -> Result<u32, String> {
    if !n.is_finite() || n < 0. || f64::from(n) * 1024. > f64::from(u32::MAX) {
        return Err(format!("invalid network cost {n}"));
    }
    Ok((n * 1024.).round() as u32)
}
pub(super) fn decode(b: &Node, n: &Names) -> Result<Box<dyn Stage>, String> {
    b.keys(&[
        "stage",
        "when",
        "out",
        "level",
        "nodes",
        "order",
        "passable",
        "cost",
        "cheap_on_out",
        "no_2x2",
    ])?;
    let level = n.level(b.named("level")?)?;
    if b.named("order")? != "nearest_tree" {
        return Err("order: expected nearest_tree".into());
    }
    Ok(Box::new(Network {
        level,
        out: mask(n, Some(level), b.named("out")?)?,
        nodes: b
            .req("nodes")?
            .list()?
            .iter()
            .map(|v| n.site(v.text()?))
            .collect::<Result<_, _>>()?,
        passable: expression(b.req("passable")?, n, Some(level), &[])?,
        cost: expression(b.req("cost")?, n, Some(level), &[])?,
        cheap: b
            .get("cheap_on_out")
            .map(|v| cost_units(v.num()?))
            .transpose()?,
        no_square: b
            .get("no_2x2")
            .map(|v| v.integer(1))
            .transpose()?
            .unwrap_or(0)
            != 0,
    }))
}
fn completes_square(tree: &[u8], w: u16, h: u16, i: usize) -> bool {
    let (x, y) = xy(w, i);
    for dx in [-1, 1] {
        for dy in [-1, 1] {
            if [(x + dx, y), (x, y + dy), (x + dx, y + dy)]
                .iter()
                .all(|&(x, y)| index(w, h, x, y).is_some_and(|j| tree[j] != 0))
            {
                return true;
            }
        }
    }
    false
}

/// Find the lowest total cost from start to any goal. Predecessors are fixed by
/// (cost, cell index) pops and index-ordered neighbors, including zero-cost edges.
pub(super) fn path(
    w: u16,
    h: u16,
    start: usize,
    goal: impl Fn(usize) -> bool,
    cost: impl Fn(usize) -> Option<u32>,
    cx: &dyn GenCx,
) -> Result<Option<Vec<usize>>, String> {
    let len = usize::from(w) * usize::from(h);
    let mut dist = vec![u64::MAX; len];
    let mut parent = vec![usize::MAX; len];
    let mut heap = BinaryHeap::new();
    dist[start] = 0;
    heap.push(Reverse((0, start)));
    while let Some(Reverse((d, i))) = heap.pop() {
        check(cx)?;
        if d != dist[i] {
            continue;
        }
        if goal(i) {
            let mut route = vec![i];
            while *route.last().unwrap() != start {
                route.push(parent[*route.last().unwrap()]);
            }
            return Ok(Some(route));
        }
        for j in neighbors(w, h, i) {
            let Some(step) = cost(j) else {
                continue;
            };
            let nd = d + u64::from(step);
            if nd < dist[j] {
                dist[j] = nd;
                parent[j] = i;
                heap.push(Reverse((nd, j)));
            }
        }
    }
    Ok(None)
}
impl Stage for Network {
    fn run(&self, l: &mut Layers, e: &Env, cx: &dyn GenCx) -> Result<(), String> {
        check(cx)?;
        let mut nodes = vec![];
        for &list in &self.nodes {
            for s in l.sites(list) {
                check(cx)?;
                if s.level != self.level {
                    return Err(format!(
                        "network: site in '{}' is on another level",
                        e.names.sites[list]
                    ));
                }
                nodes.push(
                    index(e.w, e.h, s.x.into(), s.y.into())
                        .ok_or("network: site outside footprint")?,
                );
            }
        }
        let mut tree = vec![0; l.kinds(self.level).len()];
        if let Some(&root) = nodes.first() {
            let mut costs = vec![None; tree.len()];
            for y in 1..=e.h {
                check(cx)?;
                for x in 1..=e.w {
                    let c = Cell::new(l, e, self.level, x.into(), y.into());
                    if self.passable.eval(&c) != 0. {
                        costs[index(e.w, e.h, x.into(), y.into()).unwrap()] =
                            Some(cost_units(self.cost.eval(&c))?);
                    }
                }
            }
            for &i in &nodes {
                if costs[i].is_none() {
                    return Err(format!("network: impassable node at {:?}", xy(e.w, i)));
                }
            }
            tree[root] = 1;
            nodes.sort_unstable();
            nodes.dedup();
            let mut nearest: Vec<_> = nodes
                .into_iter()
                .filter(|&i| i != root)
                .map(|i| (squared(xy(e.w, i), xy(e.w, root)), i, root))
                .collect();
            // Keep each pending node's nearest connected endpoint. Only one
            // new endpoint enters the tree each round.
            while let Some((pos, _)) = nearest.iter().enumerate().min_by_key(|(_, key)| *key) {
                check(cx)?;
                let (_, dst, src) = nearest.swap_remove(pos);
                if tree[dst] == 0 {
                    let step = |i: usize| {
                        let base = costs[i]?;
                        if tree[i] != 0 {
                            return Some(self.cheap.unwrap_or(base));
                        }
                        if self.no_square && completes_square(&tree, e.w, e.h, i) {
                            return None;
                        }
                        Some(base)
                    };
                    let route = path(e.w, e.h, src, |i| i == dst, step, cx)?
                        .ok_or_else(|| format!("network: no path to node {:?}", xy(e.w, dst)))?;
                    // Walk back from the destination to its first contact with
                    // the existing tree. Adding the rest would make a cycle.
                    let end = route
                        .iter()
                        .position(|&i| neighbors(e.w, e.h, i).any(|j| tree[j] != 0))
                        .unwrap();
                    // A zero-cost detour can double back beside itself even
                    // on a cheapest path. Skip such chords before painting.
                    let branch = &route[..=end];
                    if self.no_square && branch.iter().any(|&i| costs[i] == Some(0)) {
                        let mut order = vec![None; tree.len()];
                        for (pos, &i) in branch.iter().enumerate() {
                            order[i] = Some(pos);
                        }
                        let mut pos = 0;
                        loop {
                            let i = branch[pos];
                            tree[i] = 1;
                            if pos == end {
                                break;
                            }
                            pos = neighbors(e.w, e.h, i)
                                .filter_map(|j| order[j])
                                .max()
                                .unwrap();
                        }
                    } else {
                        for &i in branch {
                            tree[i] = 1;
                        }
                    }
                }
                for key in &mut nearest {
                    check(cx)?;
                    let (_, next, _) = *key;
                    *key = (*key).min((squared(xy(e.w, next), xy(e.w, dst)), next, dst));
                }
            }
        }
        l.mask_mut(self.out).copy_from_slice(&tree);
        Ok(())
    }
}
