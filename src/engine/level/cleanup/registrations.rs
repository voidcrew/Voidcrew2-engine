//! Reverse lookup from coordinate to DM-owned registration tables. The initial
//! sweep is resumable. Afterwards only mutated owners and aliased lists need
//! rereading. Nothing here owns a VM reference or calls into DM.
use super::*;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Duration;

type Owner = Option<u32>; // None is the global starlight table.
type Edge = (Owner, u32, u32); // owner, field, reason

#[derive(Default)]
struct Changes {
    pending: BTreeSet<Owner>,
    lists: HashMap<u32, BTreeSet<Owner>>,
    special: BTreeSet<u32>,
    scanning_owner: Option<Owner>,
}

#[derive(Clone, Default)]
pub(crate) struct Journal {
    changes: Rc<RefCell<Changes>>,
    tile_fields: Rc<BTreeSet<u32>>,
}
impl Journal {
    pub(crate) fn list_write(&self, id: u32) {
        let mut c = self.changes.borrow_mut();
        let Changes { pending, lists, .. } = &mut *c;
        if let Some(owners) = lists.get(&id) {
            pending.extend(owners);
        }
    }
    pub(crate) fn list_writes(&self, ids: &[u32]) {
        let mut c = self.changes.borrow_mut();
        let Changes { pending, lists, .. } = &mut *c;
        if lists.is_empty() {
            return;
        }
        for &id in ids {
            if let Some(owners) = lists.get(&id) {
                pending.extend(owners);
            }
        }
    }
    pub(crate) fn object_write(&self, id: u32, field: Option<u32>) {
        let mut c = self.changes.borrow_mut();
        if field.is_none_or(|f| self.tile_fields.contains(&f)) || c.special.contains(&id) {
            c.pending.insert(Some(id));
        }
    }
    pub(crate) fn tile_field(&self, id: u32, field: u32) {
        if self.tile_fields.contains(&field) {
            self.changes.borrow_mut().pending.insert(Some(id));
        }
    }

    pub(crate) fn watches_field(&self, field: u32) -> bool {
        self.tile_fields.contains(&field)
    }

    pub(crate) fn watches_list(&self, id: u32) -> bool {
        self.changes.borrow().lists.contains_key(&id)
    }

    /// Skip queueing `id`'s owners when a removal only dropped non-tile keys and
    /// values (plus dead tile-free sublists that are immediately pruned from `lists`).
    /// Returns `false` if an owner referencing `id` is currently mid-scan.
    pub(crate) fn can_skip_removal_dirty(&self, id: u32, dead_sublists: &[u32]) -> bool {
        let mut c = self.changes.borrow_mut();
        let Some(owners) = c.lists.get(&id) else {
            return true;
        };
        if let Some(scanning) = c.scanning_owner
            && owners.contains(&scanning)
        {
            return false;
        }
        for &sub_id in dead_sublists {
            c.lists.remove(&sub_id);
        }
        true
    }

    /// Skip queueing `id`'s owners when a write only stored non-tile keys/values
    /// (and optional tile-free sublist `new_sublist`, which inherits `id`'s watched
    /// owners so any later tile written into it still dirties those owners).
    /// Returns `false` if an owner referencing `id` is currently mid-scan.
    pub(crate) fn can_skip_set_dirty(
        &self,
        id: u32,
        new_sublist: Option<u32>,
        dead_old_sublist: Option<u32>,
    ) -> bool {
        let mut c = self.changes.borrow_mut();
        let Some(owners) = c.lists.get(&id) else {
            return true;
        };
        if let Some(scanning) = c.scanning_owner
            && owners.contains(&scanning)
        {
            return false;
        }
        if let Some(sub_id) = new_sublist
            && sub_id != id
        {
            let owners_copy: Vec<Owner> = owners.iter().copied().collect();
            c.lists.entry(sub_id).or_default().extend(owners_copy);
        }
        if let Some(old_sub) = dead_old_sublist
            && old_sub != id
            && Some(old_sub) != new_sublist
        {
            c.lists.remove(&old_sub);
        }
        true
    }

    /// Prune empty lists reclaimed by list GC from `journal.lists` without
    /// dirtying their former owners (unless an owner is currently mid-scan).
    pub(crate) fn prune_empty_dead_lists(&self, ids: &[u32]) {
        let mut c = self.changes.borrow_mut();
        let Changes {
            pending,
            lists,
            scanning_owner,
            ..
        } = &mut *c;
        if lists.is_empty() {
            return;
        }
        for &id in ids {
            if let Some(owners) = lists.remove(&id)
                && let Some(scanning) = *scanning_owner
                && owners.contains(&scanning)
            {
                pending.insert(scanning);
            }
        }
    }
}

#[derive(Default)]
struct References {
    lists: BTreeSet<u32>,
    targets: BTreeSet<(u32, u32, u32)>,
    birth: u32,
}

#[derive(Default)]
struct Scan {
    owner: Owner,
    old: References,
    refs: References,
    values: Vec<(Val, u32, u32)>,
    pages: Vec<(u32, u32, u32, crate::runtime::ListCursor)>,
    seen: BTreeSet<(u32, u32)>,
}
impl Scan {
    fn push(&mut self, v: Val, field: u32, flag: u32) {
        if v.tag == 0x28 || (v.tag == 0x29 && is_tile(v.data)) {
            self.values.push((v, field, flag));
        }
    }
}

#[derive(Default)]
struct TileCensus {
    dims: (u16, u16, u16),
    pending: VecDeque<Rect>,
    offset: usize,
    sparse: Vec<u32>,
}

impl TileCensus {
    fn resize(&mut self, dims: (u16, u16, u16)) {
        let (w, h, d) = dims;
        let (mut old_w, mut old_h, mut old_d) = self.dims;
        if dims == self.dims {
            return;
        }
        self.dims = dims;
        let small_plane_resized = w <= 255 && h <= 255 && (w != old_w || h != old_h);
        if small_plane_resized || w < old_w || h < old_h || d < old_d {
            self.pending.clear();
            self.offset = 0;
            self.sparse.clear();
            (old_w, old_h, old_d) = (0, 0, 0);
        }
        if w == 0 || h == 0 {
            return;
        }
        // Packed ids and creation serials inside the old bounds survive growth.
        // Their registration lists remain watched, including during a partial census.
        for z in 1..=old_d {
            if w > old_w && old_h > 0 {
                self.pending.push_back(Rect { z, x: old_w + 1, y: 1, w: w - old_w, h: old_h });
            }
            if h > old_h {
                self.pending.push_back(Rect { z, x: 1, y: old_h + 1, w, h: h - old_h });
            }
        }
        for z in old_d + 1..=d {
            let band: u16 = 64;
            let mut y: u16 = 1;
            while y <= h {
                let bh = band.min(h - y + 1);
                self.pending.push_back(Rect { z, x: 1, y, w, h: bh });
                y += bh;
            }
        }
    }

    fn next(&mut self) -> Option<u32> {
        let rect = *self.pending.front()?;
        let id = rect.id(self.offset);
        self.offset += 1;
        if self.offset == usize::from(rect.w) * usize::from(rect.h) {
            self.pending.pop_front();
            self.offset = 0;
        }
        Some(id)
    }

    fn next_in_sync(&mut self, vm: &Vm, tiles: &TileMap, roots: &BTreeMap<u32, u32>) -> Option<u32> {
        if let Some(id) = self.sparse.pop() {
            return Some(id);
        }
        while let Some(&rect) = self.pending.front() {
            if self.offset == 0 {
                let bindings_or_images = tiles
                    .bindings
                    .any_tile_column_has_field(|f| roots.contains_key(&f))
                    || tiles.any_image_has_field(|f| roots.contains_key(&f));
                if !bindings_or_images {
                    let has_default = tiles.level_may_have(rect.z, |c| {
                        vm.world
                            .class_defaults
                            .get(c as usize)
                            .is_some_and(|d| {
                                d.iter().any(|&(f, v)| roots.contains_key(&f) && v.truthy())
                            })
                    });
                    if !has_default {
                        self.pending.pop_front();
                        if !crate::engine::rustdream_disabled("cleanup_inc_sync") {
                            tiles.unbound_fields_matching(
                                rect,
                                |f, v| roots.contains_key(&f) && v.truthy(),
                                &mut self.sparse,
                            );
                        } else {
                            tiles.unbound_fields_in(rect, &mut self.sparse);
                        }
                        if let Some(id) = self.sparse.pop() {
                            return Some(id);
                        }
                        continue;
                    }
                }
            }
            return self.next();
        }
        None
    }
}

#[derive(Default)]
pub(crate) struct Index {
    scan: Option<Scan>,
    schema: Option<Schema>,
    journal: Journal,
    roots: BTreeMap<u32, u32>,
    special_classes: HashMap<u32, u32>,
    by_owner: HashMap<Owner, References>,
    by_tile: BTreeMap<u32, BTreeSet<Edge>>,
    objects: u32,
    cells: TileCensus,
    star: Option<Val>,
    star_field: u32,
}

impl Index {
    pub(super) fn schema(&self) -> &Schema {
        self.schema.as_ref().unwrap()
    }

    pub(super) fn ensure_init(&mut self, vm: &Vm) {
        if vm.world.ref_counts.borrow().cleanup.is_none() || self.schema.is_none() {
            self.init(vm);
        }
    }

    /// Update the reverse index in place for tiles whose signal fields were
    /// natively scrubbed, avoiding redundant rescanning of tens of thousands
    /// of now-empty tiles during `rd_cleanup_sync`.
    pub(super) fn apply_scrubbed_tiles(&mut self, vm: &Vm, z: u16, tile_ids: &[u32]) {
        if tile_ids.is_empty() || self.schema.is_none() {
            return;
        }
        let Some(tiles) = vm.world.tiles.as_deref() else { return };
        let scan_owner = self.scan.as_ref().and_then(|s| s.owner);
        let fast_unbound_only = !tiles.bindings.any_tile_column_has_field(|f| self.roots.contains_key(&f))
            && !tiles.any_image_has_field(|f| self.roots.contains_key(&f))
            && !tiles.level_may_have(z, |c| {
                vm.world
                    .class_defaults
                    .get(c as usize)
                    .is_some_and(|d| d.iter().any(|&(f, v)| self.roots.contains_key(&f) && v.truthy()))
            });
        let lists = vm.lists();
        let mut scratch = Vec::new();
        let mut journal = self.journal.changes.borrow_mut();
        let watch = &tiles.band_watch;
        let watch_checked = watch.checked();
        for &id in tile_ids {
            if scan_owner == Some(id) {
                continue;
            }
            let has_other_root = if fast_unbound_only {
                tiles.unbound_fields_of(id, &mut scratch);
                scratch.iter().any(|&(f, v)| {
                    self.roots.contains_key(&f)
                        && v.truthy()
                        && (v.tag != 0x28 || lists.len(v.data) != 0)
                })
            } else {
                self.roots.keys().any(|&f| {
                    vm.heap()
                        .get(id, f)
                        .is_some_and(|v| v.truthy() && (v.tag != 0x28 || lists.len(v.data) != 0))
                })
            };
            if has_other_root {
                continue;
            }
            let owner = Some(id);
            journal.pending.remove(&owner);
            if let Some(old) = self.by_owner.remove(&owner) {
                for list in old.lists {
                    if let Some(owners) = journal.lists.get_mut(&list) {
                        owners.remove(&owner);
                        if owners.is_empty() {
                            journal.lists.remove(&list);
                        }
                    }
                }
                for (tile, f, flag) in old.targets {
                    if watch_checked {
                        watch.write_field(tile, Some(f), Some(Val::object(id)));
                    }
                    if let Some(edges) = self.by_tile.get_mut(&tile) {
                        edges.remove(&(owner, f, flag));
                        if edges.is_empty() {
                            self.by_tile.remove(&tile);
                        }
                    }
                }
            }
        }
    }

    /// Update `by_owner`, `by_tile`, and `journal.lists` in place after `scrub_safe_signals`
    /// removed `(tile_id, removed_tp_val)` entries from an external listener's `_signal_procs`
    /// list (`lsp_id`). Avoids dirtying singleton elements (e.g. watery_tile / decal) that
    /// still hold tens of thousands of tiles on other live planets.
    /// Falls back to `journal.list_write(lsp_id)` whenever the owner is not already cleanly indexed.
    pub(in super::super) fn apply_scrubbed_listener_removals(
        &mut self,
        vm: &Vm,
        listener_id: u32,
        sigproc_field: u32,
        lsp_id: u32,
        removed: &[(u32, Val)],
    ) {
        if removed.is_empty() || self.schema.is_none() {
            return;
        }
        let owner = Some(listener_id);
        let can_apply_in_place = listener_id < self.objects
            && self.scan.as_ref().and_then(|s| s.owner) != owner
            && self.by_owner.contains_key(&owner)
            && {
                let journal = self.journal.changes.borrow();
                !journal.pending.contains(&owner)
                    && journal
                        .lists
                        .get(&lsp_id)
                        .is_some_and(|owners| owners.len() == 1 && owners.contains(&owner))
            };
        if !can_apply_in_place {
            self.journal.list_write(lsp_id);
            return;
        }
        let Some(tiles) = vm.world.tiles.as_deref() else {
            self.journal.list_write(lsp_id);
            return;
        };
        let watch = &tiles.band_watch;
        let watch_checked = watch.checked();
        let counts = vm.world.ref_counts.borrow();
        let mut journal = self.journal.changes.borrow_mut();
        let Some(refs) = self.by_owner.get_mut(&owner) else {
            return;
        };
        for &(tile_id, tp_val) in removed {
            if refs.targets.remove(&(tile_id, sigproc_field, LISTENER)) {
                if watch_checked {
                    watch.write_field(tile_id, Some(sigproc_field), Some(Val::object(listener_id)));
                }
                if let Some(edges) = self.by_tile.get_mut(&tile_id) {
                    edges.remove(&(owner, sigproc_field, LISTENER));
                    if edges.is_empty() {
                        self.by_tile.remove(&tile_id);
                    }
                }
            }
            if tp_val.tag == 0x28 && counts.list(tp_val.data) == 0 && refs.lists.remove(&tp_val.data) {
                if let Some(owners) = journal.lists.get_mut(&tp_val.data) {
                    owners.remove(&owner);
                    if owners.is_empty() {
                        journal.lists.remove(&tp_val.data);
                    }
                }
            }
        }
    }

    fn init(&mut self, vm: &Vm) {
        *self = Self::default();
        self.schema = Some(Schema::new(vm));
        self.star_field = names(vm, "starlight")[0];
        for (name, flag) in [
            ("_listen_lookup", LISTENER),
            ("_signal_procs", LISTENER),
            ("_datum_components", COMPONENT),
            ("active_turfs", ATMOS),
            ("starlight", STAR),
        ] {
            for f in names(vm, name) {
                self.roots.insert(f, flag);
            }
        }
        self.journal.tile_fields = Rc::new(self.roots.keys().copied().collect());
        vm.world.ref_counts.borrow_mut().cleanup = Some(self.journal.clone());
    }

    pub(in super::super) fn sync(&mut self, vm: &Vm) -> Result<bool, String> {
        if vm.world.ref_counts.borrow().cleanup.is_none() {
            self.init(vm);
        }
        let tiles = vm
            .world
            .tiles
            .as_deref()
            .ok_or("cleanup requires tile storage")?;
        self.cells.resize(tiles.dims());
        let star = global(vm, "starlight");
        if self.star != star {
            self.star = star;
            self.journal.changes.borrow_mut().pending.insert(None);
        }
        let start = Instant::now();
        let fast_skip_arena = !crate::engine::rustdream_disabled("cleanup_inc_sync");
        for unit in 0..4096 {
            if unit % 32 == 0 && unit != 0 && start.elapsed() >= Duration::from_millis(2) {
                self.journal.changes.borrow_mut().scanning_owner =
                    self.scan.as_ref().map(|s| s.owner);
                return Ok(false);
            }
            if let Some(mut scan) = self.scan.take() {
                let (done, touched_edges) = self.step(vm, &mut scan);
                if !done {
                    self.scan = Some(scan);
                } else if !scan.refs.targets.is_empty() || !scan.refs.lists.is_empty() {
                    self.by_owner.insert(scan.owner, scan.refs);
                }
                if touched_edges && start.elapsed() >= Duration::from_millis(2) {
                    self.journal.changes.borrow_mut().scanning_owner =
                        self.scan.as_ref().map(|s| s.owner);
                    return Ok(false);
                }
                continue;
            }
            let arena_len = vm.heap().arena_len();
            if fast_skip_arena && self.objects < arena_len {
                let mut skipped = 0u32;
                let mut found: Option<u32> = None;
                while self.objects < arena_len {
                    let id = self.objects;
                    self.objects += 1;
                    if let Some(class) = vm.heap().class_of(id) {
                        let special = self.special_class_flag(vm, class);
                        let has_root = special != 0
                            || self.roots.keys().any(|&f| {
                                vm.heap()
                                    .get(id, f)
                                    .is_some_and(|v| v.tag == 0x28 || (v.tag == 0x29 && is_tile(v.data)))
                            });
                        if has_root {
                            found = Some(id);
                            break;
                        }
                    }
                    skipped += 1;
                    if skipped & 255 == 0 && start.elapsed() >= Duration::from_millis(2) {
                        self.journal.changes.borrow_mut().scanning_owner = None;
                        return Ok(false);
                    }
                }
                if let Some(id) = found {
                    self.scan = Some(self.start_owner(vm, Some(id)));
                    continue;
                }
            }
            let owner = if self.objects < arena_len {
                self.objects += 1;
                Some(self.objects - 1)
            } else if let Some(id) = self.cells.next_in_sync(vm, tiles, &self.roots) {
                Some(id)
            } else if let Some(owner) = self.journal.changes.borrow_mut().pending.pop_first() {
                owner
            } else {
                self.journal.changes.borrow_mut().scanning_owner = None;
                return Ok(true);
            };
            self.scan = Some(self.start_owner(vm, owner));
        }
        self.journal.changes.borrow_mut().scanning_owner = self.scan.as_ref().map(|s| s.owner);
        Ok(false)
    }

    fn special_class_flag(&mut self, vm: &Vm, class: u32) -> u32 {
        *self.special_classes.entry(class).or_insert_with(|| {
            let mut c = class as usize;
            while let Some(path) = vm.class_paths.get(c) {
                match path.as_str() {
                    "/datum/component" | "/datum/element" => return COMPONENT,
                    "/datum/excited_group" => return ATMOS,
                    _ => (),
                }
                let parent = vm.world.class_parents.get(c).copied().unwrap_or(u32::MAX) as usize;
                if parent == c {
                    break;
                }
                c = parent;
            }
            0
        })
    }

    fn start_owner(&mut self, vm: &Vm, owner: Owner) -> Scan {
        let mut scan = Scan {
            owner,
            old: self.by_owner.remove(&owner).unwrap_or_default(),
            ..Default::default()
        };
        let Some(id) = owner else {
            if let Some(value) = self.star {
                scan.push(value, self.star_field, STAR);
            }
            return scan;
        };
        let Some(class) = vm.heap().class_of(id) else {
            self.journal.changes.borrow_mut().special.remove(&id);
            return scan;
        };
        scan.refs.birth = vm.heap().created_seq(id);
        let special = self.special_class_flag(vm, class);
        if special != 0 {
            self.journal.changes.borrow_mut().special.insert(id);
            let mut roots = Vec::new();
            vm.heap().own_fields(id, &mut roots);
            for (f, v) in roots {
                scan.push(v, f, self.roots.get(&f).copied().unwrap_or(special));
            }
            for &(f, v) in vm
                .world
                .class_defaults
                .get(class as usize)
                .into_iter()
                .flatten()
            {
                if matches!(v.tag, 0x28 | 0x29) && vm.heap().own(id, f).is_none() {
                    scan.push(v, f, self.roots.get(&f).copied().unwrap_or(special));
                }
            }
        } else {
            self.journal.changes.borrow_mut().special.remove(&id);
            for (&f, &flag) in &self.roots {
                if let Some(v) = vm.heap().get(id, f) {
                    if is_tile(id) && v.truthy() && (v.tag != 0x28 || vm.lists().len(v.data) != 0) {
                        scan.push(Val::object(id), f, flag);
                    }
                    scan.push(v, f, flag);
                }
            }
        }
        scan
    }

    // Readers are admitted only when the current scan and mutation journal
    // are both drained. Removing old edges and publishing new ones can thus
    // be sliced even for singleton elements with thousands of targets.
    // (finished, touched edges or a physical page). Empty owners can share
    // the outer clock check, while large list/edge scans check every batch.
    fn step(&mut self, vm: &Vm, scan: &mut Scan) -> (bool, bool) {
        let owner = scan.owner;
        let mut journal = self.journal.changes.borrow_mut();
        let watch = &vm.world.tiles.as_ref().unwrap().band_watch;
        for edge in 0..256 {
            if let Some(list) = scan.old.lists.pop_first() {
                if let Some(owners) = journal.lists.get_mut(&list) {
                    owners.remove(&owner);
                    if owners.is_empty() {
                        journal.lists.remove(&list);
                    }
                }
            } else if let Some((tile, f, flag)) = scan.old.targets.pop_first() {
                if watch.checked() {
                    watch.write_field(tile, Some(f), owner.map(Val::object));
                }
                let edges = self.by_tile.get_mut(&tile).unwrap();
                edges.remove(&(owner, f, flag));
                if edges.is_empty() {
                    self.by_tile.remove(&tile);
                }
            } else if let Some((v, f, flag)) = scan.values.pop() {
                if v.tag == 0x29 {
                    if scan.refs.targets.insert((v.data, f, flag)) {
                        self.by_tile
                            .entry(v.data)
                            .or_default()
                            .insert((owner, f, flag));
                        if watch.checked() {
                            watch.write_field(v.data, Some(f), owner.map(Val::object));
                        }
                    }
                } else if scan.seen.insert((v.data, f)) {
                    scan.refs.lists.insert(v.data);
                    journal.lists.entry(v.data).or_default().insert(owner);
                    scan.pages.push((v.data, f, flag, Default::default()));
                }
            } else if let Some((list, f, flag, mut cursor)) = scan.pages.pop() {
                let done = vm
                    .lists()
                    .reference_page(list, &mut cursor, |v| scan.push(v, f, flag));
                if !done {
                    scan.pages.push((list, f, flag, cursor));
                }
                // Charge a physical list page as a full unit of work.
                return (false, true);
            } else {
                return (true, edge != 0);
            }
        }
        (false, true)
    }

    pub(in super::super) fn visit(
        &self,
        vm: &Vm,
        rect: Rect,
        mut f: impl FnMut(u32, Owner, u32, u32),
    ) {
        for y in rect.y..rect.y + rect.h {
            let first = tile_id(rect.x, y, rect.z);
            for (&tile, edges) in self.by_tile.range(first..=first + u32::from(rect.w - 1)) {
                for &(owner, field, flag) in edges {
                    // A raw replacement invalidates the old owner's tables,
                    // including one on a sibling plane between index slices.
                    if owner
                        .is_some_and(|id| vm.heap().created_seq(id) != self.by_owner[&owner].birth)
                    {
                        continue;
                    }
                    f(tile, owner, field, flag);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn growth_preserves_an_incomplete_wide_census() {
        let mut census = TileCensus::default();
        census.resize((255, 2, 1));
        let mut seen = BTreeSet::from([census.next().unwrap()]);
        census.resize((256, 3, 2));
        seen.insert(census.next().unwrap());
        census.resize((260, 4, 3));
        while let Some(id) = census.next() {
            assert!(seen.insert(id), "visited a retained coordinate twice");
        }
        for z in 1..=3 {
            for y in 1..=4 {
                for x in 1..=260 {
                    assert!(seen.contains(&tile_id(x, y, z)));
                }
            }
        }
        assert_eq!(seen.len(), 260 * 4 * 3);
        census.resize((256, 3, 1));
        assert_eq!(std::iter::from_fn(|| census.next()).count(), 256 * 3);
    }

    #[test]
    fn appended_planes_keep_partial_sweep_and_queued_old_owner_edits() {
        let mut index = Index::default();
        index.cells.resize((10, 12, 3));
        for _ in 0..205 {
            index.cells.next().unwrap();
        }
        let owner = Some(tile_id(5, 4, 1));
        index.journal.changes.borrow_mut().pending.insert(owner);
        index.cells.resize((10, 12, 6));
        assert!(index.journal.changes.borrow().pending.contains(&owner));
        assert_eq!(std::iter::from_fn(|| index.cells.next()).count(), 720 - 205);
        index.cells.resize((10, 12, 7));
        assert_eq!(std::iter::from_fn(|| index.cells.next()).count(), 120);
        index.cells.resize((10, 12, 6));
        assert_eq!(index.cells.next(), Some(tile_id(1, 1, 1)));
        index.cells.resize((12, 10, 6));
        assert_eq!(index.cells.next(), Some(tile_id(1, 1, 1)));
    }

    #[test]
    fn long_registration_list_yields_then_applies_aliased_write_across_z_growth() {
        crate::engine::lighting::with_lighting_fixture(1, |vm, proto| {
            let tiles = vm.world.tiles.as_ref().unwrap();
            let owner = tile_id(1, 1, 1);
            let field = vm.alloc_name("_listen_lookup");
            let old = Val::object(tile_id(2, 2, 2));
            let list = vm.lists().create(vec![old; 256], false);
            vm.heap().set(owner, field, Val { tag: 0x28, data: list });
            let mut index = Index::default();
            while !index.sync(vm).unwrap() {}
            assert!(index.by_tile.contains_key(&old.data));
            tiles.grow_z(3, proto);
            let new = Val::object(tile_id(2, 2, 3));
            vm.lists().cut(list, 0..256);
            vm.lists().append(list, &[new], &[]);
            while !index.sync(vm).unwrap() {}
            assert_eq!(index.cells.dims, tiles.dims());
            assert!(index.cells.pending.is_empty());
            assert!(!index.by_tile.contains_key(&old.data));
            assert!(index.by_tile[&new.data].contains(&(Some(owner), field, LISTENER)));
        });
    }

    #[test]
    fn removing_non_tile_signal_entry_skips_dirtying_singleton_owner() {
        crate::engine::lighting::with_lighting_fixture(1, |vm, _| {
            let listener = vm.heap().alloc(0, &[]);
            let movable = vm.heap().alloc(0, &[]);
            let field = vm.alloc_name("_signal_procs");
            let tile = Val::object(tile_id(2, 2, 1));
            let sig_procs = vm.lists().create(vec![], false);
            let tile_sub = vm.lists().create(vec![], false);
            vm.lists().set(tile_sub, Val::num(1.), Val::num(2.));
            let mob_sub = vm.lists().create(vec![], false);
            vm.lists().set(mob_sub, Val::num(3.), Val::num(4.));
            vm.lists().set(sig_procs, tile, Val { tag: 0x28, data: tile_sub });
            vm.lists().set(sig_procs, Val::object(movable), Val { tag: 0x28, data: mob_sub });
            vm.heap().set(listener, field, Val { tag: 0x28, data: sig_procs });

            let mut index = Index::default();
            while !index.sync(vm).unwrap() {}
            assert!(index.by_tile.contains_key(&tile.data));
            assert!(index.journal.changes.borrow().pending.is_empty());

            // Removing a non-tile movable key and its dead tile-free sublist must not dirty listener.
            vm.lists().subtract_items(sig_procs, &[Val::object(movable)]);
            assert!(
                index.journal.changes.borrow().pending.is_empty(),
                "non-tile removal should not dirty singleton owner"
            );
            assert!(
                !index.journal.changes.borrow().lists.contains_key(&mob_sub),
                "dead sublist must be pruned from journal.lists"
            );

            // UnregisterSignal order on a non-assoc_only target_procs list (created with
            // initial positional key, matching `list(sig = proc)`): emptying target_procs
            // before removing movable from _signal_procs must also never dirty listener.
            let movable2 = vm.heap().alloc(0, &[]);
            let sig_key = Val::num(99.);
            let mob2_sub = vm.lists().create(vec![sig_key], false);
            vm.lists().set(mob2_sub, sig_key, Val::num(7.));
            vm.lists().set(sig_procs, Val::object(movable2), Val { tag: 0x28, data: mob2_sub });
            while !index.sync(vm).unwrap() {}
            assert!(index.journal.changes.borrow().pending.is_empty());
            assert!(index.journal.changes.borrow().lists.contains_key(&mob2_sub));

            vm.lists().subtract_items(mob2_sub, &[sig_key]);
            assert!(
                index.journal.changes.borrow().pending.is_empty(),
                "emptying non-assoc_only target_procs must not dirty singleton owner"
            );
            vm.lists().subtract_items(sig_procs, &[Val::object(movable2)]);
            assert!(
                index.journal.changes.borrow().pending.is_empty(),
                "removing movable2 with empty target_procs must not dirty singleton owner"
            );
            assert!(
                !index.journal.changes.borrow().lists.contains_key(&mob2_sub),
                "dead non-assoc_only sublist must be pruned from journal.lists"
            );

            // Single-item `L -= x` (`builtins.rs` -> `lists.cut(id, pos..pos+1)`) on both
            // non-assoc_only `target_procs` and assoc_only `_signal_procs` must never dirty listener.
            let movable3 = vm.heap().alloc(0, &[]);
            let sig_key3 = Val::num(101.);
            let mob3_sub = vm.lists().create(vec![sig_key3], false);
            vm.lists().set(mob3_sub, sig_key3, Val::num(8.));
            vm.lists().set(sig_procs, Val::object(movable3), Val { tag: 0x28, data: mob3_sub });
            while !index.sync(vm).unwrap() {}
            assert!(index.journal.changes.borrow().pending.is_empty());
            assert!(index.journal.changes.borrow().lists.contains_key(&mob3_sub));

            let pos_sig = vm.lists().last_position(mob3_sub, sig_key3).unwrap();
            vm.lists().cut(mob3_sub, pos_sig..pos_sig + 1);
            assert!(
                index.journal.changes.borrow().pending.is_empty(),
                "lists.cut on non-assoc_only target_procs must not dirty singleton owner"
            );
            let pos_mob = vm.lists().last_position(sig_procs, Val::object(movable3)).unwrap();
            vm.lists().cut(sig_procs, pos_mob..pos_mob + 1);
            assert!(
                index.journal.changes.borrow().pending.is_empty(),
                "lists.cut removing movable3 with empty target_procs must not dirty singleton owner"
            );
            assert!(
                !index.journal.changes.borrow().lists.contains_key(&mob3_sub),
                "dead sublist removed via lists.cut must be pruned from journal.lists"
            );

            // Removing a tile key must still dirty listener and update by_tile on sync.
            vm.lists().subtract_items(sig_procs, &[tile]);
            assert!(index.journal.changes.borrow().pending.contains(&Some(listener)));
            while !index.sync(vm).unwrap() {}
            assert!(!index.by_tile.contains_key(&tile.data));
        });
    }

    #[test]
    fn detaching_empty_aliased_sublist_skips_dirty_until_mutated_or_prunes_on_reclaim() {
        crate::engine::lighting::with_lighting_fixture(1, |vm, _| {
            let listener = vm.heap().alloc(0, &[]);
            let movable = vm.heap().alloc(0, &[]);
            let holder = vm.heap().alloc(0, &[]);
            let field = vm.alloc_name("_signal_procs");
            let local_field = vm.alloc_name("tmp_local");
            let tile = Val::object(tile_id(2, 2, 1));
            let sig_procs = vm.lists().create(vec![], false);
            let tile_sub = vm.lists().create(vec![], false);
            vm.lists().set(tile_sub, Val::num(1.), Val::num(2.));
            let mob_sub = vm.lists().create(vec![Val::num(9.)], false);
            vm.lists().set(mob_sub, Val::num(9.), Val::num(10.));
            vm.lists().set(sig_procs, tile, Val { tag: 0x28, data: tile_sub });
            vm.lists().set(sig_procs, Val::object(movable), Val { tag: 0x28, data: mob_sub });
            vm.heap().set(listener, field, Val { tag: 0x28, data: sig_procs });

            let mut index = Index::default();
            while !index.sync(vm).unwrap() {}
            assert!(index.journal.changes.borrow().pending.is_empty());

            // Simulate DM `UnregisterSignal`: local var holds `mob_sub` (refcount=2 -> 1).
            vm.heap().set(holder, local_field, Val { tag: 0x28, data: mob_sub });
            vm.lists().subtract_items(mob_sub, &[Val::num(9.)]);
            vm.lists().subtract_items(sig_procs, &[Val::object(movable)]);
            assert!(
                index.journal.changes.borrow().pending.is_empty(),
                "detaching empty aliased target_procs must not dirty singleton owner"
            );
            assert!(
                index.journal.changes.borrow().lists.contains_key(&mob_sub),
                "aliased empty sublist must stay watched until reclaimed"
            );

            // Releasing the local ref and reclaiming the empty list prunes it cleanly without dirtying.
            vm.heap().set(holder, local_field, Val::null());
            let mut dropped_items = Vec::new();
            let mut dropped_assoc = Vec::new();
            vm.lists().collect_ordinary_batch(&[mob_sub], &mut dropped_items, &mut dropped_assoc);
            assert!(
                index.journal.changes.borrow().pending.is_empty(),
                "reclaiming an empty dead sublist must not dirty former owner"
            );
            assert!(
                !index.journal.changes.borrow().lists.contains_key(&mob_sub),
                "reclaimed empty sublist must be removed from journal.lists"
            );

            // Conversely, if an aliased empty sublist IS later mutated before reclaim, it must dirty owner.
            let movable2 = vm.heap().alloc(0, &[]);
            let mob2_sub = vm.lists().create(vec![Val::num(11.)], false);
            vm.lists().set(mob2_sub, Val::num(11.), Val::num(12.));
            vm.lists().set(sig_procs, Val::object(movable2), Val { tag: 0x28, data: mob2_sub });
            while !index.sync(vm).unwrap() {}
            assert!(index.journal.changes.borrow().pending.is_empty());

            vm.heap().set(holder, local_field, Val { tag: 0x28, data: mob2_sub });
            vm.lists().subtract_items(mob2_sub, &[Val::num(11.)]);
            vm.lists().subtract_items(sig_procs, &[Val::object(movable2)]);
            assert!(index.journal.changes.borrow().pending.is_empty());
            vm.lists().append(mob2_sub, &[tile], &[]);
            assert!(
                index.journal.changes.borrow().pending.contains(&Some(listener)),
                "mutating a still-aliased detached sublist must dirty its watched owner"
            );
        });
    }

    #[test]
    fn rd_clear_signal_refs_matches_dm_and_preserves_cleanup_index() {
        crate::engine::lighting::with_lighting_fixture(1, |vm, _| {
            let singleton = vm.heap().alloc(0, &[]);
            let other = vm.heap().alloc(0, &[]);
            let target_mob = vm.heap().alloc(0, &[]);
            let dying = vm.heap().alloc(0, &[]);
            let tile_id_val = tile_id(2, 2, 1);
            let f_ll = vm.alloc_name("_listen_lookup");
            let f_sp = vm.alloc_name("_signal_procs");

            let sig_a = Val::num(11.);
            let sig_b = Val::num(12.);
            let sig_t = Val::num(13.);
            let proc_v = Val::num(99.);

            // singleton listens to a tile (kept) and to dying (should detach without dirtying singleton).
            let sing_sp = vm.lists().create(vec![], false);
            let sing_tile_tp = vm.lists().create(vec![sig_t], false);
            vm.lists().set(sing_tile_tp, sig_t, proc_v);
            let sing_dying_tp = vm.lists().create(vec![sig_a], false);
            vm.lists().set(sing_dying_tp, sig_a, proc_v);
            vm.lists().set(sing_sp, Val::object(tile_id_val), Val { tag: 0x28, data: sing_tile_tp });
            vm.lists().set(sing_sp, Val::object(dying), Val { tag: 0x28, data: sing_dying_tp });
            vm.heap().set(singleton, f_sp, Val { tag: 0x28, data: sing_sp });

            // other also listens to dying on sig_a, and shares target_mob on sig_b with dying.
            let other_sp = vm.lists().create(vec![], false);
            let other_dying_tp = vm.lists().create(vec![sig_a], false);
            vm.lists().set(other_dying_tp, sig_a, proc_v);
            let other_tm_tp = vm.lists().create(vec![sig_b], false);
            vm.lists().set(other_tm_tp, sig_b, proc_v);
            vm.lists().set(other_sp, Val::object(dying), Val { tag: 0x28, data: other_dying_tp });
            vm.lists().set(other_sp, Val::object(target_mob), Val { tag: 0x28, data: other_tm_tp });
            vm.heap().set(other, f_sp, Val { tag: 0x28, data: other_sp });

            // dying._listen_lookup[sig_a] = list(singleton, other); self-signal on sig_b.
            let dying_ll = vm.lists().create(vec![], false);
            let sig_a_listeners = vm.lists().create(vec![Val::object(singleton), Val::object(other)], false);
            vm.lists().set(dying_ll, sig_a, Val { tag: 0x28, data: sig_a_listeners });
            vm.lists().set(dying_ll, sig_b, Val::object(dying));
            vm.heap().set(dying, f_ll, Val { tag: 0x28, data: dying_ll });

            // target_mob._listen_lookup[sig_b] = list(other, dying) -> should collapse to scalar `other`.
            let tm_ll = vm.lists().create(vec![], false);
            let tm_b_listeners = vm.lists().create(vec![Val::object(other), Val::object(dying)], false);
            vm.lists().set(tm_ll, sig_b, Val { tag: 0x28, data: tm_b_listeners });
            vm.heap().set(target_mob, f_ll, Val { tag: 0x28, data: tm_ll });

            // tile._listen_lookup[sig_t] = list(singleton, dying) -> should collapse to scalar `singleton`.
            // tile._listen_lookup[sig_a] = dying -> should be removed.
            let tile_ll = vm.lists().create(vec![], false);
            let tile_t_listeners = vm.lists().create(vec![Val::object(singleton), Val::object(dying)], false);
            vm.lists().set(tile_ll, sig_t, Val { tag: 0x28, data: tile_t_listeners });
            vm.lists().set(tile_ll, sig_a, Val::object(dying));
            vm.heap().set(tile_id_val, f_ll, Val { tag: 0x28, data: tile_ll });

            // dying._signal_procs: self(sig_b), target_mob(sig_b), tile(sig_t, sig_a).
            let dying_sp = vm.lists().create(vec![], false);
            let dying_self_tp = vm.lists().create(vec![sig_b], false);
            vm.lists().set(dying_self_tp, sig_b, proc_v);
            let dying_tm_tp = vm.lists().create(vec![sig_b], false);
            vm.lists().set(dying_tm_tp, sig_b, proc_v);
            let dying_tile_tp = vm.lists().create(vec![sig_t, sig_a], false);
            vm.lists().set(dying_tile_tp, sig_t, proc_v);
            vm.lists().set(dying_tile_tp, sig_a, proc_v);
            vm.lists().set(dying_sp, Val::object(dying), Val { tag: 0x28, data: dying_self_tp });
            vm.lists().set(dying_sp, Val::object(target_mob), Val { tag: 0x28, data: dying_tm_tp });
            vm.lists().set(dying_sp, Val::object(tile_id_val), Val { tag: 0x28, data: dying_tile_tp });
            vm.heap().set(dying, f_sp, Val { tag: 0x28, data: dying_sp });

            let mut index = Index::default();
            while !index.sync(vm).unwrap() {}
            assert!(index.journal.changes.borrow().pending.is_empty());

            super::clear_signal_refs_inner(vm, dying);

            assert_eq!(vm.heap().get(dying, f_ll).unwrap_or_else(Val::null), Val::null());
            assert_eq!(vm.heap().get(dying, f_sp).unwrap_or_else(Val::null), Val::null());
            assert!(vm.lists().get(sing_sp, Val::object(dying)).is_none());
            assert!(vm.lists().get(sing_sp, Val::object(tile_id_val)).is_some());
            assert!(vm.lists().get(other_sp, Val::object(dying)).is_none());
            assert!(vm.lists().get(other_sp, Val::object(target_mob)).is_some());
            assert_eq!(vm.lists().get(tm_ll, sig_b), Some(Val::object(other)));
            assert_eq!(vm.lists().get(tile_ll, sig_t), Some(Val::object(singleton)));
            assert!(vm.lists().get(tile_ll, sig_a).is_none());
            // singleton must NOT have been dirtied by dying detaching.
            assert!(
                !index.journal.changes.borrow().pending.contains(&Some(singleton)),
                "rd_clear_signal_refs must not dirty singleton element on non-tile detach"
            );
            while !index.sync(vm).unwrap() {}
            assert!(index.by_tile[&tile_id_val].contains(&(Some(singleton), f_sp, LISTENER)));
            assert!(!index.by_tile[&tile_id_val].iter().any(|(o, _, _)| *o == Some(dying)));
        });
    }

    #[test]
    fn tile_census_sync_skips_tiles_without_root_fields() {
        crate::engine::lighting::with_lighting_fixture(1, |vm, _| {
            let f_other = vm.alloc_name("baseturfs");
            let f_ll = vm.alloc_name("_listen_lookup");
            let tile_noise = tile_id(2, 2, 1);
            let tile_root = tile_id(3, 3, 1);
            let tile_zero = tile_id(4, 4, 1);

            vm.heap().set(tile_noise, f_other, Val::num(7.));
            vm.heap().set(tile_zero, f_ll, Val::null());
            let ll = vm.lists().create(vec![], false);
            let listener = vm.heap().alloc(0, &[]);
            vm.lists().set(ll, Val::num(1.), Val::object(listener));
            vm.heap().set(tile_root, f_ll, Val { tag: 0x28, data: ll });

            let mut index = Index::default();
            while !index.sync(vm).unwrap() {}
            assert!(
                index.by_owner.contains_key(&Some(tile_root)),
                "tile with truthy root field must be indexed"
            );
            assert!(
                !index.by_owner.contains_key(&Some(tile_noise)),
                "tile with only non-root fields must be skipped"
            );
            assert!(
                !index.by_owner.contains_key(&Some(tile_zero)),
                "tile with null root field must be skipped"
            );
        });
    }

    #[test]
    fn incremental_set_and_append_skip_dirty_for_non_tiles_but_watch_sublists() {
        crate::engine::lighting::with_lighting_fixture(1, |vm, _| {
            let f_sp = vm.alloc_name("_signal_procs");
            let singleton = vm.heap().alloc(0, &[]);
            let movable = vm.heap().alloc(0, &[]);
            let tile_a = tile_id(2, 2, 1);
            let tile_b = tile_id(3, 3, 1);
            let sig = Val { tag: 0x06, data: vm.alloc_name("sig_test") };
            let proc_v = Val::num(1.);

            // Seed singleton._signal_procs with one existing tile registration.
            let sp = vm.lists().create(vec![], false);
            let tp_a = vm.lists().create(vec![], false);
            vm.lists().set(tp_a, sig, proc_v);
            vm.lists().set(sp, Val::object(tile_a), Val { tag: 0x28, data: tp_a });
            vm.heap().set(singleton, f_sp, Val { tag: 0x28, data: sp });

            let mut index = Index::default();
            while !index.sync(vm).unwrap() {}
            assert!(index.journal.changes.borrow().pending.is_empty());

            // 1. RegisterSignal on a non-tile movable inserts a tile-free sublist into `sp`:
            // must NOT dirty `singleton`, AND must watch `tp_mob` under `singleton`.
            let tp_mob = vm.lists().create(vec![], false);
            vm.lists().set(tp_mob, sig, proc_v);
            vm.lists().set(sp, Val::object(movable), Val { tag: 0x28, data: tp_mob });
            assert!(
                !index.journal.changes.borrow().pending.contains(&Some(singleton)),
                "non-tile RegisterSignal with clean sublist must not dirty singleton"
            );
            assert!(
                index.journal.watches_list(tp_mob),
                "inserted clean sublist must inherit watched owners"
            );

            // 2. Appending a non-tile object to a watched list must NOT dirty `singleton`.
            vm.lists().append(tp_mob, &[Val::object(movable)], &[]);
            assert!(
                !index.journal.changes.borrow().pending.contains(&Some(singleton)),
                "appending non-tile to watched sublist must not dirty singleton"
            );

            // 3. Writing a tile into that inherited sublist MUST dirty `singleton`!
            vm.lists().set(tp_mob, Val::object(tile_b), proc_v);
            assert!(
                index.journal.changes.borrow().pending.contains(&Some(singleton)),
                "writing a tile into an inherited sublist must dirty singleton"
            );
            while !index.sync(vm).unwrap() {}
            assert!(
                index.by_tile.get(&tile_b).is_some_and(|e| e.contains(&(Some(singleton), f_sp, LISTENER))),
                "resync after tile write in inherited sublist must index tile_b"
            );
        });
    }
}
