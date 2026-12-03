//! Population stages produce ordered plans. The game thread owns every spawn.
use super::super::{
    doc::{Grid, index},
    expr::{Cell, Expr, Scope},
    seam::*,
};
use super::rows::check_cancelled as check;
use crate::engine::{jobs::GenCx, random};
use std::sync::Mutex;

mod decorate;
mod landmarks;
mod place;
mod tables;
#[cfg(test)]
mod tests;

/// Document readers can register the report counter before decoding stage
/// expressions or allocating an attempt's layers.
pub(crate) fn register_counters(root: &Node, names: &mut Names) -> Result<(), String> {
    if names.counter(landmarks::MISSED).is_err()
        && root
            .items("stages")?
            .iter()
            .any(|s| s.named("stage") == Ok("landmarks"))
    {
        names.counters.push(landmarks::MISSED.into());
    }
    Ok(())
}

pub(crate) fn decode(
    kind: &str,
    body: &Node,
    names: &Names,
) -> Option<Result<Box<dyn Stage>, String>> {
    Some(match kind {
        "scatter" => tables::scatter(body, names),
        "fauna" => tables::fauna(body, names),
        "landmarks" => landmarks::decode(body, names),
        "decorate" => decorate::decode(body, names),
        "place" => place::decode(body, names),
        _ => return None,
    })
}

fn level(body: &Node, n: &Names) -> Result<Level, String> {
    n.level(body.named("level")?)
        .map_err(|e| format!("level: {e}"))
}

fn pair<'a>(v: &'a Node, key: &str) -> Result<&'a [Node; 2], String> {
    v.list()
        .ok()
        .and_then(|v| v.try_into().ok())
        .ok_or_else(|| format!("{key}: expected a pair"))
}

fn positive_pair(v: &Node, key: &str) -> Result<[u16; 2], String> {
    let [a, b] = pair(v, key)?;
    let positive = |v: &Node| {
        v.integer(u16::MAX.into())
            .ok()
            .filter(|&n| n > 0)
            .map(|n| n as u16)
            .ok_or_else(|| format!("{key}: expected a positive integer"))
    };
    Ok([positive(a)?, positive(b)?])
}

fn expr(v: &Node, n: &Names, l: Level, locals: &[&str], key: &str) -> Result<Expr, String> {
    super::core::expression(
        v,
        n,
        &Scope {
            level: Some(l),
            locals,
        },
        key,
    )
}

fn opt_expr(b: &Node, k: &str, n: &Names, l: Level) -> Result<Option<Expr>, String> {
    b.get(k).map(|v| expr(v, n, l, &[], k)).transpose()
}

fn matches(test: &Option<Expr>, c: &Cell) -> bool {
    test.as_ref().is_none_or(|e| e.eval(c) != 0.)
}

fn palette(b: &Node, k: &str, n: &Names) -> Result<u32, String> {
    n.palette_id(b.named(k)?).map_err(|e| format!("{k}: {e}"))
}

fn tag(n: &Names, l: Level, name: &str) -> Result<LayerId, String> {
    match n.grid(Some(l), name)? {
        Grid::Tag(id) => Ok(id),
        _ => Err(format!("'{name}' must be a tag")),
    }
}

fn mask(n: &Names, l: Level, name: &str) -> Result<LayerId, String> {
    match n.grid(Some(l), name)? {
        Grid::Mask(id) => Ok(id),
        _ => Err(format!("'{name}' must be a mask")),
    }
}

fn cell_index(w: u16, x: u16, y: u16) -> usize {
    (usize::from(y) - 1) * usize::from(w) + usize::from(x) - 1
}

// Workers append to private bands. Reading the bands in order is independent of
// worker scheduling and preserves the order of multiple rules on the same tile.
fn scan_rows<T: Send>(
    env: &Env,
    cx: &dyn GenCx,
    row: impl Fn(u16, &mut Vec<T>) + Sync,
) -> Result<Vec<T>, String> {
    const HEIGHT: usize = 8;
    let h = usize::from(env.h);
    let bands: Vec<_> = (0..h.div_ceil(HEIGHT))
        .map(|_| Mutex::new(Vec::new()))
        .collect();
    cx.par_for(h, HEIGHT, &|i, range| {
        let mut rows = bands[i].lock().unwrap();
        for y in range {
            if cx.cancelled() {
                return;
            }
            row(y as u16 + 1, &mut rows);
        }
    });
    check(cx)?;
    Ok(bands
        .into_iter()
        .flat_map(|b| b.into_inner().unwrap())
        .collect())
}

fn publish(plan: &mut Vec<Placed>, rows: Vec<Placed>) {
    if !rows.is_empty() {
        plan.extend(rows);
        // Stable for equal coordinates: earlier stage, then earlier rule.
        plan.sort_by_key(|p| (p.level, p.y, p.x));
    }
}

fn roll(stream: u64, idx: usize) -> f32 {
    random::draw(stream, idx as u64, 1 << 24) as f32 / (1 << 24) as f32
}
