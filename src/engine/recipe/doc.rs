mod definition;
pub(crate) use definition::*;

use super::seam::{Kind, LayerId, Level};
use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Node {
    Null,
    Num(f64),
    Text(String),
    List(Vec<Node>),
    Map(Vec<(String, Node)>),
}

impl<'de> Deserialize<'de> for Node {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Read;
        impl<'de> Visitor<'de> for Read {
            type Value = Node;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a recipe JSON value")
            }
            fn visit_unit<E>(self) -> Result<Node, E> {
                Ok(Node::Null)
            }
            fn visit_bool<E>(self, v: bool) -> Result<Node, E> {
                Ok(Node::Num(u8::from(v) as f64))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Node, E> {
                Ok(Node::Num(v as f64))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Node, E> {
                Ok(Node::Num(v as f64))
            }
            fn visit_f64<E>(self, v: f64) -> Result<Node, E> {
                Ok(Node::Num(v))
            }
            fn visit_str<E>(self, v: &str) -> Result<Node, E> {
                Ok(Node::Text(v.into()))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Node, A::Error> {
                let mut rows = vec![];
                while let Some(v) = a.next_element()? {
                    rows.push(v);
                }
                Ok(Node::List(rows))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Node, A::Error> {
                let mut rows = vec![];
                while let Some(kv) = a.next_entry()? {
                    rows.push(kv);
                }
                Ok(Node::Map(rows))
            }
        }
        deserializer.deserialize_any(Read)
    }
}
impl Node {
    pub fn json(s: &str) -> Result<Self, String> {
        serde_json::from_str(s.trim_start_matches('\u{feff}')).map_err(|e| e.to_string())
    }
    pub fn text(&self) -> Result<&str, String> {
        match self {
            Self::Text(s) => Ok(s),
            _ => Err("expected text".into()),
        }
    }
    pub fn num(&self) -> Result<f32, String> {
        match self {
            Self::Num(n) if (*n as f32).is_finite() => Ok(*n as f32),
            _ => Err("expected finite number".into()),
        }
    }
    pub fn integer(&self, max: u32) -> Result<u32, String> {
        match self {
            Self::Num(n) if *n >= 0. && *n <= f64::from(max) && n.fract() == 0. => Ok(*n as u32),
            _ => Err(format!("expected integer in 0..{max}")),
        }
    }
    pub fn list(&self) -> Result<&[Node], String> {
        match self {
            Self::List(a) => Ok(a),
            _ => Err("expected list".into()),
        }
    }
    pub fn map(&self) -> Result<&[(String, Node)], String> {
        match self {
            Self::Map(a) => Ok(a),
            _ => Err("expected object".into()),
        }
    }
    pub fn get(&self, k: &str) -> Option<&Node> {
        self.map()
            .ok()?
            .iter()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v)
    }
    pub fn req(&self, k: &str) -> Result<&Node, String> {
        self.get(k).ok_or_else(|| format!("missing key '{k}'"))
    }
    pub fn keys(&self, allowed: &[&str]) -> Result<(), String> {
        for (k, _) in self.entries()? {
            if !allowed.contains(&k.as_str()) {
                return Err(format!("unknown key '{k}'"));
            }
        }
        Ok(())
    }
    /// Iterate a dictionary after checking duplicate keys. Free-text notes are metadata.
    pub fn entries(&self) -> Result<impl Iterator<Item = &(String, Node)>, String> {
        let rows = self.map()?;
        let mut seen = BTreeSet::new();
        for (k, v) in rows {
            if !seen.insert(k) {
                return Err(format!("duplicate key '{k}'"));
            }
            if k == "note" {
                v.text().map_err(|e| format!("note: {e}"))?;
            }
        }
        Ok(rows.iter().filter(|(k, _)| k != "note"))
    }
    pub fn items(&self, key: &str) -> Result<&[Node], String> {
        self.req(key)?.list().map_err(|e| format!("{key}: {e}"))
    }
    pub fn number(&self, key: &str) -> Result<f32, String> {
        self.req(key)?.num().map_err(|e| format!("{key}: {e}"))
    }
    pub fn named(&self, k: &str) -> Result<&str, String> {
        self.req(k)?.text().map_err(|e| format!("{k}: {e}"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Grid {
    Kind(Level),
    Field(LayerId),
    Mask(LayerId),
    Tag(LayerId),
}

#[derive(Default, Debug)]
pub(crate) struct Names {
    pub levels: Vec<String>,
    pub kinds: Vec<Vec<String>>,
    pub grids: BTreeMap<(Option<Level>, String), Grid>,
    pub field_count: usize,
    pub mask_count: usize,
    pub tag_values: Vec<Vec<String>>,
    pub biome_tags: BTreeSet<LayerId>,
    pub sets: BTreeMap<String, Vec<(Level, Kind)>>,
    pub params: Vec<String>,
    pub defaults: Vec<[f32; 3]>,
    pub sites: Vec<String>,
    pub counters: Vec<String>,
    pub palette: Vec<String>,
    pub connectors: BTreeMap<String, Connector>,
}

pub(crate) fn index(items: &[String], s: &str, what: &str) -> Result<usize, String> {
    items
        .iter()
        .position(|item| item == s)
        .ok_or_else(|| format!("unknown {what} '{s}'"))
}
fn strings(n: &Node, limit: usize) -> Result<Vec<String>, String> {
    let mut names = vec![];
    for v in n.list()? {
        let s = v.text()?;
        if names.iter().any(|x| x == s) {
            return Err(format!("duplicate name '{s}'"));
        }
        names.push(s.to_owned());
    }
    if names.len() > limit {
        return Err(format!("too many names (limit {limit})"));
    }
    Ok(names)
}
fn collect_classic_turfs(root: &Node) -> Result<Vec<String>, String> {
    let mut turfs = Vec::new();
    let mut push = |s: &str| {
        if !turfs.iter().any(|t| t == s) {
            turfs.push(s.to_owned());
        }
    };
    if let Some(biomes) = root.get("biomes") {
        for (_, row) in biomes.entries()? {
            for key in ["open", "closed"] {
                if let Some(v) = row.get(key) {
                    for pair in v.list()? {
                        if let Some(Node::Text(s)) = pair.list()?.first() {
                            push(s);
                        }
                    }
                }
            }
        }
    }
    if let Some(stages) = root.get("stages") {
        for stage in stages.list()? {
            match stage.get("stage").and_then(|v| v.text().ok()) {
                Some("ore") => {
                    if let Some(walls) = stage.get("walls") {
                        for (wall, cfg) in walls.entries()? {
                            push(wall);
                            if let Some(specials) = cfg.get("specials") {
                                for pair in specials.list()? {
                                    if let Some(Node::Text(s)) = pair.list()?.first() {
                                        push(s);
                                    }
                                }
                            }
                        }
                    }
                }
                Some("rivers") => {
                    if let Some(Node::Text(s)) = stage.get("turf") {
                        push(s);
                    }
                }
                Some("level_links") => {
                    if let Some(levels) = stage.get("levels") {
                        for row in levels.list()? {
                            if let Some(Node::Text(s)) = row.get("landing_turf") {
                                push(s);
                            }
                        }
                    }
                }
                _ => (),
            }
        }
    }
    if turfs.is_empty() {
        turfs.push("turf".into());
    }
    Ok(turfs)
}

impl Names {
    pub fn level(&self, s: &str) -> Result<Level, String> {
        index(&self.levels, s, "level").map(|i| i as Level)
    }
    pub fn kind(&self, l: Level, s: &str) -> Result<Kind, String> {
        index(
            &self.kinds[l as usize],
            s,
            &format!("kind on level '{}'", self.levels[l as usize]),
        )
        .map(|i| i as Kind)
    }
    pub fn site(&self, s: &str) -> Result<usize, String> {
        index(&self.sites, s, "site list")
    }
    pub fn counter(&self, s: &str) -> Result<usize, String> {
        index(&self.counters, s, "counter")
    }
    pub fn palette_id(&self, s: &str) -> Result<u32, String> {
        index(&self.palette, s, "palette name").map(|i| i as u32)
    }
    pub fn grid(&self, level: Option<Level>, s: &str) -> Result<Grid, String> {
        if s == "kind" {
            return level
                .map(Grid::Kind)
                .ok_or_else(|| "kind needs a level".into());
        }
        let name = s.to_owned();
        self.grids
            .get(&(level, name.clone()))
            .or_else(|| self.grids.get(&(None, name)))
            .copied()
            .ok_or_else(|| format!("unknown layer '{s}'"))
    }
    fn add_grid(&mut self, l: Option<Level>, s: &str, g: Grid) -> Result<(), String> {
        if s == "kind" || self.grids.contains_key(&(l, s.into())) {
            return Err(format!("duplicate layer '{s}'"));
        }
        self.grids.insert((l, s.into()), g);
        Ok(())
    }
    pub fn from_doc(root: &Node) -> Result<Self, String> {
        let levels = strings(root.req("levels")?, 256).map_err(|e| format!("levels: {e}"))?;
        if levels.is_empty() {
            return Err("levels: expected at least one level".into());
        }
        let mut n = Self {
            levels,
            ..Self::default()
        };
        let kinds = root.req("kinds")?;
        for (level, _) in kinds.entries()? {
            n.level(level).map_err(|e| format!("kinds: {e}"))?;
        }
        for level in &n.levels {
            let row = kinds.req(level)?;
            let names = if row.text() == Ok("turfs") {
                if let Some(entries) = root.get("palette").and_then(|p| p.get(level)) {
                    entries.entries()?.map(|(k, _)| k.clone()).collect()
                } else {
                    collect_classic_turfs(root)?
                }
            } else {
                strings(row, 65536).map_err(|e| format!("kinds.{level}: {e}"))?
            };
            if names.is_empty() || names.len() > 65536 {
                return Err(format!("kinds.{level}: expected 1..65536 kinds"));
            }
            n.kinds.push(names);
        }
        if let Some(params) = root.get("params") {
            for (key, v) in params.entries()? {
                let values = match v {
                    Node::List(a) if a.len() == 3 => [a[0].num()?, a[1].num()?, a[2].num()?],
                    _ => {
                        [v.num().map_err(|_| {
                            format!("params.{key}: expected number or three band values")
                        })?; 3]
                    }
                };
                n.params.push(key.clone());
                n.defaults.push(values);
            }
        }
        if let Some(sets) = root.get("sets") {
            for (key, v) in sets.entries()? {
                let mut values = vec![];
                for name in v.list()? {
                    let name = name.text()?;
                    let (l, k) = name
                        .split_once('.')
                        .ok_or_else(|| format!("sets.{key}: expected level.kind, got '{name}'"))?;
                    let l = n.level(l)?;
                    values.push((l, n.kind(l, k)?));
                }
                values.sort_unstable();
                values.dedup();
                n.sets.insert(key.clone(), values);
            }
        }
        for l in 0..n.levels.len() {
            for s in ["reserved", "no_ruin", "landing"] {
                n.add_grid(Some(l as Level), s, Grid::Mask(n.mask_count))?;
                n.mask_count += 1;
            }
        }
        if let Some(layers) = root.get("layers") {
            layers.keys(&["fields", "masks", "tags", "sites"])?;
            if let Some(v) = layers.get("sites") {
                n.sites = strings(v, usize::MAX)?;
            }
            for group in ["fields", "masks"] {
                if let Some(v) = layers.get(group) {
                    for row in v.list()? {
                        let (s, l) = match row {
                            Node::Text(s) => (s.as_str(), None),
                            _ => {
                                row.keys(&["name", "level"])?;
                                (row.named("name")?, Some(n.level(row.named("level")?)?))
                            }
                        };
                        let g = if group == "fields" {
                            let id = n.field_count;
                            n.field_count += 1;
                            Grid::Field(id)
                        } else {
                            let id = n.mask_count;
                            n.mask_count += 1;
                            Grid::Mask(id)
                        };
                        n.add_grid(l, s, g)?;
                    }
                }
            }
            if let Some(tags) = layers.get("tags") {
                for (s, row) in tags.entries()? {
                    row.keys(&["levels", "values"])?;
                    let is_biomes = row.req("values")?.text() == Ok("biomes");
                    let values = if is_biomes {
                        root.req("biomes")?
                            .entries()?
                            .map(|(k, _)| k.clone())
                            .collect()
                    } else {
                        strings(row.req("values")?, 256)?
                    };
                    if values.is_empty() || values.len() > 256 {
                        return Err(format!("tags.{s}.values: expected 1..256 names"));
                    }
                    for lv in strings(row.req("levels")?, 256)? {
                        let l = n.level(&lv)?;
                        let id = n.tag_values.len();
                        n.add_grid(Some(l), s, Grid::Tag(id))?;
                        if is_biomes {
                            n.biome_tags.insert(id);
                        }
                        n.tag_values.push(values.clone());
                    }
                }
            }
        }
        // Counters are declared by count steps, including steps nested in a group.
        fn counters(steps: &Node, out: &mut Vec<String>) -> Result<(), String> {
            for step in steps.list()? {
                if let Some(v) = step.get("count") {
                    let s = v.text()?;
                    if !out.iter().any(|x| x == s) {
                        out.push(s.into());
                    }
                }
                if let Some(children) = step.get("group").and_then(|v| v.get("steps")) {
                    counters(children, out)?;
                }
            }
            Ok(())
        }
        if let Some(stages) = root.get("stages") {
            for (pos, stage) in stages.list()?.iter().enumerate() {
                if stage.get("stage").and_then(|v| v.text().ok()) == Some("feature") {
                    if let Some(steps) = stage.get("steps") {
                        counters(steps, &mut n.counters)
                            .map_err(|e| format!("stage {} (feature).steps: {e}", pos + 1))?;
                    }
                }
            }
        }
        // Intern symbols referenced by plans in document order. The bridge may supply
        // an authoritative game palette separately and reject unbound type names.
        fn symbols(node: &Node, key: &str, names: &mut Vec<String>) {
            fn intern(s: &str, names: &mut Vec<String>) {
                if !names.iter().any(|n| n == s) {
                    names.push(s.into());
                }
            }
            match node {
                Node::Map(map) => {
                    for (k, v) in map {
                        if k == "note" {
                            continue;
                        }
                        if key == "vars" {
                            intern(k, names);
                        }
                        if key == "objects" || key == "areas" {
                            if let Node::Text(s) = v {
                                intern(s, names);
                            }
                        }
                        symbols(v, k, names);
                    }
                }
                Node::List(list) => {
                    for v in list {
                        symbols(v, key, names);
                    }
                }
                Node::Text(s)
                    if matches!(
                        key,
                        "turf" | "object" | "place" | "mob" | "prefab" | "default" | "name"
                    ) =>
                {
                    intern(s, names)
                }
                _ => (),
            }
        }
        n.palette = ["arg", "dir", "icon_state", "light"]
            .map(String::from)
            .to_vec();
        symbols(root, "", &mut n.palette);
        if let Some(defs) = root.get("connectors") {
            for (name, row) in defs.entries()? {
                let connector =
                    Connector::decode(row, &n).map_err(|e| format!("connectors.{name}: {e}"))?;
                n.connectors.insert(name.clone(), connector);
            }
        }
        Ok(n)
    }
}
