//! WP-35's temporary implementation of the WP-33 tile-column interface.
//! Only engine probes declare bindings here. Production uses engine::vars.
use crate::engine::bridge::{self as api, BridgeEntry, BridgeOut};
use crate::engine::tiles::TileMap;
use crate::runtime::Val;
use std::cell::RefCell;

// WP-33 registers its implementation in SYSTEMS, ahead of test entries.
pub(crate) const TEST_BIND: BridgeEntry = BridgeEntry {
    name: "rd_var_bind",
    system: "level",
    min_args: 1,
    max_args: 1,
    call: |cx, args| {
        let tiles = cx
            .vm
            .world
            .tiles
            .as_deref()
            .ok_or("test binding requires tiles")?;
        for row in api::list_items(cx, args[0])? {
            let values = api::list_items(cx, row)?;
            if values.len() != 4 || api::arg_text(cx, &values, 2)? != "tile" {
                return Err("test stand-in expects a tile binding".into());
            }
            let kind = match api::arg_text(cx, &values, 3)?.as_str() {
                "bit" => ColKind::Bit,
                "u8" => ColKind::U8,
                "u32" => ColKind::U32,
                "val" => ColKind::Val,
                "palette8" => ColKind::Palette8,
                "palette16" => ColKind::Palette16,
                _ => return Err("unsupported test binding".into()),
            };
            let class = api::arg_class(cx, &values, 0)?;
            let name = api::arg_text(cx, &values, 1)?;
            let ids = cx.vm.string_ids(&name);
            let mut field_by_class = std::collections::HashMap::new();
            for (i, &tag) in cx.frame.class_tags.iter().enumerate() {
                let mut parents = std::iter::successors(Some(i as u32), |&p| {
                    cx.vm
                        .class_parents
                        .get(p as usize)
                        .copied()
                        .filter(|&next| next != 0xffff && next != p)
                })
                .take(cx.vm.class_paths.len());
                if tag == 0x0a && parents.any(|p| p == class) {
                    if let Some(&field) = ids
                        .iter()
                        .find(|&&f| crate::runtime::vars_known(cx.frame, i, f))
                    {
                        field_by_class.insert(i as u32, field);
                    }
                }
            }
            if !field_by_class.contains_key(&class) {
                return Err(format!("undeclared test field {name}"));
            }
            if let Some(id) = tiles.bindings.column(&name) {
                let mut cols = tiles.bindings.columns.borrow_mut();
                let col = &mut cols[usize::from(id.0)];
                if col.kind != kind {
                    return Err(format!("conflicting test binding for {name}"));
                }
                col.field_by_class.extend(field_by_class);
            } else {
                tiles.bindings.columns.borrow_mut().push(Column {
                    name,
                    kind,
                    field_by_class,
                });
            }
        }
        Ok(BridgeOut::Value(Val::num(
            tiles.bindings.columns.borrow().len() as f32,
        )))
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ColumnId(pub u16);
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ColKind {
    Bit,
    U8,
    U16,
    U32,
    F32,
    Val,
    Palette8,
    Palette16,
}

struct Column {
    name: String,
    kind: ColKind,
    field_by_class: std::collections::HashMap<u32, u32>,
}
#[derive(Default)]
pub(crate) struct Bindings {
    columns: RefCell<Vec<Column>>,
}
impl Bindings {
    pub(crate) fn column(&self, name: &str) -> Option<ColumnId> {
        self.columns
            .borrow()
            .iter()
            .position(|c| c.name == name)
            .map(|i| ColumnId(i as u16))
    }
    pub(crate) fn find(&self, class: u32, field: u32) -> Option<ColumnId> {
        self.columns
            .borrow()
            .iter()
            .position(|c| c.field_by_class.get(&class) == Some(&field))
            .map(|i| ColumnId(i as u16))
    }
    pub(crate) fn kind(&self, c: ColumnId) -> ColKind {
        self.columns.borrow()[usize::from(c.0)].kind
    }
    pub(crate) fn class_has(&self, class: u32) -> bool {
        self.columns
            .borrow()
            .iter()
            .any(|c| c.field_by_class.contains_key(&class))
    }
    // Stand-in values are ordinary counted fields, already cleared on replacement.
    pub(crate) fn clear(&self, _id: u32, _class: u32, _release: impl FnMut(Val)) {}
}
#[allow(dead_code)]
pub(crate) fn col_get(tiles: &TileMap, c: ColumnId, tile: u32) -> Val {
    let cols = tiles.bindings.columns.borrow();
    tiles
        .class_of(tile)
        .and_then(|class| cols[usize::from(c.0)].field_by_class.get(&class))
        .and_then(|&field| tiles.own(tile, field))
        .unwrap_or_else(Val::null)
}
pub(crate) fn col_set(tiles: &TileMap, c: ColumnId, tile: u32, v: Val) -> Result<(), ()> {
    let cols = tiles.bindings.columns.borrow();
    let col = cols.get(usize::from(c.0)).ok_or(())?;
    let field = col
        .field_by_class
        .get(&tiles.class_of(tile).ok_or(())?)
        .ok_or(())?;
    tiles.set_own(tile, *field, v);
    Ok(())
}
