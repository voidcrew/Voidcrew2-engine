//! A tile view borrows only Sync level, image and column payloads. Coordinate
//! pages, the VM's Rc handles, counts, and the first-in-area memo stay private.
use super::*;
use crate::engine::vars::{ColumnId, FrozenBindings};

#[derive(Clone, Copy)]
pub(crate) struct FrozenTiles<'a> {
    width: u16,
    height: u16,
    levels: &'a [Level],
    images: &'a [ImageRow],
    bindings: FrozenBindings<'a>,
    type_field: u32,
}

impl TileMap {
    pub(crate) fn with_frozen<R>(
        &self,
        token: &FrozenToken,
        bindings: FrozenBindings<'_>,
        f: impl FnOnce(FrozenTiles<'_>) -> R,
    ) -> R {
        drop(self.erased.borrow_mut());
        let levels = self.levels.reserve(token);
        let images = self.images.reserve(token);
        f(FrozenTiles {
            width: self.width.get(),
            height: self.height.get(),
            levels: levels.read(token),
            images: images.read(token),
            bindings,
            type_field: self.type_field,
        })
    }
}

/// Decoded metadata for a live coordinate. Packed palette indices stay internal.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TileInfo {
    pub(crate) class: u32,
    pub(crate) area: Option<u32>,
    pub(crate) flags: u8,
    pub(crate) image: u16,
    pub(crate) look: Option<LookKey>,
}

impl FrozenTiles<'_> {
    pub(crate) fn len(&self) -> usize {
        usize::from(self.width) * usize::from(self.height) * self.levels.len()
    }

    pub(crate) fn id_at(&self, index: usize) -> Option<u32> {
        if index >= self.len() {
            return None;
        }
        let (w, h) = (usize::from(self.width), usize::from(self.height));
        Some(tile_id(
            (index % w + 1) as u16,
            (index / w % h + 1) as u16,
            (index / w / h + 1) as u16,
        ))
    }

    pub(crate) fn value_page_count(&self) -> usize {
        usize::from(self.width.div_ceil(16)) * usize::from(self.height.div_ceil(16)) * self.levels.len()
    }

    fn page_origin(&self, page: usize) -> (usize, u16, u16) {
        let nx = usize::from(self.width.div_ceil(16));
        let ny = usize::from(self.height.div_ceil(16));
        (page / (nx * ny), (page % nx) as u16 * 16 + 1, (page / nx % ny) as u16 * 16 + 1)
    }

    pub(crate) fn value_page(&self, page: usize) -> Option<(&std::sync::Mutex<crate::runtime::reclaim::FieldPage>, u32)> {
        let (z, x, y) = self.page_origin(page);
        let key = usize::from(slot(tile_id(x, y, 1)).0);
        Some((self.levels[z].value_pages.get(key)?, self.bindings.generation))
    }

    pub(crate) fn value_page_fields(&self, page: usize, loc: u32, mut visit: impl FnMut(u32, Val)) {
        let (z, x0, y0) = self.page_origin(page);
        for y in y0..=(y0 + 15).min(self.height) {
            for x in x0..=(x0 + 15).min(self.width) {
                self.fields(tile_id(x, y, z as u16 + 1), loc, &mut visit);
            }
        }
    }

    pub(crate) fn ids(&self) -> impl Iterator<Item = u32> + use<> {
        let (w, h, d) = (self.width, self.height, self.levels.len() as u16);
        (1..=d).flat_map(move |z| (1..=h).flat_map(move |y| (1..=w).map(move |x| tile_id(x, y, z))))
    }

    fn level(&self, id: u32) -> Option<&Level> {
        let (x, y, z) = tile_xyz(id);
        if !is_tile(id) || x > self.width || y > self.height {
            return None;
        }
        self.levels.get(usize::from(z - 1))
    }

    pub(crate) fn tile(&self, id: u32) -> Option<TileInfo> {
        let level = self.level(id)?;
        let cell = level.cell(id);
        let class = level.classes.decode(id, cell.class);
        if class == DELETED_CLASS {
            return None;
        }
        let area = level.areas.decode(id, cell.area);
        let look = level.look_key(cell, || class);
        Some(TileInfo {
            class,
            area: (area != NONE).then_some(area),
            flags: cell.flags,
            image: cell.image,
            look,
        })
    }

    pub(crate) fn arrival(&self, id: u32) -> Option<u64> {
        self.tile(id)?.area?;
        self.level(id)?.arrival(id)
    }

    fn image(&self, id: u16) -> Option<&ImageRow> {
        self.images.get(usize::from(id.checked_sub(1)?))
    }

    pub(crate) fn own(&self, id: u32, field: u32, loc: u32) -> Option<Val> {
        let tile = self.tile(id)?;
        if field == loc {
            return tile.area.map(Val::object);
        }
        if field == self.type_field {
            return Some(Val {
                tag: 0x0a,
                data: tile.class,
            });
        }
        self.stored_own(id, tile, field)
    }

    fn stored_own(&self, id: u32, tile: TileInfo, field: u32) -> Option<Val> {
        let image = self.image(tile.image);
        let field = image.map_or(field, |i| i.canonical(field));
        let m = self.bindings.member(tile.class, field);
        let stored = m.map_or(field, |m| m.field);
        m.and_then(|m| self.bindings.own(id, m))
            .or_else(|| self.level(id)?.row(id)?.get(&stored).copied())
            .or_else(|| image?.value(field))
    }

    /// Visit effective own fields, including image-backed fields and the
    /// synthetic type and loc. The visitation order is storage order.
    pub(crate) fn fields(&self, id: u32, loc: u32, mut visit: impl FnMut(u32, Val)) {
        let Some(tile) = self.tile(id) else { return };
        let row = self.level(id).and_then(|l| l.row(id));
        let synthetic = |f| f == loc || f == self.type_field;
        if let Some(row) = row {
            for (field, value) in row.entries().filter(|(f, _)| !synthetic(*f)) {
                visit(field, value);
            }
        }
        self.bindings.entries(id, tile.class, |field, value| {
            if !synthetic(field) {
                visit(field, value);
            }
        });
        if let Some(image) = self.image(tile.image) {
            for &(field, value) in &image.values {
                let m = self.bindings.member(tile.class, field);
                let stored = m.map_or(field, |m| m.field);
                if !synthetic(stored)
                    && row.and_then(|r| r.get(&stored)).is_none()
                    && m.and_then(|m| self.bindings.own(id, m)).is_none()
                {
                    visit(stored, value);
                }
            }
        }
        visit(
            self.type_field,
            Val {
                tag: 0x0a,
                data: tile.class,
            },
        );
        if let Some(area) = tile.area {
            visit(loc, Val::object(area));
        }
    }

    /// Native column semantics: a DM spill reads as the class default. The VM's
    /// one-shot warning is deliberately outside this read path.
    pub(crate) fn column(&self, id: u32, column: ColumnId) -> Option<Val> {
        let tile = self.tile(id)?;
        let m = self.bindings.by_column(tile.class, column)?;
        if self
            .level(id)?
            .row(id)
            .and_then(|r| r.get(&m.field))
            .is_some()
        {
            return Some(m.default.unwrap_or_else(Val::null));
        }
        Some(
            self.stored_own(id, tile, m.field)
                .or(m.default)
                .unwrap_or_else(Val::null),
        )
    }
}
