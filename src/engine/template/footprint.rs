//! Static targets in the map reader's iteration order. No constructors run here.
use super::Template;
use crate::engine::bridge::{self as api, BridgeCx, BridgeOut, BridgeResult};
use crate::runtime::Val;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;

#[derive(Default)]
pub(super) struct Cache {
    files: RefCell<HashMap<PathBuf, (Vec<u8>, Option<Rc<Layout>>)>>,
    resources: RefCell<HashMap<u32, Option<Rc<Layout>>>>,
}

struct Target {
    x: u16,
    y: u16,
    ground: bool,
    fixture: bool,
}
struct Layout {
    size: [u16; 2],
    targets: Vec<Target>,
}

impl Layout {
    fn decode(bytes: &[u8], resolve: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let template =
            Template::parse_with_paths(std::str::from_utf8(bytes).ok()?, resolve).ok()?;
        let mut models = Vec::with_capacity(template.models.len());
        for m in &template.models {
            let [objs @ .., turf, area] = m.members.as_slice() else {
                return None;
            };
            if super::root(&turf.path) != "turf"
                || super::root(&area.path) != "area"
                || objs
                    .iter()
                    .any(|o| !matches!(super::root(&o.path), "obj" | "mob"))
            {
                return None;
            }
            models.push((
                turf.path != "/turf/template_noop" || area.path != "/area/template_noop",
                !objs.is_empty(),
            ));
        }
        let mut targets = Vec::new();
        let mut size = [0u16; 2];
        let mut seen = HashSet::new();
        for block in template.blocks {
            if block.origin[2] != 1 {
                return None;
            }
            for row in (0..block.height).rev() {
                for col in 0..block.width {
                    let x = u16::try_from(block.origin[0] + col).ok()?;
                    let y = u16::try_from(block.origin[1] + row).ok()?;
                    if !seen.insert((x, y)) {
                        return None;
                    }
                    size = [size[0].max(x), size[1].max(y)];
                    let (ground, fixture) =
                        models[block.tiles[(row as usize) * (block.width as usize) + col as usize]];
                    if ground || fixture {
                        targets.push(Target {
                            x: x - 1,
                            y: y - 1,
                            ground,
                            fixture,
                        });
                    }
                }
            }
        }
        (seen.len() == usize::from(size[0]) * usize::from(size[1]))
            .then_some(Self { size, targets })
    }

    fn project<T: Copy>(
        &self,
        origin: (i32, i32),
        dims: (i32, i32),
        at: impl Fn(i32, i32) -> Option<T>,
    ) -> Option<[Vec<T>; 3]> {
        let (ox, oy) = origin;
        if ox < 1
            || oy < 1
            || ox.checked_add(i32::from(self.size[0]) - 1)? > dims.0
            || oy.checked_add(i32::from(self.size[1]) - 1)? > dims.1
        {
            return None;
        }
        let mut ground = Vec::new();
        let mut fixtures = Vec::new();
        let mut boundary = Vec::new();
        let mut seen = HashSet::new();
        for t in &self.targets {
            let (x, y) = (ox + i32::from(t.x), oy + i32::from(t.y));
            let tile = at(x, y)?;
            if t.ground {
                ground.push(tile)
            }
            if t.fixture {
                fixtures.push(tile)
            }
            for ny in (y - 1).max(1)..=y.saturating_add(1).min(dims.1) {
                for nx in (x - 1).max(1)..=x.saturating_add(1).min(dims.0) {
                    if seen.insert((nx, ny)) {
                        boundary.push(at(nx, ny)?);
                    }
                }
            }
        }
        Some([ground, fixtures, boundary])
    }
}

impl Cache {
    fn layout(&self, cx: &BridgeCx, path: Val) -> Option<Rc<Layout>> {
        let decode = |bytes: &[u8]| {
            Layout::decode(bytes, |p| {
                let class = cx.vm.text_to_path(p);
                cx.vm
                    .class_paths
                    .get(class.data as usize)
                    .filter(|_| matches!(class.tag, 8..=11 | 0x20))
                    .cloned()
            })
            .map(Rc::new)
        };
        if path.tag == 0x0c {
            if let Some(hit) = self.resources.borrow().get(&path.data) {
                return hit.clone();
            }
            let layout = decode(&cx.vm.icon_store.resource(path.data)?);
            self.resources
                .borrow_mut()
                .insert(path.data, layout.clone());
            return layout;
        }
        if !matches!(path.tag, 6 | 0x27) {
            return None;
        }
        let file = cx.vm.resolve_path(&cx.vm.string_of(path.data));
        let bytes = std::fs::read(&file).ok()?;
        if let Some((old, layout)) = self.files.borrow().get(&file)
            && old == &bytes
        {
            return layout.clone();
        }
        let layout = decode(&bytes);
        self.files
            .borrow_mut()
            .insert(file, (bytes, layout.clone()));
        layout
    }
}

pub(super) fn read(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let project = || {
        let w = u16::try_from(api::arg_int(cx, a, 2).ok()?).ok()?;
        let h = u16::try_from(api::arg_int(cx, a, 3).ok()?).ok()?;
        let grid = cx.vm.world.grid.borrow();
        let id = api::arg_object(cx, a, 1).ok()?;
        let (x, y, z) = grid.positions.coords(id)?;
        let (mw, mh, _) = grid.dimensions;
        drop(grid);
        if cx.vm.turf_at(x, y, z) != Some(id) {
            return None;
        }
        let layout = cx.vm.engine.templates.footprints.layout(cx, a[0])?;
        if layout.size != [w, h] {
            return None;
        }
        let [ground, fixtures, air] = layout.project((x, y), (mw, mh), |x, y| {
            cx.vm.turf_at(x, y, z).map(Val::object)
        })?;
        Some(api::make_assoc(
            cx,
            &[
                ("ground", api::make_list(cx, &ground)),
                ("fixtures", api::make_list(cx, &fixtures)),
                ("air_boundary", api::make_list(cx, &air)),
            ],
        ))
    };
    Ok(BridgeOut::Value(project().unwrap_or_else(Val::null)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn edited_fixtures_noops_order_clipping_and_rejections() {
        let source = r#""a" = (/mob/custom{name = "edited"},/turf/template_noop,/area/template_noop)
"b" = (/turf/plain{name = "floor"},/area/template_noop)
"c" = (/turf/template_noop,/area/custom)
"d" = (/turf/template_noop,/area/template_noop)
(2,1,1) = {"
a
b
"}
(1,1,1) = {"
c
d
"}"#;
        let parse = |s: &str| Layout::decode(s.as_bytes(), |p| Some(p.into()));
        let layout = parse(source).unwrap();
        let [ground, fixtures, air] = layout.project((1, 1), (3, 2), |x, y| Some((x, y))).unwrap();
        assert_eq!(ground, [(2, 1), (1, 2)]);
        assert_eq!(fixtures, [(2, 2)]);
        assert_eq!(air, [(1, 1), (2, 1), (3, 1), (1, 2), (2, 2), (3, 2)]);
        assert!(
            layout
                .project((3, 1), (3, 2), |x, y| Some((x, y)))
                .is_none()
        );
        for replacement in ["(2,1,1)", "(1,1,2)", "(3,1,1)"] {
            // A shifted first block leaves a gap only when moved beyond both starting columns.
            let bad = if replacement == "(3,1,1)" {
                source.replace("(2,1,1)", "(3,1,1)")
            } else {
                source.replace("(1,1,1)", replacement)
            };
            assert!(parse(&bad).is_none());
        }
    }
}
