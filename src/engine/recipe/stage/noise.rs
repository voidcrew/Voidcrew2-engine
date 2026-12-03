use super::super::{
    doc::{Grid, Names, Node},
    seam::*,
};
use super::rows::{cells, check_cancelled};
use crate::engine::{jobs::GenCx, random};

// The classic planet implementation keeps Lattice private to its parent. Load
// that source behind a local adapter until the classic package exports it.
#[path = "../../planet/noise.rs"]
mod classic;

#[derive(Clone, Copy)]
struct Octave {
    period: f32,
    weight: f32,
}
pub(super) struct Noise {
    out: LayerId,
    gradient: bool,
    domain: u64,
    octaves: Vec<Octave>,
    warp: Option<(f32, f32)>,
}
fn positive(body: &Node, key: &str) -> Result<f32, String> {
    let v = body.number(key)?;
    if v > 0. {
        Ok(v)
    } else {
        Err(format!("{key} must be positive"))
    }
}
impl Noise {
    pub fn decode(b: &Node, n: &Names) -> Result<Self, String> {
        b.keys(&[
            "stage", "when", "out", "level", "type", "stream", "octaves", "warp",
        ])?;
        let l = super::core::level(b, n)?;
        let Grid::Field(out) = n
            .grid(l, b.named("out")?)
            .map_err(|e| format!("out: {e}"))?
        else {
            return Err("out: expected a field".into());
        };
        let gradient = match b.named("type")? {
            "gradient" => true,
            "value" => false,
            s => return Err(format!("type: unknown noise '{s}'")),
        };
        let domain = b
            .req("stream")?
            .integer(u32::MAX)
            .map_err(|e| format!("stream: {e}"))? as u64;
        let mut octaves = vec![];
        for row in b.items("octaves")? {
            row.keys(&["period", "weight"])
                .map_err(|e| format!("octaves: {e}"))?;
            let weight = row.number("weight")?;
            if weight < 0. {
                return Err("octaves.weight must be nonnegative".into());
            }
            octaves.push(Octave {
                period: positive(row, "period")?,
                weight,
            });
        }
        let sum: f32 = octaves.iter().map(|o| o.weight).sum();
        if !sum.is_finite() || sum <= 0. {
            return Err("octaves: weights must have a finite positive sum".into());
        }
        for o in &mut octaves {
            o.weight /= sum;
        }
        let warp = b
            .get("warp")
            .map(|v| -> Result<_, String> {
                v.keys(&["period", "amp"])?;
                Ok((positive(v, "period")?, v.number("amp")?))
            })
            .transpose()?;
        Ok(Self {
            out,
            gradient,
            domain,
            octaves,
            warp,
        })
    }
}

// Value noise assigns an independent value to each octave corner. Gradient
// noise and both warp components use the existing classic gradient lattice.
fn value(seed: u64, x: f64, y: f64) -> f32 {
    let (ix, iy) = (x.floor() as i64, y.floor() as i64);
    let fade = |t: f32| t * t * (3. - 2. * t);
    let (tx, ty) = (fade((x - x.floor()) as f32), fade((y - y.floor()) as f32));
    let corner = |x: i64, y: i64| {
        classic::draw(random::stream(seed, x as u64), y as u64, 1 << 24) as f32 / 16777216.
    };
    let lerp = |a: f32, b: f32, t: f32| a + (b - a) * t;
    let row = |y| lerp(corner(ix, y), corner(ix.wrapping_add(1), y), tx);
    lerp(row(iy), row(iy.wrapping_add(1)), ty)
}
impl Stage for Noise {
    fn run(&self, layers: &mut Layers, e: &Env<'_>, cx: &dyn GenCx) -> Result<(), String> {
        use classic::{Field, Lattice};
        let seed = random::stream(e.stream, self.domain);
        let warp = self
            .warp
            .map(|(period, amp)| {
                Lattice::build(e.w, e.h, period, random::stream(seed, 0), false, cx).map(|lat| (lat, amp))
            })
            .transpose()?;
        let mut octaves = vec![];
        for (i, o) in self.octaves.iter().enumerate() {
            let stream = random::stream(seed, 1 + i as u64);
            let lattice = if self.gradient {
                Some(Lattice::build(e.w, e.h, o.period, stream, false, cx)?)
            } else {
                None
            };
            octaves.push((o, stream, lattice));
        }
        let field = cells(e.w, e.h, 1, cx, |x, y, out| {
            let (x, y) = (x - 1, y - 1);
            let (wx, wy) = warp.as_ref().map_or((0., 0.), |(lat, amp)| {
                (
                    (lat.sample(Field::Heat, x, y) * 2. - 1.) * amp,
                    (lat.sample(Field::Humidity, x, y) * 2. - 1.) * amp,
                )
            });
            let (x, y) = (f64::from(x) + f64::from(wx), f64::from(y) + f64::from(wy));
            out[0] = octaves
                .iter()
                .map(|(o, stream, lat)| {
                    let v = if let Some(lat) = lat {
                        let (x, y) = (
                            x.clamp(0., f64::from(e.w - 1)),
                            y.clamp(0., f64::from(e.h - 1)),
                        );
                        let (ix, iy) = (x as i32, y as i32);
                        let (tx, ty) = (x.fract() as f32, y.fract() as f32);
                        let row = |y| {
                            let a = lat.sample(Field::Heat, ix, y);
                            a + (lat.sample(Field::Heat, ix + 1, y) - a) * tx
                        };
                        let a = row(iy);
                        a + (row(iy + 1) - a) * ty
                    } else {
                        value(*stream, x / f64::from(o.period), y / f64::from(o.period))
                    };
                    v * o.weight
                })
                .sum::<f32>();
        })?;
        layers.field_mut(self.out).copy_from_slice(&field);
        Ok(())
    }
}
