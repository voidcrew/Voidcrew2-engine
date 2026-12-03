//! Resolve the document declarations a stand-alone stage body cannot see.
//! Can be called before dispatch by document readers that retain the root.
use super::*;
use std::collections::BTreeMap;

pub(crate) struct SolverDeclarations {
    attrs: BTreeMap<String, Node>,
    open: Node,
}
impl SolverDeclarations {
    pub fn read(root: &Node) -> Result<Self, String> {
        let mut attrs = BTreeMap::new();
        for stage in root.req("stages")?.list()? {
            if stage.named("stage")? != "sites" {
                continue;
            }
            let list = stage.named("out")?;
            let names = stage
                .get("attrs")
                .map(|v| {
                    v.list()?
                        .iter()
                        .map(|r| Ok(Node::Text(array::<2>(r)?[0].text()?.to_owned())))
                        .collect::<Result<Vec<_>, String>>()
                })
                .transpose()?
                .unwrap_or_default();
            let schema = Node::List(names);
            if let Some(prev) = attrs.insert(list.to_owned(), schema.clone()) {
                if prev != schema {
                    return Err(format!(
                        "inconsistent attribute names on site list '{list}'"
                    ));
                }
            }
        }
        let mut open = Vec::new();
        if let Some(p) = root.get("palette") {
            for (level, row) in p.entries()? {
                let kinds = row
                    .entries()?
                    .filter(|(_, v)| v.get("vertical").and_then(|v| v.text().ok()) == Some("open"))
                    .map(|(k, _)| Node::Text(k.clone()))
                    .collect::<Vec<_>>();
                if !kinds.is_empty() {
                    open.push((level.clone(), Node::List(kinds)));
                }
            }
        }
        Ok(Self {
            attrs,
            open: Node::Map(open),
        })
    }
    /// Explicit copies are accepted for callers restricted to the original
    /// three-argument Decode seam. Check them against the author declarations.
    pub fn bind(&self, stage: &Node) -> Result<Node, String> {
        let binding = match stage.named("stage")? {
            "feature" => self
                .attrs
                .get(stage.named("for")?)
                .filter(|v| v.list().is_ok_and(|a| !a.is_empty()))
                .map(|v| ("attrs", v)),
            "reach" if stage.named("falls")? != "none" => Some(("open", &self.open)),
            _ => None,
        };
        let mut body = stage.clone();
        if let Some((key, value)) = binding {
            if let Some(actual) = stage.get(key) {
                if actual != value {
                    return Err(format!("{key} does not match document declarations"));
                }
            } else if let Node::Map(fields) = &mut body {
                fields.push((key.to_owned(), value.clone()));
            }
        }
        Ok(body)
    }
}
