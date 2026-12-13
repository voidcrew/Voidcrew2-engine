//! Reverse lookup from coordinate to DM-owned registration tables. The initial
//! sweep is resumable. Afterwards only mutated owners and aliased lists need
//! rereading. Nothing here owns a VM reference or calls into DM.
use super::*;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Duration;

pub(super) type Owner = Option<u32>; // None is the global starlight table.
pub(super) type Edge = (Owner, u32, u32); // owner, field, reason

#[derive(Default)]
pub(super) struct Changes {
    pending: BTreeSet<Owner>,
    lists: HashMap<u32, BTreeSet<Owner>>,
    special: BTreeSet<u32>,
}

impl Changes {
    pub(super) fn list_write(&mut self, id: u32) {
        if let Some(owners) = self.lists.get(&id) {
            self.pending.extend(owners);
        }
    }
    pub(super) fn list_writes(&mut self, ids: &[u32]) {
        if self.lists.is_empty() {
            return;
        }
        for &id in ids {
            self.list_write(id);
        }
    }
    pub(super) fn is_special(&self, id: u32) -> bool {
        self.special.contains(&id)
    }
    pub(super) fn owner(&mut self, owner: Owner) {
        self.pending.insert(owner);
    }
}

/// Fields whose tables can name a coordinate, with the reason each one gives.
pub(super) fn root_fields(vm: &Vm) -> BTreeMap<u32, u32> {
    let mut roots = BTreeMap::new();
    for (name, flag) in [
        ("_listen_lookup", LISTENER),
        ("_signal_procs", LISTENER),
        ("_datum_components", COMPONENT),
        ("active_turfs", ATMOS),
        ("starlight", STAR),
    ] {
        for f in names(vm, name) {
            roots.insert(f, flag);
        }
    }
    roots
}

/// Classes registered through every field they have, not only the root fields.
#[derive(Default)]
pub(super) struct Classes(HashMap<u32, u32>);
impl Classes {
    pub(super) fn flag(&mut self, vm: &Vm, class: u32) -> u32 {
        *self.0.entry(class).or_insert_with(|| {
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
}

/// Every value through which a live owner registers: (value, field, reason).
pub(super) fn held_values(
    vm: &Vm,
    roots: &BTreeMap<u32, u32>,
    id: u32,
    class: u32,
    special: u32,
    mut held: impl FnMut(Val, u32, u32),
) {
    if special != 0 {
        let mut fields = Vec::new();
        vm.heap().own_fields(id, &mut fields);
        for (f, v) in fields {
            held(v, f, roots.get(&f).copied().unwrap_or(special));
        }
        for &(f, v) in vm
            .world
            .class_defaults
            .get(class as usize)
            .into_iter()
            .flatten()
        {
            if matches!(v.tag, 0x28 | 0x29) && vm.heap().own(id, f).is_none() {
                held(v, f, roots.get(&f).copied().unwrap_or(special));
            }
        }
    } else {
        for (&f, &flag) in roots {
            if let Some(v) = vm.heap().get(id, f) {
                if is_tile(id) && v.truthy() && (v.tag != 0x28 || vm.lists().len(v.data) != 0) {
                    held(Val::object(id), f, flag);
                }
                held(v, f, flag);
            }
        }
    }
}

/// Whether a tile whose signal fields were cleared natively is registered through
/// another field.
pub(super) fn still_registered<'a>(
    vm: &'a Vm,
    tiles: &'a TileMap,
    roots: &'a BTreeMap<u32, u32>,
    z: u16,
) -> impl FnMut(u32) -> bool + 'a {
    let fast_unbound_only = !tiles.bindings.any_tile_column_has_field(|f| roots.contains_key(&f))
        && !tiles.any_image_has_field(|f| roots.contains_key(&f))
        && !tiles.level_may_have(z, |c| {
            vm.world
                .class_defaults
                .get(c as usize)
                .is_some_and(|d| d.iter().any(|&(f, v)| roots.contains_key(&f) && v.truthy()))
        });
    let lists = vm.lists();
    let mut scratch = Vec::new();
    move |id| {
        if fast_unbound_only {
            tiles.unbound_fields_of(id, &mut scratch);
            scratch.iter().any(|&(f, v)| {
                roots.contains_key(&f) && v.truthy() && (v.tag != 0x28 || lists.len(v.data) != 0)
            })
        } else {
            roots.keys().any(|&f| {
                vm.heap()
                    .get(id, f)
                    .is_some_and(|v| v.truthy() && (v.tag != 0x28 || lists.len(v.data) != 0))
            })
        }
    }
}

/// Name an owner for diagnostics.
pub(super) fn kind<'a>(vm: &'a Vm, owner: Owner) -> &'a str {
    match owner {
        None => "starlight",
        Some(id) if is_tile(id) => "tile",
        Some(id) => vm
            .heap()
            .class_of(id)
            .and_then(|c| vm.class_paths.get(c as usize))
            .map_or("gone", String::as_str),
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
pub(super) struct TileCensus {
    dims: (u16, u16, u16),
    pending: VecDeque<Rect>,
    offset: usize,
    sparse: Vec<u32>,
}

impl TileCensus {
    pub(super) fn resize(&mut self, dims: (u16, u16, u16)) {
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
            let band = if crate::engine::rustdream_disabled("cleanup_inc_sync") { h } else { 64 };
            let mut y: u16 = 1;
            while y <= h {
                let bh = band.min(h - y + 1);
                self.pending.push_back(Rect { z, x: 1, y, w, h: bh });
                y += bh;
            }
        }
    }

    pub(super) fn left(&self) -> bool {
        !self.pending.is_empty() || !self.sparse.is_empty()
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

    /// The next tile to read, or what the look for one came to. A band without
    /// any takes most of a millisecond, so the caller gets to check its clock.
    pub(super) fn step(&mut self, vm: &Vm, tiles: &TileMap, roots: &BTreeMap<u32, u32>) -> Swept {
        if let Some(id) = self.sparse.pop() {
            return Swept::Tile(id);
        }
        let Some(&rect) = self.pending.front() else { return Swept::Done };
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
                        .is_some_and(|d| d.iter().any(|&(f, v)| roots.contains_key(&f) && v.truthy()))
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
                    return Swept::Band;
                }
            }
        }
        self.next().map_or(Swept::Done, Swept::Tile)
    }

    fn next_in_sync(&mut self, vm: &Vm, tiles: &TileMap, roots: &BTreeMap<u32, u32>) -> Option<u32> {
        loop {
            match self.step(vm, tiles, roots) {
                Swept::Tile(id) => return Some(id),
                Swept::Band => (),
                Swept::Done => return None,
            }
        }
    }
}

pub(super) enum Swept {
    Tile(u32),
    Band,
    Done,
}

#[derive(Default)]
pub(crate) struct Index {
    scan: Option<Scan>,
    schema: Option<Schema>,
    pub(super) changes: Rc<RefCell<Changes>>,
    roots: BTreeMap<u32, u32>,
    classes: Classes,
    by_owner: HashMap<Owner, References>,
    by_tile: BTreeMap<u32, BTreeSet<Edge>>,
    objects: u32,
    cells: TileCensus,
    star: Option<Val>,
    star_field: u32,
    trace: trace::Trace,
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
        let mut registered = still_registered(vm, tiles, &self.roots, z);
        let mut journal = self.changes.borrow_mut();
        let watch = &tiles.band_watch;
        let watch_checked = watch.checked();
        for &id in tile_ids {
            if scan_owner == Some(id) || registered(id) {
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

    fn init(&mut self, vm: &Vm) {
        *self = Self { trace: trace::Trace::default(), ..Self::unwatched(vm) };
        let fields = Rc::new(self.roots.keys().copied().collect());
        vm.world.ref_counts.borrow_mut().cleanup =
            Some(Journal { by_owner: Some(self.changes.clone()), by_list: None, tile_fields: fields });
    }

    /// An index over the world as it is, which no later write reaches.
    pub(super) fn unwatched(vm: &Vm) -> Self {
        Self {
            schema: Some(Schema::new(vm)),
            star_field: names(vm, "starlight")[0],
            roots: root_fields(vm),
            trace: trace::Trace::off(),
            ..Self::default()
        }
    }

    pub(super) fn sync(&mut self, vm: &Vm) -> Result<bool, String> {
        let start = Instant::now();
        let ready = self.slice(vm)?;
        if self.trace.on() {
            let (queued, lists) = {
                let c = self.changes.borrow();
                (c.pending.len(), c.lists.len())
            };
            let left = vm.heap().arena_len().saturating_sub(self.objects) as usize;
            self.trace.call(vm, start, ready, (left, queued, lists));
        }
        Ok(ready)
    }

    fn slice(&mut self, vm: &Vm) -> Result<bool, String> {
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
            self.changes.borrow_mut().pending.insert(None);
        }
        let start = Instant::now();
        let fast_skip_arena = !crate::engine::rustdream_disabled("cleanup_inc_sync");
        for unit in 0..4096 {
            if unit % 32 == 0 && unit != 0 && start.elapsed() >= Duration::from_millis(2) {
                return Ok(false);
            }
            if let Some(mut scan) = self.scan.take() {
                let since = self.trace.clock();
                let (done, touched_edges) = self.step(vm, &mut scan);
                if self.trace.on() {
                    self.trace.work(trace::Kind::of(vm, scan.owner, None), u64::from(done), since, 1);
                }
                if !done {
                    self.scan = Some(scan);
                } else if !scan.refs.targets.is_empty() || !scan.refs.lists.is_empty() {
                    self.by_owner.insert(scan.owner, scan.refs);
                }
                if touched_edges && start.elapsed() >= Duration::from_millis(2) {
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
                        let special = self.classes.flag(vm, class);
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
            } else if let Some(owner) = self.changes.borrow_mut().pending.pop_first() {
                owner
            } else {
                return Ok(true);
            };
            self.scan = Some(self.start_owner(vm, owner));
        }
        Ok(false)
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
            self.changes.borrow_mut().special.remove(&id);
            return scan;
        };
        scan.refs.birth = vm.heap().created_seq(id);
        let special = self.classes.flag(vm, class);
        if special != 0 {
            self.changes.borrow_mut().special.insert(id);
        } else {
            self.changes.borrow_mut().special.remove(&id);
        }
        held_values(vm, &self.roots, id, class, special, |v, f, flag| scan.push(v, f, flag));
        scan
    }

    // Readers are admitted only when the current scan and mutation journal
    // are both drained. Removing old edges and publishing new ones can thus
    // be sliced even for singleton elements with thousands of targets.
    // (finished, touched edges or a physical page). Empty owners can share
    // the outer clock check, while large list/edge scans check every batch.
    fn step(&mut self, vm: &Vm, scan: &mut Scan) -> (bool, bool) {
        let owner = scan.owner;
        let mut journal = self.changes.borrow_mut();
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

    pub(super) fn visit(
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
        index.changes.borrow_mut().pending.insert(owner);
        index.cells.resize((10, 12, 6));
        assert!(index.changes.borrow().pending.contains(&owner));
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
    fn scalar_mutations_of_a_turfs_empty_registration_list_update_its_self_edge() {
        crate::engine::lighting::with_lighting_fixture(1, |vm, _| {
            let tile = tile_id(2, 2, 1);
            let field = vm.alloc_name("_listen_lookup");
            let table = vm.lists().create(vec![], false);
            vm.heap().set(tile, field, Val { tag: 0x28, data: table });
            let mut index = Index::default();
            while !index.sync(vm).unwrap() {}
            assert!(!index.by_tile.contains_key(&tile));
            vm.lists().append(table, &[Val::num(1.)], &[]);
            while !index.sync(vm).unwrap() {}
            assert!(index.by_tile[&tile].contains(&(Some(tile), field, LISTENER)));
            vm.lists().subtract_items(table, &[Val::num(1.)]);
            while !index.sync(vm).unwrap() {}
            assert!(!index.by_tile.contains_key(&tile));
        });
    }
}
