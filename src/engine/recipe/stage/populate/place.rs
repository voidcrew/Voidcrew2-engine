use super::*;

struct Place {
    list: ListId,
    level: Option<Level>,
    connector: bool,
    object: u32,
    direction: Option<(u32, Value)>,
    offsets: Vec<[i16; 2]>,
}

fn direction(name: &str) -> Result<f32, String> {
    match name {
        "north" => Ok(1.),
        "south" => Ok(2.),
        "east" => Ok(4.),
        "west" => Ok(8.),
        "northeast" => Ok(5.),
        "southeast" => Ok(6.),
        "northwest" => Ok(9.),
        "southwest" => Ok(10.),
        _ => Err(format!("connector.dir: unknown direction '{name}'")),
    }
}

pub(super) fn decode(b: &Node, n: &Names) -> Result<Box<dyn Stage>, String> {
    b.keys(&[
        "stage",
        "when",
        "at",
        "level",
        "offsets",
        "object",
        "connector",
    ])?;
    let list = n.site(b.named("at")?).map_err(|e| format!("at: {e}"))?;
    let (object, direction, connector, level) = match (b.get("connector"), b.get("object")) {
        (Some(v), None) => {
            if b.get("level").is_some() {
                return Err("level: connector uses the site level".into());
            }
            let name = v.text()?;
            let def = n
                .connectors
                .get(name)
                .ok_or_else(|| format!("connector: unknown '{name}'"))?;
            let dir = def.dir.as_deref().map(direction).transpose()?;
            let key = n.palette_id("dir")?;
            (def.object, dir.map(|v| (key, Value::Num(v))), true, None)
        }
        (None, Some(_)) => (palette(b, "object", n)?, None, false, Some(level(b, n)?)),
        _ => return Err("expected exactly one of connector and object".into()),
    };
    let mut offsets = vec![];
    if let Some(v) = b.get("offsets") {
        let offset = |v: &Node| match v {
            Node::Num(d)
                if d.fract() == 0. && (f64::from(i16::MIN)..=f64::from(i16::MAX)).contains(d) =>
            {
                Ok(*d as i16)
            }
            _ => Err("offsets: expected signed integer offset".to_string()),
        };
        for v in v.list()? {
            let [x, y] = pair(v, "offsets")?;
            offsets.push([offset(x)?, offset(y)?]);
        }
    } else {
        offsets.push([0, 0]);
    }
    Ok(Box::new(Place {
        list,
        level,
        connector,
        object,
        direction,
        offsets,
    }))
}

impl Stage for Place {
    fn run(&self, l: &mut Layers, e: &Env, cx: &dyn GenCx) -> Result<(), String> {
        let mut rows = vec![];
        check(cx)?;
        for s in l.sites(self.list) {
            for &[dx, dy] in &self.offsets {
                check(cx)?;
                let (x, y) = (
                    i32::from(s.x) + i32::from(dx),
                    i32::from(s.y) + i32::from(dy),
                );
                if (1..=e.w.into()).contains(&x) && (1..=e.h.into()).contains(&y) {
                    rows.push(Placed {
                        level: self.level.unwrap_or(s.level),
                        x: x as u16,
                        y: y as u16,
                        name: self.object,
                        vars: self.direction.iter().cloned().collect(),
                    });
                }
            }
        }
        publish(
            if self.connector {
                l.connectors_mut()
            } else {
                l.objects_mut()
            },
            rows,
        );
        Ok(())
    }
}
