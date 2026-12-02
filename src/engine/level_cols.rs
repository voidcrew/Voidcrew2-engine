//! WP-35's temporary implementation of the WP-33 tile-column interface.
//! Only the synthetic probe declares a binding here. Production uses engine::vars.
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
            if values.len() != 4
                || api::arg_text(cx, &values, 2)? != "tile"
                || api::arg_text(cx, &values, 3)? != "u8"
            {
                return Err("test stand-in expects a tile u8 binding".into());
            }
            let class = api::arg_class(cx, &values, 0)?;
            let name = api::arg_text(cx, &values, 1)?;
            let field = cx
                .vm
                .string_ids(&name)
                .into_iter()
                .find(|&id| {
                    cx.vm.class_defaults[class as usize]
                        .binary_search_by_key(&id, |v| v.0)
                        .is_ok()
                })
                .unwrap_or(values[1].data);
            tiles.bindings.declare(&name, class, field, ColKind::U8);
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
    class: u32,
    field: u32,
}
#[derive(Default)]
pub(crate) struct Bindings {
    columns: RefCell<Vec<Column>>,
}
impl Bindings {
    pub(crate) fn declare(&self, name: &str, class: u32, field: u32, kind: ColKind) {
        if self.column(name).is_none() {
            self.columns.borrow_mut().push(Column {
                name: name.into(),
                class,
                field,
                kind,
            });
        }
    }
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
            .position(|c| c.class == class && c.field == field)
            .map(|i| ColumnId(i as u16))
    }
    pub(crate) fn kind(&self, c: ColumnId) -> ColKind {
        self.columns.borrow()[usize::from(c.0)].kind
    }
    pub(crate) fn class_has(&self, class: u32) -> bool {
        self.columns.borrow().iter().any(|c| c.class == class)
    }
    // Stand-in values are ordinary counted fields, already cleared on replacement.
    pub(crate) fn clear(&self, _id: u32, _class: u32, _release: impl FnMut(Val)) {}
}
#[allow(dead_code)]
pub(crate) fn col_get(tiles: &TileMap, c: ColumnId, tile: u32) -> Val {
    let field = tiles.bindings.columns.borrow()[usize::from(c.0)].field;
    tiles.own(tile, field).unwrap_or_else(Val::null)
}
pub(crate) fn col_set(tiles: &TileMap, c: ColumnId, tile: u32, v: Val) -> Result<(), ()> {
    let cols = tiles.bindings.columns.borrow();
    let col = cols.get(usize::from(c.0)).ok_or(())?;
    if tiles.class_of(tile) != Some(col.class) {
        return Err(());
    }
    tiles.set_own(tile, col.field, v);
    Ok(())
}
