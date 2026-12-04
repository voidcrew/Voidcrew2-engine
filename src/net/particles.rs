//! `atom.particles` on the wire: array ten of the movable record frames
//! (`0x0008` for the obj table, the header-less `0x0007` for the mob table;
//! Fugue `proto/g3_inview.cpp`, summarised in docs/NETWORK-PROTOCOL.md).
//!
//! ```text
//! record   [ref u32][key u16][particle id u32]
//!          id 0xffff: the atom has no particles (nothing follows)
//!          else [len u16][fixed block of len bytes] slots [0 u16]
//! fixed    [width u16][height u16][count u16][spawning f32]
//!          [bound1 3 x f32][bound2 3 x f32][gravity 3 x f32]
//!          [n u8][transform n x f32]
//!          [stops u16] stops x ([position f32][r g b a]) then, when stops > 0,
//!          [loop u8][colour space u8]
//! slot     [var u16][kind u8][len u16][body of len bytes], or
//!          [var u16][0xff] for an unsupported non-null value
//! body     [distribution u8] then by kind:
//!          0 num, 1 vector, 2 colour, 3 colour matrix: the two ends
//!          0x20 box: two vectors; 0x21 shape: [shape u16] and two numbers
//!          (shape 0 circle, 1 sphere, 2 square, 3 cube)
//!          kind | 0x80: one constant value instead of two ends (a plain
//!          number, vector or colour assigned to the var)
//!          5 icons: [n u16] n x ([ordinal u32][weight f32])
//!          6 icon states: [n u16] n x ([cstring][weight f32])
//! ```
//!
//! Stock DreamDaemon 516.1689 sent 164, 174 and 23 byte frames for the attach,
//! edit and clear of `tests/live/client_parity.dme`; `tests` rebuilds those
//! three bodies. The particle id only has to stay the same while the same
//! `/particles` datum is attached: the client then keeps the particles that
//! are already flying and applies the new values to the emitter.
use std::sync::Arc;

use super::*;
use crate::runtime::generator::{End, Generator, Kind};
use crate::runtime::{colors, VEC_TAG};

/// The DM var id that names each generator-valued var on the wire.
const SLOTS: &[(u16, &str)] = &[
    (0x145, "lifespan"), (0x146, "fade"), (0x2b, "icon"), (0x2c, "icon_state"),
    (0x147, "position"), (0x148, "velocity"), (0xf2, "color"), (0x14a, "color_change"),
    (0x131, "radius"), (0x14b, "friction"),
    (0x14c, "drift"), (0x14d, "scale"), (0x14e, "rotation"),
    (0x14f, "spin"), (0x159, "grow"), (0x15a, "fadein"),
];
const ICON: u16 = 0x2b;
const ICON_STATE: u16 = 0x2c;

/// The particle id that means "no particles".
const NO_PARTICLES: u32 = 0xffff;

/// One gradient stop: position and `[r, g, b, a]`.
pub(crate) type Stop = (f32, [u8; 4]);

/// The values every particle set sends, whatever its generators are.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Fixed {
    pub width: u16,
    pub height: u16,
    pub count: u16,
    pub spawning: f32,
    pub bound1: [f32; 3],
    pub bound2: [f32; 3],
    pub gravity: [f32; 3],
    /// Matrix components in wire order, or a DM list with up to sixteen entries.
    pub transform: Vec<f32>,
    pub gradient: Vec<Stop>,
    pub gradient_loop: bool,
    pub gradient_space: u8,
}

impl Default for Fixed {
    /// What `new /particles` reads back in DM (tests/probes_diff/particlesdefaults).
    fn default() -> Self {
        Self {
            width: 100, height: 100, count: 100, spawning: 1.0,
            bound1: [-1000.0; 3], bound2: [1000.0; 3], gravity: [0.0; 3],
            transform: Vec::new(), gradient: Vec::new(), gradient_loop: false, gradient_space: 0,
        }
    }
}

impl Fixed {
    fn bytes(&self) -> Vec<u8> {
        let mut w = Writer::with_capacity(64);
        w.u16le(self.width).u16le(self.height).u16le(self.count).f32le(self.spawning);
        for vector in [self.bound1, self.bound2, self.gravity] {
            for n in vector { w.f32le(n); }
        }
        w.u8(self.transform.len() as u8);
        for &component in &self.transform { w.f32le(component); }
        let stops = &self.gradient[..self.gradient.len().min(usize::from(u16::MAX))];
        w.u16le(stops.len() as u16);
        for (position, rgba) in stops {
            w.f32le(*position).raw(rgba);
        }
        if !stops.is_empty() {
            w.u8(u8::from(self.gradient_loop)).u8(self.gradient_space);
        }
        w.into_vec()
    }
}

/// The value of one generator-valued var.
#[derive(Clone)]
pub(crate) enum Value {
    Invalid,
    Num(f32),
    Vector([f32; 3]),
    Color([u8; 4]),
    Matrix([f32; 20]),
    Generator(Generator),
    /// `icon`: resource ordinals and their weights.
    Icons(Vec<(u32, f32)>),
    /// `icon_state`: names and their weights.
    States(Vec<(String, f32)>),
}

fn write_end(w: &mut Writer, end: &End) {
    match end {
        End::Num(n) => { w.f32le(*n); }
        End::Vec { c, .. } => { for &n in c { w.f32le(n); } }
        End::Rgba { rgba, .. } => { w.raw(rgba); }
        End::Matrix(m) => { for &n in m { w.f32le(n); } }
    }
}

impl Value {
    /// `[kind u8][len u16][body]`, or `None` for a value the wire has no form for.
    fn bytes(&self) -> Option<Vec<u8>> {
        let mut body = Writer::with_capacity(32);
        let kind = match self {
            Value::Invalid => return None,
            Value::Num(n) => { body.u8(0).f32le(*n); 0x80 }
            Value::Vector(v) => {
                body.u8(0);
                for &n in v { body.f32le(n); }
                0x81
            }
            Value::Color(rgba) => { body.u8(0).raw(rgba); 0x82 }
            Value::Matrix(m) => {
                body.u8(0);
                for &n in m { body.f32le(n); }
                0x83
            }
            Value::Generator(g) => {
                body.u8(g.dist);
                let kind = match g.kind {
                    Kind::Blank => return None,
                    Kind::Num => 0,
                    Kind::Vector => 1,
                    Kind::Color => if matches!(g.a, End::Matrix(_)) { 3 } else { 2 },
                    Kind::Box => 0x20,
                    Kind::Circle | Kind::Sphere | Kind::Square | Kind::Cube => {
                        body.u16le(match g.kind {
                            Kind::Circle => 0,
                            Kind::Sphere => 1,
                            Kind::Square => 2,
                            _ => 3,
                        });
                        0x21
                    }
                };
                // Both ends always: a `generator()` whose ends are equal is still
                // a generator (a circle of one radius picks a direction), and the
                // two-end form is the one every kind is known to decode.
                write_end(&mut body, &g.a);
                write_end(&mut body, &g.b);
                kind
            }
            Value::Icons(icons) => {
                body.u8(0).u16le(u16::try_from(icons.len()).ok()?);
                for &(ordinal, weight) in icons { body.u32le(ordinal).f32le(weight); }
                5
            }
            Value::States(states) => {
                body.u8(0).u16le(u16::try_from(states.len()).ok()?);
                for (state, weight) in states { body.cstr_wire(state).f32le(*weight); }
                6
            }
        };
        let len = u16::try_from(body.len()).ok()?;
        let mut w = Writer::with_capacity(3 + body.len());
        w.u8(kind).u16le(len).raw(&body.buf);
        Some(w.into_vec())
    }
}

/// One `/particles` datum as the wire carries it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Definition {
    id: u32,
    fixed: Vec<u8>,
    slots: Vec<(u16, Vec<u8>)>,
}

impl Definition {
    /// `id` is the datum's object id. `0xffff` is taken by "no particles", so
    /// ids from there up move one place; they stay distinct.
    pub(crate) fn new(id: u32, fixed: &Fixed, values: &[(u16, Value)]) -> Option<Self> {
        let id = if id >= NO_PARTICLES { id.checked_add(1)? } else { id };
        let fixed = fixed.bytes();
        if fixed.len() > usize::from(u16::MAX) { return None; }
        let slots = SLOTS.iter().filter_map(|&(var, _)| {
            let (_, value) = values.iter().find(|(id, _)| *id == var)?;
            Some((var, value.bytes().unwrap_or_else(|| vec![0xff])))
        }).collect();
        Some(Self { id, fixed, slots })
    }
}

/// What one movable record says about its particles.
#[derive(Clone)]
pub(crate) struct Record {
    pub reference: u32,
    pub key: u16,
    /// `None` clears the atom's particles.
    pub definition: Option<Arc<Definition>>,
}

/// Complete record frames for one table, at most 250 records each: every
/// other array empty, then the particle records and the tail byte.
pub(crate) fn frames(table: Table, records: &[Record]) -> Vec<(u16, Vec<u8>)> {
    const BATCH: usize = 250;
    if records.is_empty() { return Vec::new(); }
    let final_empty = (records.len() % BATCH == 0).then_some(&records[..0]);
    records.chunks(BATCH).chain(final_empty).map(|chunk| {
        let mut w = Writer::with_capacity(16 + chunk.len() * 96);
        w.u8(1); // flags
        w.raw(&[0; 9]); // new, pos, bind, dir, appearance, pixel, bounds, step, visContents
        w.u8(chunk.len() as u8);
        for record in chunk {
            w.u32le(record.reference).u16le(record.key);
            let Some(d) = &record.definition else {
                w.u32le(NO_PARTICLES);
                continue;
            };
            w.u32le(d.id).u16le(d.fixed.len() as u16).raw(&d.fixed);
            for (var, value) in &d.slots {
                w.u16le(*var).raw(value);
            }
            w.u16le(0);
        }
        w.u8(u8::from(chunk.len() == BATCH));
        table_frame(table, w.into_vec())
    }).collect()
}

fn number(value: Val, default: f32) -> f32 {
    if value.tag == 0x2a && value.as_f32().is_finite() { value.as_f32() } else { default }
}

/// A DM vector, a list of up to three numbers, or one number for every axis.
fn vector(vm: &Vm<'_>, value: Val, default: f32) -> [f32; 3] {
    match value.tag {
        VEC_TAG => vm.world.vectors.borrow().get(value.data as usize)
            .map_or([default; 3], |v| [v.x, v.y, v.z]),
        0x28 => {
            let mut out = [default; 3];
            vm.lists().with_positions(value.data, |items| {
                for (slot, &item) in out.iter_mut().zip(items) { *slot = number(item, default); }
            });
            out
        }
        _ => [number(value, default); 3],
    }
}

fn rgba(vm: &Vm<'_>, value: Val) -> Option<[u8; 4]> {
    if !matches!(value.tag, 0x06 | 0x0d) { return None; }
    let (rgb, alpha) = colors::parse(&vm.string_of(value.data))?;
    let [_, r, g, b] = rgb.to_be_bytes();
    Some([r, g, b, alpha.unwrap_or(255)])
}

/// `icon` and `icon_state`: one value, or a list whose associated numbers are weights.
fn weighted(vm: &Vm<'_>, value: Val) -> Vec<(Val, f32)> {
    if value.tag != 0x28 { return vec![(value, 1.0)]; }
    let lists = vm.lists();
    lists.items(value.data).into_iter()
        .map(|item| (item, lists.get(value.data, item).map_or(1.0, |weight| number(weight, 1.0))))
        .collect()
}

fn value(vm: &Vm<'_>, resources: &[ResourceFile], var: u16, v: Val) -> Option<Value> {
    if var == ICON {
        return Some(Value::Icons(weighted(vm, v).into_iter()
            .map(|(icon, weight)| (icon_ordinal(vm, resources, Some(icon)), weight)).collect()));
    }
    if var == ICON_STATE {
        return Some(Value::States(weighted(vm, v).into_iter()
            .map(|(state, weight)| (text_of(vm, Some(state)), weight)).collect()));
    }
    if let Some(generator) = vm.generator_of(v) {
        return Some(Value::Generator(generator));
    }
    match v.tag {
        0x2a => Some(Value::Num(v.as_f32())),
        0x06 | 0x0d => rgba(vm, v).map(Value::Color),
        0x28 => match vm.lists().items(v.data).as_slice() {
            [one] if one.tag == 0x2a => Some(Value::Num(one.as_f32())),
            [_, _] | [_, _, _] => Some(Value::Vector(vector(vm, v, 0.0))),
            values if values.len() > 3 => match color_value_from(vm, v, [255; 4])? {
                ColorValue::Matrix(m) => Some(Value::Matrix(m)),
                ColorValue::Plain(c) => Some(Value::Color(c)),
            },
            _ => None,
        },
        VEC_TAG => Some(Value::Vector(vector(vm, v, 0.0))),
        _ => None,
    }
}

/// `gradient`: colours with optional positions, `"loop"` and `"space" = n`.
fn gradient(vm: &Vm<'_>, value: Val, fixed: &mut Fixed) {
    if value.tag != 0x28 { return; }
    let lists = vm.lists();
    let mut items = Vec::new();
    for item in lists.items(value.data) {
        match item.tag {
            0x2a => items.push(colors::GradientItem::Position(item.as_f32())),
            0x06 | 0x0d => {
                let text = vm.string_of(item.data);
                match text.as_str() {
                    "space" => fixed.gradient_space = lists.get(value.data, item)
                        .map_or(0, |space| number(space, 0.0) as u8),
                    "loop" => items.push(colors::GradientItem::Loop),
                    _ => items.push(colors::GradientItem::Color(colors::parse(&text))),
                }
            }
            _ => {}
        }
    }
    if let Some((stops, looped)) = colors::gradient_stops(&items) {
        fixed.gradient = stops.into_iter().map(|(position, (rgb, alpha))| {
            let [_, r, g, b] = rgb.to_be_bytes();
            (position, [r, g, b, alpha.unwrap_or(255)])
        }).collect();
        fixed.gradient_loop = looped;
    }
}

/// True for `/particles` and its subtypes.
pub(crate) fn is_particles_path(path: &str) -> bool {
    path == "/particles" || path.starts_with("/particles/")
}

/// The wire form of the `/particles` datum `id`, or `None` when `id` is not one.
pub(crate) fn definition(vm: &Vm<'_>, resources: &[ResourceFile], id: u32) -> Option<Definition> {
    let class = vm.heap().class_of(id)?;
    if !vm.class_paths.get(class as usize).is_some_and(|path| is_particles_path(path)) {
        return None;
    }
    let get = |name: &str| field_any_live(vm, id, name).unwrap_or_else(Val::null);
    let defaults = Fixed::default();
    let size = |name: &str, default: u16| number(get(name), f32::from(default)).clamp(0.0, 65535.0) as u16;
    let mut fixed = Fixed {
        width: size("width", defaults.width),
        height: size("height", defaults.height),
        count: size("count", defaults.count),
        spawning: number(get("spawning"), defaults.spawning),
        bound1: vector(vm, get("bound1"), -1000.0),
        bound2: vector(vm, get("bound2"), 1000.0),
        gravity: vector(vm, get("gravity"), 0.0),
        transform: match get("transform") {
            matrix if matrix.tag == 0x29 => ["a", "d", "b", "e", "c", "f"].iter()
                .zip([1., 0., 0., 1., 0., 0.])
                .map(|(field, default)| number_any(vm, matrix.data, field).unwrap_or(default)).collect(),
            list if list.tag == 0x28 && (6..=20).contains(&vm.lists().len(list.data)) =>
                vm.lists().items(list.data).into_iter().take(16).map(|v| number(v, 0.0)).collect(),
            _ => Vec::new(),
        },
        ..defaults
    };
    gradient(vm, get("gradient"), &mut fixed);
    let values: Vec<(u16, Value)> = SLOTS.iter().filter_map(|&(var, name)| {
        let v = get(name);
        if v.tag == 0 { return None; }
        Some((var, value(vm, resources, var, v).unwrap_or(Value::Invalid)))
    }).collect();
    Definition::new(id, &fixed, &values)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_fixed(spawning: f32) -> Fixed {
        Fixed { width: 37, height: 42, count: 9, spawning, ..Fixed::default() }
    }

    /// `/particles/test` of tests/live/client_parity.dme, with icon ordinal 3.
    fn fixture_values() -> Vec<(u16, Value)> {
        vec![
            (ICON, Value::Icons(vec![(3, 1.0)])),
            (ICON_STATE, Value::States(vec![("right_leg".into(), 1.0)])),
            (0xf2, Value::Color([0x33, 0x44, 0x55, 0xff])),
            (0x145, Value::Num(11.0)),
            (0x147, Value::Generator(Generator {
                kind: Kind::Box,
                a: End::Vec { c: [-1.0, -2.0, -3.0], dim: 3 },
                b: End::Vec { c: [3.0, 4.0, 5.0], dim: 3 },
                dist: 0,
            })),
        ]
    }

    fn record(definition: Option<Definition>) -> Record {
        Record { reference: 7, key: 2, definition: definition.map(Arc::new) }
    }

    fn f32s(values: &[f32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    fn cat(parts: &[&[u8]]) -> Vec<u8> {
        parts.concat()
    }

    #[test]
    fn the_fixture_records_have_the_lengths_stock_sent() {
        // The relay counts one cipher byte on top of the plain body:
        // stock's 164, 174 and 23 byte frames are 163, 173 and 22 byte bodies.
        let attached = Definition::new(12, &fixture_fixed(2.0), &fixture_values()).unwrap();
        let attach = frames(Table::Obj, &[record(Some(attached))]);
        assert_eq!(attach.len(), 1);
        assert_eq!(attach[0].0, crate::net::messages::S2C_INVIEW);
        assert_eq!(attach[0].1.len(), 163);

        let mut values = fixture_values();
        values.push((0x146, Value::Num(6.0)));
        let edited = Definition::new(12, &fixture_fixed(4.0), &values).unwrap();
        let edit = frames(Table::Obj, &[record(Some(edited))]);
        assert_eq!(edit[0].1.len(), 173);

        let clear = frames(Table::Obj, &[record(None)]);
        let mut expected = Writer::new();
        expected.u8(1).raw(&[0; 9]).u8(1).u32le(7).u16le(2).u32le(0xffff).u8(0);
        assert_eq!(clear[0].1, expected.into_vec());
        assert_eq!(clear[0].1.len(), 22);
    }

    #[test]
    fn a_record_lists_its_header_fixed_block_and_slots_in_var_order() {
        let definition = Definition::new(12, &fixture_fixed(2.0), &fixture_values()).unwrap();
        let body = frames(Table::Obj, &[record(Some(definition))]).remove(0).1;
        let mut expected = Writer::new();
        expected.u8(1).raw(&[0; 9]).u8(1).u32le(7).u16le(2).u32le(12).u16le(49);
        expected.u16le(37).u16le(42).u16le(9).f32le(2.0);
        expected.raw(&f32s(&[-1000.0; 3])).raw(&f32s(&[1000.0; 3])).raw(&f32s(&[0.0; 3]));
        expected.u8(0).u16le(0);
        // lifespan: a constant number
        expected.u16le(0x145).u8(0x80).u16le(5).u8(0).f32le(11.0);
        // icon: one ordinal with weight 1
        expected.u16le(0x2b).u8(5).u16le(11).u8(0).u16le(1).u32le(3).f32le(1.0);
        // icon_state: one name with weight 1
        expected.u16le(0x2c).u8(6).u16le(17).u8(0).u16le(1).cstr("right_leg").f32le(1.0);
        // position: a box between two vectors
        expected.u16le(0x147).u8(0x20).u16le(25).u8(0)
            .raw(&f32s(&[-1.0, -2.0, -3.0])).raw(&f32s(&[3.0, 4.0, 5.0]));
        // color
        expected.u16le(0xf2).u8(0x82).u16le(5).u8(0).raw(&[0x33, 0x44, 0x55, 0xff]);
        // No more slots, then the frame's tail byte.
        expected.u16le(0).u8(0);
        assert_eq!(body, expected.into_vec());
    }

    #[test]
    fn generators_keep_their_distribution_shape_and_both_ends() {
        let num = |a: f32, b: f32, dist: u8| Value::Generator(Generator {
            kind: Kind::Num, a: End::Num(a), b: End::Num(b), dist,
        });
        // generator("num", -20, 20): two ends.
        assert_eq!(num(-20.0, 20.0, 0).bytes().unwrap(),
            cat(&[&[0, 9, 0, 0], &f32s(&[-20.0, 20.0])]));
        // Equal ends stay a generator; only a plain value uses the constant form.
        assert_eq!(num(3.0, 3.0, 2).bytes().unwrap(),
            cat(&[&[0, 9, 0, 2], &f32s(&[3.0, 3.0])]));
        assert_eq!(Value::Num(3.0).bytes().unwrap(), cat(&[&[0x80, 5, 0, 0], &f32s(&[3.0])]));
        // generator("sphere", 0, 16, NORMAL_RAND): shape 1 before the radii.
        let sphere = Value::Generator(Generator {
            kind: Kind::Sphere, a: End::Num(0.0), b: End::Num(16.0), dist: 1,
        });
        assert_eq!(sphere.bytes().unwrap(),
            cat(&[&[0x21, 11, 0, 1, 1, 0], &f32s(&[0.0, 16.0])]));
        let vector = Value::Generator(Generator {
            kind: Kind::Vector,
            a: End::Vec { c: [0.0, -0.2, 0.0], dim: 2 },
            b: End::Vec { c: [0.0, 0.2, 0.0], dim: 2 },
            dist: 0,
        });
        assert_eq!(vector.bytes().unwrap(),
            cat(&[&[1, 25, 0, 0], &f32s(&[0.0, -0.2, 0.0, 0.0, 0.2, 0.0])]));
        assert_eq!(Value::Vector([0.0, 0.95, 0.0]).bytes().unwrap(),
            cat(&[&[0x81, 13, 0, 0], &f32s(&[0.0, 0.95, 0.0])]));
        // A weighted icon_state list.
        let states = Value::States(vec![("dot".into(), 4.0), ("cross".into(), 1.0)]);
        assert_eq!(states.bytes().unwrap(), cat(&[
            &[6, 21, 0, 0, 2, 0], b"dot\0", &f32s(&[4.0]), b"cross\0", &f32s(&[1.0]),
        ]));
        // A generator made from a non-text type has no wire form.
        let blank = Value::Generator(Generator { kind: Kind::Blank, a: End::Num(0.0), b: End::Num(0.0), dist: 0 });
        assert!(blank.bytes().is_none());
    }

    #[test]
    fn the_fixed_block_carries_transform_and_gradient() {
        let fixed = Fixed {
            transform: vec![2.0, 0.0, 0.0, 0.0, 2.0, 0.0],
            gradient: vec![(0.0, [0xfb, 0xaf, 0x4d, 0xff]), (1.0, [0xfd, 0x48, 0x1c, 0xff])],
            gradient_loop: true,
            gradient_space: 1,
            ..Fixed::default()
        };
        let bytes = fixed.bytes();
        // 46 bytes of sizes, spawning and the three vectors come first.
        assert_eq!(bytes.len(), 46 + 1 + 24 + 2 + 2 * 8 + 2);
        assert_eq!(bytes[46], 6);
        assert_eq!(bytes[47..71].to_vec(), f32s(&[2.0, 0.0, 0.0, 0.0, 2.0, 0.0]));
        assert_eq!(bytes[71..].to_vec(), cat(&[
            &[2, 0], &f32s(&[0.0]), &[0xfb, 0xaf, 0x4d, 0xff],
            &f32s(&[1.0]), &[0xfd, 0x48, 0x1c, 0xff], &[1, 1],
        ]));
        // No transform and no gradient: one zero byte and a zero count.
        assert_eq!(Fixed::default().bytes().len(), 49);
    }

    #[test]
    fn unsupported_nonnull_values_use_the_short_slot_form() {
        let d = Definition::new(12, &Fixed::default(), &[(0x146, Value::Invalid)]).unwrap();
        assert_eq!(d.slots, vec![(0x146, vec![0xff])]);
        assert!(Definition::new(12, &Fixed::default(), &[]).unwrap().slots.is_empty());
    }

    #[test]
    fn mobs_use_the_mob_table_frame_and_ids_skip_the_clear_marker() {
        let frame = frames(Table::Mob, &[record(None)]).remove(0);
        assert_eq!(frame.0, crate::net::messages::S2C_WORLDSTATE);
        let low = Definition::new(0xfffe, &Fixed::default(), &[]).unwrap();
        let high = Definition::new(0xffff, &Fixed::default(), &[]).unwrap();
        assert_eq!((low.id, high.id), (0xfffe, 0x10000));
        // 256 records split into two complete frames.
        let many: Vec<Record> = (0..256).map(|n| Record { reference: n, key: 1, definition: None }).collect();
        let split = frames(Table::Obj, &many);
        assert_eq!(split.len(), 2);
        assert_eq!((split[0].1[10], split[1].1[10]), (250, 6));
        let exact = frames(Table::Obj, &many[..250]);
        assert_eq!((exact[0].1.last(), exact[1].1[10]), (Some(&1), 0));
    }
}
