use super::*;
use std::fmt::Write;

#[derive(Clone, Copy)]
enum Side {
    N,
    S,
    E,
    W,
}
impl Side {
    fn read(s: &str) -> Result<Self, String> {
        match s {
            "n" => Ok(Self::N),
            "s" => Ok(Self::S),
            "e" => Ok(Self::E),
            "w" => Ok(Self::W),
            _ => Err(format!("sides: unknown side '{s}'")),
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::N => "n",
            Self::S => "s",
            Self::E => "e",
            Self::W => "w",
        }
    }
    fn offset(self) -> (i32, i32) {
        match self {
            Self::N => (0, 1),
            Self::S => (0, -1),
            Self::E => (1, 0),
            Self::W => (-1, 0),
        }
    }
}

enum Source {
    Junction {
        mask: LayerId,
        object: u32,
    },
    Edge {
        from: Vec<Kind>,
        against: Vec<Kind>,
        sides: Vec<Side>,
        object: u32,
    },
    Tag {
        id: LayerId,
        objects: Vec<Option<u32>>,
    },
}
enum Part {
    Text(String),
    Junction,
    Side,
    Tag(LayerId),
}
fn template(mut s: &str, source: &Source, n: &Names, level: Level) -> Result<Vec<Part>, String> {
    let mut parts = vec![];
    while let Some(i) = s.find(['{', '}']) {
        if s.as_bytes()[i] == b'}' {
            return Err("state: unmatched '}'".into());
        }
        if i != 0 {
            parts.push(Part::Text(s[..i].into()));
        }
        let (key, rest) = s[i + 1..]
            .split_once('}')
            .ok_or("state: unclosed placeholder")?;
        parts.push(match key {
            "junction" if matches!(source, Source::Junction { .. }) => Part::Junction,
            "side" if matches!(source, Source::Edge { .. }) => Part::Side,
            _ => Part::Tag(tag(n, level, key).map_err(|e| format!("state: {e}"))?),
        });
        s = rest;
    }
    if !s.is_empty() {
        parts.push(Part::Text(s.into()));
    }
    Ok(parts)
}

struct Light {
    when: Expr,
    range: Expr,
    power: Expr,
    color: String,
    key: u32,
}
struct Decorate {
    level: Level,
    source: Source,
    state: Vec<Part>,
    state_key: u32,
    light: Option<Light>,
}

pub(super) fn decode(b: &Node, n: &Names) -> Result<Box<dyn Stage>, String> {
    let level = level(b, n)?;
    let kind = b.named("kind")?;
    let mut keys = vec!["stage", "when", "level", "kind", "from", "state", "light"];
    let source = match kind {
        "junction" => {
            keys.push("object");
            Source::Junction {
                mask: mask(n, level, b.named("from")?).map_err(|e| format!("from: {e}"))?,
                object: palette(b, "object", n)?,
            }
        }
        "edge" => {
            keys.extend(["object", "against", "sides"]);
            let from = b
                .req("from")?
                .list()?
                .iter()
                .map(|v| n.kind(level, v.text()?))
                .collect::<Result<_, _>>()
                .map_err(|e| format!("from: {e}"))?;
            let name = b.named("against")?;
            let against = n
                .sets
                .get(name)
                .ok_or_else(|| format!("against: unknown set '{name}'"))?
                .iter()
                .filter(|&&(l, _)| l == level)
                .map(|&(_, k)| k)
                .collect();
            let mut sides = vec![];
            for v in b.req("sides")?.list()? {
                let side = Side::read(v.text()?)?;
                if sides.iter().any(|s: &Side| s.label() == side.label()) {
                    return Err("sides: duplicate side".into());
                }
                sides.push(side);
            }
            Source::Edge {
                from,
                against,
                sides,
                object: palette(b, "object", n)?,
            }
        }
        "tag" => {
            keys.push("objects");
            let id = tag(n, level, b.named("from")?).map_err(|e| format!("from: {e}"))?;
            let mut objects = vec![None; n.tag_values[id].len()];
            for (k, v) in b.req("objects")?.entries()? {
                let i = index(&n.tag_values[id], k, "tag value")
                    .map_err(|e| format!("objects: {e}"))?;
                objects[i] = Some(n.palette_id(v.text()?)?);
            }
            Source::Tag { id, objects }
        }
        _ => return Err(format!("kind: unknown decoration '{kind}'")),
    };
    b.keys(&keys)?;
    let light = b
        .get("light")
        .map(|v| -> Result<_, String> {
            v.keys(&["when", "range", "power", "color"])?;
            let locals: &[&str] = if kind == "junction" {
                &["junction"]
            } else {
                &[]
            };
            let param = |k| expr(v.req(k)?, n, level, locals, k);
            Ok(Light {
                when: param("when")?,
                range: param("range")?,
                power: param("power")?,
                color: v.named("color")?.to_owned(),
                key: n.palette_id("light")?,
            })
        })
        .transpose()
        .map_err(|e| format!("light: {e}"))?;
    Ok(Box::new(Decorate {
        level,
        state: template(b.named("state")?, &source, n, level)?,
        source,
        state_key: n.palette_id("icon_state")?,
        light,
    }))
}

fn neighbor(c: &Cell, dx: i32, dy: i32) -> Option<usize> {
    let (x, y) = (c.x + dx, c.y + dy);
    ((1..=i32::from(c.env.w)).contains(&x) && (1..=i32::from(c.env.h)).contains(&y))
        .then(|| cell_index(c.env.w, x as u16, y as u16))
}

// tg's icon_smoothing.dm: N,S,E,W, then NE,SE,SW,NW. A corner joins
// only if the mask also covers both adjoining cardinal neighbors.
fn junction(c: &Cell, grid: &[u8]) -> u8 {
    let on = |dx, dy| neighbor(c, dx, dy).is_some_and(|i| grid[i] != 0);
    let [n, s, e, w] = [on(0, 1), on(0, -1), on(1, 0), on(-1, 0)];
    let bits = [
        n,
        s,
        e,
        w,
        n && e && on(1, 1),
        s && e && on(1, -1),
        s && w && on(-1, -1),
        n && w && on(-1, 1),
    ];
    bits.iter()
        .enumerate()
        .fold(0, |mask, (i, &on)| mask | (u8::from(on) << i))
}

impl Decorate {
    fn row(&self, c: &Cell, i: usize, object: u32, junction: u8, side: &str) -> Placed {
        let mut state = String::new();
        for part in &self.state {
            match part {
                Part::Text(v) => state.push_str(v),
                Part::Junction => write!(state, "{junction}").unwrap(),
                Part::Side => state.push_str(side),
                Part::Tag(id) => {
                    state.push_str(&c.env.names.tag_values[*id][usize::from(c.layers.tag(*id)[i])])
                }
            }
        }
        let mut vars = vec![(self.state_key, Value::Text(state))];
        if let Some(light) = &self.light {
            let cell = Cell {
                locals: &[junction.into()],
                ..*c
            };
            if light.when.eval(&cell) != 0. {
                vars.push((
                    light.key,
                    Value::Light {
                        range: light.range.eval(&cell),
                        power: light.power.eval(&cell),
                        color: light.color.clone(),
                    },
                ));
            }
        }
        Placed {
            level: c.level,
            x: c.x as u16,
            y: c.y as u16,
            name: object,
            vars,
        }
    }
}
impl Stage for Decorate {
    fn run(&self, layers: &mut Layers, e: &Env, cx: &dyn GenCx) -> Result<(), String> {
        let rows = scan_rows(e, cx, |y, out| {
            for x in 1..=e.w {
                let i = cell_index(e.w, x, y);
                let c = Cell::new(layers, e, self.level, x.into(), y.into());
                match &self.source {
                    Source::Junction { mask, object } => {
                        let grid = layers.mask(*mask);
                        if grid[i] != 0 {
                            out.push(self.row(&c, i, *object, junction(&c, grid), ""));
                        }
                    }
                    Source::Edge {
                        from,
                        against,
                        sides,
                        object,
                    } => {
                        let kinds = layers.kinds(self.level);
                        if from.contains(&kinds[i]) {
                            for &side in sides {
                                let (dx, dy) = side.offset();
                                if neighbor(&c, dx, dy)
                                    .is_some_and(|j| against.binary_search(&kinds[j]).is_ok())
                                {
                                    out.push(self.row(&c, i, *object, 0, side.label()));
                                }
                            }
                        }
                    }
                    Source::Tag { id, objects } => {
                        if let Some(object) = objects[usize::from(layers.tag(*id)[i])] {
                            out.push(self.row(&c, i, object, 0, ""));
                        }
                    }
                }
            }
        })?;
        publish(layers.objects_mut(), rows);
        Ok(())
    }
}
