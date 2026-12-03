use super::*;
use crate::engine::random;
use std::sync::Mutex;

enum Order {
    Scan,
    Best,
    Shuffled,
}
struct Sites {
    level: Level,
    out: ListId,
    append: bool,
    region: [Option<[Expr; 2]>; 2],
    step: [usize; 2],
    with: Vec<Expr>,
    require: Expr,
    score: Option<Expr>,
    attrs: Vec<Expr>,
    order: Order,
    max: Expr,
    tries: usize,
    spacing: Vec<f32>,
    others: Vec<(ListId, f32)>,
}
fn distance(n: &Node) -> Result<f32, String> {
    let d = n.num()?;
    if d < 0. {
        return Err("spacing must be non-negative".into());
    }
    Ok(d)
}
pub(super) fn decode(b: &Node, n: &Names) -> Result<Box<dyn Stage>, String> {
    b.keys(&[
        "stage",
        "when",
        "out",
        "append",
        "level",
        "region",
        "with",
        "require",
        "score",
        "select",
        "ties",
        "tries",
        "max",
        "spacing",
        "connector",
        "attrs",
    ])?;
    let level = n.level(b.named("level")?)?;
    if let Some(v) = b.get("connector") {
        let name = v.text()?;
        if !n.connectors.contains_key(name) {
            return Err(format!("connector: unknown connector '{name}'"));
        }
    }
    let l = Some(level);
    let order = match b.named("select")? {
        "best" => Order::Best,
        "scan" => Order::Scan,
        "shuffled" => Order::Shuffled,
        v => return Err(format!("select: unknown order '{v}'")),
    };
    if let Some(v) = b.get("ties") {
        if v.text()? != "scan" {
            return Err("ties: expected scan".into());
        }
    }
    let mut region = [None, None];
    let mut step = [1, 1];
    if let Some(r) = b.get("region") {
        r.keys(&["x", "y", "step"])?;
        for (i, axis) in ["x", "y"].iter().enumerate() {
            region[i] = r.get(axis).map(|v| expr_array(v, n, l, &[])).transpose()?;
        }
        if let Some(v) = r.get("step") {
            for (i, v) in array::<2>(v)?.iter().enumerate() {
                step[i] = v.integer(u16::MAX.into())? as usize;
                if step[i] == 0 {
                    return Err("region.step must be positive".into());
                }
            }
        }
    }
    let mut locals = Vec::new();
    let with = bindings(b.get("with"), n, l, &mut locals)?;
    let mut attrs = Vec::new();
    if let Some(v) = b.get("attrs") {
        let mut keys = Vec::new();
        for row in v.list()? {
            let [k, v] = array(row)?;
            let key = k.text()?;
            if keys.len() == 4 || keys.contains(&key) {
                return Err("attrs: expected up to four distinct names".into());
            }
            keys.push(key);
            attrs.push(expression(v, n, l, &locals)?);
        }
    }
    let mut spacing = vec![0.];
    let mut others = Vec::new();
    if let Some(v) = b.get("spacing") {
        v.keys(&["self", "lists"])?;
        if let Some(v) = v.get("self") {
            spacing = match v {
                Node::List(_) => array::<2>(v)?
                    .iter()
                    .map(distance)
                    .collect::<Result<_, _>>()?,
                _ => vec![distance(v)?],
            };
            if spacing.len() == 2 && spacing[1] > spacing[0] {
                return Err("spacing.self: second pass must be relaxed".into());
            }
        }
        if let Some(lists) = v.get("lists") {
            for (k, v) in lists.entries()? {
                others.push((n.site(k)?, distance(v)?));
            }
        }
    }
    Ok(Box::new(Sites {
        level,
        out: n.site(b.named("out")?)?,
        append: b
            .get("append")
            .map(|v| v.integer(1))
            .transpose()?
            .unwrap_or(0)
            != 0,
        region,
        step,
        with,
        require: expression(b.req("require")?, n, l, &locals)?,
        score: optional_expr(b, "score", n, l, &locals)?,
        attrs,
        order,
        max: expression(b.req("max")?, n, l, &[])?,
        tries: b
            .get("tries")
            .map(|v| v.integer(u32::MAX))
            .transpose()?
            .map_or(usize::MAX, |i| i as usize),
        spacing,
        others,
    }))
}
struct Candidate {
    index: usize,
    score: f32,
    site: Site,
}
impl Stage for Sites {
    fn run(&self, layers: &mut Layers, env: &Env, cx: &dyn GenCx) -> Result<(), String> {
        check(cx)?;
        let origin = Cell::new(layers, env, self.level, 1, 1);
        let max = self.max.eval(&origin) as usize;
        let axis = |i: usize, limit: u16| {
            let [min, max] = self.region[i]
                .as_ref()
                .map(|v| v.each_ref().map(|e| e.eval(&origin) as i32))
                .unwrap_or([1, limit.into()]);
            // Preserve the stride's origin when the requested range starts off-map.
            let first = i64::from(min)
                + (((1i64 - i64::from(min)).max(0) + self.step[i] as i64 - 1)
                    / self.step[i] as i64)
                    * self.step[i] as i64;
            (first..=i64::from(max.min(limit.into())))
                .step_by(self.step[i])
                .map(|v| v as i32)
                .collect::<Vec<_>>()
        };
        let xs = axis(0, env.w);
        let ys = axis(1, env.h);
        let mut positions = Vec::new();
        for &y in &ys {
            check(cx)?;
            positions.extend(xs.iter().map(|&x| index(env.w, env.h, x, y).unwrap()));
        }
        if matches!(self.order, Order::Shuffled) {
            positions.sort_by_cached_key(|&i| (random::draw(env.stream, i as u64, u64::MAX), i));
        }
        positions.truncate(self.tries);
        const CHUNK: usize = 256;
        let chunks: Vec<_> = (0..positions.len().div_ceil(CHUNK))
            .map(|_| Mutex::new(Vec::new()))
            .collect();
        cx.par_for(positions.len(), CHUNK, &|chunk, range| {
            let mut found = Vec::new();
            let mut values = Vec::with_capacity(self.with.len());
            for &i in &positions[range] {
                if cx.cancelled() {
                    break;
                }
                let (x, y) = xy(env.w, i);
                let c = Cell::new(layers, env, self.level, x, y);
                values.clear();
                bind(&self.with, &c, &mut values);
                let c = Cell {
                    locals: &values,
                    ..c
                };
                if self.require.eval(&c) == 0. {
                    continue;
                }
                let mut attrs = [0.; 4];
                for (v, e) in attrs.iter_mut().zip(&self.attrs) {
                    *v = e.eval(&c);
                }
                found.push(Candidate {
                    index: i,
                    score: self.score.as_ref().map_or(0., |e| e.eval(&c)),
                    site: Site {
                        level: self.level,
                        x: x as u16,
                        y: y as u16,
                        attrs,
                    },
                });
            }
            *chunks[chunk].lock().unwrap() = found;
        });
        check(cx)?;
        let mut candidates: Vec<_> = chunks
            .into_iter()
            .flat_map(|s| s.into_inner().unwrap())
            .collect();
        if matches!(self.order, Order::Best) {
            candidates
                .sort_unstable_by(|a, b| b.score.total_cmp(&a.score).then(a.index.cmp(&b.index)));
        }
        let mut picks = if self.append {
            layers.sites(self.out).to_vec()
        } else {
            Vec::new()
        };
        let initial = picks.len();
        for &d in &self.spacing {
            for c in &candidates {
                check(cx)?;
                if picks.len() - initial >= max {
                    break;
                }
                let far = |site: &Site, dist: f32| {
                    let a = (i32::from(c.site.x), i32::from(c.site.y));
                    let b = (i32::from(site.x), i32::from(site.y));
                    (squared(a, b) as f64) >= f64::from(dist).powi(2)
                };
                if picks.iter().any(|s| {
                    (s.level == self.level && s.x == c.site.x && s.y == c.site.y) || !far(s, d)
                }) {
                    continue;
                }
                if self
                    .others
                    .iter()
                    .any(|&(id, d)| layers.sites(id).iter().any(|s| !far(s, d)))
                {
                    continue;
                }
                picks.push(c.site);
            }
        }
        *layers.sites_mut(self.out) = picks;
        Ok(())
    }
}
