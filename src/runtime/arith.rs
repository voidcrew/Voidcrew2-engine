//! Operand-type rules for DM's binary arithmetic and bitwise operators.
//!
//! dd.exe accepts some mixed-type operands, coercing the other side to 0 or passing it
//! through, and raises `type mismatch` or `Undefined operation` for the rest. The rules
//! are irregular (`5 * "t"` is 0, but `"t" * 5` is an error), so they are tabulated here
//! from a dd.exe 516 probe covering every operator × {num, null, text, datum, list,
//! type} pair; `tests/probes_diff/arith` holds that probe.
//!
//! Operands of other kinds (vectors, resources, procs, ...) are left to the caller.

use super::state::*;
use super::lists::equality_key;
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Num,
    Null,
    Text,
    Obj,
    List,
    Type,
}

fn kind(v: Val) -> Option<Kind> {
    Some(match v.tag {
        0x2A => Kind::Num,
        0x00 => Kind::Null,
        0x06 => Kind::Text,
        0x29 | 0x0E => Kind::Obj,
        0x28 => Kind::List,
        0x08 | 0x09 | 0x0A | 0x0B | 0x20 => Kind::Type,
        _ => return None,
    })
}

/// What the operator does with this pair of operands.
pub(crate) enum Arith {
    /// The operands are valid; compute the operator as usual.
    Compute,
    /// dd.exe's result for this pair, with no computation.
    Value(Val),
    /// A list operation (`+`, `-`, `&`, `|`, `^` with a list on the left).
    List,
    TypeMismatch,
    /// Like `TypeMismatch`, with a null left operand shown as `0`.
    TypeMismatchZero,
    Undefined,
    DivisionByZero,
    /// `illegal: pow(a,b)`: a negative base with a fractional exponent.
    IllegalPow,
}

/// The rule for `a <op> b`, or `None` if an operand kind isn't covered.
pub(crate) fn rule(op: &str, a: Val, b: Val) -> Option<Arith> {
    use Kind::*;
    let (ka, kb) = (kind(a)?, kind(b)?);
    let zero = b.tag == 0x2A && b.as_f32() == 0.0;
    Some(match op {
        "+" => match ka {
            List => Arith::List,
            Null => Arith::Compute,
            Num if matches!(kb, Num | Null) => Arith::Compute,
            Text if matches!(kb, Text | Null) => Arith::Compute,
            _ => Arith::TypeMismatch,
        },
        "-" => match ka {
            List => Arith::List,
            Num | Null if matches!(kb, Num | Null) => Arith::Compute,
            Null => Arith::TypeMismatchZero,
            _ => Arith::TypeMismatch,
        },
        "*" => match ka {
            Num if kb == Num => Arith::Compute,
            Num | Null => Arith::Value(Val::num(0.0)),
            _ => Arith::Undefined,
        },
        "/" => match ka {
            Num if kb == Num && zero => Arith::DivisionByZero,
            Num if kb == Num => Arith::Compute,
            Null => Arith::Value(Val::num(0.0)),
            _ => Arith::Undefined,
        },
        "%" | "%%" => match ka {
            Num | Null if kb != Num || zero => Arith::DivisionByZero,
            Num => Arith::Compute,
            Null => Arith::Value(Val::num(0.0)),
            _ => Arith::TypeMismatch,
        },
        "**" => match ka {
            Num if kb == Num && a.as_f32() < 0.0 && b.as_f32().fract() != 0.0 => Arith::IllegalPow,
            Num if kb == Num => Arith::Compute,
            Num => Arith::Value(Val::num(1.0)),
            Null if kb == Num => Arith::Value(Val::num(0f32.powf(b.as_f32()))),
            Null => Arith::Value(Val::num(1.0)),
            _ => Arith::TypeMismatch,
        },
        "&" => match ka {
            List => Arith::List,
            Num if kb == Num => Arith::Compute,
            Num if kb == Null => Arith::Value(Val::num(0.0)),
            Null => Arith::Value(Val::num(0.0)),
            _ => Arith::TypeMismatch,
        },
        "|" | "^" => match ka {
            List => Arith::List,
            Num if matches!(kb, Num | Null) => Arith::Compute,
            Null => Arith::Value(b),
            _ => Arith::TypeMismatch,
        },
        "<<" | ">>" => match ka {
            Num if kb == Num => Arith::Compute,
            Num => Arith::Value(a),
            Null => Arith::Value(Val::num(0.0)),
            _ => Arith::TypeMismatch,
        },
        _ => return None,
    })
}

impl<'a> Vm<'a> {
    /// `A <op> B` through a datum's own `operator<op>` proc (`symbol` is e.g. "|" or
    /// "|="): `Some(result)` when A's type defines one. Built-in datums (/matrix,
    /// /icon, /sound, ...) keep their built-in arithmetic.
    pub(crate) fn has_operator(&self, a: Val, symbol: &str) -> bool {
        if a.tag != 0x29 || self.builtin_types.borrow().contains_key(&a.data) {
            return false;
        }
        let Some(class) = self.heap().class_of(a.data) else {
            return false;
        };
        if self.class_paths.get(class as usize).is_some_and(|p| p == "/icon" || p == "/matrix" || p == "/sound") {
            return false;
        }
        self.class_method(class as usize, &format!("operator{symbol}")).is_some()
    }

    pub(crate) fn call_operator(&self, f: &Frame, a: Val, symbol: &str, b: Val, depth: usize) -> Result<Option<Val>, String> {
        self.call_operator_args(f, a, symbol, &[b], depth)
    }

    /// `call_operator` with any argument list: `-A` and `++A` pass none, `A++` passes 1.
    pub(crate) fn call_operator_args(&self, f: &Frame, a: Val, symbol: &str, args: &[Val], depth: usize) -> Result<Option<Val>, String> {
        if a.tag != 0x29 || self.builtin_types.borrow().contains_key(&a.data) {
            return Ok(None);
        }
        let Some(class) = self.heap().class_of(a.data) else {
            return Ok(None);
        };
        if self.class_paths.get(class as usize).is_some_and(|p| p == "/icon" || p == "/matrix" || p == "/sound") {
            return Ok(None);
        }
        let Some(proc) = self.class_method(class as usize, &format!("operator{symbol}")) else {
            return Ok(None);
        };
        let suspended = self.exec.suspended.replace(false);
        let result = self.call_frame(proc, args.to_vec(), depth + 1, a, f);
        self.exec.suspended.set(suspended);
        result.map(Some)
    }

    /// `rule`, except for objects with operators of their own: `/matrix` and `/icon`
    /// arithmetic is built in, and any datum can overload an operator.
    pub(crate) fn arith_rule(&self, op: &str, a: Val, b: Val) -> Option<Arith> {
        if self.has_own_operators(a, op) || self.has_own_operators(b, op) {
            return None;
        }
        rule(op, a, b)
    }

    fn has_own_operators(&self, v: Val, op: &str) -> bool {
        if v.tag != 0x29 {
            return false;
        }
        let Some(class) = self.heap().class_of(v.data) else {
            return false;
        };
        let mut class = class as usize;
        for _ in 0..64 {
            let Some(path) = self.class_paths.get(class) else { return false };
            if path == "/matrix" || path == "/icon"
                || self.proc_index.contains_key(&format!("{path}/proc/operator{op}"))
            {
                return true;
            }
            match self.world.class_parents.get(class) {
                Some(&parent) if parent != 0xFFFF => class = parent as usize,
                _ => return false,
            }
        }
        false
    }

    /// An operand as dd.exe prints it in an operator error: `5`, `null`, `"t"`,
    /// `/datum (/datum)`, `/list (/list)`.
    pub(crate) fn operand_text(&self, f: &Frame, v: Val) -> String {
        match v.tag {
            0x28 => "/list (/list)".into(),
            0x26 => {
                let path = self.proc_paths.get(v.data as usize).cloned().unwrap_or_default();
                format!("{path} ({path})")
            }
            0x08 | 0x09 | 0x0A | 0x0B | 0x20 => {
                let path = self.class_paths.get(v.data as usize).cloned().unwrap_or_default();
                format!("{path} ({path})")
            }
            _ => self.describe_arg(f, v),
        }
    }

    /// The error for `a <op> b`, if `rule` says it raises one.
    pub(crate) fn arith_error(&self, f: &Frame, op: &str, a: Val, b: Val, rule: &Arith) -> Option<String> {
        let left = || self.operand_text(f, a);
        let right = || self.operand_text(f, b);
        Some(match rule {
            Arith::TypeMismatch => format!("type mismatch: {} {op} {}", left(), right()),
            Arith::TypeMismatchZero => format!("type mismatch: 0 {op} {}", right()),
            Arith::Undefined => format!("Undefined operation: {} {op} {}", left(), right()),
            Arith::DivisionByZero => "Division by zero".into(),
            Arith::IllegalPow => format!("illegal: pow({:.6},{:.6})", a.as_f32(), b.as_f32()),
            _ => return None,
        })
    }

    /// `L & x`, `L | x` and `L ^ x`, where a non-list `x` (null too) is a one-item list. The
    /// result is a new list in `L`'s order, then `x`'s, and each item keeps the value it
    /// had in the list it came from (dd.exe).
    pub(crate) fn list_bitwise(&self, f: &Frame, op: &str, a: Val, b: Val) -> Val {
        let left = f.list_keys(a.data);
        let right = if b.tag == 0x28 { f.list_keys(b.data) } else { vec![b] };
        let has = |items: &[Val], v: &Val| items.iter().any(|x| val_eq(x, v));
        let out: Vec<Val> = match op {
            "&" => multiset_and(left, right),
            "|" => {
                let mut out = left;
                if right.len() >= 64 {
                    let mut present: HashSet<_> = out.iter().copied().filter_map(equality_key).collect();
                    out.extend(right.into_iter().filter(|&item| equality_key(item).is_none_or(|key| present.insert(key))));
                } else {
                    for x in right {
                        if !has(&out, &x) {
                            out.push(x);
                        }
                    }
                }
                out
            }
            _ => {
                let mut out: Vec<Val> = left.iter().copied().filter(|x| !has(&right, x)).collect();
                out.extend(right.iter().copied().filter(|x| !has(&left, x)));
                out
            }
        };
        let lists = f.lists();
        let mut values = if b.tag == 0x28 { lists.values_of(b.data) } else { Vec::new() };
        // L's own values win over x's for items in both.
        values.extend(lists.values_of(a.data));
        // The result is an alist when L is one.
        if lists.is_alist(a.data) {
            let id = lists.create(Vec::new(), true);
            for key in out {
                let value = values.iter().rev().find(|(k, _)| val_eq(k, &key)).map_or_else(Val::null, |(_, v)| *v);
                lists.set(id, key, value);
            }
            return Val { tag: 0x28, data: id };
        }
        let id = lists.create(Vec::new(), false);
        lists.append(id, &out, &values);
        Val { tag: 0x28, data: id }
    }

    /// `L ^= x` on a `/list`, in place: each item of x cancels one matching copy in L,
    /// and the items of x with no copy left are appended with their values.
    pub(crate) fn list_xor_inplace(&self, f: &Frame, a: Val, b: Val) -> Val {
        let right = if b.tag == 0x28 { f.list_keys(b.data) } else { vec![b] };
        let mut out = f.list_keys(a.data);
        let mut extra = Vec::new();
        for r in right {
            match out.iter().position(|x| val_eq(x, &r)) {
                Some(i) => { out.remove(i); }
                None => extra.push(r),
            }
        }
        let lists = f.lists();
        lists.replace_items(a.data, out);
        let values = if b.tag == 0x28 { lists.values_of(b.data) } else { Vec::new() };
        lists.append(a.data, &extra, &values);
        a
    }
}

/// `L & M` keeps an item of L only while M has an unused matching copy:
/// `list(7,1,7,9) & list(7,9)` is 7,9 (dd.exe).
pub(crate) fn multiset_and(left: Vec<Val>, mut pool: Vec<Val>) -> Vec<Val> {
    if left.len() >= 64 && pool.len() >= 64 {
        let mut counts = HashMap::<_, usize>::with_capacity(pool.len());
        for key in pool.into_iter().filter_map(equality_key) {
            *counts.entry(key).or_default() += 1;
        }
        return left.into_iter().filter(|&value| {
            if let Some(n) = equality_key(value).and_then(|k| counts.get_mut(&k)) && *n > 0 {
                *n -= 1;
                true
            } else {
                false
            }
        }).collect();
    }
    left.into_iter().filter(|x| match pool.iter().position(|p| val_eq(p, x)) {
        Some(i) => { pool.remove(i); true }
        None => false,
    }).collect()
}

/// How `<`, `>`, `<=` and `>=` treat a pair of operands (the same for all four).
pub(crate) enum Compare {
    Numbers,
    /// Text order; a null left operand is "".
    Texts,
    /// dd.exe returns the left operand itself when the right one is an object, list
    /// or type.
    Left,
    /// `type mismatch: cannot compare a to b`, with a null right operand shown as 0.
    Mismatch,
}

/// `kind` for the comparisons, where proc paths, files and icons are references like
/// objects (`3 < /proc/p` is 3, dd.exe). Arithmetic on them keeps its own paths.
fn compare_kind(v: Val) -> Option<Kind> {
    match v.tag {
        0x26 | 0x0C | 0x27 | super::icons::PIXELS => Some(Kind::Obj),
        _ => kind(v),
    }
}

pub(crate) fn compare_rule(a: Val, b: Val) -> Option<Compare> {
    use Kind::*;
    let (ka, kb) = (compare_kind(a)?, compare_kind(b)?);
    Some(match (ka, kb) {
        (_, Obj | List | Type) => Compare::Left,
        (Num | Null, Num | Null) => Compare::Numbers,
        (Null | Text, Text) => Compare::Texts,
        _ => Compare::Mismatch,
    })
}

impl<'a> Vm<'a> {
    pub(crate) fn compare_error(&self, f: &Frame, a: Val, b: Val) -> String {
        let right = if b.tag == 0x00 { "0".into() } else { self.operand_text(f, b) };
        format!("type mismatch: cannot compare {} to {right}", self.operand_text(f, a))
    }
}
