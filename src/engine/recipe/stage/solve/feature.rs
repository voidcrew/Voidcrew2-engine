use super::*;

/// The four site payload slots are named by the source list. Bind feature lets once per site.
struct Feature {
    list: ListId,
    attrs: usize,
    programs: Vec<Result<Program, String>>,
}
struct Program {
    lets: Vec<Expr>,
    steps: Vec<Step>,
}
enum Step {
    Grid(Box<GridStep>),
    Site {
        list: ListId,
        level: Level,
        at: [Expr; 2],
        when: Option<Expr>,
    },
    Count(CounterId),
    Group {
        when: Option<Expr>,
        steps: Vec<Step>,
    },
}
struct GridStep {
    level: Level,
    rect: [Expr; 4],
    margin: Option<Expr>,
    clamp: [Option<[Expr; 2]>; 2],
    with: Vec<Expr>,
    when: Option<Expr>,
    write: Write,
}
enum Write {
    Paint(Vec<(Option<Expr>, Kind)>),
    Tag(Vec<(LayerId, Expr, usize)>),
    Mask(LayerId, Expr),
}
enum Change {
    Kind(Kind),
    Tag(LayerId, u8),
    Mask(LayerId, u8),
}

pub(super) fn decode(b: &Node, n: &Names) -> Result<Box<dyn Stage>, String> {
    b.keys(&["stage", "when", "for", "attrs", "let", "steps"])?;
    let list = n.site(b.named("for")?)?;
    let mut attrs = vec![];
    if let Some(a) = b.get("attrs") {
        for v in a.list()? {
            let name = v.text()?;
            if attrs.contains(&name) || attrs.len() == 4 {
                return Err("attrs: expected up to four distinct names".into());
            }
            attrs.push(name);
        }
    }
    // Site lists may contain more than one level. Resolve unqualified expressions
    // against each possible anchor level, then choose once per actual site.
    let programs = (0..n.levels.len())
        .map(|l| {
            let mut locals = attrs.clone();
            let lets = bindings(b.get("let"), n, Some(l as Level), &mut locals)?;
            let steps = steps(b.req("steps")?, n, l as Level, &locals)?;
            Ok(Program { lets, steps })
        })
        .collect::<Vec<Result<_, String>>>();
    if programs.iter().all(Result::is_err) {
        return Err(programs.into_iter().next().unwrap().err().unwrap());
    }
    Ok(Box::new(Feature {
        list,
        attrs: attrs.len(),
        programs,
    }))
}
fn steps<'a>(
    v: &'a Node,
    n: &Names,
    anchor: Level,
    locals: &[&'a str],
) -> Result<Vec<Step>, String> {
    v.list()?
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let mut entries = v.entries()?;
            let (kind, b) = entries.next().ok_or("empty step")?;
            if entries.next().is_some() {
                return Err("expected one operation per feature step".into());
            }
            let decode = || {
                Ok(match kind.as_str() {
                    "count" => Step::Count(n.counter(b.text()?)?),
                    "group" => {
                        b.keys(&["when", "steps"])?;
                        Step::Group {
                            when: optional_expr(b, "when", n, Some(anchor), locals)?,
                            steps: steps(b.req("steps")?, n, anchor, locals)?,
                        }
                    }
                    "site" => {
                        b.keys(&["list", "level", "at", "when"])?;
                        let level = n.level(b.named("level")?)?;
                        Step::Site {
                            list: n.site(b.named("list")?)?,
                            level,
                            at: expr_array(b.req("at")?, n, Some(level), locals)?,
                            when: optional_expr(b, "when", n, Some(level), locals)?,
                        }
                    }
                    "paint" | "tag" | "mask" => {
                        Step::Grid(Box::new(GridStep::decode(kind, b, n, anchor, locals)?))
                    }
                    _ => return Err(format!("unknown step '{kind}'")),
                })
            };
            decode().map_err(|e: String| format!("steps[{}].{kind}: {e}", i + 1))
        })
        .collect()
}
impl GridStep {
    fn decode<'a>(
        kind: &str,
        b: &'a Node,
        n: &Names,
        anchor: Level,
        locals: &[&'a str],
    ) -> Result<Self, String> {
        let mut keys = vec!["level", "box", "margin", "clamp", "with", "when", "set"];
        match kind {
            "paint" => keys.push("rules"),
            "mask" => keys.push("mask"),
            _ => {}
        }
        b.keys(&keys)?;
        let level = if kind == "mask" && b.get("level").is_none() {
            anchor
        } else {
            n.level(b.named("level")?)?
        };
        let l = Some(level);
        let rect = expr_array(b.req("box")?, n, l, locals)?;
        let margin = optional_expr(b, "margin", n, l, locals)?;
        let mut clamp = [None, None];
        if let Some(c) = b.get("clamp") {
            if margin.is_some() {
                return Err("margin and clamp are exclusive".into());
            }
            c.keys(&["x", "y"])?;
            for (i, key) in ["x", "y"].iter().enumerate() {
                clamp[i] = c
                    .get(key)
                    .map(|v| expr_array(v, n, l, locals))
                    .transpose()?;
            }
        }
        let mut locals = locals.to_vec();
        let with = bindings(b.get("with"), n, l, &mut locals)?;
        let when = optional_expr(b, "when", n, l, &locals)?;
        let write = match kind {
            "paint" => {
                let mut rules = Vec::new();
                if let Some(rs) = b.get("rules") {
                    if b.get("set").is_some() {
                        return Err("set and rules are exclusive".into());
                    }
                    for r in rs.list()? {
                        r.keys(&["when", "set"])?;
                        rules.push((
                            optional_expr(r, "when", n, l, &locals)?,
                            n.kind(level, r.named("set")?)?,
                        ));
                    }
                } else {
                    rules.push((None, n.kind(level, b.named("set")?)?));
                }
                Write::Paint(rules)
            }
            "tag" => {
                let mut tags = vec![];
                for (name, v) in b.req("set")?.entries()? {
                    let Grid::Tag(id) = n.grid(l, name)? else {
                        return Err(format!("{name}: expected tag"));
                    };
                    tags.push((id, expression(v, n, l, &locals)?, n.tag_values[id].len()));
                }
                Write::Tag(tags)
            }
            _ => Write::Mask(
                mask(n, l, b.named("mask")?)?,
                expression(b.req("set")?, n, l, &locals)?,
            ),
        };
        Ok(Self {
            level,
            rect,
            margin,
            clamp,
            with,
            when,
            write,
        })
    }
    fn changes(&self, base: &Cell, cx: &dyn GenCx) -> Result<Vec<(usize, Change)>, String> {
        let base = Cell {
            level: self.level,
            ..*base
        };
        let [dx0, dy0, dx1, dy1] = self.rect.each_ref().map(|v| v.eval(&base) as i32);
        let limits = |axis: usize, len: u16| {
            let m = self
                .margin
                .as_ref()
                .map_or(0, |e| e.eval(&base) as i32)
                .max(0);
            let [lo, hi] = self.clamp[axis]
                .as_ref()
                .map(|a| a.each_ref().map(|v| v.eval(&base) as i32))
                .unwrap_or([1i32.saturating_add(m), i32::from(len) - m]);
            [lo.max(1), hi.min(len.into())]
        };
        let [xl, xh] = limits(0, base.env.w);
        let [yl, yh] = limits(1, base.env.h);
        let mut changes = vec![];
        let mut values = base.locals.to_vec();
        for y in base.y.saturating_add(dy0).max(yl)..=base.y.saturating_add(dy1).min(yh) {
            check(cx)?;
            for x in base.x.saturating_add(dx0).max(xl)..=base.x.saturating_add(dx1).min(xh) {
                let c = Cell { x, y, ..base };
                values.truncate(base.locals.len());
                bind(&self.with, &c, &mut values);
                let c = Cell {
                    locals: &values,
                    ..c
                };
                if !holds(&self.when, &c) {
                    continue;
                }
                let i = index(base.env.w, base.env.h, x, y).unwrap();
                match &self.write {
                    Write::Paint(rs) => {
                        if let Some((_, k)) = rs.iter().find(|(when, _)| holds(when, &c)) {
                            changes.push((i, Change::Kind(*k)));
                        }
                    }
                    Write::Tag(tags) => {
                        for (id, e, len) in tags {
                            let v = e.eval(&c);
                            if !(v >= 0. && v < *len as f32 && v.fract() == 0.) {
                                return Err(format!("invalid tag value {v} at ({x},{y})"));
                            }
                            changes.push((i, Change::Tag(*id, v as u8)));
                        }
                    }
                    Write::Mask(id, e) => {
                        changes.push((i, Change::Mask(*id, u8::from(e.eval(&c) != 0.))))
                    }
                }
            }
        }
        Ok(changes)
    }
}
fn at_site<'a>(s: Site, l: &'a Layers, e: &'a Env, locals: &'a [f32]) -> Cell<'a> {
    let (x, y) = (i32::from(s.x), i32::from(s.y));
    Cell {
        locals,
        anchor: Some((x, y)),
        ..Cell::new(l, e, s.level, x, y)
    }
}
fn apply(
    steps: &[Step],
    s: Site,
    l: &mut Layers,
    e: &Env,
    locals: &[f32],
    cx: &dyn GenCx,
) -> Result<(), String> {
    for step in steps {
        check(cx)?;
        let c = at_site(s, l, e, locals);
        match step {
            Step::Grid(g) => {
                // Collect only the affected box. All grids, including multiple
                // tag assignments, stay at their pre-step values during evaluation.
                for (i, v) in g.changes(&c, cx)? {
                    match v {
                        Change::Kind(k) => l.kinds_mut(g.level)[i] = k,
                        Change::Tag(id, k) => l.tag_mut(id)[i] = k,
                        Change::Mask(id, k) => l.mask_mut(id)[i] = k,
                    }
                }
            }
            Step::Count(id) => l.bump(*id, 1),
            Step::Group { when, steps } => {
                if holds(when, &c) {
                    apply(steps, s, l, e, locals, cx)?;
                }
            }
            Step::Site {
                list,
                level,
                at,
                when,
            } => {
                let c = Cell { level: *level, ..c };
                if holds(when, &c) {
                    let [dx, dy] = at.each_ref().map(|a| a.eval(&c) as i32);
                    let (x, y) = (c.x.saturating_add(dx), c.y.saturating_add(dy));
                    if index(e.w, e.h, x, y).is_some() {
                        l.sites_mut(*list).push(Site {
                            level: *level,
                            x: x as u16,
                            y: y as u16,
                            attrs: [0.; 4],
                        });
                    }
                }
            }
        }
    }
    Ok(())
}
impl Stage for Feature {
    fn run(&self, l: &mut Layers, e: &Env, cx: &dyn GenCx) -> Result<(), String> {
        check(cx)?;
        for i in 0..l.sites(self.list).len() {
            check(cx)?;
            let s = l.sites(self.list)[i];
            let p = self.programs[usize::from(s.level)]
                .as_ref()
                .map_err(Clone::clone)?;
            let mut locals = s.attrs[..self.attrs].to_vec();
            bind(&p.lets, &at_site(s, l, e, &[]), &mut locals);
            apply(&p.steps, s, l, e, &locals, cx)?;
        }
        Ok(())
    }
}
