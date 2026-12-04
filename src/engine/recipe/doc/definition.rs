use super::super::{
    expr::{Expr, Scope},
    input::Input,
    seam::{Kind, Level, Stage},
    stage::{
        self,
        core::{Check, expression},
    },
};
use super::{Names, Node};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Side {
    Lower,
    Upper,
}
impl Side {
    fn read(n: &Node) -> Result<Self, String> {
        match n.text()? {
            "lower" => Ok(Self::Lower),
            "upper" => Ok(Self::Upper),
            s => Err(format!("expected lower or upper, found '{s}'")),
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Endpoint {
    Offset(i16, i16, Side),
    Adjacent(Side),
}
impl Endpoint {
    fn read(n: &Node) -> Result<Self, String> {
        let offset = |v: &Node| -> Result<i16, String> {
            match v {
                Node::Num(x)
                    if x.fract() == 0. && (i16::MIN as f64..=i16::MAX as f64).contains(x) =>
                {
                    Ok(*x as i16)
                }
                _ => Err("expected integer offset".into()),
            }
        };
        match n.list()? {
            [x, y, l] => Ok(Self::Offset(offset(x)?, offset(y)?, Side::read(l)?)),
            [a, l] if a.text() == Ok("adjacent") => Ok(Self::Adjacent(Side::read(l)?)),
            _ => Err("expected [dx,dy,side] or [adjacent,side]".into()),
        }
    }
}
#[derive(Debug)]
pub(crate) struct Connector {
    pub object: u32,
    pub on: Side,
    pub dir: Option<String>,
    pub moves: Vec<(Endpoint, Endpoint, bool)>,
    pub catches_fall: bool,
}
impl Connector {
    pub(super) fn decode(b: &Node, n: &Names) -> Result<Self, String> {
        fn flag(b: &Node, k: &str) -> Result<bool, String> {
            Ok(b.get(k)
                .map(|v| v.integer(1))
                .transpose()
                .map_err(|e| format!("{k}: {e}"))?
                .unwrap_or(0)
                == 1)
        }
        b.keys(&["object", "on", "dir", "moves", "catches_fall"])?;
        let mut moves = vec![];
        if let Some(rows) = b.get("moves") {
            for row in rows.list()? {
                row.keys(&["from", "to", "both"])?;
                moves.push((
                    Endpoint::read(row.req("from")?).map_err(|e| format!("moves.from: {e}"))?,
                    Endpoint::read(row.req("to")?).map_err(|e| format!("moves.to: {e}"))?,
                    flag(row, "both")?,
                ));
            }
        }
        Ok(Self {
            object: n.palette_id(b.named("object")?)?,
            on: Side::read(b.req("on")?).map_err(|e| format!("on: {e}"))?,
            dir: b.get("dir").map(Node::text).transpose()?.map(str::to_owned),
            moves,
            catches_fall: flag(b, "catches_fall")?,
        })
    }
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Vertical {
    #[default]
    Solid,
    Open,
    Window,
}
#[derive(Debug)]
pub(crate) struct Tile {
    pub turfs: Vec<(u32, f32)>,
    pub area: Option<u32>,
    pub vertical: Vertical,
}
pub(crate) enum Action {
    Input(Input),
    Stage(Box<dyn Stage>),
    Check(Check),
}
pub(crate) struct Step {
    pub kind: String,
    pub when: Option<Expr>,
    pub action: Action,
}
#[derive(Clone, Debug)]
pub(crate) struct ClassicBiomeDoc {
    pub name: String,
    pub key: String,
    pub open: Vec<(String, u32)>,
    pub closed: Vec<(String, u32)>,
    pub flora_chance: f32,
    pub flora: Vec<(String, u32)>,
    pub feature_chance: f32,
    pub features: Vec<(String, u32)>,
    pub mob_chance: f32,
    pub mobs: Vec<(String, u32)>,
    pub dangerous: Vec<(String, u32)>,
    pub megafauna: Vec<(String, u32)>,
}

pub(crate) struct Recipe {
    pub name: String,
    pub names: Names,
    pub sizes: (u16, u16),
    pub stages: Vec<Step>,
    pub checks: Vec<Check>,
    pub retries: u32,
    pub palette: Vec<Vec<Tile>>,
    pub areas: BTreeMap<String, u32>,
    pub preview: BTreeMap<(Level, Kind), [u8; 3]>,
    pub classic_biomes: Vec<ClassicBiomeDoc>,
    pub classic: Option<Arc<super::super::stage::classic::ClassicContext>>,
}

fn weights(v: &Node) -> Result<Vec<(&str, f32)>, String> {
    let mut rows = vec![];
    for pair in v.list()? {
        let [name, weight] = pair.list()? else {
            return Err("expected [name, weight]".into());
        };
        let weight = weight.num()?;
        if weight <= 0. {
            return Err("weight must be positive".into());
        }
        rows.push((name.text()?, weight));
    }
    if rows.is_empty() {
        return Err("empty weighted list".into());
    }
    Ok(rows)
}
fn int_weights(v: &Node, allow_empty: bool) -> Result<Vec<(String, u32)>, String> {
    let mut rows = vec![];
    for pair in v.list()? {
        let [name, weight] = pair.list()? else {
            return Err("expected [name, weight]".into());
        };
        let weight = weight.integer(u32::MAX)?;
        if weight == 0 {
            return Err("weight must be positive".into());
        }
        rows.push((name.text()?.to_owned(), weight));
    }
    if !allow_empty && rows.is_empty() {
        return Err("empty weighted list".into());
    }
    Ok(rows)
}

fn decode_biomes(root: &Node) -> Result<Vec<ClassicBiomeDoc>, String> {
    let Some(defs) = root.get("biomes") else {
        return Ok(vec![]);
    };
    let mut raw = BTreeMap::new();
    let mut order = Vec::new();
    for (name, row) in defs.entries()? {
        let validate = || -> Result<(), String> {
            row.keys(&[
                "key",
                "inherit",
                "open",
                "closed",
                "flora",
                "features",
                "mobs",
                "dangerous",
                "megafauna",
            ])?;
            row.named("key")?;
            if let Some(parent) = row.get("inherit") {
                defs.req(parent.text()?)?;
            }
            for key in ["open", "closed", "dangerous", "megafauna"] {
                if let Some(v) = row.get(key) {
                    int_weights(v, key != "open").map_err(|e| format!("{key}: {e}"))?;
                }
            }
            for key in ["flora", "features", "mobs"] {
                if let Some(v) = row.get(key) {
                    v.keys(&["chance", "list"])?;
                    let c = v.req("chance")?.num()?;
                    if !(0.0..=100.0).contains(&c) {
                        return Err(format!("{key}.chance: must be in 0..=100"));
                    }
                    int_weights(v.req("list")?, true).map_err(|e| format!("{key}.list: {e}"))?;
                }
            }
            Ok(())
        };
        validate().map_err(|e| format!("biomes.{name}: {e}"))?;
        order.push(name.clone());
        raw.insert(name.as_str(), row);
    }
    fn resolve<'a>(
        name: &'a str,
        raw: &BTreeMap<&'a str, &'a Node>,
        visiting: &mut BTreeSet<&'a str>,
        resolved: &mut BTreeMap<&'a str, ClassicBiomeDoc>,
    ) -> Result<ClassicBiomeDoc, String> {
        if let Some(doc) = resolved.get(name) {
            return Ok(doc.clone());
        }
        if !visiting.insert(name) {
            return Err(format!("biomes.{name}: cyclic inherit"));
        }
        let row = raw[name];
        let mut doc = if let Some(parent) = row.get("inherit") {
            let mut base = resolve(parent.text()?, raw, visiting, resolved)?;
            base.name = name.to_owned();
            base.key = row.named("key")?.to_owned();
            base
        } else {
            ClassicBiomeDoc {
                name: name.to_owned(),
                key: row.named("key")?.to_owned(),
                open: vec![],
                closed: vec![],
                flora_chance: 2.,
                flora: vec![],
                feature_chance: 0.1,
                features: vec![],
                mob_chance: 6.,
                mobs: vec![],
                dangerous: vec![],
                megafauna: vec![],
            }
        };
        if let Some(v) = row.get("open") {
            doc.open = int_weights(v, false)?;
        }
        if let Some(v) = row.get("closed") {
            doc.closed = int_weights(v, true)?;
        }
        if let Some(v) = row.get("flora") {
            doc.flora_chance = v.req("chance")?.num()?;
            doc.flora = int_weights(v.req("list")?, true)?;
        }
        if let Some(v) = row.get("features") {
            doc.feature_chance = v.req("chance")?.num()?;
            doc.features = int_weights(v.req("list")?, true)?;
        }
        if let Some(v) = row.get("mobs") {
            doc.mob_chance = v.req("chance")?.num()?;
            doc.mobs = int_weights(v.req("list")?, true)?;
        }
        if let Some(v) = row.get("dangerous") {
            doc.dangerous = int_weights(v, true)?;
        }
        if let Some(v) = row.get("megafauna") {
            doc.megafauna = int_weights(v, true)?;
        }
        if doc.open.is_empty() {
            return Err(format!("biomes.{name}: open turf list is required"));
        }
        visiting.remove(name);
        resolved.insert(name, doc.clone());
        Ok(doc)
    }
    let mut visiting = BTreeSet::new();
    let mut resolved = BTreeMap::new();
    let mut out = Vec::with_capacity(order.len());
    for name in &order {
        out.push(resolve(name, &raw, &mut visiting, &mut resolved)?);
    }
    Ok(out)
}
fn paint_origin(root: &Node, level: &str, kind: &str) -> String {
    let rows = root
        .get("stages")
        .and_then(|v| v.list().ok())
        .unwrap_or(&[]);
    for (i, b) in rows.iter().enumerate() {
        if b.named("stage") == Ok("paint")
            && b.named("level") == Ok(level)
            && b.get("rules")
                .and_then(|r| r.list().ok())
                .is_some_and(|rules| rules.iter().any(|r| r.named("set") == Ok(kind)))
        {
            return format!("stage {} (paint).rules.set", i + 1);
        }
    }
    "document".into()
}
fn validate_plan_palette(
    stage: &Node,
    kind: &str,
    has: &impl Fn(&str) -> bool,
) -> Result<(), String> {
    // Only these stage operands are game type names. Variables, pad names and
    // template strings share an interner but do not require a game type.
    fn walk(n: &Node, kind: &str, path: &str, has: &impl Fn(&str) -> bool) -> Result<(), String> {
        match n {
            Node::Map(_) => {
                for (key, v) in n.entries()? {
                    let sub = format!("{path}.{key}");
                    if matches!(key.as_str(), "prefab" | "mob" | "place" | "object")
                        || (key == "default" && kind == "fauna")
                    {
                        if let Node::Text(s) = v {
                            if !has(s) {
                                return Err(format!("{sub}: missing game palette entry '{s}'"));
                            }
                        }
                    } else if key == "objects" && kind == "decorate" {
                        for (k, v) in v.entries()? {
                            let s = v.text()?;
                            if !has(s) {
                                return Err(format!("{sub}.{k}: missing game palette entry '{s}'"));
                            }
                        }
                    }
                    walk(v, kind, &sub, has)?;
                }
            }
            Node::List(a) => {
                for (i, v) in a.iter().enumerate() {
                    walk(v, kind, &format!("{path}[{i}]"), has)?;
                }
            }
            _ => (),
        }
        Ok(())
    }
    walk(stage, kind, "", has)
}
impl Recipe {
    pub fn decode(root: &Node) -> Result<Self, String> {
        Self::decode_with(root, None, &[])
    }
    /// The game can supply a type-name palette and additional numeric parameters.
    /// A standalone preview resolves the symbolic palette without a VM.
    pub fn decode_with(
        root: &Node,
        game_palette: Option<&[String]>,
        parameters: &[(String, f32)],
    ) -> Result<Self, String> {
        root.keys(&[
            "recipe",
            "name",
            "sizes",
            "levels",
            "params",
            "kinds",
            "sets",
            "layers",
            "areas",
            "biomes",
            "connectors",
            "stages",
            "palette",
            "checks",
            "preview",
        ])
        .map_err(|e| format!("document: {e}"))?;
        if root
            .req("recipe")?
            .integer(1)
            .map_err(|e| format!("document.recipe: {e}"))?
            != 1
        {
            return Err("document.recipe: expected version 1".into());
        }
        let name = root.named("name")?.to_owned();
        let sizes = root.req("sizes")?;
        sizes
            .keys(&["min", "max"])
            .map_err(|e| format!("sizes: {e}"))?;
        let side = |key| {
            sizes
                .req(key)?
                .integer(1024)
                .map(|v| v as u16)
                .map_err(|e| format!("sizes.{key}: {e}"))
        };
        let sizes = (side("min")?, side("max")?);
        if sizes.0 == 0 || sizes.0 > sizes.1 {
            return Err("sizes: expected 1 <= min <= max <= 1024".into());
        }
        let mut names = Names::from_doc(root).map_err(|e| format!("document declarations: {e}"))?;
        for (key, v) in parameters {
            if !v.is_finite() {
                return Err(format!("game_params.{key}: expected finite number"));
            }
            if let Some(i) = names.params.iter().position(|s| s == key) {
                names.defaults[i] = [*v; 3];
            } else {
                names.params.push(key.clone());
                names.defaults.push([*v; 3]);
            }
        }
        let classic_biomes = decode_biomes(root)?;
        let has = |s: &str| game_palette.is_none_or(|p| p.iter().any(|v| v == s));
        let symbol = |s: &str| -> Result<u32, String> {
            if !has(s) {
                return Err(format!("missing game palette entry '{s}'"));
            }
            names.palette_id(s)
        };
        let mut areas = BTreeMap::new();
        if let Some(v) = root.get("areas") {
            for (key, v) in v.entries()? {
                areas.insert(
                    key.clone(),
                    symbol(v.text()?).map_err(|e| format!("areas.{key}: {e}"))?,
                );
            }
        }
        for (key, c) in &names.connectors {
            let s = &names.palette[c.object as usize];
            if !has(s) {
                return Err(format!(
                    "connectors.{key}.object: missing game palette entry '{s}'"
                ));
            }
        }
        let kinds_node = root.req("kinds")?;
        let mut palette = vec![];
        if let Some(table) = root.get("palette") {
            for (level, row) in table.entries()? {
                let l = names.level(level).map_err(|e| format!("palette: {e}"))?;
                for (k, _) in row.entries()? {
                    names
                        .kind(l, k)
                        .map_err(|e| format!("palette.{level}: {e}"))?;
                }
            }
            for (l, level) in names.levels.iter().enumerate() {
                if kinds_node.req(level)?.text() == Ok("turfs") && table.get(level).is_none() {
                    palette.push(vec![]);
                    continue;
                }
                let mut tiles = vec![];
                for k in &names.kinds[l] {
                    let tile = || -> Result<Tile, String> {
                        let entry = table.req(level)?.req(k)?;
                        entry.keys(&["turf", "area", "vertical"])?;
                        let turf = entry.req("turf")?;
                        let weights = match turf {
                            Node::Text(s) => vec![(s.as_str(), 1.)],
                            _ => weights(turf)?,
                        };
                        let turfs = weights
                            .into_iter()
                            .map(|(s, w)| Ok((symbol(s)?, w)))
                            .collect::<Result<_, String>>()?;
                        let area = entry
                            .get("area")
                            .map(|a| {
                                let key = a.text()?;
                                areas
                                    .get(key)
                                    .copied()
                                    .ok_or_else(|| format!("unknown area '{key}'"))
                            })
                            .transpose()?;
                        let vertical = match entry.get("vertical").map(Node::text).transpose()? {
                            None | Some("solid") => Vertical::Solid,
                            Some("open") => Vertical::Open,
                            Some("window") => Vertical::Window,
                            Some(s) => return Err(format!("vertical: unknown class '{s}'")),
                        };
                        Ok(Tile {
                            turfs,
                            area,
                            vertical,
                        })
                    };
                    tiles.push(tile().map_err(|e| {
                        format!("{}: palette.{level}.{k}: {e}", paint_origin(root, level, k))
                    })?);
                }
                palette.push(tiles);
            }
        } else {
            for level in &names.levels {
                if kinds_node.req(level)?.text() != Ok("turfs") {
                    return Err("missing key 'palette'".into());
                }
                palette.push(vec![]);
            }
        }
        let mut preview = BTreeMap::new();
        if let Some(v) = root.get("preview") {
            for (level, row) in v.entries()? {
                let l = names.level(level).map_err(|e| format!("preview: {e}"))?;
                for (k, v) in row.entries()? {
                    let id = names
                        .kind(l, k)
                        .map_err(|e| format!("preview.{level}: {e}"))?;
                    let color = v.text()?;
                    let s = color.strip_prefix('#').unwrap_or("");
                    if s.len() != 6 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
                        return Err(format!("preview.{level}.{k}: expected #RRGGBB"));
                    }
                    let rgb = u32::from_str_radix(s, 16).unwrap().to_be_bytes();
                    preview.insert((l, id), [rgb[1], rgb[2], rgb[3]]);
                }
            }
        }
        let mut stages = vec![];
        for (i, stage) in root.items("stages")?.iter().enumerate() {
            let kind = stage
                .named("stage")
                .map_err(|e| format!("stage {} (unknown).stage: {e}", i + 1))?;
            let decode = || -> Result<Step, String> {
                let when = stage
                    .get("when")
                    .map(|v| {
                        expression(
                            v,
                            &names,
                            &Scope {
                                level: None,
                                locals: &[],
                            },
                            "when",
                        )
                    })
                    .transpose()?;
                if when.as_ref().is_some_and(|e| !e.is_stage_condition()) {
                    return Err("when: expected band, params, counts or scalar math".into());
                }
                let action = if kind == "input" {
                    Action::Input(Input::decode(stage, &names)?)
                } else if kind == "check" {
                    Action::Check(Check::decode(stage, &names, true)?)
                } else {
                    Action::Stage(stage::decode_at(kind, stage, &names, i)?)
                };
                let classic_stage = matches!(
                    kind,
                    "classic_climate"
                        | "automaton"
                        | "bands"
                        | "biome"
                        | "terrain"
                        | "ore"
                        | "dock_strip"
                        | "ruins"
                        | "rivers"
                        | "level_links"
                ) || (kind == "scatter" && stage.get("rolls").is_some())
                    || (kind == "fauna"
                        && stage.get("mode").and_then(|v| v.text().ok()) == Some("classic"));
                if game_palette.is_some() && !classic_stage {
                    validate_plan_palette(stage, kind, &has)?;
                }
                Ok(Step {
                    kind: kind.into(),
                    when,
                    action,
                })
            };
            stages.push(decode().map_err(|e| format!("stage {} ({kind}): {e}", i + 1))?);
        }
        let mut retries = 0;
        let mut checks = vec![];
        if let Some(c) = root.get("checks") {
            c.keys(&["retries", "list"])
                .map_err(|e| format!("checks: {e}"))?;
            retries = c
                .get("retries")
                .map(|v| v.integer(255))
                .transpose()
                .map_err(|e| format!("checks.retries: {e}"))?
                .unwrap_or(0);
            for (i, v) in c.items("list")?.iter().enumerate() {
                checks.push(
                    Check::decode(v, &names, false)
                        .map_err(|e| format!("end check {}: {e}", i + 1))?,
                );
            }
        }
        Ok(Self {
            name,
            names,
            sizes,
            stages,
            checks,
            retries,
            palette,
            areas,
            preview,
            classic_biomes,
            classic: None,
        })
    }
}
