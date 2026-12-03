//! Pattern selection, local carving and graph solvers for planet recipes.
use super::super::{
    doc::Grid,
    expr::{Cell, Expr, Scope},
    seam::*,
};
use crate::engine::jobs::GenCx;

pub(crate) mod declarations;
mod feature;
#[cfg(test)]
mod mycelial;
mod network;
mod reach;
mod sites;
#[cfg(test)]
mod tests;

pub(crate) fn decode(
    kind: &str,
    body: &Node,
    names: &Names,
) -> Option<Result<Box<dyn Stage>, String>> {
    Some(match kind {
        "sites" => sites::decode(body, names),
        "feature" => feature::decode(body, names),
        "network" => network::decode(body, names),
        "reach" => reach::decode(body, names),
        _ => return None,
    })
}

fn check(cx: &dyn GenCx) -> Result<(), String> {
    if cx.cancelled() {
        Err("cancelled".into())
    } else {
        Ok(())
    }
}

fn expression(
    node: &Node,
    names: &Names,
    level: Option<Level>,
    locals: &[&str],
) -> Result<Expr, String> {
    let number;
    let text = match node {
        Node::Num(_) => {
            number = node.num()?.to_string();
            &number
        }
        _ => node.text()?,
    };
    Expr::compile(text, names, &Scope { level, locals }).map_err(|e| format!("'{text}': {e}"))
}

fn array<const N: usize>(v: &Node) -> Result<&[Node; N], String> {
    v.list()?
        .try_into()
        .map_err(|_| format!("expected {N} elements"))
}
fn expr_array<const N: usize>(
    v: &Node,
    n: &Names,
    l: Option<Level>,
    locals: &[&str],
) -> Result<[Expr; N], String> {
    array::<N>(v)?
        .iter()
        .map(|v| expression(v, n, l, locals))
        .collect::<Result<Vec<_>, _>>()?
        .try_into()
        .map_err(|_| "wrong array length".into())
}
fn mask(n: &Names, l: Option<Level>, key: &str) -> Result<LayerId, String> {
    match n.grid(l, key)? {
        Grid::Mask(id) => Ok(id),
        _ => Err(format!("'{key}' must be a mask")),
    }
}
fn optional_expr(
    body: &Node,
    key: &str,
    n: &Names,
    l: Option<Level>,
    locals: &[&str],
) -> Result<Option<Expr>, String> {
    body.get(key)
        .map(|v| expression(v, n, l, locals))
        .transpose()
        .map_err(|e| format!("{key}: {e}"))
}
fn holds(when: &Option<Expr>, cell: &Cell) -> bool {
    when.as_ref().is_none_or(|e| e.eval(cell) != 0.)
}

/// Expressions can use earlier bindings in the same ordered list.
fn bindings<'a>(
    node: Option<&'a Node>,
    n: &Names,
    l: Option<Level>,
    locals: &mut Vec<&'a str>,
) -> Result<Vec<Expr>, String> {
    let mut out = Vec::new();
    if let Some(node) = node {
        for v in node.list()? {
            let [name, expr] = array(v)?;
            let name = name.text()?;
            if locals.contains(&name) {
                return Err(format!("duplicate binding '{name}'"));
            }
            out.push(expression(expr, n, l, locals)?);
            locals.push(name);
        }
    }
    Ok(out)
}
fn bind(exprs: &[Expr], cell: &Cell, values: &mut Vec<f32>) {
    for expr in exprs {
        let value = expr.eval(&Cell {
            locals: values,
            ..*cell
        });
        values.push(value);
    }
}

/// Convert 1-based recipe coordinates without wrapping at row boundaries.
fn index(w: u16, h: u16, x: i32, y: i32) -> Option<usize> {
    (x >= 1 && y >= 1 && x <= i32::from(w) && y <= i32::from(h))
        .then(|| (y as usize - 1) * usize::from(w) + x as usize - 1)
}
fn xy(w: u16, i: usize) -> (i32, i32) {
    (
        (i % usize::from(w)) as i32 + 1,
        (i / usize::from(w)) as i32 + 1,
    )
}
fn neighbors(w: u16, h: u16, i: usize) -> impl Iterator<Item = usize> {
    let (x, y) = xy(w, i);
    [(x, y - 1), (x - 1, y), (x + 1, y), (x, y + 1)]
        .into_iter()
        .filter_map(move |(x, y)| index(w, h, x, y))
}
fn squared(a: (i32, i32), b: (i32, i32)) -> i64 {
    i64::from(a.0 - b.0).pow(2) + i64::from(a.1 - b.1).pow(2)
}
