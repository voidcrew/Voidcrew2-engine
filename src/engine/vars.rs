//! DM field bindings. A presence bit distinguishes an explicit default (including
//! null) from an inherited value. Only chunks containing non-default writes
//! allocate a typed payload. Column IDs are stable for the life of this world.
use crate::engine::bridge::{self, BridgeCx, BridgeEntry, BridgeOut, BridgeResult};
use crate::engine::level::Rect;
use crate::engine::tiles::{TileMap, is_tile, tile_id};
use crate::runtime::{Val, class_default_value, refcount::counted};
use std::cell::{Cell, OnceCell};
use crate::engine::phase::{PhaseCell, FrozenToken};
use std::collections::{HashMap, HashSet};

mod frozen;
pub(crate) use frozen::FrozenBindings;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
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

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct ColumnId(pub u16);

#[derive(Clone, Copy)]
pub(crate) struct Member {
    pub(crate) column: ColumnId,
    pub(crate) field: u32,
    pub(crate) default: Option<Val>,
}

/// A resolved class field and the last observed offset in sparse instance storage.
#[derive(Clone, Copy)]
pub(crate) struct FieldSlot<'a> {
    pub(crate) member: Option<Member>,
    pub(crate) default: Option<Val>,
    pub(crate) position: &'a Cell<usize>,
}

#[derive(Clone, Default)]
struct Class {
    aliases: Vec<(u32, usize)>,
    members: Vec<Member>,
}

#[derive(Clone, Default)]
struct Schema {
    names: HashMap<String, ColumnId>,
    kinds: Vec<(ColKind, bool)>,
    has_tracked_default: Vec<bool>,
    column_fields: Vec<Vec<u32>>,
    classes: Vec<Option<Box<Class>>>,
    declarations: HashSet<(u32, ColumnId)>,
}

impl Schema {
    fn row(&self, class: u32) -> Option<&Class> {
        self.classes.get(class as usize)?.as_deref()
    }

    fn member(&self, class: u32, field: u32) -> Option<Member> {
        let row = self.row(class)?;
        let at = row.aliases.binary_search_by_key(&field, |&(id, _)| id).ok()?;
        Some(row.members[row.aliases[at].1])
    }
}

#[derive(Default)]
pub(crate) struct Bindings {
    generation: Cell<u32>,
    flags: OnceCell<Box<[Cell<bool>]>>,
    schema: PhaseCell<Schema>,
    data: PhaseCell<Vec<Column>>,
}

#[derive(Default)]
pub(crate) struct DroppedPages(Vec<Page>);

impl DroppedPages {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Bindings {
    pub(crate) fn column_bytes(&self) -> usize {
        use crate::engine::memory::{map_bytes, vec_bytes};
        let columns = self.data.borrow();
        vec_bytes(&columns) + columns.iter().map(|c| {
            let blocks: usize = c.pages.values().filter_map(|page| page.payload.as_ref()).map(|p| match p {
                Payload::Bits(b) => size_of_val(b.as_ref()),
                Payload::Bytes(b) => size_of_val(b.as_ref()),
                Payload::Shorts(b) => size_of_val(b.as_ref()),
                Payload::Words(b) => size_of_val(b.as_ref()),
                Payload::Values(b) => size_of_val(b.as_ref()),
            }).sum();
            map_bytes(&c.pages) + blocks + map_bytes(&c.palette.indices)
                + vec_bytes(&c.palette.values) + vec_bytes(&c.palette.free)
        }).sum::<usize>()
    }

    pub(crate) fn generation(&self) -> u32 { self.generation.get() }

    pub(crate) fn active(&self) -> bool {
        self.flags.get().is_some()
    }
    #[inline]
    pub(crate) fn class_has(&self, class: u32) -> bool {
        self.flags
            .get()
            .and_then(|v| v.get(class as usize))
            .is_some_and(Cell::get)
    }

    pub(crate) fn find(&self, class: u32, field: u32) -> Option<ColumnId> {
        self.member(class, field).map(|m| m.column)
    }

    pub(crate) fn column(&self, name: &str) -> Option<ColumnId> {
        self.schema.borrow().names.get(name).copied()
    }

    /// Decode a level builder's byte stream using the kind declared by DM.
    pub(crate) fn kind(&self, column: ColumnId) -> ColKind {
        self.schema.borrow().kinds[usize::from(column.0)].0
    }

    pub(crate) fn member(&self, class: u32, field: u32) -> Option<Member> {
        self.schema.borrow().member(class, field)
    }

    fn by_column(&self, class: u32, column: ColumnId) -> Option<Member> {
        self.schema
            .borrow()
            .row(class)?
            .members
            .iter()
            .find(|m| m.column == column)
            .copied()
    }

    pub(crate) fn own(&self, id: u32, m: Member) -> Option<Val> {
        self.data.borrow()[usize::from(m.column.0)].get(id, m.default)
    }

    pub(crate) fn store(&self, id: u32, m: Member, v: Val) -> Result<Option<Val>, ()> {
        self.data.borrow_mut()[usize::from(m.column.0)].put(id, m.default, v)
    }

    pub(crate) fn take(&self, id: u32, m: Member) -> Option<Val> {
        self.data.borrow_mut()[usize::from(m.column.0)].remove(id, m.default)
    }

    /// Bulk-install one bound column over a freshly cleared tile rectangle (`rect`).
    /// Caller guarantees every tile in `rect` was just cleared from this column.
    /// Any value that cannot be encoded in the column's storage kind is appended
    /// to `fallbacks` for ordinary sparse installation.
    pub(crate) fn install_tile_column(
        &self,
        rect: Rect,
        col: ColumnId,
        fields: &[Option<Member>],
        cells: &[crate::engine::tiles::Cell],
        mut value_at: impl FnMut(usize, usize) -> Val,
        mut on_tracked: impl FnMut(u32, Val),
        fallbacks: &mut Vec<(u32, u32, Val)>,
    ) {
        let mut columns = self.data.borrow_mut();
        let column = &mut columns[usize::from(col.0)];
        let kind = column.kind;
        let pal_limit = if kind == ColKind::Palette8 { 256 } else { 65536 };
        let (left, bottom) = (rect.x - 1, rect.y - 1);
        let (right, top) = (left + rect.w, bottom + rect.h);
        let (cx0, cx1) = (left / 16, right.div_ceil(16));
        let (cy0, cy1) = (bottom / 16, top.div_ceil(16));
        let width = usize::from(rect.w);
        let mut last_pal: Option<((u8, u32), u32, usize)> = None;
        for cy in cy0..cy1 {
            let y0 = usize::from(bottom.saturating_sub(cy * 16));
            let y1 = usize::from((top - cy * 16).min(16));
            for cx in cx0..cx1 {
                let x0 = usize::from(left.saturating_sub(cx * 16));
                let x1 = usize::from((right - cx * 16).min(16));
                let base = tile_id(cx * 16 + 1, cy * 16 + 1, rect.z);
                let mut page = column.pages.remove(&base).unwrap_or_default();
                let mut wrote_any = false;
                for dy in y0..y1 {
                    let wy = usize::from(cy * 16) + dy - usize::from(bottom);
                    let row_off = wy * width;
                    for dx in x0..x1 {
                        let wx = usize::from(cx * 16) + dx - usize::from(left);
                        let off = row_off + wx;
                        let ci = usize::from(cells[off].class);
                        let Some(m) = fields[ci] else { continue };
                        let v = value_at(off, ci);
                        let pi = dy * 16 + dx;
                        let id = page_tile_id(base, pi);
                        if Some(v) == m.default {
                            mark(&mut page.present, pi, true);
                            mark(&mut page.changed, pi, false);
                            wrote_any = true;
                            if counted::tracked(v) {
                                on_tracked(id, v);
                            }
                            continue;
                        }
                        let word = match kind {
                            ColKind::Val => 0,
                            ColKind::Palette8 | ColKind::Palette16 => {
                                let key = (v.tag, v.data);
                                if let Some((ck, idx, ref mut pending)) = last_pal
                                    && ck == key
                                {
                                    *pending += 1;
                                    idx
                                } else {
                                    if let Some((_, prev_idx, pending)) = last_pal.take()
                                        && pending != 0
                                    {
                                        column.palette.values[prev_idx as usize].1 += pending;
                                    }
                                    match column.palette.acquire(v, pal_limit) {
                                        Ok(idx) => {
                                            last_pal = Some((key, idx, 0));
                                            idx
                                        }
                                        Err(()) => {
                                            fallbacks.push((id, m.field, v));
                                            continue;
                                        }
                                    }
                                }
                            }
                            ColKind::F32 => {
                                if v.tag == 0x2a {
                                    v.data
                                } else {
                                    fallbacks.push((id, m.field, v));
                                    continue;
                                }
                            }
                            _ => {
                                let max = match kind {
                                    ColKind::Bit => 1,
                                    ColKind::U8 => 255,
                                    ColKind::U16 => 65535,
                                    _ => u32::MAX,
                                };
                                let n = v.as_f32();
                                if v.tag != 0x2a
                                    || n.is_sign_negative()
                                    || n.fract() != 0.0
                                    || f64::from(n) > f64::from(max)
                                {
                                    fallbacks.push((id, m.field, v));
                                    continue;
                                }
                                n as u32
                            }
                        };
                        mark(&mut page.present, pi, true);
                        mark(&mut page.changed, pi, true);
                        page.payload
                            .get_or_insert_with(|| Payload::new(kind))
                            .set(pi, v, word);
                        wrote_any = true;
                        if counted::tracked(v) {
                            on_tracked(id, v);
                        }
                    }
                }
                if page.present != [0; 4] {
                    if wrote_any && page.changed == [0; 4] {
                        page.payload = None;
                    }
                    column.pages.insert(base, page);
                }
            }
        }
        if let Some((_, prev_idx, pending)) = last_pal
            && pending != 0
        {
            column.palette.values[prev_idx as usize].1 += pending;
        }
    }

    /// Bulk-install newly created non-default `Val` entries (e.g. `atmos_adjacent_turfs`)
    /// into a `ColKind::Val` tile column on freshly cleared tiles.
    pub(crate) fn install_tile_val_batch(
        &self,
        col: ColumnId,
        entries: &[(u32, Val)],
        mut on_tracked: impl FnMut(u32, Val),
    ) {
        let mut columns = self.data.borrow_mut();
        let column = &mut columns[usize::from(col.0)];
        debug_assert_eq!(column.kind, ColKind::Val);
        let mut cur_base = u32::MAX;
        let mut cur_page: Option<Page> = None;
        for &(id, v) in entries {
            let (base, pi) = address(id);
            if base != cur_base {
                if let Some(p) = cur_page.take() {
                    column.pages.insert(cur_base, p);
                }
                cur_base = base;
                cur_page = Some(column.pages.remove(&base).unwrap_or_default());
            }
            let page = cur_page.as_mut().unwrap();
            mark(&mut page.present, pi, true);
            mark(&mut page.changed, pi, true);
            page.payload
                .get_or_insert_with(|| Payload::new(ColKind::Val))
                .set(pi, v, 0);
            if counted::tracked(v) {
                on_tracked(id, v);
            }
        }
        if let Some(p) = cur_page {
            column.pages.insert(cur_base, p);
        }
    }

    pub(crate) fn entries(&self, id: u32, class: u32, mut visit: impl FnMut(Member, Val)) {
        let schema = self.schema.borrow();
        let Some(row) = schema.row(class) else { return };
        let columns = self.data.borrow();
        for &m in &row.members {
            if let Some(v) = columns[usize::from(m.column.0)].get(id, m.default) {
                visit(m, v);
            }
        }
    }

    pub(crate) fn tile_reference_owners(&self, owners: &mut HashSet<u32>) {
        for column in self.data.borrow().iter() {
            if !matches!(column.kind, ColKind::Val | ColKind::Palette8 | ColKind::Palette16) {
                continue;
            }
            for (&base, page) in &column.pages {
                if !is_tile(base) { continue; }
                for (word, &bits) in page.present.iter().enumerate() {
                    let mut bits = bits;
                    while bits != 0 {
                        let i = word as u32 * 64 + bits.trailing_zeros();
                        // Inverse of address(): four low x bits and four low y bits.
                        owners.insert(base | (i & 15) | ((i & 0xf0) << 6));
                        bits &= bits - 1;
                    }
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn find_holders(
        &self,
        targets: &[Val],
        class_of: impl Fn(u32) -> Option<u32>,
        out: &mut Vec<(u32, u32)>,
    ) {
        self.find_holders_filtered(targets, true, class_of, out);
    }

    /// Find `(owner_id, canonical_field_id)` for every bound cell whose current
    /// value is in `targets`. Skips numeric columns and palette columns whose
    /// palette contains none of `targets`. When `include_tiles` is false, also
    /// skips all tile pages.
    pub(crate) fn find_holders_filtered(
        &self,
        targets: &[Val],
        include_tiles: bool,
        class_of: impl Fn(u32) -> Option<u32>,
        out: &mut Vec<(u32, u32)>,
    ) {
        if !self.active() || targets.is_empty() {
            return;
        }
        let columns = self.data.borrow();
        let schema = self.schema.borrow();
        for (col_idx, column) in columns.iter().enumerate() {
            if !matches!(column.kind, ColKind::Val | ColKind::Palette8 | ColKind::Palette16)
                || column.pages.is_empty()
            {
                continue;
            }
            let col_id = ColumnId(col_idx as u16);
            let default_matches = schema.classes.iter().flatten().any(|row| {
                row.members
                    .iter()
                    .any(|m| m.column == col_id && m.default.is_some_and(|d| targets.contains(&d)))
            });
            let palette_matches = !matches!(column.kind, ColKind::Palette8 | ColKind::Palette16)
                || targets
                    .iter()
                    .any(|t| column.palette.indices.contains_key(&(t.tag, t.data)));
            if !palette_matches && !default_matches {
                continue;
            }
            for (&base, page) in &column.pages {
                let tile = is_tile(base);
                if tile && !include_tiles {
                    continue;
                }
                if palette_matches
                    && let Some(payload) = &page.payload
                {
                    for (word, &changed) in page.changed.iter().enumerate() {
                        let mut bits = changed & page.present[word];
                        while bits != 0 {
                            let i = word * 64 + bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            let val = payload.get(i, column.kind, &column.palette);
                            if targets.contains(&val) {
                                let id = if tile {
                                    base | (i as u32 & 15) | ((i as u32 & 0xf0) << 6)
                                } else {
                                    base | i as u32
                                };
                                if let Some(class) = class_of(id)
                                    && let Some(row) = schema.row(class)
                                    && let Some(m) = row.members.iter().find(|m| m.column == col_id)
                                {
                                    out.push((id, m.field));
                                }
                            }
                        }
                    }
                }
                if default_matches {
                    for (word, &present) in page.present.iter().enumerate() {
                        let mut bits = present & !page.changed[word];
                        while bits != 0 {
                            let i = word * 64 + bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            let id = if tile {
                                base | (i as u32 & 15) | ((i as u32 & 0xf0) << 6)
                            } else {
                                base | i as u32
                            };
                            if let Some(class) = class_of(id)
                                && let Some(row) = schema.row(class)
                                && let Some(m) = row.members.iter().find(|m| m.column == col_id)
                                && m.default.is_some_and(|d| targets.contains(&d))
                            {
                                out.push((id, m.field));
                            }
                        }
                    }
                }
            }
        }
    }

    /// Find `(owner_id, canonical_field_id)` for every bound cell whose current
    /// value satisfies `pred`. Used for untracked targets (shrunk tiles, icons).
    pub(crate) fn find_holders_matching(
        &self,
        pred: impl Fn(Val) -> bool,
        include_tiles: bool,
        class_of: impl Fn(u32) -> Option<u32>,
        out: &mut Vec<(u32, u32)>,
    ) {
        if !self.active() {
            return;
        }
        let columns = self.data.borrow();
        let schema = self.schema.borrow();
        for (col_idx, column) in columns.iter().enumerate() {
            if !matches!(column.kind, ColKind::Val | ColKind::Palette8 | ColKind::Palette16)
                || column.pages.is_empty()
            {
                continue;
            }
            let col_id = ColumnId(col_idx as u16);
            let default_matches = schema.classes.iter().flatten().any(|row| {
                row.members
                    .iter()
                    .any(|m| m.column == col_id && m.default.is_some_and(&pred))
            });
            let palette_matches = !matches!(column.kind, ColKind::Palette8 | ColKind::Palette16)
                || column.palette.values.iter().any(|&(v, count)| count > 0 && pred(v));
            if !palette_matches && !default_matches {
                continue;
            }
            for (&base, page) in &column.pages {
                let tile = is_tile(base);
                if tile && !include_tiles {
                    continue;
                }
                if palette_matches
                    && let Some(payload) = &page.payload
                {
                    for (word, &changed) in page.changed.iter().enumerate() {
                        let mut bits = changed & page.present[word];
                        while bits != 0 {
                            let i = word * 64 + bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            let val = payload.get(i, column.kind, &column.palette);
                            if pred(val) {
                                let id = if tile {
                                    base | (i as u32 & 15) | ((i as u32 & 0xf0) << 6)
                                } else {
                                    base | i as u32
                                };
                                if let Some(class) = class_of(id)
                                    && let Some(row) = schema.row(class)
                                    && let Some(m) = row.members.iter().find(|m| m.column == col_id)
                                {
                                    out.push((id, m.field));
                                }
                            }
                        }
                    }
                }
                if default_matches {
                    for (word, &present) in page.present.iter().enumerate() {
                        let mut bits = present & !page.changed[word];
                        while bits != 0 {
                            let i = word * 64 + bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            let id = if tile {
                                base | (i as u32 & 15) | ((i as u32 & 0xf0) << 6)
                            } else {
                                base | i as u32
                            };
                            if let Some(class) = class_of(id)
                                && let Some(row) = schema.row(class)
                                && let Some(m) = row.members.iter().find(|m| m.column == col_id)
                                && m.default.is_some_and(&pred)
                            {
                                out.push((id, m.field));
                            }
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn clear(&self, id: u32, class: u32, mut release: impl FnMut(u32, Val)) {
        let schema = self.schema.borrow();
        let Some(row) = schema.row(class) else { return };
        let mut columns = self.data.borrow_mut();
        for &m in &row.members {
            if let Some(v) = columns[usize::from(m.column.0)].remove(id, m.default) {
                release(m.field, v);
            }
        }
    }

    pub(crate) fn any_tile_column_has_field(&self, predicate: impl Fn(u32) -> bool) -> bool {
        if !self.active() {
            return false;
        }
        let schema = self.schema.borrow();
        schema.column_fields.iter().enumerate().any(|(i, fields)| {
            schema.kinds[i].1 && fields.iter().any(|&f| predicate(f))
        })
    }

    /// Clear all tile-bound columns across `rect` a 16x16 page at a time,
    /// skipping scalar columns with no tracked defaults and avoiding per-tile
    /// hash lookups on aligned chunks.
    pub(crate) fn clear_tile_rect(
        &self,
        rect: Rect,
        class_of: impl Fn(u32) -> u32,
        release: impl FnMut(u32, Val),
    ) {
        self.clear_tile_rect_into(rect, class_of, release, None);
    }

    pub(crate) fn clear_tile_rect_into(
        &self,
        rect: Rect,
        class_of: impl Fn(u32) -> u32,
        mut release: impl FnMut(u32, Val),
        mut dropped: Option<&mut DroppedPages>,
    ) {
        if !self.active() {
            return;
        }
        let schema = self.schema.borrow();
        let mut columns = self.data.borrow_mut();
        let (left, bottom) = (rect.x - 1, rect.y - 1);
        let (right, top) = (left + rect.w, bottom + rect.h);
        let (cx0, cx1) = (left / 16, right.div_ceil(16));
        let (cy0, cy1) = (bottom / 16, top.div_ceil(16));
        for (col_idx, column) in columns.iter_mut().enumerate() {
            if !schema.kinds[col_idx].1 || column.pages.is_empty() {
                continue;
            }
            let tracked_default = schema.has_tracked_default[col_idx];
            let is_scalar = matches!(
                column.kind,
                ColKind::Bit | ColKind::U8 | ColKind::U16 | ColKind::U32 | ColKind::F32
            );
            let is_palette = matches!(column.kind, ColKind::Palette8 | ColKind::Palette16);
            let col_id = ColumnId(col_idx as u16);
            for cy in cy0..cy1 {
                let y0 = usize::from(bottom.saturating_sub(cy * 16));
                let y1 = usize::from((top - cy * 16).min(16));
                for cx in cx0..cx1 {
                    let x0 = usize::from(left.saturating_sub(cx * 16));
                    let x1 = usize::from((right - cx * 16).min(16));
                    let base = tile_id(cx * 16 + 1, cy * 16 + 1, rect.z);
                    if (x0, y0, x1, y1) == (0, 0, 16, 16) {
                        let Some(page) = column.pages.remove(&base) else { continue };
                        if is_scalar && !tracked_default {
                            if page.payload.is_some()
                                && let Some(out) = dropped.as_deref_mut()
                            {
                                out.0.push(page);
                            }
                            continue;
                        }
                        if tracked_default {
                            for w in 0..4 {
                                let mut bits = page.present[w] & !page.changed[w];
                                while bits != 0 {
                                    let i = w * 64 + bits.trailing_zeros() as usize;
                                    bits &= bits - 1;
                                    let id = page_tile_id(base, i);
                                    if let Some(row) = schema.row(class_of(id))
                                        && let Some(m) = row.members.iter().find(|m| m.column == col_id)
                                        && let Some(v) = m.default
                                        && counted::tracked(v)
                                    {
                                        release(id, v);
                                    }
                                }
                            }
                        }
                        if !is_scalar
                            && let Some(payload) = &page.payload
                        {
                            for w in 0..4 {
                                let mut bits = page.present[w] & page.changed[w];
                                while bits != 0 {
                                    let i = w * 64 + bits.trailing_zeros() as usize;
                                    bits &= bits - 1;
                                    let v = payload.get(i, column.kind, &column.palette);
                                    if is_palette {
                                        column.palette.release(v);
                                    }
                                    if counted::tracked(v) {
                                        release(page_tile_id(base, i), v);
                                    }
                                }
                            }
                        }
                        if page.payload.is_some()
                            && let Some(out) = dropped.as_deref_mut()
                        {
                            out.0.push(page);
                        }
                    } else {
                        let Some(page) = column.pages.get_mut(&base) else { continue };
                        let sub = page_mask(x0, y0, x1, y1);
                        if tracked_default {
                            for w in 0..4 {
                                let mut bits = page.present[w] & !page.changed[w] & sub[w];
                                while bits != 0 {
                                    let i = w * 64 + bits.trailing_zeros() as usize;
                                    bits &= bits - 1;
                                    let id = page_tile_id(base, i);
                                    if let Some(row) = schema.row(class_of(id))
                                        && let Some(m) = row.members.iter().find(|m| m.column == col_id)
                                        && let Some(v) = m.default
                                        && counted::tracked(v)
                                    {
                                        release(id, v);
                                    }
                                }
                            }
                        }
                        if !is_scalar
                            && let Some(payload) = &page.payload
                        {
                            for w in 0..4 {
                                let mut bits = page.present[w] & page.changed[w] & sub[w];
                                while bits != 0 {
                                    let i = w * 64 + bits.trailing_zeros() as usize;
                                    bits &= bits - 1;
                                    let v = payload.get(i, column.kind, &column.palette);
                                    if is_palette {
                                        column.palette.release(v);
                                    }
                                    if counted::tracked(v) {
                                        release(page_tile_id(base, i), v);
                                    }
                                }
                            }
                        }
                        for w in 0..4 {
                            page.present[w] &= !sub[w];
                            page.changed[w] &= !sub[w];
                        }
                        if page.present == [0; 4] {
                            if let Some(removed) = column.pages.remove(&base)
                                && removed.payload.is_some()
                                && let Some(out) = dropped.as_deref_mut()
                            {
                                out.0.push(removed);
                            }
                        } else if page.changed == [0; 4] {
                            page.payload = None;
                        }
                    }
                }
            }
        }
    }

    /// Visit present cells of one tile column in `rect`. Stops early if `visit` returns true.
    pub(crate) fn visit_tile_col_rect(
        &self,
        rect: Rect,
        col: ColumnId,
        class_of: impl Fn(u32) -> Option<u32>,
        mut visit: impl FnMut(u32, Val) -> bool,
    ) -> bool {
        if !self.active() {
            return false;
        }
        let schema = self.schema.borrow();
        let columns = self.data.borrow();
        let col_idx = usize::from(col.0);
        let Some(column) = columns.get(col_idx) else { return false };
        if !schema.kinds[col_idx].1 || column.pages.is_empty() {
            return false;
        }
        let (left, bottom) = (rect.x - 1, rect.y - 1);
        let (right, top) = (left + rect.w, bottom + rect.h);
        let (cx0, cx1) = (left / 16, right.div_ceil(16));
        let (cy0, cy1) = (bottom / 16, top.div_ceil(16));
        for cy in cy0..cy1 {
            let y0 = usize::from(bottom.saturating_sub(cy * 16));
            let y1 = usize::from((top - cy * 16).min(16));
            for cx in cx0..cx1 {
                let x0 = usize::from(left.saturating_sub(cx * 16));
                let x1 = usize::from((right - cx * 16).min(16));
                let base = tile_id(cx * 16 + 1, cy * 16 + 1, rect.z);
                let Some(page) = column.pages.get(&base) else { continue };
                let sub = if (x0, y0, x1, y1) == (0, 0, 16, 16) {
                    [u64::MAX; 4]
                } else {
                    page_mask(x0, y0, x1, y1)
                };
                if let Some(payload) = &page.payload {
                    for w in 0..4 {
                        let mut bits = page.present[w] & page.changed[w] & sub[w];
                        while bits != 0 {
                            let i = w * 64 + bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            let v = payload.get(i, column.kind, &column.palette);
                            if visit(page_tile_id(base, i), v) {
                                return true;
                            }
                        }
                    }
                }
                if schema.has_tracked_default[col_idx] {
                    for w in 0..4 {
                        let mut bits = page.present[w] & !page.changed[w] & sub[w];
                        while bits != 0 {
                            let i = w * 64 + bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            let id = page_tile_id(base, i);
                            if let Some(class) = class_of(id)
                                && let Some(row) = schema.row(class)
                                && let Some(m) = row.members.iter().find(|m| m.column == col)
                                && let Some(v) = m.default
                                && visit(id, v)
                            {
                                return true;
                            }
                        }
                    }
                }
            }
        }
        false
    }

    /// Visit bound tile column values in `rect` that could yield cleanup obligations.
    /// Skips scalar non-reason columns and palette columns whose live entries are all safe.
    pub(crate) fn visit_tile_rect_obligations(
        &self,
        rect: Rect,
        is_reason_field: impl Fn(u32) -> bool,
        palette_val_unsafe: impl Fn(&[u32], Val) -> bool,
        class_of: impl Fn(u32) -> Option<u32>,
        mut visit: impl FnMut(u32, u32, Val),
    ) {
        if !self.active() {
            return;
        }
        let schema = self.schema.borrow();
        let columns = self.data.borrow();
        let (left, bottom) = (rect.x - 1, rect.y - 1);
        let (right, top) = (left + rect.w, bottom + rect.h);
        let (cx0, cx1) = (left / 16, right.div_ceil(16));
        let (cy0, cy1) = (bottom / 16, top.div_ceil(16));
        for (col_idx, column) in columns.iter().enumerate() {
            if !schema.kinds[col_idx].1 || column.pages.is_empty() {
                continue;
            }
            let fields = &schema.column_fields[col_idx];
            let is_reason = fields.iter().any(|&f| is_reason_field(f));
            let tracked_default = schema.has_tracked_default[col_idx];
            let is_scalar = matches!(
                column.kind,
                ColKind::Bit | ColKind::U8 | ColKind::U16 | ColKind::U32 | ColKind::F32
            );
            if !is_reason && is_scalar && !tracked_default {
                continue;
            }
            if !is_reason
                && !tracked_default
                && matches!(column.kind, ColKind::Palette8 | ColKind::Palette16)
                && !column
                    .palette
                    .values
                    .iter()
                    .any(|&(v, count)| count != 0 && palette_val_unsafe(fields, v))
            {
                continue;
            }
            let single_field = (fields.len() == 1).then(|| fields[0]);
            let col_id = ColumnId(col_idx as u16);
            for cy in cy0..cy1 {
                let y0 = usize::from(bottom.saturating_sub(cy * 16));
                let y1 = usize::from((top - cy * 16).min(16));
                for cx in cx0..cx1 {
                    let x0 = usize::from(left.saturating_sub(cx * 16));
                    let x1 = usize::from((right - cx * 16).min(16));
                    let base = tile_id(cx * 16 + 1, cy * 16 + 1, rect.z);
                    let Some(page) = column.pages.get(&base) else { continue };
                    let sub = if (x0, y0, x1, y1) == (0, 0, 16, 16) {
                        [u64::MAX; 4]
                    } else {
                        page_mask(x0, y0, x1, y1)
                    };
                    if let Some(payload) = &page.payload {
                        for w in 0..4 {
                            let mut bits = page.present[w] & page.changed[w] & sub[w];
                            while bits != 0 {
                                let i = w * 64 + bits.trailing_zeros() as usize;
                                bits &= bits - 1;
                                let v = payload.get(i, column.kind, &column.palette);
                                if !is_reason && !matches!(v.tag, 0x28 | 0x29) {
                                    continue;
                                }
                                let id = page_tile_id(base, i);
                                let field = single_field.or_else(|| {
                                    let class = class_of(id)?;
                                    schema.row(class)?.members.iter().find(|m| m.column == col_id).map(|m| m.field)
                                });
                                if let Some(f) = field {
                                    visit(id, f, v);
                                }
                            }
                        }
                    }
                    if is_reason || tracked_default {
                        for w in 0..4 {
                            let mut bits = page.present[w] & !page.changed[w] & sub[w];
                            while bits != 0 {
                                let i = w * 64 + bits.trailing_zeros() as usize;
                                bits &= bits - 1;
                                let id = page_tile_id(base, i);
                                if let Some(class) = class_of(id)
                                    && let Some(row) = schema.row(class)
                                    && let Some(m) = row.members.iter().find(|m| m.column == col_id)
                                    && let Some(v) = m.default
                                {
                                    visit(id, m.field, v);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    fn install(&self, mut schema: Schema, class_count: usize) {
        let flags = self
            .flags
            .get_or_init(|| (0..class_count).map(|_| Cell::new(false)).collect());
        schema.has_tracked_default = vec![false; schema.kinds.len()];
        schema.column_fields = vec![Vec::new(); schema.kinds.len()];
        for (id, row) in schema.classes.iter_mut().enumerate() {
            if let Some(row) = row {
                row.aliases.sort_unstable_by_key(|&(field, _)| field);
                flags[id].set(true);
                for m in &row.members {
                    let ci = usize::from(m.column.0);
                    if m.default.is_some_and(counted::tracked) {
                        schema.has_tracked_default[ci] = true;
                    }
                    if !schema.column_fields[ci].contains(&m.field) {
                        schema.column_fields[ci].push(m.field);
                    }
                }
            }
        }
        let mut columns = self.data.borrow_mut();
        for &(kind, _) in &schema.kinds[columns.len()..] {
            columns.push(Column::new(kind));
        }
        self.schema.replace(schema);
        self.generation.set(self.generation.get().checked_add(1).expect("binding generation overflow"));
    }
}

// Contiguous 16x16 pages in coordinate space, or 256 adjacent arena slots.
fn address(id: u32) -> (u32, usize) {
    if is_tile(id) {
        (id & !0x3c0f, ((id & 15) | ((id >> 6) & 0xf0)) as usize)
    } else {
        (id & !255, (id & 255) as usize)
    }
}

#[inline]
fn page_tile_id(base: u32, i: usize) -> u32 {
    let i = i as u32;
    base | (i & 15) | ((i & 0xf0) << 6)
}

fn page_mask(x0: usize, y0: usize, x1: usize, y1: usize) -> Mask {
    let mut mask = [0u64; 4];
    let row = ((1u64 << (x1 - x0)) - 1) << x0;
    for y in y0..y1 {
        mask[y / 4] |= row << ((y % 4) * 16);
    }
    mask
}

type Mask = [u64; 4];
fn marked(mask: &Mask, index: usize) -> bool {
    mask[index / 64] & (1 << (index % 64)) != 0
}
fn mark(mask: &mut Mask, index: usize, on: bool) {
    let bit = 1 << (index % 64);
    if on {
        mask[index / 64] |= bit;
    } else {
        mask[index / 64] &= !bit;
    }
}

enum Payload {
    Bits(Box<Mask>),
    Bytes(Box<[u8; 256]>),
    Shorts(Box<[u16; 256]>),
    Words(Box<[u32; 256]>),
    Values(Box<[Val; 256]>),
}
impl Payload {
    fn new(kind: ColKind) -> Self {
        match kind {
            ColKind::Bit => Self::Bits(Box::default()),
            ColKind::U8 | ColKind::Palette8 => Self::Bytes(Box::new([0; 256])),
            ColKind::U16 | ColKind::Palette16 => Self::Shorts(Box::new([0; 256])),
            ColKind::U32 | ColKind::F32 => Self::Words(Box::new([0; 256])),
            ColKind::Val => Self::Values(Box::new([Val::null(); 256])),
        }
    }
    fn set(&mut self, index: usize, v: Val, word: u32) {
        match self {
            Self::Bits(bits) => mark(bits, index, word != 0),
            Self::Bytes(data) => data[index] = word as u8,
            Self::Shorts(data) => data[index] = word as u16,
            Self::Words(data) => data[index] = word,
            Self::Values(data) => data[index] = v,
        }
    }
    fn get(&self, index: usize, kind: ColKind, palette: &Palette) -> Val {
        let word = match self {
            Self::Bits(bits) => u32::from(marked(bits, index)),
            Self::Bytes(data) => u32::from(data[index]),
            Self::Shorts(data) => u32::from(data[index]),
            Self::Words(data) => data[index],
            Self::Values(data) => return data[index],
        };
        match kind {
            ColKind::Palette8 | ColKind::Palette16 => palette.values[word as usize].0,
            ColKind::F32 => Val {
                tag: 0x2a,
                data: word,
            },
            _ => Val::num(word as f32),
        }
    }
}

#[derive(Default)]
struct Page {
    present: Mask,
    changed: Mask,
    payload: Option<Payload>,
}

// Used indices never move. The palette itself holds no DM reference. Each
// populated cell owns one reference, just as it would in the field table.
#[derive(Default)]
struct Palette {
    indices: HashMap<(u8, u32), u32>,
    values: Vec<(Val, usize)>,
    free: Vec<u32>,
}
impl Palette {
    fn replace(&mut self, old: Option<Val>, new: Option<Val>, limit: usize) -> Result<u32, ()> {
        // At capacity a sole owner can reuse its own slot. On a failed
        // reservation, the caller still sees the complete previous value.
        if let (Some(old), Some(new)) = (old, new)
            && !self.indices.contains_key(&(new.tag, new.data))
        {
            let index = self.indices[&(old.tag, old.data)];
            if self.values[index as usize].1 == 1 {
                self.indices.remove(&(old.tag, old.data));
                self.indices.insert((new.tag, new.data), index);
                self.values[index as usize].0 = new;
                return Ok(index);
            }
        }
        let index = match new {
            Some(value) => self.acquire(value, limit)?,
            None => 0,
        };
        if let Some(value) = old {
            self.release(value);
        }
        Ok(index)
    }

    fn acquire(&mut self, v: Val, limit: usize) -> Result<u32, ()> {
        let key = (v.tag, v.data);
        if let Some(&i) = self.indices.get(&key) {
            self.values[i as usize].1 += 1;
            return Ok(i);
        }
        let i = if let Some(i) = self.free.pop() {
            self.values[i as usize] = (v, 1);
            i
        } else {
            if self.values.len() == limit {
                return Err(());
            }
            let i = self.values.len() as u32;
            self.values.push((v, 1));
            i
        };
        self.indices.insert(key, i);
        Ok(i)
    }
    fn release(&mut self, v: Val) {
        let key = (v.tag, v.data);
        let i = self.indices[&key];
        let entry = &mut self.values[i as usize];
        entry.1 -= 1;
        if entry.1 == 0 {
            entry.0 = Val::null();
            self.indices.remove(&key);
            self.free.push(i);
        }
    }
}

struct Column {
    kind: ColKind,
    pages: HashMap<u32, Page>,
    palette: Palette,
    warned: bool,
}
impl Column {
    fn new(kind: ColKind) -> Self {
        Self {
            kind,
            pages: HashMap::new(),
            palette: Palette::default(),
            warned: false,
        }
    }
    fn get(&self, id: u32, default: Option<Val>) -> Option<Val> {
        let (key, i) = address(id);
        let page = self.pages.get(&key)?;
        if !marked(&page.present, i) {
            return None;
        }
        if !marked(&page.changed, i) {
            return default;
        }
        Some(page.payload.as_ref()?.get(i, self.kind, &self.palette))
    }
    fn put(&mut self, id: u32, default: Option<Val>, v: Val) -> Result<Option<Val>, ()> {
        let old = self.get(id, default);
        if old == Some(v) {
            return Ok(old);
        }
        let changed = Some(v) != default;
        let word = match self.kind {
            ColKind::Val => 0,
            ColKind::Palette8 | ColKind::Palette16 => self.palette.replace(
                old.filter(|&v| Some(v) != default),
                changed.then_some(v),
                if self.kind == ColKind::Palette8 {
                    256
                } else {
                    65536
                },
            )?,
            ColKind::F32 if v.tag == 0x2a => v.data,
            ColKind::F32 => return Err(()),
            kind => {
                let max = match kind {
                    ColKind::Bit => 1,
                    ColKind::U8 => 255,
                    ColKind::U16 => 65535,
                    _ => u32::MAX,
                };
                let n = v.as_f32();
                // An integer column must round-trip even the sign of zero.
                if v.tag != 0x2a
                    || n.is_sign_negative()
                    || n.fract() != 0.0
                    || f64::from(n) > f64::from(max)
                {
                    return Err(());
                }
                n as u32
            }
        };
        let (key, i) = address(id);
        let page = self.pages.entry(key).or_default();
        mark(&mut page.present, i, true);
        mark(&mut page.changed, i, changed);
        if changed {
            page.payload
                .get_or_insert_with(|| Payload::new(self.kind))
                .set(i, v, word);
        } else if page.changed == [0; 4] {
            page.payload = None;
        }
        Ok(old)
    }
    fn remove(&mut self, id: u32, default: Option<Val>) -> Option<Val> {
        let old = self.get(id, default)?;
        let (key, i) = address(id);
        let page = self.pages.get_mut(&key).unwrap();
        if marked(&page.changed, i) && matches!(self.kind, ColKind::Palette8 | ColKind::Palette16) {
            self.palette.release(old);
        }
        mark(&mut page.present, i, false);
        mark(&mut page.changed, i, false);
        if page.present == [0; 4] {
            self.pages.remove(&key);
        } else if page.changed == [0; 4] {
            page.payload = None;
        }
        Some(old)
    }
}

pub(crate) fn col_get(tiles: &TileMap, c: ColumnId, tile: u32) -> Val {
    let Some(m) = tiles
        .class_of(tile)
        .and_then(|class| tiles.bindings.by_column(class, c))
    else {
        return Val::null();
    };
    if tiles.raw_own(tile, m.field).is_some() {
        let mut columns = tiles.bindings.data.borrow_mut();
        let warned = &mut columns[c.0 as usize].warned;
        if !*warned {
            eprintln!(
                "rustdream: var column {} has a DM override at tile {tile}; native read uses the class default",
                c.0
            );
            *warned = true;
        }
        return m.default.unwrap_or_else(Val::null);
    }
    tiles.own(tile, m.field).or(m.default).unwrap_or_else(Val::null)
}

pub(crate) fn col_set(tiles: &TileMap, c: ColumnId, tile: u32, v: Val) -> Result<(), ()> {
    let m = tiles
        .bindings
        .by_column(tiles.class_of(tile).ok_or(())?, c)
        .ok_or(())?;
    tiles.set_bound(tile, m, v, false).map(|_| ())
}

fn bound(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let class = bridge::arg_class(cx, args, 0)?;
    let name = bridge::arg_text(cx, args, 1)?;
    let bindings = &cx.vm.world.bindings;
    let found = bindings
        .column(&name)
        .is_some_and(|c| bindings.by_column(class, c).is_some());
    Ok(BridgeOut::Value(Val::num(u8::from(found) as f32)))
}

fn bind(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let bindings = &cx.vm.world.bindings;
    let mut schema = bindings.schema.borrow().clone();
    schema.classes.resize_with(cx.vm.class_paths.len(), || None);
    let initial = schema.declarations.len();
    for entry in bridge::list_items(cx, args[0])? {
        let row = bridge::list_items(cx, entry)?;
        if row.len() != 4 {
            return Err("expected [type path, var name, store, kind]".into());
        }
        let class = bridge::arg_class(cx, &row, 0)?;
        let name = bridge::arg_text(cx, &row, 1)?;
        let tile = match bridge::arg_text(cx, &row, 2)?.as_str() {
            "tile" if cx.frame.world.class_tags[class as usize] == 0x0a => true,
            "tile" => return Err("tile store requires a turf type".into()),
            "object" => false,
            _ => return Err("unknown var store".into()),
        };
        let kind = match bridge::arg_text(cx, &row, 3)?.as_str() {
            "bit" => ColKind::Bit,
            "u8" => ColKind::U8,
            "u16" => ColKind::U16,
            "u32" => ColKind::U32,
            "f32" => ColKind::F32,
            "val" => ColKind::Val,
            "palette8" => ColKind::Palette8,
            "palette16" => ColKind::Palette16,
            _ => return Err("unknown column kind".into()),
        };
        let aliases = cx.vm.string_ids(&name);
        let declared = |id: usize| {
            aliases
                .iter()
                .copied()
                .find(|&f| crate::runtime::vars_known(cx.frame, id, f))
        };
        if declared(class as usize).is_none() {
            return Err(format!("undeclared field {name}"));
        }
        // These values live in VM-owned indexes or are computed by the interpreter.
        let atom = matches!(cx.frame.world.class_tags[class as usize], 0x08..=0x0b);
        if matches!(name.as_str(), "type" | "parent_type" | "vars")
            || (atom && matches!(name.as_str(), "loc" | "x" | "y" | "z" | "contents"))
        {
            return Err(format!("field {name} has native storage"));
        }
        let c = if let Some(&c) = schema.names.get(&name) {
            if schema.kinds[c.0 as usize] != (kind, tile) {
                return Err(format!("conflicting declaration for {name}"));
            }
            c
        } else {
            let c = ColumnId(
                schema
                    .kinds
                    .len()
                    .try_into()
                    .map_err(|_| "too many var columns")?,
            );
            schema.names.insert(name.clone(), c);
            schema.kinds.push((kind, tile));
            c
        };
        if !schema.declarations.insert((class, c)) {
            continue;
        }
        for id in 0..cx.vm.class_paths.len() {
            let mut parent = id as u32;
            for _ in 0..cx.vm.class_paths.len() {
                if parent == class {
                    break;
                }
                let Some(&next) = cx.vm.world.class_parents.get(parent as usize) else {
                    break;
                };
                if next == 0xffff || parent == next {
                    break;
                }
                parent = next;
            }
            if parent != class {
                continue;
            }
            let binding = schema.classes[id].get_or_insert_with(Box::default);
            if binding.members.iter().any(|m| m.column == c) {
                continue;
            }
            let field_default = aliases.iter().find_map(|&f| {
                class_default_value(&cx.frame.world.class_defaults, &cx.frame.world.class_tags, id as u32, f)
                    .map(|v| (f, v))
            });
            let field = field_default
                .map(|p| p.0)
                .or_else(|| declared(id))
                .unwrap_or(aliases[0]);
            let index = binding.members.len();
            binding.members.push(Member {
                column: c,
                field,
                default: field_default.map(|p| p.1),
            });
            for &alias in &aliases {
                binding.aliases.push((alias, index));
            }
        }
    }
    let count = schema.declarations.len();
    if count != initial {
        bindings.install(schema, cx.vm.class_paths.len());
        cx.frame.heap().sweep_bindings();
    }
    Ok(BridgeOut::Value(Val::num(count as f32)))
}

pub(super) fn bridge_entries() -> &'static [BridgeEntry] {
    &[
        BridgeEntry {
            name: "rd_var_bind",
            system: "vars",
            min_args: 1,
            max_args: 1,
            call: bind,
        },
        BridgeEntry {
            name: "rd_var_bound",
            system: "vars",
            min_args: 2,
            max_args: 2,
            call: bound,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::tiles::{Proto, tile_id};
    use crate::runtime::heap::with_binding_test_heap;

    fn schema(kind: ColKind, default: Val) -> Schema {
        let m = Member {
            column: ColumnId(0),
            field: 5,
            default: Some(default),
        };
        Schema {
            names: HashMap::from([("sample".into(), m.column)]),
            kinds: vec![(kind, true)],
            has_tracked_default: Vec::new(),
            column_fields: Vec::new(),
            classes: vec![Some(Box::new(Class {
                aliases: vec![(55, 0), (5, 0)],
                members: vec![m],
            }))],
            declarations: HashSet::from([(0, m.column)]),
        }
    }

    #[test]
    fn installing_bindings_sweeps_existing_instances_and_balances_edges() {
        let bindings = Bindings::default();
        with_binding_test_heap(&bindings, |heap, counts| {
            let id = heap.alloc(0, &[]);
            let target = heap.alloc(0, &[]);
            heap.set(id, 55, Val::object(target));
            let generation = bindings.generation();
            bindings.install(schema(ColKind::Val, Val::num(20.0)), 1);
            heap.sweep_bindings();
            assert_ne!(generation, bindings.generation());
            let position = Cell::new(0);
            let member = bindings.member(0, 55);
            assert_eq!(heap.site_value(id, 55, member, &position), Some(Val::object(target)));
            assert!(bindings.member(u32::MAX, 5).is_none());
            assert!(bindings.member(0, 54).is_none());
            assert_eq!(bindings.member(0, 55).unwrap().field, 5);
            let m = bindings.member(0, 5).unwrap();
            assert_eq!(bindings.own(id, m), Some(Val::object(target)));
            assert_eq!(heap.memory_sample(1).fields, 0);
            assert_eq!(counts.borrow().object(target), 1);
            assert_eq!(heap.allocated_own(id, 55), Some(Val::object(target)));
            assert_eq!(
                heap.allocated_set(id, 5, Val::null()),
                Some(Val::object(target))
            );
            assert_eq!(counts.borrow().object(target), 0);
            let mut fields = Vec::new();
            heap.allocated_own_fields(id, &mut fields);
            assert_eq!(fields, [(5, Val::null())]);
            heap.replace(id, 0, &[(55, Val::object(target))]);
            assert_eq!(counts.borrow().object(target), 1);
            heap.tombstone(id);
            assert_eq!(counts.borrow().object(target), 0);
            assert_eq!(bindings.own(id, m), None);
        });
    }

    #[test]
    fn native_column_and_dm_overlay_share_lifecycle_and_default() {
        let counts = std::rc::Rc::default();
        let map = TileMap::new(3, 5, 4, vec![0], counts, Default::default());
        map.resize_xy(17, 18);
        map.grow_z(2, Proto { class: 0, area: 1 });
        let id = tile_id(16, 17, 1);
        map.set_own(id, 55, Val::num(18.0));
        map.bindings.install(schema(ColKind::U8, Val::num(0.0)), 1);
        map.migrate_bindings(id, 0, &mut Vec::new());
        let c = map.bindings.column("sample").unwrap();
        assert_eq!(map.raw_own(id, 55), None);
        assert_eq!(col_get(&map, c, id), Val::num(18.0));
        let text = Val { tag: 6, data: 8 };
        assert!(col_set(&map, c, id, text).is_err());
        assert_eq!(map.set_own(id, 55, text), Some(Val::num(18.0)));
        assert_eq!(col_get(&map, c, id), Val::num(0.0));
        assert_eq!(map.own(id, 5), Some(text));
        col_set(&map, c, id, Val::num(0.0)).unwrap();
        assert_eq!(map.raw_own(id, 5), None);
        assert_eq!(map.own(id, 55), Some(Val::num(0.0)));
        let mut touched = Vec::new();
        map.touched_in(1, 16, 17, 1, 1, &mut touched);
        assert_eq!(touched, [id]);
        map.reset_class(id, 0);
        assert_eq!(map.own(id, 5), None);
        assert_eq!(col_get(&map, c, id), Val::num(0.0));
        assert!(!map.has_own(id));
        assert!(map.bindings.data.borrow()[0].pages.is_empty());
    }

    #[test]
    fn image_and_binding_aliases_share_one_effective_field() {
        use crate::engine::level::{Cell as TileCell, LookKey, Rect};

        let map = TileMap::new(1, 2, 3, vec![0], Default::default(), Default::default());
        let proto = Proto { class: 0, area: 1 };
        map.resize_xy(1, 1);
        map.grow_z(1, proto);
        let tile = tile_id(1, 1, 1);
        let image_value = Val::num(7.0);
        let other = (12, Val::object(19));
        // The image and the binding chose different canonical spelling IDs.
        let image = map.define_image(0, vec![other, (55, image_value)],
            HashMap::from([(5, 55)])).unwrap();
        let look = LookKey { class: 0, image, junction: 0, variant: 0 };
        let cells = [TileCell { image, ..Default::default() }];
        let rect = Rect { z: 1, x: 1, y: 1, w: 1, h: 1 };
        map.replace_rect(rect, proto, Some((&cells, &[0], &[1], &[look])));
        let default = Val::num(0.0);
        assert_eq!(map.set_own(tile, 5, default), Some(image_value));
        map.bindings.install(schema(ColKind::U8, default), 1);
        let column = map.bindings.column("sample").unwrap();
        let mut fields = Vec::new();
        map.migrate_bindings(tile, 0, &mut fields);
        assert_eq!(map.raw_own(tile, 55), None);
        assert_eq!(col_get(&map, column, tile), default);
        map.own_fields(tile, &mut fields);
        assert_eq!(fields, [(5, default), other]);

        let spill = Val::object(20);
        assert_eq!(map.set_own(tile, 55, spill), Some(default));
        assert_eq!(map.own(tile, 5), Some(spill));
        map.stored_fields(tile, &mut fields);
        assert_eq!(fields, [(5, spill)]);
        map.own_fields(tile, &mut fields);
        assert_eq!(fields, [(5, spill), other]);
        assert_eq!(col_get(&map, column, tile), default);

        assert_eq!(map.unset(tile, 55), Some(spill));
        assert_eq!(map.own(tile, 5), Some(image_value));
        assert_eq!(col_get(&map, column, tile), image_value);
        map.own_fields(tile, &mut fields);
        assert_eq!(fields, [(5, image_value), other]);
        map.stored_fields(tile, &mut fields);
        assert!(fields.is_empty());
        assert_eq!(map.set_own(tile, 5, default), Some(image_value));
        assert_eq!(map.unset(tile, 55), Some(default));
        map.replace_rect(rect, proto, None);
        assert_eq!(col_get(&map, column, tile), default);
    }

    #[test]
    fn typed_columns_round_trip_limits_and_preserve_exact_values() {
        for (kind, max) in [
            (ColKind::Bit, 1.0),
            (ColKind::U8, 255.0),
            (ColKind::U16, 65535.0),
            (ColKind::U32, 4294967040.0),
        ] {
            let mut col = Column::new(kind);
            let default = Some(Val::num(0.0));
            col.put(35, default, default.unwrap()).unwrap();
            assert!(col.pages[&0].payload.is_none());
            col.put(35, default, Val::num(max)).unwrap();
            assert_eq!(col.get(35, default), Some(Val::num(max)));
            for n in [-0.0, -1.0, 1.5, f32::NAN, max * 2.0] {
                assert!(col.put(35, default, Val::num(n)).is_err());
            }
            col.put(35, default, default.unwrap()).unwrap();
            assert!(col.pages[&0].payload.is_none());
        }
        for kind in [
            ColKind::F32,
            ColKind::Val,
            ColKind::Palette8,
            ColKind::Palette16,
        ] {
            let mut col = Column::new(kind);
            for (i, bits) in [0x80000000, 0x7fc00011, 0x7f800000].into_iter().enumerate() {
                let id = tile_id(16 + i as u16, 17, 2);
                let v = Val {
                    tag: 0x2a,
                    data: bits,
                };
                col.put(id, None, v).unwrap();
                assert_eq!(col.get(id, None), Some(v));
            }
        }
    }

    #[test]
    fn palette_exhaustion_preserves_cells_and_reuses_vacated_indices() {
        let mut col = Column::new(ColKind::Palette8);
        for i in 0..256 {
            col.put(i, None, Val::object(i)).unwrap();
        }
        assert_eq!(col.put(256, None, Val::object(256)), Err(()));
        assert_eq!(
            col.put(0, None, Val::object(1024)),
            Ok(Some(Val::object(0)))
        );
        assert_eq!(col.get(0, None), Some(Val::object(1024)));
        col.put(256, None, Val::object(255)).unwrap();
        col.remove(255, None);
        assert_eq!(col.put(257, None, Val::object(256)), Err(()));
        col.remove(256, None);
        col.put(257, None, Val::object(256)).unwrap();
        assert_eq!(col.get(257, None), Some(Val::object(256)));
        assert_eq!(col.palette.values.len(), 256);
    }

    #[test]
    fn vars_memo_is_one_counted_edge_outside_tile_fields() {
        let counts = std::rc::Rc::new(std::cell::RefCell::new(crate::runtime::refcount::RefCounts::default()));
        let map = TileMap::new(99, 100, 101, vec![0], counts.clone(), Default::default());
        map.resize_xy(1, 1);
        map.grow_z(1, Proto { class: 0, area: 1 });
        let tile = tile_id(1, 1, 1);
        let view = Val {
            tag: 0x28,
            data: 12,
        };
        counts.borrow_mut().register_vars_view(tile, view);
        assert_eq!(counts.borrow().vars_memo(tile), Some(view));
        assert_eq!(counts.borrow().list(view.data), 1);
        assert!(!map.has_own(tile));
        map.set_class(tile, 0);
        assert_eq!(counts.borrow().vars_memo(tile), None);
        assert_eq!(counts.borrow().list(view.data), 0);
    }

    #[test]
    fn planet_footprint_stores_five_writes_per_tile_without_ordinary_fields() {
        let map = TileMap::new(
            99,
            100,
            101,
            vec![0],
            Default::default(),
            Default::default(),
        );
        map.resize_xy(123, 123);
        map.grow_z(1, Proto { class: 0, area: 1 });
        let fields = [
            ("generating_biome", ColKind::Palette8, Val::object(3)),
            ("turf_flags", ColKind::U32, Val::num(512.0)),
            ("mineralAmt", ColKind::U8, Val::num(3.0)),
            ("smoothing_junction", ColKind::U8, Val::num(42.0)),
            ("icon_state", ColKind::Palette16, Val { tag: 6, data: 7 }),
        ];
        let mut schema = Schema::default();
        schema.classes.push(Some(Box::default()));
        let row = schema.classes[0].as_mut().unwrap();
        for (i, &(name, kind, _)) in fields.iter().enumerate() {
            let column = ColumnId(i as u16);
            schema.kinds.push((kind, true));
            schema.names.insert(name.into(), column);
            schema.declarations.insert((0, column));
            row.members.push(Member {
                column,
                field: i as u32,
                default: None,
            });
            row.aliases.push((i as u32, i));
        }
        let ordinary_fields = || {
            map.ids()
                .map(|id| {
                    (0..5)
                        .filter(|&field| map.raw_own(id, field).is_some())
                        .count()
                })
                .sum::<usize>()
        };
        for id in map.ids() {
            for (i, &(_, _, value)) in fields.iter().enumerate() {
                map.set_own(id, i as u32, value);
            }
        }
        assert_eq!(ordinary_fields(), 75645);
        map.bindings.install(schema, 1);
        let mut scratch = Vec::new();
        for id in map.ids() {
            map.migrate_bindings(id, 0, &mut scratch);
        }
        assert_eq!(ordinary_fields(), 0);
        let columns = map.bindings.data.borrow();
        assert_eq!(columns.iter().map(|c| c.pages.len()).sum::<usize>(), 320);
        drop(columns);
        for id in map.ids() {
            for (i, &(_, _, value)) in fields.iter().enumerate() {
                assert_eq!(col_get(&map, ColumnId(i as u16), id), value);
            }
        }
    }

    #[test]
    fn find_holders_locates_val_and_palette_targets_and_skips_absent_palettes() {
        let bindings = Bindings::default();
        with_binding_test_heap(&bindings, |heap, counts| {
            let target = Val::object(heap.alloc(0, &[]));
            let other = Val::object(heap.alloc(0, &[]));
            let owner_a = heap.alloc(0, &[]);
            let owner_b = heap.alloc(0, &[]);
            bindings.install(schema(ColKind::Palette8, Val::null()), 1);
            heap.set(owner_a, 5, target);
            heap.set(owner_b, 5, other);
            assert_eq!(counts.borrow().object(target.data), 1);

            let mut hits = Vec::new();
            bindings.find_holders(&[Val::object(999)], |id| heap.class_of(id), &mut hits);
            assert!(hits.is_empty());

            bindings.find_holders(&[target], |id| heap.class_of(id), &mut hits);
            assert_eq!(hits, vec![(owner_a, 5)]);
            for (owner, field) in hits {
                heap.set(owner, field, Val::null());
            }
            assert_eq!(heap.own(owner_a, 5), Some(Val::null()));
            assert_eq!(heap.own(owner_b, 5), Some(other));
            assert_eq!(counts.borrow().object(target.data), 0);
        });
    }

    #[test]
    fn find_holders_finds_explicitly_present_default_values_without_payload() {
        let bindings = Bindings::default();
        with_binding_test_heap(&bindings, |heap, counts| {
            let default_ref = Val::object(heap.alloc(0, &[]));
            let owner = heap.alloc(0, &[]);
            bindings.install(schema(ColKind::Palette8, default_ref), 1);
            // Writing the member's own default sets `present` without allocating `payload` or setting `changed`.
            heap.set(owner, 5, default_ref);
            assert_eq!(counts.borrow().object(default_ref.data), 1);

            let mut hits = Vec::new();
            bindings.find_holders(&[default_ref], |id| heap.class_of(id), &mut hits);
            assert_eq!(hits, vec![(owner, 5)]);
            for (h, field) in hits {
                heap.set(h, field, Val::null());
            }
            assert_eq!(heap.own(owner, 5), Some(Val::null()));
            assert_eq!(counts.borrow().object(default_ref.data), 0);
        });
    }

    #[test]
    fn bound_columns_on_tiles_and_objects_respect_include_tiles_and_matching() {
        let map = TileMap::new(99, 100, 101, vec![0], Default::default(), Default::default());
        map.resize_xy(4, 4);
        map.grow_z(1, Proto { class: 0, area: 1 });
        let bindings = &map.bindings;
        let mut s = Schema::default();
        s.classes.push(Some(Box::default()));
        let row = s.classes[0].as_mut().unwrap();
        for (i, &(name, kind)) in [("v_val", ColKind::Val), ("v_p8", ColKind::Palette8), ("v_p16", ColKind::Palette16)].iter().enumerate() {
            let column = ColumnId(i as u16);
            s.kinds.push((kind, true));
            s.names.insert(name.into(), column);
            s.declarations.insert((0, column));
            row.members.push(Member { column, field: i as u32, default: None });
            row.aliases.push((i as u32, i));
        }
        bindings.install(s, 1);

        let tile = crate::engine::tiles::tile_id(2, 2, 1);
        let arena_owner = 7u32;
        let target = Val::object(42);
        let shrunk_tile_val = Val::object(crate::engine::tiles::tile_id(2, 2, 2));

        for field in 0..3u32 {
            let m = bindings.member(0, field).unwrap();
            bindings.store(arena_owner, m, target).unwrap();
            map.set_own(tile, field, target);
        }

        let class_of = |id: u32| if crate::engine::tiles::is_tile(id) { map.class_of(id) } else { Some(0) };

        let mut no_tiles = Vec::new();
        bindings.find_holders_filtered(&[target], false, class_of, &mut no_tiles);
        assert_eq!(no_tiles.len(), 3);
        assert!(no_tiles.iter().all(|&(id, _)| id == arena_owner));

        let mut with_tiles = Vec::new();
        bindings.find_holders_filtered(&[target], true, class_of, &mut with_tiles);
        assert_eq!(with_tiles.len(), 6);
        assert_eq!(with_tiles.iter().filter(|&&(id, _)| id == tile).count(), 3);

        // Also test untracked predicate matching on bound columns (e.g. shrunk tile refs).
        let m0 = bindings.member(0, 0).unwrap();
        bindings.store(arena_owner, m0, shrunk_tile_val).unwrap();
        map.set_own(tile, 0, shrunk_tile_val);
        let mut matched = Vec::new();
        bindings.find_holders_matching(|v| v == shrunk_tile_val, true, class_of, &mut matched);
        assert_eq!(matched.len(), 2);
        assert!(matched.contains(&(arena_owner, 0)));
        assert!(matched.contains(&(tile, 0)));
    }
}
