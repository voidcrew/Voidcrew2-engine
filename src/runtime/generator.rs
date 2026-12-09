//! `generator()` and the `/generator` datum (opcode 0x15e MakeGenerator, `Rand()`).
//!
//! As in BYOND, `/generator` is a DM type from the built-in stddef code: its `New`
//! runs `MakeGenerator(type, rand, A, B)` and keeps the result, a native generator
//! value (tag `BINOBJ`), in `_binobj`; `Rand()` is the `Rand` opcode on that value.
//! `"[G]"` and `"[G._binobj]"` both print the generator's description.
//!
//! Behaviour comes from the DM reference (`/proc/generator`) and dd.exe probes
//! (tests/probes_diff/generator). The draw order and formulas were measured in dd.exe
//! itself: after `rand_seed(s)`, `G.Rand()` is compared with plain `rand()` draws from
//! the same seed, so every formula here consumes the VM's one random stream in the
//! order dd.exe does.
//!
//! * a value from `A..B` is `(B - A) * t + A`, where the fraction `t` is:
//!   UNIFORM `r`; NORMAL `sigmoid(sqrt(2) * erfinv(2r - 1))` with Winitzki's erfinv
//!   approximation (a = 0.147), which reproduces dd.exe to float precision; LINEAR and
//!   SQUARE the inverse CDF of a density proportional to |x| (or x^2) over the sorted
//!   range, with dd.exe's own handling of a range that crosses zero (`linear`, `square`;
//!   Fugue's model/particles.cpp has the same curves for the client side).
//! * `num` always draws once, even when `A == B`.
//! * `vector` lerps both ends by one fraction, distributed over max(|A|)..max(|B|);
//!   `box` draws each axis in x, y, z order and skips an axis whose ends are equal.
//! * `circle` / `sphere`: the radius is drawn first (no draw when `A == B`), then a
//!   direction from components `2r - 1`; a candidate outside the unit disc/ball (or
//!   within 0.0001 of its centre) drops its first component and draws one more (a
//!   sliding window), until one lands inside.
//! * `square` / `cube`: the half-size is drawn first (no draw when `A == B`), then one
//!   draw picks a side (4) or a face (6) and its fractional part is one coordinate; a
//!   cube draws one more for the second face coordinate.
//! * `color` lerps channels (truncated) or the 20 colour-matrix values.

use super::state::{Frame, Val, Vector, Vm, VEC_TAG};

/// The value tag of a native generator (BYOND's binobj tag).
pub(crate) const BINOBJ: u8 = 0x45;

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Kind {
    /// A non-text type: dd.exe makes a generator that prints as "" and returns `rand()`.
    Blank,
    Num,
    Vector,
    Box,
    Color,
    Circle,
    Sphere,
    Square,
    Cube,
}

#[derive(Clone)]
pub(crate) enum End {
    Num(f32),
    Vec { c: [f32; 3], dim: u8 },
    /// `#rrggbb[aa]` as written, plus its channels.
    Rgba { text: String, rgba: [u8; 4] },
    Matrix([f32; 20]),
}

#[derive(Clone)]
pub(crate) struct Generator {
    pub(crate) kind: Kind,
    pub(crate) a: End,
    pub(crate) b: End,
    pub(crate) dist: u8,
}

const DIST_NAMES: [&str; 4] = ["UNIFORM_RAND", "NORMAL_RAND", "LINEAR_RAND", "SQUARE_RAND"];

const IDENTITY: [f32; 20] = [
    1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0,
];

/// Winitzki's closed-form approximation of erf^-1 (a = 0.147).
fn erfinv(x: f32) -> f32 {
    let a = 0.147f32;
    let l = (1.0 - x * x).ln();
    let first = 2.0 / (std::f32::consts::PI * a) + l / 2.0;
    ((first * first - l / a).sqrt() - first).sqrt().copysign(x)
}

/// LINEAR_RAND: density proportional to |x| over the sorted range. A range that
/// crosses zero picks a side with weight lo^2 : hi^2, and the positive side's fraction
/// is measured from zero although the caller lerps from the range's low end (dd.exe,
/// generator T19).
fn linear(u: f32, lo: f32, hi: f32) -> f32 {
    let (lo, hi) = if hi < lo { (hi, lo) } else { (lo, hi) };
    let span = hi - lo;
    if span < 0.0001 {
        return u;
    }
    if lo < 0.0 {
        if hi <= 0.0 {
            return 1.0 - linear(1.0 - u, -hi, -lo);
        }
        let w = lo * lo / (hi * hi + lo * lo);
        if u < w {
            return 1.0 - linear(1.0 - u / w, 0.0, -lo);
        }
        let u = (u - w) / (1.0 - w);
        if hi < 0.0001 {
            return u;
        }
        return (hi * hi * u).sqrt() / hi;
    }
    (((hi * hi - lo * lo) * u + lo * lo).sqrt() - lo) / span
}

/// SQUARE_RAND: density proportional to x^2. On a range that crosses zero the split
/// weight keeps lo^3's sign, so it is negative: the draw always lands on the positive
/// side, and a symmetric range divides by zero and gives NaN (dd.exe, generator T20, T21).
fn square(u: f32, lo: f32, hi: f32) -> f32 {
    let (mut lo, hi) = if hi < lo { (hi, lo) } else { (lo, hi) };
    if hi - lo < 0.0001 {
        return u;
    }
    let mut u = u;
    let hi3 = hi * hi * hi;
    let mut lo3 = 0.0;
    if lo >= 0.0 {
        lo3 = lo * lo * lo;
    } else {
        if hi <= 0.0 {
            return 1.0 - square(1.0 - u, -hi, -lo);
        }
        let neg = lo * lo * lo;
        let w = neg / (hi3 + neg);
        if u < w {
            return 1.0 - square(1.0 - u / w, 0.0, -lo);
        }
        lo = 0.0;
        u = (u - w) / (1.0 - w);
        if hi < 0.0001 {
            return u;
        }
    }
    (((hi3 - lo3) * u + lo3).cbrt() - lo) / (hi - lo)
}

impl Generator {
    /// The fraction of the way from `lo` to `hi` for one uniform draw `u`.
    fn fraction(dist: u8, u: f32, lo: f32, hi: f32) -> f32 {
        match dist {
            1 => {
                if u <= 0.0 {
                    return 0.0;
                }
                if u >= 1.0 {
                    return 1.0;
                }
                let z = std::f32::consts::SQRT_2 * erfinv(2.0 * u - 1.0);
                1.0 / (1.0 + (-z).exp())
            }
            2 => linear(u, lo, hi),
            3 => square(u, lo, hi),
            _ => u,
        }
    }
}

/// The largest of a vector end's |x|, |y|, |z|: the range a vector generator's
/// distribution works over (generator T25).
fn max_abs(c: &[f32; 3]) -> f32 {
    c.iter().fold(0.0f32, |m, v| m.max(v.abs()))
}

impl Vm<'_> {
    fn gen_number(&self, v: Val) -> f32 {
        if v.tag == 0x2A { v.as_f32() } else { 0.0 }
    }

    fn gen_vector(&self, f: &Frame, v: Val) -> Result<End, String> {
        match v.tag {
            0x00 => Ok(End::Vec { c: [0.0; 3], dim: 2 }),
            VEC_TAG => {
                let vec = self.world.vectors.borrow().get(v.data as usize).copied().ok_or("expected vector or list")?;
                Ok(End::Vec { c: [vec.x, vec.y, vec.z], dim: vec.dim.max(2) })
            }
            0x28 => {
                let items = f.lists().items(v.data);
                let mut c = [0.0; 3];
                for (slot, item) in c.iter_mut().zip(&items) {
                    *slot = self.gen_number(*item);
                }
                Ok(End::Vec { c, dim: if items.len() >= 3 { 3 } else { 2 } })
            }
            _ => Err("expected vector or list".into()),
        }
    }

    fn gen_color(&self, f: &Frame, v: Val) -> Result<End, String> {
        match v.tag {
            0x00 => Ok(End::Rgba { text: "#ffffff".into(), rgba: [255; 4] }),
            0x06 => {
                let text = self.string_of(v.data);
                let (rgb, alpha) = super::colors::parse(&text).ok_or("bad color value")?;
                let [_, r, g, b] = rgb.to_be_bytes();
                let a = alpha.unwrap_or(255);
                let text = if alpha.is_some() {
                    format!("#{r:02x}{g:02x}{b:02x}{a:02x}")
                } else {
                    format!("#{r:02x}{g:02x}{b:02x}")
                };
                Ok(End::Rgba { text, rgba: [r, g, b, a] })
            }
            0x28 => {
                let items: Vec<f32> = f.lists().items(v.data).iter().map(|item| self.gen_number(*item)).collect();
                let mut m = IDENTITY;
                match items.len() {
                    9 | 12 => {
                        for (i, value) in items.iter().enumerate() {
                            let (row, col) = (i / 3, i % 3);
                            m[if row == 3 { 16 } else { row * 4 } + col] = *value;
                        }
                    }
                    16 | 20 => m[..items.len()].copy_from_slice(&items),
                    _ => return Err("bad color value".into()),
                }
                Ok(End::Matrix(m))
            }
            // dd.exe reads a number or a vector as the identity colour matrix.
            _ => Ok(End::Matrix(IDENTITY)),
        }
    }

    /// Opcode 0x15e `MakeGenerator(type, rand, A, B)`: a native generator value.
    /// `/generator/New` passes its arguments in that order. A generator value as the
    /// type copies it (the operator procs build `new /generator(_binobj + x)`).
    pub(crate) fn make_generator(&self, f: &Frame, stack_args: &[Val]) -> Result<Val, String> {
        let raw = |i: usize| stack_args.get(i).copied().unwrap_or_else(Val::null);
        if raw(0).tag == BINOBJ {
            return Ok(raw(0));
        }
        let args = [raw(0), raw(2), raw(3), raw(1)];
        let arg = |i: usize| args[i];
        let kind = if arg(0).tag == 0x06 {
            let name = self.string_of(arg(0).data);
            match name.as_str() {
                "num" => Kind::Num,
                "vector" => Kind::Vector,
                "box" => Kind::Box,
                "color" => Kind::Color,
                "circle" => Kind::Circle,
                "sphere" => Kind::Sphere,
                "square" => Kind::Square,
                "cube" => Kind::Cube,
                _ => return Err(format!("unknown generator type {name}")),
            }
        } else {
            Kind::Blank
        };
        let (a, b) = match kind {
            Kind::Blank => (End::Num(0.0), End::Num(0.0)),
            Kind::Vector | Kind::Box => (self.gen_vector(f, arg(1))?, self.gen_vector(f, arg(2))?),
            Kind::Color => {
                let (a, b) = (self.gen_color(f, arg(1))?, self.gen_color(f, arg(2))?);
                // One matrix end makes both ends matrices.
                match (&a, &b) {
                    (End::Matrix(_), End::Rgba { rgba, .. }) => (a.clone(), End::Matrix(rgba_matrix(*rgba))),
                    (End::Rgba { rgba, .. }, End::Matrix(_)) => (End::Matrix(rgba_matrix(*rgba)), b.clone()),
                    _ => (a, b),
                }
            }
            _ => (End::Num(self.gen_number(arg(1))), End::Num(self.gen_number(arg(2)))),
        };
        let dist = arg(3).as_f32();
        let dist = if arg(3).tag == 0x2A && (1.0..=3.0).contains(&dist) && dist.fract() == 0.0 { dist as u8 } else { 0 };
        // Each call makes a distinct value: dd.exe compares two generators made from the
        // same arguments as different (generator T27), so they are not interned.
        let mut generators = self.generators.borrow_mut();
        let id = generators.len() as u32;
        generators.push(Generator { kind, a, b, dist });
        Ok(Val { tag: BINOBJ, data: id })
    }

    pub(crate) fn generator_of(&self, value: Val) -> Option<Generator> {
        let value = self.generator_value(value)?;
        self.generators.borrow().get(value.data as usize).cloned()
    }

    pub(crate) fn export_generator(&self, id: u32) -> Option<serde_json::Value> {
        let g = self.generators.borrow().get(id as usize).cloned()?;
        let kind = match g.kind {
            Kind::Blank => "blank",
            Kind::Num => "num",
            Kind::Vector => "vector",
            Kind::Box => "box",
            Kind::Color => "color",
            Kind::Circle => "circle",
            Kind::Sphere => "sphere",
            Kind::Square => "square",
            Kind::Cube => "cube",
        };
        let enc_end = |e: &End| match e {
            End::Num(x) => serde_json::json!(["n", x.to_bits()]),
            End::Vec { c, dim } => serde_json::json!(["v", dim, c[0].to_bits(), c[1].to_bits(), c[2].to_bits()]),
            End::Rgba { text, rgba } => serde_json::json!(["c", text, rgba[0], rgba[1], rgba[2], rgba[3]]),
            End::Matrix(m) => serde_json::json!(["m", m.iter().map(|x| x.to_bits()).collect::<Vec<_>>()]),
        };
        Some(serde_json::json!([kind, enc_end(&g.a), enc_end(&g.b), g.dist]))
    }

    pub(crate) fn import_generator(&self, j: &serde_json::Value) -> Option<Val> {
        let arr = j.as_array()?;
        let kind = match arr.first()?.as_str()? {
            "blank" => Kind::Blank,
            "num" => Kind::Num,
            "vector" => Kind::Vector,
            "box" => Kind::Box,
            "color" => Kind::Color,
            "circle" => Kind::Circle,
            "sphere" => Kind::Sphere,
            "square" => Kind::Square,
            "cube" => Kind::Cube,
            _ => return None,
        };
        let dec_end = |v: &serde_json::Value| -> Option<End> {
            let e = v.as_array()?;
            match e.first()?.as_str()? {
                "n" => Some(End::Num(f32::from_bits(e.get(1)?.as_u64()? as u32))),
                "v" => Some(End::Vec {
                    dim: e.get(1)?.as_u64()? as u8,
                    c: [
                        f32::from_bits(e.get(2)?.as_u64()? as u32),
                        f32::from_bits(e.get(3)?.as_u64()? as u32),
                        f32::from_bits(e.get(4)?.as_u64()? as u32),
                    ],
                }),
                "c" => Some(End::Rgba {
                    text: e.get(1)?.as_str()?.to_owned(),
                    rgba: [
                        e.get(2)?.as_u64()? as u8,
                        e.get(3)?.as_u64()? as u8,
                        e.get(4)?.as_u64()? as u8,
                        e.get(5)?.as_u64()? as u8,
                    ],
                }),
                "m" => {
                    let items = e.get(1)?.as_array()?;
                    if items.len() != 20 {
                        return None;
                    }
                    let mut m = [0.0f32; 20];
                    for (slot, item) in m.iter_mut().zip(items) {
                        *slot = f32::from_bits(item.as_u64()? as u32);
                    }
                    Some(End::Matrix(m))
                }
                _ => None,
            }
        };
        let a = dec_end(arr.get(1)?)?;
        let b = dec_end(arr.get(2)?)?;
        let dist = arr.get(3)?.as_u64()? as u8;
        let mut generators = self.generators.borrow_mut();
        let id = generators.len() as u32;
        generators.push(Generator { kind, a, b, dist });
        Some(Val { tag: BINOBJ, data: id })
    }

    /// True when `class` is /generator or derives from it.
    pub(crate) fn class_is_generator(&self, class: u32) -> bool {
        let mut class = class;
        for _ in 0..64 {
            if self.class_paths.get(class as usize).is_some_and(|p| p == "/generator") {
                return true;
            }
            let Some(&parent) = self.world.class_parents.get(class as usize) else { break };
            if parent == class || parent == 0xFFFF {
                break;
            }
            class = parent;
        }
        false
    }

    /// The native generator a value stands for: a generator value itself, or the
    /// `_binobj` of a /generator datum (or a subtype's). The Rand opcode takes either
    /// (OPCODES.md 0x022; generator T28).
    pub(crate) fn generator_value(&self, value: Val) -> Option<Val> {
        match value.tag {
            BINOBJ => Some(value),
            0x29 => {
                let class = self.heap().allocated_class(value.data)?;
                if !self.class_is_generator(class) {
                    return None;
                }
                self.field_by_name(value, "_binobj").filter(|inner| inner.tag == BINOBJ)
            }
            _ => None,
        }
    }

    fn gen_num_text(&self, x: f32) -> String {
        self.render_val(&Val::num(x))
    }

    fn end_text(&self, end: &End) -> String {
        match end {
            End::Num(x) => self.gen_num_text(*x),
            End::Vec { c, .. } => format!(
                "list({},{},{})",
                self.gen_num_text(c[0]),
                self.gen_num_text(c[1]),
                self.gen_num_text(c[2])
            ),
            End::Rgba { text, .. } => format!("\"{text}\""),
            End::Matrix(m) => {
                let rows: Vec<String> = m
                    .chunks(4)
                    .map(|row| row.iter().map(|x| self.gen_num_text(*x)).collect::<Vec<_>>().join(", "))
                    .collect();
                format!("list({})", rows.join(","))
            }
        }
    }

    /// `"[G]"`: `generator("num", 1, 2, UNIFORM_RAND)`. dd.exe prints a colour
    /// generator's first end twice; a non-text type prints as "".
    pub(crate) fn generator_text(&self, value: Val) -> Option<String> {
        let g = self.generator_of(value)?;
        let name = match g.kind {
            Kind::Blank => return Some(String::new()),
            Kind::Num => "num",
            Kind::Vector => "vector",
            Kind::Box => "box",
            Kind::Color => "color",
            Kind::Circle => "circle",
            Kind::Sphere => "sphere",
            Kind::Square => "square",
            Kind::Cube => "cube",
        };
        let second = if g.kind == Kind::Color { &g.a } else { &g.b };
        Some(format!(
            "generator(\"{name}\", {}, {}, {})",
            self.end_text(&g.a),
            self.end_text(second),
            DIST_NAMES[g.dist as usize]
        ))
    }

    fn push_gen_vector(&self, dim: u8, c: [f32; 3]) -> Val {
        let mut vecs = self.world.vectors.borrow_mut();
        let id = vecs.len() as u32;
        vecs.push(Vector { dim, x: c[0], y: c[1], z: c[2] });
        Val { tag: VEC_TAG, data: id }
    }

    /// One value from `lo..hi` with the generator's distribution (one draw).
    fn gen_draw(&self, dist: u8, lo: f32, hi: f32) -> f32 {
        (hi - lo) * Generator::fraction(dist, self.next_rand(), lo, hi) + lo
    }

    /// The radius (or half-size) of a shape generator: `a` itself when `a == b`,
    /// which spends no draw (generator T23, T24).
    fn gen_radius(&self, dist: u8, a: f32, b: f32) -> f32 {
        if a == b { a } else { self.gen_draw(dist, a, b) }
    }

    /// The `Rand` opcode on a generator value (`/generator/proc/Rand`).
    pub(crate) fn generator_rand(&self, f: &Frame, value: Val) -> Option<Val> {
        let g = self.generator_of(value)?;
        let number = |end: &End| if let End::Num(x) = end { *x } else { 0.0 };
        let (a, b) = (number(&g.a), number(&g.b));
        Some(match g.kind {
            Kind::Blank => Val::num(self.next_rand()),
            Kind::Num => Val::num(self.gen_draw(g.dist, a, b)),
            Kind::Vector | Kind::Box => {
                let (End::Vec { c: ca, dim: da }, End::Vec { c: cb, dim: db }) = (&g.a, &g.b) else {
                    return Some(Val::null());
                };
                let dim = (*da).max(*db);
                let mut out = [0.0f32; 3];
                if g.kind == Kind::Vector {
                    let t = Generator::fraction(g.dist, self.next_rand(), max_abs(ca), max_abs(cb));
                    for i in 0..3 {
                        out[i] = ca[i] + (cb[i] - ca[i]) * t;
                    }
                } else {
                    // An axis whose ends are equal spends no draw (generator T22).
                    for i in 0..3 {
                        out[i] = if ca[i] == cb[i] { ca[i] } else { self.gen_draw(g.dist, ca[i], cb[i]) };
                    }
                }
                self.push_gen_vector(dim, out)
            }
            Kind::Circle | Kind::Sphere => {
                let radius = self.gen_radius(g.dist, a, b);
                let n = if g.kind == Kind::Circle { 2 } else { 3 };
                let mut window: Vec<f32> = (0..n).map(|_| 2.0 * self.next_rand() - 1.0).collect();
                loop {
                    let length = window.iter().map(|c| c * c).sum::<f32>().sqrt();
                    if (0.0001..=1.0).contains(&length) {
                        let mut out = [0.0f32; 3];
                        for (slot, c) in out.iter_mut().zip(&window) {
                            *slot = c * radius / length;
                        }
                        break self.push_gen_vector(n as u8, out);
                    }
                    window.remove(0);
                    window.push(2.0 * self.next_rand() - 1.0);
                }
            }
            Kind::Square => {
                let m = self.gen_radius(g.dist, a, b);
                let p = self.next_rand() * 4.0;
                let side = (p as usize).min(3);
                let s = 2.0 * (p - side as f32) - 1.0;
                let [x, y] = [[s, -1.0], [-s, 1.0], [1.0, s], [-1.0, -s]][side];
                self.push_gen_vector(2, [x * m, y * m, 0.0])
            }
            Kind::Cube => {
                let m = self.gen_radius(g.dist, a, b);
                let p = self.next_rand() * 6.0;
                let face = (p as usize).min(5);
                let s = 2.0 * (p - face as f32) - 1.0;
                let u = 2.0 * self.next_rand() - 1.0;
                let c = [
                    [s, u, 1.0],
                    [-s, -u, -1.0],
                    [s, 1.0, u],
                    [-s, -1.0, -u],
                    [1.0, u, s],
                    [-1.0, -u, -s],
                ][face];
                self.push_gen_vector(3, [c[0] * m, c[1] * m, c[2] * m])
            }
            Kind::Color => {
                let t = Generator::fraction(g.dist, self.next_rand(), 0.0, 1.0);
                match (&g.a, &g.b) {
                    (End::Rgba { rgba: x, .. }, End::Rgba { rgba: y, .. }) => {
                        let c: Vec<u8> = (0..4)
                            .map(|i| (f32::from(x[i]) + (f32::from(y[i]) - f32::from(x[i])) * t) as u8)
                            .collect();
                        let text = if c[3] == 255 {
                            format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2])
                        } else {
                            format!("#{:02x}{:02x}{:02x}{:02x}", c[0], c[1], c[2], c[3])
                        };
                        Val { tag: 0x06, data: self.alloc_string(text) }
                    }
                    (End::Matrix(x), End::Matrix(y)) => {
                        let items = (0..20).map(|i| Val::num(x[i] + (y[i] - x[i]) * t)).collect();
                        Val { tag: 0x28, data: f.push_list(items) }
                    }
                    _ => Val::null(),
                }
            }
        })
    }
}

/// A colour as the matrix that maps white to it.
fn rgba_matrix(rgba: [u8; 4]) -> [f32; 20] {
    let mut m = [0.0; 20];
    for i in 0..4 {
        m[i * 5] = f32::from(rgba[i]) / 255.0;
    }
    m
}

#[cfg(test)]
mod tests {
    use super::Generator;

    fn value(dist: u8, a: f32, b: f32, u: f32) -> f32 {
        (b - a) * Generator::fraction(dist, u, a, b) + a
    }

    #[test]
    fn same_sign_linear_and_square_follow_the_measured_curves() {
        // dd.exe: generator("num", 10, 20, LINEAR_RAND) after rand() = 0.191519439 gives 12.5481405.
        assert!((value(2, 10.0, 20.0, 0.191_519_44) - 12.548_14).abs() < 1e-3);
        // SQUARE_RAND over 10..20 gives 13.2773485.
        assert!((value(3, 10.0, 20.0, 0.191_519_44) - 13.277_349).abs() < 1e-3);
        // LINEAR_RAND from 20 down to 10 mirrors the curve: r = 0.0103741288 gives 19.8455811.
        assert!((value(2, 20.0, 10.0, 0.010_374_129) - 19.845_58).abs() < 1e-3);
        // Negative ranges: -20..-10 SQUARE_RAND, r = 0.41702199, gives -17.191431.
        assert!((value(3, -20.0, -10.0, 0.417_022) + 17.191_431).abs() < 1e-3);
    }

    #[test]
    fn ranges_crossing_zero() {
        // LINEAR over -10..10 splits at w = 0.5; above it the fraction is sqrt((u - w) / (1 - w)).
        assert!((Generator::fraction(2, 0.75, -10.0, 10.0) - 0.5f32.sqrt()).abs() < 1e-6);
        // Below it: 1 - linear(1 - u / w, 0, 10) = 1 - sqrt(1 - u / w).
        assert!((Generator::fraction(2, 0.25, -10.0, 10.0) - (1.0 - 0.5f32.sqrt())).abs() < 1e-6);
        // SQUARE over -10..20: w = -1000 / 7000, so u is rescaled onto the positive side.
        let w = -1000.0f32 / 7000.0;
        let u = (0.3 - w) / (1.0 - w);
        assert!((Generator::fraction(3, 0.3, -10.0, 20.0) - (8000.0 * u).cbrt() / 20.0).abs() < 1e-5);
        // A symmetric SQUARE range divides by zero.
        assert!(Generator::fraction(3, 0.3, -10.0, 10.0).is_nan());
    }

    #[test]
    fn normal_matches_dd_to_float_precision() {
        // dd.exe: generator("num", 10, 20, NORMAL_RAND) after rand() = 0.0103741288 gives 10.9027071.
        assert!((value(1, 10.0, 20.0, 0.010_374_129) - 10.902_707).abs() < 1e-3);
        assert!((value(1, 10.0, 20.0, 0.967_029_8) - 18.627_411).abs() < 1e-3);
    }
}
