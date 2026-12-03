use super::*;
use std::collections::BTreeMap;

struct Selector {
    biome: Option<LayerId>,
    values: Vec<u16>,
    guard: Option<Expr>,
}
impl Selector {
    fn read(b: &Node, n: &Names, level: Level) -> Result<Self, String> {
        let (biome, values) = match (b.get("kinds"), b.get("biomes")) {
            (Some(k), None) => (
                None,
                k.list()?
                    .iter()
                    .map(|v| n.kind(level, v.text()?))
                    .collect::<Result<_, _>>()?,
            ),
            (None, Some(v)) => {
                let id = tag(n, level, "biome")?;
                (
                    Some(id),
                    v.list()?
                        .iter()
                        .map(|v| index(&n.tag_values[id], v.text()?, "biome").map(|i| i as u16))
                        .collect::<Result<_, _>>()?,
                )
            }
            _ => return Err("expected exactly one of kinds and biomes".into()),
        };
        Ok(Self {
            biome,
            values,
            guard: opt_expr(b, "where", n, level)?,
        })
    }
    fn accepts(&self, c: &Cell, i: usize) -> bool {
        let value = match self.biome {
            Some(id) => u16::from(c.layers.tag(id)[i]),
            None => c.layers.kinds(c.level)[i],
        };
        self.values.contains(&value) && matches(&self.guard, c)
    }
}

fn probability(b: &Node, key: &str, n: &Names, level: Level) -> Result<Expr, String> {
    let v = b.req(key)?;
    if let Node::Num(p) = v
        && !(0.0..=1.0).contains(p)
    {
        return Err(format!("{key}: expected a probability in 0..1"));
    }
    expr(v, n, level, &[], key)
}

enum VarValue {
    Number(Expr),
    Text(String),
}
impl VarValue {
    fn eval(&self, c: &Cell) -> Value {
        match self {
            Self::Number(v) => Value::Num(v.eval(c)),
            Self::Text(s) => Value::Text(s.clone()),
        }
    }
}

struct ScatterRow {
    above: bool,
    threshold: Expr,
    object: u32,
    unless: Option<Expr>,
    group: Option<usize>,
    spacing: u16,
    vars: Vec<(u32, VarValue)>,
}
struct Group {
    cap: usize,
    spacing: u16,
    bucket_size: u16,
}
struct Scatter {
    level: Level,
    guard: Expr,
    hashed: bool,
    groups: Vec<Group>,
    tables: Vec<(Selector, std::ops::Range<usize>)>,
    rows: Vec<ScatterRow>,
}

fn spacing(b: &Node) -> Result<u16, String> {
    b.get("spacing")
        .map(|v| v.integer(u16::MAX.into()))
        .transpose()
        .map(|v| v.unwrap_or(0) as u16)
        .map_err(|e| format!("spacing: {e}"))
}

fn scatter_row(
    b: &Node,
    n: &Names,
    level: Level,
    ids: &BTreeMap<String, usize>,
    groups: &mut Vec<Group>,
) -> Result<ScatterRow, String> {
    b.keys(&[
        "below", "above", "place", "group", "spacing", "arg", "vars", "unless",
    ])?;
    let (above, key) = match (b.get("above"), b.get("below")) {
        (Some(_), None) => (true, "above"),
        (None, Some(_)) => (false, "below"),
        _ => return Err("expected exactly one of below and above".into()),
    };
    let mut gap = spacing(b)?;
    let group = if let Some(v) = b.get("group") {
        let name = v.text()?;
        let id = *ids
            .get(name)
            .ok_or_else(|| format!("group: unknown '{name}'"))?;
        gap = gap.max(groups[id].spacing);
        groups[id].bucket_size = groups[id].bucket_size.max(gap);
        Some(id)
    } else if gap > 0 {
        groups.push(Group {
            cap: usize::MAX,
            spacing: gap,
            bucket_size: gap,
        });
        Some(groups.len() - 1)
    } else {
        None
    };
    let mut vars = vec![];
    if let Some(v) = b.get("arg") {
        vars.push((
            n.palette_id("arg")?,
            VarValue::Number(expr(v, n, level, &[], "arg")?),
        ));
    }
    if let Some(v) = b.get("vars") {
        for (k, value) in v.entries()? {
            if k == "arg" && b.get("arg").is_some() {
                return Err("vars.arg duplicates arg".into());
            }
            let val = match value {
                Node::Text(s) => VarValue::Text(s.clone()),
                Node::Map(_) => {
                    value.keys(&["expr"])?;
                    VarValue::Number(expr(value.req("expr")?, n, level, &[], k)?)
                }
                _ => VarValue::Number(expr(value, n, level, &[], k)?),
            };
            vars.push((n.palette_id(k)?, val));
        }
    }
    Ok(ScatterRow {
        above,
        threshold: probability(b, key, n, level)?,
        object: palette(b, "place", n)?,
        unless: opt_expr(b, "unless", n, level)?,
        group,
        spacing: gap,
        vars,
    })
}

pub(super) fn scatter(b: &Node, n: &Names) -> Result<Box<dyn Stage>, String> {
    b.keys(&[
        "stage", "when", "level", "where", "order", "groups", "tables",
    ])?;
    let level = level(b, n)?;
    let hashed = match b.named("order")? {
        "hashed" => true,
        "scan" => false,
        s => return Err(format!("order: unknown '{s}'")),
    };
    let mut groups = vec![];
    let mut ids = BTreeMap::new();
    if let Some(defs) = b.get("groups") {
        for (name, def) in defs.entries()? {
            def.keys(&["cap", "spacing"])
                .map_err(|e| format!("groups.{name}: {e}"))?;
            ids.insert(name.clone(), groups.len());
            groups.push(Group {
                cap: def
                    .req("cap")?
                    .integer(u32::MAX)
                    .map_err(|e| format!("groups.{name}.cap: {e}"))? as usize,
                spacing: spacing(def)?,
                bucket_size: 0,
            });
        }
    }
    let mut rows = vec![];
    let mut tables = vec![];
    for (i, t) in b.req("tables")?.list()?.iter().enumerate() {
        let mut read = || -> Result<_, String> {
            t.keys(&["kinds", "biomes", "where", "rows"])?;
            let start = rows.len();
            for (j, r) in t.req("rows")?.list()?.iter().enumerate() {
                rows.push(
                    scatter_row(r, n, level, &ids, &mut groups)
                        .map_err(|e| format!("rows[{}]: {e}", j + 1))?,
                );
            }
            Ok((Selector::read(t, n, level)?, start..rows.len()))
        };
        tables.push(read().map_err(|e| format!("tables[{}]: {e}", i + 1))?);
    }
    Ok(Box::new(Scatter {
        level,
        guard: expr(b.req("where")?, n, level, &[], "where")?,
        hashed,
        groups,
        tables,
        rows,
    }))
}

#[derive(Default)]
struct Accepted {
    count: usize,
    buckets: BTreeMap<(u16, u16), Vec<(u16, u16)>>,
}
impl Accepted {
    fn insert(&mut self, group: &Group, gap: u16, x: u16, y: u16) -> bool {
        if self.count == group.cap {
            return false;
        }
        if group.bucket_size > 0 {
            let bx = x / group.bucket_size;
            let by = y / group.bucket_size;
            for ny in by.saturating_sub(1)..=by.saturating_add(1) {
                for nx in bx.saturating_sub(1)..=bx.saturating_add(1) {
                    if self.buckets.get(&(nx, ny)).is_some_and(|pts| {
                        pts.iter().any(|&(px, py)| {
                            u64::from(x.abs_diff(px)).pow(2) + u64::from(y.abs_diff(py)).pow(2)
                                < u64::from(gap).pow(2)
                        })
                    }) {
                        return false;
                    }
                }
            }
            self.buckets.entry((bx, by)).or_default().push((x, y));
        }
        self.count += 1;
        true
    }
}

impl Stage for Scatter {
    fn run(&self, layers: &mut Layers, e: &Env, cx: &dyn GenCx) -> Result<(), String> {
        let order = random::stream(e.stream, 1);
        let mut candidates = scan_rows(e, cx, |y, out| {
            for x in 1..=e.w {
                let c = Cell::new(layers, e, self.level, x.into(), y.into());
                if self.guard.eval(&c) == 0. {
                    continue;
                }
                let i = cell_index(e.w, x, y);
                let pick = roll(e.stream, i);
                // The first matching range owns this roll, including a vetoed row.
                let selected = self
                    .tables
                    .iter()
                    .filter(|(t, _)| t.accepts(&c, i))
                    .flat_map(|(_, rs)| rs.clone())
                    .find(|&r| {
                        let row = &self.rows[r];
                        let limit = row.threshold.eval(&c);
                        if row.above {
                            pick > limit
                        } else {
                            pick < limit
                        }
                    });
                if let Some(r) = selected
                    && !self.rows[r]
                        .unless
                        .as_ref()
                        .is_some_and(|u| u.eval(&c) != 0.)
                {
                    let rank = if self.hashed {
                        random::draw(order, i as u64, u64::MAX)
                    } else {
                        0
                    };
                    out.push((rank, y, x, r));
                }
            }
        })?;
        if self.hashed {
            candidates.sort_unstable();
        }
        let mut accepted: Vec<_> = self.groups.iter().map(|_| Accepted::default()).collect();
        let mut plans = vec![];
        for (_, y, x, r) in candidates {
            check(cx)?;
            let row = &self.rows[r];
            if let Some(g) = row.group
                && !accepted[g].insert(&self.groups[g], row.spacing, x, y)
            {
                continue;
            }
            let c = Cell::new(layers, e, self.level, x.into(), y.into());
            plans.push(Placed {
                level: self.level,
                x,
                y,
                name: row.object,
                vars: row.vars.iter().map(|(key, v)| (*key, v.eval(&c))).collect(),
            });
        }
        publish(layers.objects_mut(), plans);
        Ok(())
    }
}

struct FaunaTable {
    selector: Selector,
    default: u32,
    rows: Vec<(Expr, u32)>,
}
struct Fauna {
    level: Level,
    guard: Expr,
    step: [u16; 2],
    chance: Expr,
    cap: usize,
    tables: Vec<FaunaTable>,
}

pub(super) fn fauna(b: &Node, n: &Names) -> Result<Box<dyn Stage>, String> {
    b.keys(&[
        "stage", "when", "level", "where", "step", "chance", "cap", "tables",
    ])?;
    let level = level(b, n)?;
    let mut tables = vec![];
    for (i, t) in b.req("tables")?.list()?.iter().enumerate() {
        let read = || -> Result<_, String> {
            t.keys(&["kinds", "biomes", "where", "default", "rows"])?;
            let mut rows = vec![];
            for (j, r) in t.req("rows")?.list()?.iter().enumerate() {
                let read = || -> Result<_, String> {
                    r.keys(&["below", "mob"])?;
                    Ok((probability(r, "below", n, level)?, palette(r, "mob", n)?))
                };
                rows.push(read().map_err(|e| format!("rows[{}]: {e}", j + 1))?);
            }
            Ok(FaunaTable {
                selector: Selector::read(t, n, level)?,
                default: palette(t, "default", n)?,
                rows,
            })
        };
        tables.push(read().map_err(|e| format!("tables[{}]: {e}", i + 1))?);
    }
    Ok(Box::new(Fauna {
        level,
        guard: expr(b.req("where")?, n, level, &[], "where")?,
        step: positive_pair(b.req("step")?, "step")?,
        chance: probability(b, "chance", n, level)?,
        cap: b
            .req("cap")?
            .integer(u32::MAX)
            .map_err(|e| format!("cap: {e}"))? as usize,
        tables,
    }))
}

impl Stage for Fauna {
    fn run(&self, layers: &mut Layers, e: &Env, cx: &dyn GenCx) -> Result<(), String> {
        let species = random::stream(e.stream, 1);
        let [dx, dy] = self.step;
        let mut mobs = vec![];
        for y in (1..=e.h).step_by(dy.into()) {
            check(cx)?;
            for x in (1..=e.w).step_by(dx.into()) {
                if mobs.len() == self.cap {
                    break;
                }
                let i = cell_index(e.w, x, y);
                let c = Cell::new(layers, e, self.level, x.into(), y.into());
                if self.guard.eval(&c) == 0. || roll(e.stream, i) >= self.chance.eval(&c) {
                    continue;
                }
                if let Some(t) = self.tables.iter().find(|t| t.selector.accepts(&c, i)) {
                    let pick = roll(species, i);
                    let name = t
                        .rows
                        .iter()
                        .find(|(p, _)| pick < p.eval(&c))
                        .map_or(t.default, |&(_, m)| m);
                    mobs.push(Placed {
                        level: self.level,
                        x,
                        y,
                        name,
                        vars: vec![],
                    });
                }
            }
            if mobs.len() == self.cap {
                break;
            }
        }
        publish(layers.mobs_mut(), mobs);
        Ok(())
    }
}
