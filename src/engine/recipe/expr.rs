//! A flat arena of resolved operations. Evaluation borrows the arena, including when
//! a neighbourhood predicate is evaluated at several different coordinates.
use super::{
    doc::{Grid, index},
    seam::*,
};
use crate::engine::random;

pub(crate) struct Scope<'a> {
    pub level: Option<Level>,
    pub locals: &'a [&'a str],
}
#[derive(Clone, Copy)]
pub(crate) struct Cell<'a> {
    pub layers: &'a Layers,
    pub env: &'a Env<'a>,
    pub level: Level,
    pub x: i32,
    pub y: i32,
    pub anchor: Option<(i32, i32)>,
    pub locals: &'a [f32],
    pub kinds_override: Option<(Level, &'a [Kind])>,
}
impl<'a> Cell<'a> {
    pub fn new(layers: &'a Layers, env: &'a Env<'a>, level: Level, x: i32, y: i32) -> Self {
        Self {
            layers,
            env,
            level,
            x,
            y,
            anchor: None,
            locals: &[],
            kinds_override: None,
        }
    }
    fn offset(&self, x: i32, y: i32) -> Self {
        Self {
            x: self.x.saturating_add(x),
            y: self.y.saturating_add(y),
            ..*self
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Var {
    X,
    Y,
    W,
    H,
    Edge,
    Band,
    Seed,
    Area,
    Ax,
    Ay,
    Dx,
    Dy,
}
#[derive(Debug, Clone, Copy, PartialEq)]
enum Bin {
    Or,
    And,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Add,
    Sub,
    Mul,
    Div,
    Rem,
}
#[derive(Debug, Clone, Copy, PartialEq)]
enum Fun {
    Min,
    Max,
    Clamp,
    Abs,
    Floor,
    Round,
    Sqrt,
    Hypot,
    Sin,
    Cos,
    Lerp,
    Smooth,
    If,
    Rand,
    Hash,
    All,
    Any,
    Run,
}
#[derive(Clone, Debug)]
pub(crate) enum Count {
    Sites(ListId),
    Counter(CounterId),
}
impl Count {
    pub fn resolve(n: &Names, s: &str) -> Result<Self, String> {
        if let Ok(id) = n.counter(s) {
            return Ok(Self::Counter(id));
        }
        n.site(s)
            .map(Self::Sites)
            .map_err(|_| format!("unknown site list or counter '{s}'"))
    }
    pub fn value(&self, l: &Layers) -> u32 {
        match *self {
            Self::Counter(i) => l.counter(i),
            Self::Sites(i) => l.sites(i).len() as u32,
        }
    }
}
type Id = usize;
#[derive(Debug)]
enum Op {
    Number(f32),
    Local(usize),
    Param(usize),
    Var(Var),
    Read(Grid, Option<(Id, Id)>),
    Neg(Id),
    Not(Id),
    Binary(Bin, Id, Id),
    In(Id, Box<[Kind]>),
    Near(ListId, Id),
    Count(Count),
    Call(Fun, std::ops::Range<usize>),
}
#[derive(Debug)]
pub(crate) struct Expr {
    ops: Vec<Op>,
    args: Vec<Id>,
    root: Id,
}

fn tokens(s: &str) -> Result<Vec<&str>, String> {
    let b = s.as_bytes();
    let mut result = vec![];
    let mut i = 0;
    while i < b.len() {
        let start = i;
        let c = b[i];
        i += 1;
        if c.is_ascii_whitespace() {
            continue;
        }
        if c.is_ascii_alphabetic() || c == b'_' {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
        } else if c.is_ascii_digit() || (c == b'.' && b.get(i).is_some_and(u8::is_ascii_digit)) {
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if c != b'.' && b.get(i) == Some(&b'.') {
                i += 1;
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
            }
            if matches!(b.get(i), Some(b'e' | b'E')) {
                i += 1;
                if matches!(b.get(i), Some(b'+' | b'-')) {
                    i += 1;
                }
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
            }
        } else if b"=!<>".contains(&c) && b.get(i) == Some(&b'=') {
            i += 1;
        } else if !b"()+-*/%[],.<>".contains(&c) {
            return Err(format!("unexpected character at byte {start}"));
        }
        result.push(&s[start..i]);
        if result.len() > 1024 {
            return Err("expression exceeds 1024 tokens".into());
        }
    }
    Ok(result)
}
fn binary(s: &str) -> Option<(Bin, u8)> {
    use Bin::*;
    Some(match s {
        "or" => (Or, 1),
        "and" => (And, 2),
        "==" => (Eq, 4),
        "!=" => (Ne, 4),
        "<" => (Lt, 4),
        "<=" => (Le, 4),
        ">" => (Gt, 4),
        ">=" => (Ge, 4),
        "+" => (Add, 5),
        "-" => (Sub, 5),
        "*" => (Mul, 6),
        "/" => (Div, 6),
        "%" => (Rem, 6),
        _ => return None,
    })
}

struct Parser<'a, 's> {
    ts: Vec<&'s str>,
    pos: usize,
    n: &'a Names,
    scope: &'a Scope<'a>,
    expr: Expr,
    depths: Vec<usize>,
}
impl<'a, 's> Parser<'a, 's> {
    fn peek(&self) -> &'s str {
        self.ts.get(self.pos).copied().unwrap_or("")
    }
    fn take(&mut self) -> Result<&'s str, String> {
        let s = self.peek();
        if s.is_empty() {
            return Err("unexpected end of expression".into());
        }
        self.pos += 1;
        Ok(s)
    }
    fn eat(&mut self, s: &str) -> bool {
        if self.peek() == s {
            self.pos += 1;
            true
        } else {
            false
        }
    }
    fn expect(&mut self, s: &str) -> Result<(), String> {
        if self.eat(s) {
            Ok(())
        } else {
            Err(format!("expected '{s}', found '{}'", self.peek()))
        }
    }
    fn push(&mut self, op: Op) -> Result<Id, String> {
        let depth = match &op {
            Op::Read(_, Some((a, b))) | Op::Binary(_, a, b) => self.depths[*a].max(self.depths[*b]),
            Op::Neg(i) | Op::Not(i) | Op::In(i, _) | Op::Near(_, i) => self.depths[*i],
            Op::Call(_, args) => self.expr.args[args.clone()]
                .iter()
                .map(|i| self.depths[*i])
                .max()
                .unwrap_or(0),
            _ => 0,
        } + 1;
        if depth > 64 {
            return Err("expression exceeds 64 nested operations".into());
        }
        self.depths.push(depth);
        let id = self.expr.ops.len();
        self.expr.ops.push(op);
        Ok(id)
    }
    fn parse(&mut self, min: u8, depth: usize, hint: Option<Grid>) -> Result<Id, String> {
        if depth > 64 {
            return Err("expression nesting exceeds 64".into());
        }
        let s = self.take()?;
        let mut lhs = match s {
            "(" => {
                let i = self.parse(0, depth + 1, hint)?;
                self.expect(")")?;
                i
            }
            "-" => {
                let i = self.parse(7, depth + 1, None)?;
                self.push(Op::Neg(i))?
            }
            "not" if min <= 3 => {
                let i = self.parse(3, depth + 1, None)?;
                self.push(Op::Not(i))?
            }
            _ if self.eat("(") => self.call(s, depth + 1)?,
            _ => self.reference(s, depth + 1, hint)?,
        };
        let mut compared = false;
        loop {
            let token = self.peek();
            if token == "in" && min <= 4 {
                if compared {
                    return Err("chained comparison".into());
                }
                compared = true;
                self.pos += 1;
                let s = self.take()?;
                let set = self
                    .n
                    .sets
                    .get(s)
                    .ok_or_else(|| format!("unknown set '{s}'"))?;
                let level = match self.expr.ops[lhs] {
                    Op::Read(Grid::Kind(l), _) => Some(l),
                    _ => self.scope.level,
                }
                .ok_or("kind set needs a level")?;
                let kinds = set.iter().filter(|p| p.0 == level).map(|p| p.1).collect();
                lhs = self.push(Op::In(lhs, kinds))?;
                continue;
            }
            let Some((op, prec)) = binary(token) else {
                break;
            };
            if prec < min {
                break;
            }
            if prec == 4 && compared {
                return Err("chained comparison".into());
            }
            compared = prec == 4;
            self.pos += 1;
            let hint = match self.expr.ops[lhs] {
                Op::Read(g, _) if prec == 4 => Some(g),
                _ => None,
            };
            let rhs = self.parse(prec + 1, depth + 1, hint)?;
            lhs = self.push(Op::Binary(op, lhs, rhs))?;
        }
        Ok(lhs)
    }
    fn reference(&mut self, s: &str, depth: usize, hint: Option<Grid>) -> Result<Id, String> {
        if let Ok(v) = s.parse::<f32>() {
            if !v.is_finite() {
                return Err(format!("invalid number '{s}'"));
            }
            return self.push(Op::Number(v));
        }
        let grid = if self.eat(".") {
            let l = self.n.level(s)?;
            let key = self.take()?;
            if key == "kind" {
                Grid::Kind(l)
            } else {
                *self
                    .n
                    .grids
                    .get(&(Some(l), key.into()))
                    .ok_or_else(|| format!("unknown layer '{s}.{key}'"))?
            }
        } else {
            if self.peek() != "["
                && let Some(i) = self.scope.locals.iter().rposition(|x| *x == s)
            {
                return self.push(Op::Local(i));
            }
            if let Ok(i) = index(&self.n.params, s, "param") {
                return self.push(Op::Param(i));
            }
            use Var::*;
            let var = match s {
                "x" => Some(X),
                "y" => Some(Y),
                "w" => Some(W),
                "h" => Some(H),
                "edge" => Some(Edge),
                "band" => Some(Band),
                "seed" => Some(Seed),
                "area_scale" => Some(Area),
                "ax" => Some(Ax),
                "ay" => Some(Ay),
                "dx" => Some(Dx),
                "dy" => Some(Dy),
                _ => None,
            };
            if let Some(v) = var {
                return self.push(Op::Var(v));
            }
            if let Ok(g) = self.n.grid(self.scope.level, s) {
                g
            } else {
                if let Some(Grid::Tag(id)) = hint {
                    return self.push(Op::Number(
                        index(&self.n.tag_values[id], s, "tag value")? as f32
                    ));
                }
                if let Some(Grid::Kind(l)) = hint {
                    return self.push(Op::Number(f32::from(self.n.kind(l, s)?)));
                }
                if let Some(l) = self.scope.level {
                    if let Ok(k) = self.n.kind(l, s) {
                        return self.push(Op::Number(f32::from(k)));
                    }
                    let mut value = None;
                    for ((level, _), g) in &self.n.grids {
                        if *level == Some(l) {
                            if let Grid::Tag(id) = g {
                                if let Some(i) = self.n.tag_values[*id].iter().position(|v| v == s)
                                {
                                    if value.is_some_and(|v| v != i) {
                                        return Err(format!("ambiguous tag value '{s}'"));
                                    }
                                    value = Some(i);
                                }
                            }
                        }
                    }
                    if let Some(i) = value {
                        return self.push(Op::Number(i as f32));
                    }
                }
                if self.peek() == "[" {
                    return Err(format!("unknown layer '{s}'"));
                }
                return Err(format!("unknown name '{s}'"));
            }
        };
        let offsets = if self.eat("[") {
            let x = self.parse(0, depth, None)?;
            self.expect(",")?;
            let y = self.parse(0, depth, None)?;
            self.expect("]")?;
            Some((x, y))
        } else {
            None
        };
        self.push(Op::Read(grid, offsets))
    }
    fn call(&mut self, s: &str, depth: usize) -> Result<Id, String> {
        if s == "near" || s == "count" {
            let name = self.take()?;
            if s == "count" {
                let target = Count::resolve(self.n, name)?;
                self.expect(")")?;
                return self.push(Op::Count(target));
            }
            let list = self.n.site(name)?;
            self.expect(",")?;
            let r = self.parse(0, depth, None)?;
            self.expect(")")?;
            return self.push(Op::Near(list, r));
        }
        use Fun::*;
        let (f, min, max) = match s {
            "min" => (Min, 2, usize::MAX),
            "max" => (Max, 2, usize::MAX),
            "clamp" => (Clamp, 3, 3),
            "abs" => (Abs, 1, 1),
            "floor" => (Floor, 1, 1),
            "round" => (Round, 1, 1),
            "sqrt" => (Sqrt, 1, 1),
            "hypot" => (Hypot, 2, 2),
            "sin" => (Sin, 1, 1),
            "cos" => (Cos, 1, 1),
            "lerp" => (Lerp, 3, 3),
            "smoothstep" => (Smooth, 3, 3),
            "if" => (If, 3, 3),
            "rand" => (Rand, 0, 1),
            "hash" => (Hash, 1, usize::MAX),
            "all" => (All, 5, 5),
            "any" => (Any, 5, 5),
            "run" => (Run, 4, 4),
            _ => return Err(format!("unknown function '{s}'")),
        };
        let mut ids = vec![];
        if !self.eat(")") {
            loop {
                ids.push(self.parse(0, depth, None)?);
                if self.eat(")") {
                    break;
                }
                self.expect(",")?;
            }
        }
        if !(min..=max).contains(&ids.len()) {
            return Err(format!("wrong argument count for '{s}'"));
        }
        if matches!(f, All | Any) {
            let integer = |i: Id| match self.expr.ops[i] {
                Op::Number(n) => Some(n as i32),
                Op::Neg(child) => match self.expr.ops[child] {
                    Op::Number(n) => Some(-n as i32),
                    _ => None,
                },
                _ => None,
            };
            for (lo, hi) in [(ids[0], ids[2]), (ids[1], ids[3])] {
                if let (Some(lo), Some(hi)) = (integer(lo), integer(hi)) {
                    if !(0..9).contains(&(i64::from(hi) - i64::from(lo))) {
                        return Err(format!("'{s}' box must be ordered and at most 9 by 9"));
                    }
                }
            }
        }
        let start = self.expr.args.len();
        self.expr.args.extend(ids);
        self.push(Op::Call(f, start..self.expr.args.len()))
    }
}
fn truth(v: f32) -> bool {
    v != 0.
}
fn flag(v: bool) -> f32 {
    u8::from(v) as f32
}

impl Expr {
    pub fn compile(text: &str, names: &Names, scope: &Scope) -> Result<Self, String> {
        let mut p = Parser {
            ts: tokens(text)?,
            pos: 0,
            n: names,
            scope,
            expr: Self {
                ops: vec![],
                args: vec![],
                root: 0,
            },
            depths: vec![],
        };
        p.expr.root = p.parse(0, 0, None)?;
        if !p.peek().is_empty() {
            return Err(format!("unexpected token '{}'", p.peek()));
        }
        Ok(p.expr)
    }
    pub fn is_stage_condition(&self) -> bool {
        self.ops.iter().all(|op| match op {
            Op::Var(Var::Band)
            | Op::Count(_)
            | Op::Param(_)
            | Op::Number(_)
            | Op::Neg(_)
            | Op::Not(_)
            | Op::Binary(..) => true,
            Op::Call(f, _) => !matches!(f, Fun::All | Fun::Any | Fun::Run | Fun::Rand | Fun::Hash),
            _ => false,
        })
    }
    pub fn is_static_condition(&self) -> bool {
        self.is_stage_condition() && !self.ops.iter().any(|op| matches!(op, Op::Count(_)))
    }
    pub fn uses_params(&self) -> bool {
        self.ops.iter().any(|op| matches!(op, Op::Param(_)))
    }
    pub fn eval(&self, cell: &Cell) -> f32 {
        self.at(self.root, cell)
    }
    fn at(&self, id: Id, c: &Cell) -> f32 {
        let ev = |i| self.at(i, c);
        let e = c.env;
        match &self.ops[id] {
            Op::Number(v) => *v,
            Op::Param(i) => e.params[*i],
            Op::Local(i) => c.locals[*i],
            Op::Var(v) => {
                let (ax, ay) = c.anchor.unwrap_or((c.x, c.y));
                match v {
                    Var::X => c.x as f32,
                    Var::Y => c.y as f32,
                    Var::W => e.w as f32,
                    Var::H => e.h as f32,
                    Var::Band => e.band as f32,
                    Var::Seed => e.seed as f32,
                    Var::Area => f32::from(e.w) * f32::from(e.h) / (123. * 123.),
                    Var::Edge => (i64::from(c.x) - 1)
                        .min(i64::from(c.y) - 1)
                        .min(i64::from(e.w) - i64::from(c.x))
                        .min(i64::from(e.h) - i64::from(c.y))
                        as f32,
                    Var::Ax => ax as f32,
                    Var::Ay => ay as f32,
                    Var::Dx => (i64::from(c.x) - i64::from(ax)) as f32,
                    Var::Dy => (i64::from(c.y) - i64::from(ay)) as f32,
                }
            }
            Op::Read(grid, offsets) => {
                let pos = offsets
                    .map(|(x, y)| c.offset(ev(x) as i32, ev(y) as i32))
                    .unwrap_or(*c);
                if pos.x < 1 || pos.y < 1 || pos.x > i32::from(e.w) || pos.y > i32::from(e.h) {
                    return 0.;
                }
                let i = (pos.y as usize - 1) * usize::from(e.w) + pos.x as usize - 1;
                match *grid {
                    Grid::Kind(l) => c
                        .kinds_override
                        .filter(|(v, _)| *v == l)
                        .map_or_else(|| c.layers.kinds(l), |(_, g)| g)[i]
                        as f32,
                    Grid::Field(id) => c.layers.field(id)[i],
                    Grid::Mask(id) => c.layers.mask(id)[i] as f32,
                    Grid::Tag(id) => c.layers.tag(id)[i] as f32,
                }
            }
            Op::Neg(i) => -ev(*i),
            Op::Not(i) => flag(!truth(ev(*i))),
            Op::Binary(op, a, b) => {
                let a = ev(*a);
                let b = || ev(*b);
                use Bin::*;
                match op {
                    Or => flag(truth(a) || truth(b())),
                    And => flag(truth(a) && truth(b())),
                    Eq => flag(a == b()),
                    Ne => flag(a != b()),
                    Lt => flag(a < b()),
                    Le => flag(a <= b()),
                    Gt => flag(a > b()),
                    Ge => flag(a >= b()),
                    Add => a + b(),
                    Sub => a - b(),
                    Mul => a * b(),
                    Div | Rem => {
                        let b = b();
                        if b == 0. {
                            0.
                        } else if *op == Div {
                            a / b
                        } else {
                            a % b
                        }
                    }
                }
            }
            Op::In(i, kinds) => {
                let v = ev(*i);
                flag(
                    v >= 0.
                        && v <= u16::MAX as f32
                        && v.fract() == 0.
                        && kinds.binary_search(&(v as Kind)).is_ok(),
                )
            }
            Op::Near(id, r) => {
                let r = ev(*r);
                flag(
                    r >= 0.
                        && c.layers.sites(*id).iter().any(|s| {
                            s.level == c.level
                                && (f32::from(s.x) - c.x as f32).hypot(f32::from(s.y) - c.y as f32)
                                    <= r
                        }),
                )
            }
            Op::Count(v) => v.value(c.layers) as f32,
            Op::Call(f, range) => {
                let ids = &self.args[range.clone()];
                let a = |i: usize| ev(ids[i]);
                use Fun::*;
                match f {
                    Min => ids.iter().map(|&i| ev(i)).fold(f32::INFINITY, f32::min),
                    Max => ids.iter().map(|&i| ev(i)).fold(f32::NEG_INFINITY, f32::max),
                    Clamp => a(0).max(a(1)).min(a(2)),
                    Abs => a(0).abs(),
                    Floor => a(0).floor(),
                    Round => a(0).round(),
                    Sqrt => a(0).sqrt(),
                    Hypot => a(0).hypot(a(1)),
                    Sin => a(0).to_radians().sin(),
                    Cos => a(0).to_radians().cos(),
                    Lerp => {
                        let x = a(0);
                        x + (a(1) - x) * a(2)
                    }
                    Smooth => {
                        let lo = a(0);
                        let hi = a(1);
                        if lo == hi {
                            return flag(a(2) >= hi);
                        }
                        let t = ((a(2) - lo) / (hi - lo)).clamp(0., 1.);
                        t * t * (3. - 2. * t)
                    }
                    If => {
                        if truth(a(0)) {
                            a(1)
                        } else {
                            a(2)
                        }
                    }
                    Rand | Hash => {
                        let cell = (u64::from(c.y as u32) << 32) | u64::from(c.x as u32);
                        let mut stream = random::stream(e.stream, if *f == Rand { 0 } else { 1 });
                        if *f == Rand && ids.is_empty() {
                            stream = random::stream(stream, 0);
                        }
                        for &id in ids {
                            stream = random::stream(stream, u64::from(ev(id).to_bits()));
                        }
                        let v = random::draw(stream, cell, 1 << 24) as f32;
                        if *f == Rand { v / 16777216. } else { v }
                    }
                    All | Any => {
                        let (x0, y0, x1, y1) = (a(0) as i32, a(1) as i32, a(2) as i32, a(3) as i32);
                        if x0 > x1
                            || y0 > y1
                            || i64::from(x1) - i64::from(x0) >= 9
                            || i64::from(y1) - i64::from(y0) >= 9
                        {
                            return 0.;
                        }
                        for y in y0..=y1 {
                            for x in x0..=x1 {
                                let hit = truth(self.at(ids[4], &c.offset(x, y)));
                                if hit == (*f == Any) {
                                    return flag(hit);
                                }
                            }
                        }
                        flag(*f == All)
                    }
                    Run => {
                        let (dx, dy) = (a(0) as i32, a(1) as i32);
                        let max = a(3) as u32;
                        let mut pos = *c;
                        let mut n = 0;
                        while n < max {
                            pos = pos.offset(dx, dy);
                            if !truth(self.at(ids[2], &pos)) {
                                break;
                            }
                            n += 1;
                        }
                        n as f32
                    }
                }
            }
        }
    }
}
