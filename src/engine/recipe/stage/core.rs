use super::super::{
    doc::Grid,
    expr::{Cell, Count, Expr, Scope},
    seam::*,
};
use super::{
    noise::Noise,
    rows::{cells, check_cancelled},
};
use crate::engine::{jobs::GenCx, random};

pub(super) fn level(b: &Node, n: &Names) -> Result<Option<Level>, String> {
    b.get("level")
        .map(|v| n.level(v.text()?))
        .transpose()
        .map_err(|e| format!("level: {e}"))
}
pub(crate) fn expression(v: &Node, n: &Names, scope: &Scope, key: &str) -> Result<Expr, String> {
    let text = match v {
        Node::Num(_) => v.num()?.to_string(),
        Node::Text(s) => s.clone(),
        _ => return Err(format!("{key}: expected expression")),
    };
    Expr::compile(&text, n, scope).map_err(|e| format!("{key}: {e}"))
}
fn int(b: &Node, k: &str, max: u32) -> Result<u32, String> {
    b.req(k)?.integer(max).map_err(|e| format!("{k}: {e}"))
}
fn pair<'a>(v: &'a Node, key: &str) -> Result<&'a [Node; 2], String> {
    v.list()
        .map_err(|e| format!("{key}: {e}"))?
        .try_into()
        .map_err(|_| format!("{key}: expected a pair"))
}
fn keys(b: &Node, extra: &[&str]) -> Result<(), String> {
    let mut keys = vec!["stage", "when"];
    keys.extend_from_slice(extra);
    b.keys(&keys)
}
struct Assignment {
    out: Option<Grid>,
    expr: Expr,
}
#[derive(Clone, Copy)]
enum Smoothing {
    Threshold { on: u8, off: u8 },
    Grow,
    Shrink,
}
impl Smoothing {
    fn apply(self, cell: u8, neighbors: u8) -> u8 {
        match self {
            Self::Grow => u8::from(cell != 0 || neighbors > 0),
            Self::Shrink => u8::from(cell != 0 && neighbors == 4),
            Self::Threshold { on, .. } if neighbors >= on => 1,
            Self::Threshold { off, .. } if neighbors <= off => 0,
            Self::Threshold { .. } => cell,
        }
    }
}
enum Core {
    Fields(Level, Vec<Assignment>),
    Smooth(Vec<LayerId>, u32, Smoothing),
    Paint(Level, Vec<(Option<Expr>, Kind)>),
    Point {
        level: Level,
        out: ListId,
        count: Expr,
        bounds: [Expr; 4],
    },
}
pub(crate) fn decode(kind: &str, b: &Node, n: &Names) -> Option<Result<Box<dyn Stage>, String>> {
    if kind == "check" {
        return Some(Check::decode(b, n, true).map(|check| Box::new(check) as Box<dyn Stage>));
    }
    if kind == "noise" {
        return Some(Noise::decode(b, n).map(|s| Box::new(s) as Box<dyn Stage>));
    }
    if !matches!(kind, "fields" | "smooth" | "paint" | "point") {
        return None;
    }
    Some((|| {
        let l = level(b, n)?;
        let scope = Scope {
            level: l,
            locals: &[],
        };
        let level_required = || l.ok_or_else(|| "missing key 'level'".to_owned());
        let stage = match kind {
            "fields" => {
                keys(b, &["level", "set"])?;
                let mut assignments = vec![];
                let mut locals = vec![];
                for (i, row) in b.items("set")?.iter().enumerate() {
                    let [dest, src] = pair(row, "set")?;
                    let name = dest.text().map_err(|e| format!("set[{i}]: {e}"))?;
                    let out = match n.grid(l, name) {
                        Ok(g @ (Grid::Field(_) | Grid::Mask(_))) => Some(g),
                        Ok(_) => return Err(format!("set[{i}]: '{name}' is not a field or mask")),
                        Err(_) => None,
                    };
                    let expr = expression(
                        src,
                        n,
                        &Scope {
                            level: l,
                            locals: &locals,
                        },
                        &format!("set[{i}].{name}"),
                    )?;
                    locals.push(name);
                    assignments.push(Assignment { out, expr });
                }
                if assignments.is_empty() {
                    return Err("set: expected assignments".into());
                }
                Core::Fields(l.unwrap_or(0), assignments)
            }
            "smooth" => {
                keys(
                    b,
                    &["level", "masks", "passes", "on", "off", "grow", "shrink"],
                )?;
                let mut ids = vec![];
                for v in b.items("masks")? {
                    let Grid::Mask(id) = n
                        .grid(l, v.text().map_err(|e| format!("masks: {e}"))?)
                        .map_err(|e| format!("masks: {e}"))?
                    else {
                        return Err("masks: expected mask".into());
                    };
                    if ids.contains(&id) {
                        return Err("masks: duplicate mask".into());
                    }
                    ids.push(id);
                }
                if ids.is_empty() {
                    return Err("masks: expected at least one mask".into());
                }
                let (passes, mode) = match (b.get("grow"), b.get("shrink")) {
                    (None, None) => {
                        let on = int(b, "on", 4)? as u8;
                        let off = int(b, "off", 4)? as u8;
                        if off >= on {
                            return Err("off must be below on".into());
                        }
                        (int(b, "passes", 65535)?, Smoothing::Threshold { on, off })
                    }
                    (grow, shrink) if grow.is_none() || shrink.is_none() => {
                        if ["on", "off", "passes"].iter().any(|k| b.get(k).is_some()) {
                            return Err("grow/shrink cannot also set passes, on or off".into());
                        }
                        if grow.is_some() {
                            (int(b, "grow", 65535)?, Smoothing::Grow)
                        } else {
                            (int(b, "shrink", 65535)?, Smoothing::Shrink)
                        }
                    }
                    _ => return Err("choose one of grow or shrink".into()),
                };
                Core::Smooth(ids, passes, mode)
            }
            "paint" => {
                keys(b, &["level", "rules"])?;
                let l = level_required()?;
                let mut rules = vec![];
                let rows = b.items("rules")?;
                for (i, row) in rows.iter().enumerate() {
                    row.keys(&["when", "set"])
                        .map_err(|e| format!("rules[{i}]: {e}"))?;
                    let cond = row
                        .get("when")
                        .map(|v| expression(v, n, &scope, &format!("rules[{i}].when")))
                        .transpose()?;
                    if cond.is_none() && i + 1 != rows.len() {
                        return Err(format!(
                            "rules[{i}].when: only the last rule can be unconditional"
                        ));
                    }
                    let k = n
                        .kind(l, row.named("set")?)
                        .map_err(|e| format!("rules[{i}].set: {e}"))?;
                    rules.push((cond, k));
                }
                Core::Paint(l, rules)
            }
            "point" => {
                keys(b, &["level", "out", "count", "x", "y"])?;
                let l = level_required()?;
                let [xl, xh] = pair(b.req("x")?, "x")?;
                let [yl, yh] = pair(b.req("y")?, "y")?;
                Core::Point {
                    level: l,
                    out: n.site(b.named("out")?).map_err(|e| format!("out: {e}"))?,
                    count: expression(b.req("count")?, n, &scope, "count")?,
                    bounds: [
                        expression(xl, n, &scope, "x")?,
                        expression(xh, n, &scope, "x")?,
                        expression(yl, n, &scope, "y")?,
                        expression(yh, n, &scope, "y")?,
                    ],
                }
            }
            _ => unreachable!(),
        };
        Ok(Box::new(stage) as Box<dyn Stage>)
    })())
}
impl Stage for Core {
    fn run(&self, layers: &mut Layers, e: &Env, cx: &dyn GenCx) -> Result<(), String> {
        match self {
            Core::Fields(l, assignments) => {
                // Only outputs need grid storage. Each worker reuses one set of
                // locals across its rows, including recipes with many temporaries.
                let chunks: Vec<_> = (0..usize::from(e.h).div_ceil(4))
                    .map(|_| std::sync::OnceLock::new())
                    .collect();
                cx.par_for(usize::from(e.h), 4, &|id, rows| {
                    let start = rows.start * usize::from(e.w);
                    let capacity = rows.len() * usize::from(e.w);
                    let mut columns: Vec<_> = assignments
                        .iter()
                        .enumerate()
                        .filter_map(|(i, a)| {
                            a.out.map(|grid| (i, grid, Vec::with_capacity(capacity)))
                        })
                        .collect();
                    let mut locals = vec![0.; assignments.len()];
                    for y in rows {
                        if cx.cancelled() {
                            return;
                        }
                        for x in 1..=e.w {
                            for (i, a) in assignments.iter().enumerate() {
                                let c = Cell {
                                    locals: &locals[..i],
                                    ..Cell::new(layers, e, *l, i32::from(x), y as i32 + 1)
                                };
                                let v = a.expr.eval(&c);
                                locals[i] = if matches!(a.out, Some(Grid::Mask(_))) {
                                    u8::from(v != 0.) as f32
                                } else {
                                    v
                                };
                            }
                            for (i, _, column) in &mut columns {
                                column.push(locals[*i]);
                            }
                        }
                    }
                    chunks[id]
                        .set((start, columns))
                        .expect("chunk submitted twice");
                });
                check_cancelled(cx)?;
                for chunk in chunks {
                    let (start, columns) = chunk.into_inner().expect("missing fields chunk");
                    for (_, grid, column) in columns {
                        for (row, values) in column.chunks_exact(usize::from(e.w)).enumerate() {
                            check_cancelled(cx)?;
                            let i = start + row * usize::from(e.w);
                            match grid {
                                Grid::Field(id) => layers.field_mut(id)[i..i + values.len()]
                                    .copy_from_slice(values),
                                Grid::Mask(id) => {
                                    for (dest, &v) in layers.mask_mut(id)[i..i + values.len()]
                                        .iter_mut()
                                        .zip(values)
                                    {
                                        *dest = v as u8;
                                    }
                                }
                                _ => unreachable!("validated field output"),
                            }
                        }
                    }
                }
            }
            Core::Smooth(ids, passes, mode) => {
                for id in ids {
                    for _ in 0..*passes {
                        let old = layers.mask(*id);
                        let w = usize::from(e.w);
                        let data = cells(e.w, e.h, 1, cx, |x, y, out| {
                            let i = (y as usize - 1) * w + x as usize - 1;
                            let mut n = 0;
                            if x > 1 {
                                n += old[i - 1];
                            }
                            if x < i32::from(e.w) {
                                n += old[i + 1];
                            }
                            if y > 1 {
                                n += old[i - w];
                            }
                            if y < i32::from(e.h) {
                                n += old[i + w];
                            }
                            out[0] = mode.apply(old[i], n);
                        })?;
                        layers.mask_mut(*id).copy_from_slice(&data);
                    }
                }
            }
            Core::Paint(l, rules) => {
                let data = cells(e.w, e.h, 1, cx, |x, y, out| {
                    let c = Cell::new(layers, e, *l, x, y);
                    out[0] = rules
                        .iter()
                        .find(|(when, _)| when.as_ref().is_none_or(|v| v.eval(&c) != 0.))
                        .map(|r| r.1)
                        .unwrap_or_else(|| {
                            layers.kinds(*l)[(y as usize - 1) * usize::from(e.w) + x as usize - 1]
                        });
                })?;
                layers.kinds_mut(*l).copy_from_slice(&data);
            }
            Core::Point {
                level,
                out,
                count,
                bounds,
            } => {
                let c = Cell::new(layers, e, *level, 1, 1);
                let count = count.eval(&c);
                if !count.is_finite() || count < 0. || count > f32::from(e.w) * f32::from(e.h) {
                    return Err("count outside footprint capacity".into());
                }
                let [xl, xh, yl, yh] = bounds.each_ref().map(|b| b.eval(&c));
                let range = |lo: f32, hi: f32, max: u16, key: &str| -> Result<(u16, u64), String> {
                    if !lo.is_finite() || !hi.is_finite() {
                        return Err(format!("{key}: non-finite point bound"));
                    }
                    let (lo, hi) = (lo.ceil().max(1.), hi.floor().min(f32::from(max)));
                    if lo > hi {
                        return Err(format!("{key}: empty point interval"));
                    }
                    Ok((lo as u16, (hi - lo) as u64 + 1))
                };
                let (x0, nx) = range(xl, xh, e.w, "x")?;
                let (y0, ny) = range(yl, yh, e.h, "y")?;
                let list = layers.sites_mut(*out);
                list.clear();
                for i in 0..count.floor() as u64 {
                    check_cancelled(cx)?;
                    let draw = |axis, n| random::draw(random::stream(e.stream, axis), i, n) as u16;
                    list.push(Site {
                        level: *level,
                        x: x0 + draw(0, nx),
                        y: y0 + draw(1, ny),
                        attrs: [0.; 4],
                    });
                }
            }
        }
        check_cancelled(cx)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum OnFail {
    Report,
    Retry,
    Fail,
}
pub(crate) struct Check {
    pub name: String,
    pub action: OnFail,
    test: Measure,
    min: u32,
    max: u32,
}
enum Measure {
    Count(Count),
    Reached(ListId, Vec<Option<LayerId>>),
    Cells(Level, Expr),
}
impl Check {
    pub fn decode(b: &Node, n: &Names, inline: bool) -> Result<Self, String> {
        let mut allowed = vec![
            "name", "count", "reached", "level", "none", "some", "min", "max", "on_fail",
        ];
        if inline {
            allowed.extend(["stage", "when"]);
        }
        b.keys(&allowed)?;
        let name = b.named("name")?.to_owned();
        let action = match b
            .get("on_fail")
            .map(Node::text)
            .transpose()
            .map_err(|e| format!("on_fail: {e}"))?
        {
            None => OnFail::Report,
            Some("retry") => OnFail::Retry,
            Some("fail") => OnFail::Fail,
            _ => return Err("on_fail: expected retry or fail".into()),
        };
        let choices: Vec<_> = ["count", "reached", "none", "some"]
            .into_iter()
            .filter(|k| b.get(k).is_some())
            .collect();
        let [key] = choices.as_slice() else {
            return Err("expected exactly one of count, reached, none, some".into());
        };
        let mut shape = vec!["name", *key, "on_fail"];
        match *key {
            "count" => shape.extend(["min", "max"]),
            "none" | "some" => shape.extend(["level", "min"]),
            _ => (),
        }
        if inline {
            shape.extend(["stage", "when"]);
        }
        b.keys(&shape)?;
        let test = match *key {
            "count" => Measure::Count(
                Count::resolve(n, b.named("count")?).map_err(|e| format!("count: {e}"))?,
            ),
            "reached" => {
                let list = n
                    .site(b.named("reached")?)
                    .map_err(|e| format!("reached: {e}"))?;
                let masks = (0..n.levels.len())
                    .map(|l| match n.grid(Some(l as Level), "reached") {
                        Ok(Grid::Mask(id)) => Some(id),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                if masks.iter().all(Option::is_none) {
                    return Err("reached: missing reached mask".into());
                }
                Measure::Reached(list, masks)
            }
            _ => {
                let l = level(b, n)?.ok_or("missing key 'level'")?;
                Measure::Cells(
                    l,
                    expression(
                        b.req(key)?,
                        n,
                        &Scope {
                            level: Some(l),
                            locals: &[],
                        },
                        key,
                    )?,
                )
            }
        };
        let bound = |key, default| {
            b.get(key)
                .map(|v| v.integer(u32::MAX))
                .transpose()
                .map(|v| v.unwrap_or(default))
                .map_err(|e| format!("{key}: {e}"))
        };
        let min = bound("min", u32::from(*key == "some"))?;
        let max = bound("max", if *key == "none" { 0 } else { u32::MAX })?;
        if min > max {
            return Err("min exceeds max".into());
        }
        Ok(Self {
            name,
            action,
            test,
            min,
            max,
        })
    }
    pub fn evaluate(
        &self,
        layers: &Layers,
        e: &Env,
        cx: &dyn GenCx,
    ) -> Result<(u32, bool), String> {
        check_cancelled(cx)?;
        let mut reached_all = true;
        let value = match &self.test {
            Measure::Count(c) => c.value(layers),
            Measure::Reached(list, masks) => {
                let sites = layers.sites(*list);
                let mut reached = 0;
                for s in sites {
                    check_cancelled(cx)?;
                    let i = (usize::from(s.y) - 1) * usize::from(e.w) + usize::from(s.x) - 1;
                    if masks[s.level as usize].is_some_and(|id| layers.mask(id)[i] != 0) {
                        reached += 1;
                    }
                }
                reached_all = reached == sites.len() as u32;
                reached
            }
            Measure::Cells(l, expr) => cells(e.w, e.h, 1, cx, |x, y, out| {
                out[0] = u8::from(expr.eval(&Cell::new(layers, e, *l, x, y)) != 0.)
            })?
            .into_iter()
            .map(u32::from)
            .sum(),
        };
        Ok((value, reached_all && (self.min..=self.max).contains(&value)))
    }
}

impl Stage for Check {
    fn run(&self, layers: &mut Layers, e: &Env, cx: &dyn GenCx) -> Result<(), String> {
        let (value, ok) = self.evaluate(layers, e, cx)?;
        if ok || self.action == OnFail::Report {
            Ok(())
        } else {
            Err(format!("check '{}' failed (value {value})", self.name))
        }
    }
}
