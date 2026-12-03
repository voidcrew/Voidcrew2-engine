use super::*;

pub(super) const MISSED: &str = "landmarks_missed";

struct Region {
    x: Option<[Expr; 2]>,
    y: Option<[Expr; 2]>,
    step: [u16; 2],
}
struct Pad {
    name: u32,
    level: Level,
    reserved: LayerId,
    size: [u16; 2],
    spacing: u16,
    region: Region,
    at: Option<ListId>,
    require: Option<Expr>,
}
struct Landmarks(Vec<Pad>);

pub(super) fn decode(b: &Node, n: &Names) -> Result<Box<dyn Stage>, String> {
    b.keys(&["stage", "when", "pads"])?;
    let mut pads = vec![];
    for (i, p) in b.req("pads")?.list()?.iter().enumerate() {
        let read = || -> Result<_, String> {
            p.keys(&[
                "name", "level", "region", "at", "require", "spacing", "reserve", "prefab",
            ])?;
            let level = level(p, n)?;
            // The bridge looks pads up by their declared name. DM binds each name to its prefab.
            palette(p, "prefab", n)?;
            let at = p
                .get("at")
                .map(|v| n.site(v.text()?))
                .transpose()
                .map_err(|e| format!("at: {e}"))?;
            let mut region = Region {
                x: None,
                y: None,
                step: [1, 1],
            };
            if let Some(r) = p.get("region") {
                if at.is_some() {
                    return Err("at and region are mutually exclusive".into());
                }
                r.keys(&["x", "y", "step"])?;
                let axis = |key| {
                    r.get(key)
                        .map(|v| -> Result<_, String> {
                            let [lo, hi] = pair(v, key)?;
                            Ok([expr(lo, n, level, &[], key)?, expr(hi, n, level, &[], key)?])
                        })
                        .transpose()
                };
                region.x = axis("x")?;
                region.y = axis("y")?;
                if let Some(step) = r.get("step") {
                    region.step = positive_pair(step, "step")?;
                }
            }
            Ok(Pad {
                name: palette(p, "name", n)?,
                level,
                reserved: mask(n, level, "reserved")?,
                size: positive_pair(p.req("reserve")?, "reserve")?,
                spacing: p
                    .get("spacing")
                    .map(|v| v.integer(u16::MAX.into()))
                    .transpose()
                    .map_err(|e| format!("spacing: {e}"))?
                    .unwrap_or(0) as u16,
                region,
                at,
                require: opt_expr(p, "require", n, level)?,
            })
        };
        pads.push(read().map_err(|e| format!("pads[{}]: {e}", i + 1))?);
    }
    Ok(Box::new(Landmarks(pads)))
}

impl Pad {
    // The anchor is the center. An even extent has one extra cell on the low side.
    fn bounds(&self, site: Site, e: &Env) -> Option<(u16, u16, u16, u16)> {
        let [w, h] = self.size.map(i32::from);
        let (x, y) = (i32::from(site.x) - w / 2, i32::from(site.y) - h / 2);
        let (right, top) = (x + w - 1, y + h - 1);
        (x >= 1 && y >= 1 && right <= e.w.into() && top <= e.h.into()).then_some((
            x as u16,
            y as u16,
            right as u16,
            top as u16,
        ))
    }
    fn fits(&self, site: Site, l: &Layers, e: &Env, cx: &dyn GenCx) -> Result<bool, String> {
        if site.level != self.level {
            return Ok(false);
        }
        let Some((x0, y0, x1, y1)) = self.bounds(site, e) else {
            return Ok(false);
        };
        if l.pads().iter().any(|(_, p)| {
            p.level == self.level && p.x.abs_diff(site.x).max(p.y.abs_diff(site.y)) < self.spacing
        }) {
            return Ok(false);
        }
        let grid = l.mask(self.reserved);
        for y in y0..=y1 {
            check(cx)?;
            if grid[cell_index(e.w, x0, y)..=cell_index(e.w, x1, y)]
                .iter()
                .any(|&v| v != 0)
            {
                return Ok(false);
            }
        }
        // require is a center predicate: all()/any() in the recipe choose its footprint.
        Ok(matches(
            &self.require,
            &Cell::new(l, e, self.level, site.x.into(), site.y.into()),
        ))
    }
    fn find(&self, l: &Layers, e: &Env, cx: &dyn GenCx) -> Result<Option<Site>, String> {
        if let Some(list) = self.at {
            for &site in l.sites(list) {
                check(cx)?;
                if self.fits(site, l, e, cx)? {
                    return Ok(Some(site));
                }
            }
            return Ok(None);
        }
        let c = Cell::new(l, e, self.level, 1, 1);
        let axis = |bounds: &Option<[Expr; 2]>, limit: u16| {
            let (lo, hi) = bounds.as_ref().map_or((1, i32::from(limit)), |[a, b]| {
                (a.eval(&c).ceil() as i32, b.eval(&c).floor() as i32)
            });
            lo.max(1)..=hi.min(limit.into())
        };
        let xs = axis(&self.region.x, e.w);
        for y in axis(&self.region.y, e.h).step_by(self.region.step[1].into()) {
            check(cx)?;
            for x in xs.clone().step_by(self.region.step[0].into()) {
                let site = Site {
                    level: self.level,
                    x: x as u16,
                    y: y as u16,
                    attrs: [0.; 4],
                };
                if self.fits(site, l, e, cx)? {
                    return Ok(Some(site));
                }
            }
        }
        Ok(None)
    }
}

impl Stage for Landmarks {
    fn run(&self, l: &mut Layers, e: &Env, cx: &dyn GenCx) -> Result<(), String> {
        let mut missed = vec![];
        let original_len = l.pads().len();
        let mut marked = vec![];
        let result = self.0.iter().try_for_each(|pad| -> Result<(), String> {
            check(cx)?;
            if let Some(site) = pad.find(l, e, cx)? {
                let (x0, y0, x1, y1) = pad.bounds(site, e).unwrap();
                marked.push((pad.reserved, x0, y0, x1, y1));
                let grid = l.mask_mut(pad.reserved);
                for y in y0..=y1 {
                    check(cx)?;
                    grid[cell_index(e.w, x0, y)..=cell_index(e.w, x1, y)].fill(1);
                }
                l.pads_mut().push((pad.name, site));
            } else {
                missed.push(e.names.palette[pad.name as usize].as_str());
            }
            Ok(())
        });
        if let Err(error) = result {
            // Every box was empty at selection. Undo even a partially marked box.
            for (mask, x0, y0, x1, y1) in marked {
                let grid = l.mask_mut(mask);
                for y in y0..=y1 {
                    grid[cell_index(e.w, x0, y)..=cell_index(e.w, x1, y)].fill(0);
                }
            }
            l.pads_mut().truncate(original_len);
            return Err(error);
        }
        l.pads_mut().sort_by_key(|(_, s)| (s.level, s.y, s.x));
        if !missed.is_empty() {
            if let Ok(id) = e.names.counter(MISSED) {
                l.bump(id, missed.len() as u32);
            }
            eprintln!(
                "recipe landmarks: {} missed ({})",
                missed.len(),
                missed.join(", ")
            );
        }
        Ok(())
    }
}
