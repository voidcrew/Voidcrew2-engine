//! One VM-owned cursor. Workers publish immutable row indices and column streams.
//! The VM resolves live palettes at admission, then publishes complete row spans.
use super::*;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct Layout {
    rows: Arc<[u32]>,
    masks: Option<Arc<[u8]>>,
    reciprocal: Option<Arc<[u8]>>,
}

fn neighbour(i: usize, d: usize, w: usize, n: usize) -> Option<usize> {
    match d {
        0 if i + w < n => Some(i + w),
        1 if i >= w => Some(i - w),
        2 if i % w + 1 < w => Some(i + 1),
        3 if i % w > 0 => Some(i - 1),
        _ => None,
    }
}

impl Layout {
    pub(crate) fn new(rows: Vec<u32>, width: usize, masks: Option<Vec<u8>>) -> Self {
        let reciprocal = masks.as_ref().map(|m| {
            (0..m.len())
                .map(|i| {
                    (0..4).fold(0, |bits, d| {
                        bits | if neighbour(i, d, width, m.len())
                            .is_some_and(|j| reciprocal(m[i], m[j], d))
                        {
                            1 << d
                        } else {
                            0
                        }
                    })
                })
                .collect()
        });
        Self {
            rows: rows.into(),
            masks: masks.map(Into::into),
            reciprocal,
        }
    }
}

pub(crate) enum ColumnValues {
    Direct {
        values: Arc<[Val]>,
        classes: Option<Arc<[bool]>>,
    },
    Indexed {
        indices: Arc<[u16]>,
        dictionary: Vec<Val>,
        defaults: Vec<Val>,
    },
}
impl ColumnValues {
    fn get(&self, i: usize, class: usize) -> Val {
        match self {
            Self::Direct { values, .. } => values[i],
            Self::Indexed {
                indices,
                dictionary,
                defaults,
            } => match indices[i] {
                0 => defaults[class],
                k => dictionary[usize::from(k)],
            },
        }
    }
}

struct Column {
    fields: Vec<Option<Member>>,
    values: ColumnValues,
    separate: bool,
}

pub(crate) struct Install {
    data: LevelData,
    layout: Layout,
    pub(crate) areas: Vec<u32>,
    pub(crate) plane: Option<stack::Plane>,
    fallback: Vec<u16>,
    multiz_classes: Vec<bool>,
    listener_fields: Vec<u32>,
    air: Vec<Option<Val>>,
    v3: Vec<bool>,
    emitting: Vec<bool>,
    lit: Vec<bool>,
    ambient: Vec<(bool, bool)>,
    columns: Vec<Column>,
    class_has_col: Vec<bool>,
    roots: Vec<Val>,
    adjacency: u32,
    legacy_air: bool,
    any_air_rows: bool,
    tagged: bool,
    pub(crate) stats: InstallStats,
    boundary: BTreeSet<u32>,
}

pub(crate) struct Fixture {
    data: LevelData,
    layout: Layout,
    columns: Vec<(ColumnData, Arc<[Val]>)>,
}
impl Fixture {
    pub(crate) fn prepare(mut data: LevelData) -> Result<Self, String> {
        let n = usize::from(data.width) * usize::from(data.height);
        if n == 0 || data.cells.len() != n {
            return Err("invalid level dimensions".into());
        }
        let mut rows = Vec::new();
        let mut seen = HashMap::new();
        let indices = data
            .cells
            .iter()
            .map(|&c| {
                *seen
                    .entry((c.class, c.area, c.look, c.image, c.flags))
                    .or_insert_with(|| {
                        rows.push(c);
                        (rows.len() - 1) as u32
                    })
            })
            .collect();
        data.cells = rows;
        let columns = std::mem::take(&mut data.columns)
            .into_iter()
            .map(|c| {
                let nums = c.bytes.iter().map(|&v| Val::num(v as f32)).collect();
                (c, nums)
            })
            .collect();
        let layout = Layout::new(indices, usize::from(data.width), None);
        Ok(Self {
            data,
            layout,
            columns,
        })
    }
    pub(crate) fn dims(&self) -> (u16, u16) {
        (self.data.width, self.data.height)
    }
    pub(crate) fn resolve(&self, vm: &Vm, r: Rect, areas: &[(u8, u32)]) -> Result<Install, String> {
        let tiles = r.empty(vm)?;
        let n = self.layout.rows.len();
        let mut streams = Vec::new();
        for (col, nums) in &self.columns {
            let id = tiles
                .bindings
                .column(col.name)
                .ok_or_else(|| format!("unbound level column {}", col.name))?;
            let kind = tiles.bindings.kind(id);
            let vals = if kind == ColKind::U8 && nums.len() == n {
                nums.clone()
            } else {
                values(vm, col, kind, n)?.into()
            };
            streams.push((
                col.name,
                ColumnValues::Direct {
                    values: vals,
                    classes: None,
                },
            ));
        }
        Install::begin(
            vm,
            r,
            self.data.clone(),
            areas,
            self.layout.clone(),
            streams,
            false,
        )
    }
}
impl Install {
    pub(crate) fn begin(
        vm: &Vm,
        r: Rect,
        mut data: LevelData,
        area_keys: &[(u8, u32)],
        layout: Layout,
        streams: Vec<(&'static str, ColumnValues)>,
        image_multiz: bool,
    ) -> Result<Self, String> {
        let tiles = r.empty(vm)?;
        if data.classes.is_empty()
            || data.area_keys.is_empty()
            || data
                .classes
                .iter()
                .any(|&c| vm.world.class_tags.get(c as usize) != Some(&0x0a))
        {
            return Err("invalid level turf palette".into());
        }
        let mut resolved = [None; 256];
        for &(k, id) in area_keys {
            if vm.heap().kind_of(id) != 0x0b || resolved[k as usize].replace(id).is_some() {
                return Err("invalid or duplicate area".into());
            }
        }
        let areas = data
            .area_keys
            .iter()
            .map(|&k| resolved[k as usize].ok_or("missing area key"))
            .collect::<Result<Vec<_>, _>>()?;
        for look in &data.looks {
            if vm.world.class_tags.get(look.class as usize) != Some(&0x0a)
                || (look.image != 0 && tiles.image_class(look.image) != Some(look.class))
            {
                return Err("undefined image or image class mismatch".into());
            }
        }
        for c in &data.cells {
            let look = data
                .looks
                .get(c.look as usize)
                .ok_or("invalid look index")?;
            if data.classes.get(c.class as usize) != Some(&look.class)
                || c.image != look.image
                || c.area as usize >= areas.len()
                || c.flags & !3 != 0
            {
                return Err("inconsistent level cell".into());
            }
        }
        let plane = stack::Plane::read(vm, r.z);
        if let Some(p) = plane
            && p.offset > 0
        {
            stack::resolve_rows(vm, tiles, &mut data, &areas, &p)?;
        }
        let flag = |id, name| {
            vm.field_by_name(Val::object(id), name)
                .is_some_and(|v| v.truthy())
        };
        let lit: Vec<_> = areas.iter().map(|&a| flag(a, "static_lighting")).collect();
        let ambient = areas
            .iter()
            .map(|&a| (flag(a, "ambient_lighting"), flag(a, "base_lighting_alpha")))
            .collect();
        let eligible: Vec<_> = data
            .looks
            .iter()
            .map(|&l| l.image != 0 && bridge::current_air(vm, tiles, l))
            .collect();
        let stacked = plane.is_none_or(|p| p.stacked());
        let mut by_class = HashMap::new();
        let mut fallback = Vec::with_capacity(data.cells.len());
        for c in &mut data.cells {
            let class = data.classes[c.class as usize];
            let eager = c.image != 0
                && ((tiles.vertical.get(class).is_some_and(vertical::Vertical::transparent)
                    && !tiles.see_through.is_class(class))
                    || plane.is_none()
                    || !eligible[c.look as usize]
                    || ((stacked || lit[c.area as usize]) && tiles.image_version(c.image) < 3));
            let mut index = c.look;
            if c.image != 0 && (eager || stacked) {
                index = if let Some(&k) = by_class.get(&class) {
                    k
                } else {
                    let k =
                        u16::try_from(data.looks.len()).map_err(|_| "too many fallback looks")?;
                    data.looks.push(LookKey {
                        class,
                        image: 0,
                        variant: 0,
                        junction: 0,
                    });
                    by_class.insert(class, k);
                    k
                };
                if eager {
                    c.image = 0;
                    c.look = index;
                }
            }
            fallback.push(index);
        }
        let v3: Vec<_> = data
            .looks
            .iter()
            .map(|l| tiles.image_version(l.image) >= 3)
            .collect();
        let adjacency_kind = tiles
            .bindings
            .column("atmos_adjacent_turfs")
            .map(|id| tiles.bindings.kind(id));
        if adjacency_kind.is_some_and(|k| k != ColKind::Val) && v3.contains(&true) {
            return Err("v3 adjacency requires a val binding".into());
        }
        let air_fields = vm.string_ids("air");
        let air = data
            .looks
            .iter()
            .zip(&v3)
            .map(|(l, &v3)| {
                if l.image == 0 || (v3 && !bridge::image_passes_air(vm, l.class)) {
                    return None;
                }
                air_fields
                    .iter()
                    .find_map(|&f| tiles.image_value(l.image, f))
                    .filter(|v| v.tag == 0x29)
            })
            .collect();
        let emitting = data
            .looks
            .iter()
            .map(|&l| l.image != 0 && bridge::source_obligation(vm, tiles, l))
            .collect();
        let mut roots = BTreeSet::new();
        let mut columns = Vec::new();
        let mut seen = HashSet::new();
        for (name, values) in streams {
            if !seen.insert(name) {
                return Err("duplicate level column".into());
            }
            let id = tiles.bindings.column(name).ok_or("unbound level column")?;
            let ids = vm.string_ids(name);
            let fields: Vec<_> = data
                .classes
                .iter()
                .enumerate()
                .map(|(i, &class)| {
                    if matches!(&values, ColumnValues::Direct { classes: Some(enabled), .. } if !enabled[i]) {
                        return None;
                    }
                    ids.iter()
                        .find_map(|&f| tiles.bindings.member(class, f).filter(|m| m.column == id))
                })
                .collect();
            if matches!(
                name,
                "air" | "initial_gas_mix" | "baseturfs" | "flags_1" | "vis_contents"
            ) {
                for (i, &k) in layout.rows.iter().enumerate() {
                    let c = data.cells[k as usize];
                    if c.image == 0 {
                        continue;
                    }
                    let Some(f) = fields[c.class as usize] else {
                        continue;
                    };
                    let f = f.field;
                    let expected = tiles.image_value(c.image, f).or_else(|| {
                        class_default_value(
                            &vm.world.class_defaults,
                            &vm.world.class_tags,
                            data.classes[c.class as usize],
                            f,
                        )
                    });
                    if name == "vis_contents" || Some(values.get(i, c.class as usize)) != expected {
                        return Err(format!("column {name} conflicts with initialized image"));
                    }
                }
            }
            let separate = !matches!(
                name,
                "generating_biome"
                    | "turf_flags"
                    | "planet_river"
                    | "mineralType"
                    | "mineralAmt"
                    | "scan_state"
                    | "turf_type"
                    | "smoothing_junction"
                    | "atmos_adjacent_turfs"
                    | "air"
                    | "initial_gas_mix"
                    | "baseturfs"
                    | "flags_1"
            );
            let mut remember = |v: &Val| {
                if matches!(v.tag, 0x28 | 0x29) {
                    roots.insert((v.tag, v.data));
                }
            };
            match &values {
                ColumnValues::Indexed {
                    dictionary,
                    defaults,
                    ..
                } => dictionary.iter().chain(defaults).for_each(remember),
                // The planet worker only makes immediate numbers in this variant.
                ColumnValues::Direct { values: items, .. }
                    if !matches!(
                        tiles.bindings.kind(id),
                        ColKind::Bit | ColKind::U8 | ColKind::U16 | ColKind::U32 | ColKind::F32
                    ) =>
                {
                    items.iter().for_each(&mut remember)
                }
                _ => {}
            }
            columns.push(Column {
                fields,
                values,
                separate,
            });
        }
        let any_air_rows = data.cells.iter().any(|c| {
            c.image != 0
                && c.flags & 1 == 0
                && (adjacency_kind == Some(ColKind::Val) || v3[c.look as usize])
        });
        let tagged = data
            .classes
            .iter()
            .any(|&class| vm.heap().tagged_class(class));
        let multiz_classes = data
            .classes
            .iter()
            .map(|&class| image_multiz && tiles.certified.reviewed(&vm.class_paths[class as usize]))
            .collect();
        let class_has_col = (0..data.classes.len())
            .map(|ci| columns.iter().any(|col| col.fields[ci].is_some()))
            .collect();
        Ok(Self {
            data,
            layout,
            areas,
            plane,
            fallback,
            multiz_classes,
            listener_fields: vm.string_ids("_listen_lookup"),
            air,
            v3,
            emitting,
            lit,
            ambient,
            columns,
            class_has_col,
            adjacency: vm.alloc_name("atmos_adjacent_turfs"),
            legacy_air: adjacency_kind == Some(ColKind::Val),
            any_air_rows,
            roots: roots
                .into_iter()
                .map(|(tag, data)| Val { tag, data })
                .collect(),
            tagged,
            stats: InstallStats::default(),
            boundary: Default::default(),
        })
    }

    fn cell(&mut self, vm: &Vm, tiles: &TileMap, rect: Rect, i: usize) -> Cell {
        let k = self.layout.rows[i] as usize;
        let mut c = self.data.cells[k];
        if c.image != 0
            && self.plane.is_some_and(|p| {
                p.stacked() && p.live_above_or_below(vm, tiles, rect.id(i), &self.listener_fields)
            })
        {
            if self.multiz_classes[usize::from(c.class)] {
                self.stats.image_multiz.push(rect.id(i));
            } else {
                c.image = 0;
                c.look = self.fallback[k];
            }
        }
        c
    }
}

struct WatchEntry {
    id: u32,
    rect: Rect,
    checked: bool,
    resized: bool,
    dirty: BTreeSet<u32>,
}

#[derive(Default)]
pub(crate) struct Watch {
    pub(crate) trace: std::cell::OnceCell<std::rc::Rc<crate::runtime::LightTrace>>,
    count: std::cell::Cell<u32>,
    checked_count: std::cell::Cell<u32>,
    muted_id: std::cell::Cell<u32>,
    muted_checked: std::cell::Cell<bool>,
    entries: std::cell::RefCell<Vec<WatchEntry>>,
}

impl Watch {
    pub(crate) fn checked(&self) -> bool {
        self.checked_count.get() > u32::from(self.muted_checked.get())
    }
    pub(crate) fn active_on_z(&self, z: u16) -> bool {
        if !self.active() {
            return false;
        }
        let muted = self.muted_id.get();
        self.entries
            .borrow()
            .iter()
            .any(|e| e.id != muted && e.rect.z == z)
    }
    fn register(&self, id: u32, rect: Rect, checked: bool) -> Result<(), String> {
        let mut entries = self.entries.borrow_mut();
        if entries.iter().any(|e| e.rect.overlaps(rect)) {
            return Err("another band operation is active".into());
        }
        entries.push(WatchEntry {
            id,
            rect,
            checked,
            resized: false,
            dirty: BTreeSet::new(),
        });
        self.count.set(self.count.get() + 1);
        if checked {
            self.checked_count.set(self.checked_count.get() + 1);
        }
        Ok(())
    }
    fn unregister(&self, id: u32) {
        let mut entries = self.entries.borrow_mut();
        if let Some(pos) = entries.iter().position(|e| e.id == id) {
            let entry = entries.swap_remove(pos);
            self.count.set(self.count.get().saturating_sub(1));
            if entry.checked {
                self.checked_count
                    .set(self.checked_count.get().saturating_sub(1));
            }
        }
    }
    pub(crate) fn was_resized(&self, id: u32) -> bool {
        if id == 0 || self.count.get() == 0 {
            return false;
        }
        self.entries
            .borrow()
            .iter()
            .find(|e| e.id == id)
            .is_some_and(|e| e.resized)
    }
    fn take_dirty(&self, id: u32) -> BTreeSet<u32> {
        if id == 0 || self.count.get() == 0 {
            return BTreeSet::new();
        }
        let mut entries = self.entries.borrow_mut();
        if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
            std::mem::take(&mut entry.dirty)
        } else {
            BTreeSet::new()
        }
    }
    /// Watch a rectangle as a checked release does, without one.
    #[cfg(test)]
    pub(crate) fn open_checked(&self, id: u32, rect: Rect) {
        self.register(id, rect, true).unwrap();
    }
    #[cfg(test)]
    pub(crate) fn written(&self, id: u32) -> BTreeSet<u32> {
        self.take_dirty(id)
    }
    #[track_caller]
    pub(crate) fn checked_region(&self, z: i32, x: i32, y: i32, w: i32, h: i32) {
        if !self.checked() {
            return;
        }
        let muted = self.muted_id.get();
        let mut entries = self.entries.borrow_mut();
        for entry in entries.iter_mut() {
            if !entry.checked || entry.id == muted || i32::from(entry.rect.z) != z {
                continue;
            }
            let rect = entry.rect;
            let left = x.max(i32::from(rect.x));
            let right = x
                .saturating_add(w)
                .min(i32::from(rect.x) + i32::from(rect.w));
            if left >= right {
                continue;
            }
            let bottom = y.max(i32::from(rect.y));
            let top = y
                .saturating_add(h)
                .min(i32::from(rect.y) + i32::from(rect.h));
            for row in bottom..top {
                let ids = (left..right).map(|col| tile_id(col as u16, row as u16, rect.z));
                if let Some(trace) = self.trace.get() {
                    for id in ids {
                        if entry.dirty.insert(id) {
                            trace.write(id, "first_checked_region_write", None, None, true);
                        }
                    }
                } else {
                    entry.dirty.extend(ids);
                }
            }
        }
    }
    #[track_caller]
    pub(crate) fn write_rect(&self, rect: Rect) {
        if !self.active() {
            return;
        }
        let muted = self.muted_id.get();
        let mut entries = self.entries.borrow_mut();
        for entry in entries.iter_mut() {
            if entry.id == muted || !entry.rect.overlaps(rect) {
                continue;
            }
            let left = rect.x.max(entry.rect.x);
            let right = (rect.x + rect.w).min(entry.rect.x + entry.rect.w);
            let bottom = rect.y.max(entry.rect.y);
            let top = (rect.y + rect.h).min(entry.rect.y + entry.rect.h);
            for row in bottom..top {
                for col in left..right {
                    let id = tile_id(col, row, rect.z);
                    let inserted = entry.dirty.insert(id);
                    if let Some(trace) = self.trace.get() {
                        let first = inserted && entry.checked;
                        let event = if first {
                            "first_checked_write"
                        } else {
                            "already_watched_or_unchecked"
                        };
                        trace.write(id, event, None, None, first);
                    }
                }
            }
        }
    }
    pub fn active(&self) -> bool {
        self.count.get() > u32::from(self.muted_id.get() != 0)
    }
    #[track_caller]
    pub fn write(&self, id: u32) {
        self.write_field(id, None, None);
    }

    #[track_caller]
    pub(crate) fn write_field(&self, id: u32, field: Option<u32>, value: Option<Val>) {
        let trace = self.trace.get();
        if self.count.get() == 0 {
            if let Some(trace) = trace {
                trace.write(id, "ordinary_write", field, value, false);
            }
            return;
        }
        let muted = self.muted_id.get();
        let mut in_watch = false;
        let mut muted_hit = false;
        let mut inserted_checked = false;
        {
            let mut entries = self.entries.borrow_mut();
            for entry in entries.iter_mut() {
                if !entry.rect.contains(id) {
                    continue;
                }
                if entry.id == muted {
                    muted_hit = true;
                } else {
                    in_watch = true;
                    if entry.dirty.insert(id) && entry.checked {
                        inserted_checked = true;
                    }
                }
            }
        }
        if let Some(trace) = trace {
            let first = inserted_checked;
            let event = if first {
                "first_checked_write"
            } else if in_watch {
                "already_watched_or_unchecked"
            } else if muted_hit {
                "band_muted_write"
            } else {
                "ordinary_write"
            };
            trace.write(id, event, field, value, first);
        }
    }
    pub fn resize(&self) {
        if self.count.get() == 0 {
            return;
        }
        let muted = self.muted_id.get();
        for entry in self.entries.borrow_mut().iter_mut() {
            if entry.id != muted {
                entry.resized = true;
            }
        }
    }
}

// Storage for a completed placement. Each span has its own creation serial
// because arbitrary DM allocations may run between calls.
#[derive(Default)]
pub(crate) struct Births(BTreeMap<usize, (usize, u32)>);
impl Births {
    pub(crate) fn serial(&self, i: usize) -> Option<u32> {
        let (&start, &(end, first)) = self.0.range(..=i).next_back()?;
        (i < end)
            .then(|| first.checked_add((i - start) as u32))
            .flatten()
    }
    pub(crate) fn range_at(&self, i: usize) -> Option<(usize, usize, u32)> {
        let (&start, &(end, first)) = self.0.range(..=i).next_back()?;
        (i < end).then_some((start, end, first))
    }
}

pub(crate) struct Operation {
    pub rect: Rect,
    pub cursor: usize,
    pub install: Option<Install>,
    pub births: Births,
    pub(super) proto: Proto,
    pub(super) checked: bool,
    previous: BTreeSet<u32>,
    pub(super) skipped: BTreeSet<usize>,
    pub(super) modified: BTreeSet<usize>,
    watch_id: u32,
    pub ms: f64,
    before: usize,
    freed: usize,
}

impl Operation {
    pub fn release(vm: &Vm, rect: Rect, proto: Proto) -> Result<Self, String> {
        let tiles = rect.empty(vm)?;
        Self::validate_proto(vm, proto)?;
        Ok(Self {
            rect,
            proto,
            before: tiles.level_bytes(rect.z),
            checked: false,
            cursor: 0,
            install: None,
            births: Births::default(),
            previous: BTreeSet::new(),
            skipped: BTreeSet::new(),
            modified: BTreeSet::new(),
            watch_id: 0,
            freed: 0,
            ms: 0.,
        })
    }
    fn validate_proto(vm: &Vm, proto: Proto) -> Result<(), String> {
        if vm.world.class_tags.get(proto.class as usize) != Some(&0x0a)
            || vm.heap().kind_of(proto.area) != 0x0b
        {
            return Err("release requires a turf class and live area".into());
        }
        Ok(())
    }
    pub fn commit(
        vm: &Vm,
        rect: Rect,
        install: Install,
        reset: Option<Proto>,
    ) -> Result<Self, String> {
        let tiles = rect.empty(vm)?;
        let first = rect.id(0);
        let proto = reset.unwrap_or(Proto {
            class: tiles.class_of(first).unwrap_or(vm.world.default_turf),
            area: tiles.area_of(first).unwrap_or(install.areas[0]),
        });
        Self::validate_proto(vm, proto)?;
        Ok(Self {
            rect,
            proto,
            before: 0,
            checked: false,
            cursor: 0,
            install: Some(install),
            births: Births::default(),
            previous: BTreeSet::new(),
            skipped: BTreeSet::new(),
            modified: BTreeSet::new(),
            watch_id: 0,
            freed: 0,
            ms: 0.,
        })
    }

    pub(crate) fn was_resized(&self, tiles: &TileMap) -> bool {
        self.watch_id != 0 && tiles.band_watch.was_resized(self.watch_id)
    }

    pub fn watch(&mut self, vm: &Vm, id: u32) -> Result<(), String> {
        let tiles = self.rect.check(vm)?;
        let watch = &tiles.band_watch;
        watch.register(id, self.rect, self.checked)?;
        // Field assignments are journalled by the tile store. A listener may also
        // register through a previously allocated list, including a nested signal list.
        let mut watched = HashMap::<u32, Vec<u32>>::new();
        let fields = vm.string_ids("_listen_lookup");
        if !self.checked && !fields.is_empty() {
            let owners = tiles.listener_owners(self.rect, &fields);
            for owner in owners {
                let mut pending: Vec<_> = fields
                    .iter()
                    .filter_map(|&f| vm.heap().get(owner, f))
                    .collect();
                let mut seen = HashSet::new();
                while let Some(v) = pending.pop() {
                    if v.tag != 0x28 || !seen.insert(v.data) {
                        continue;
                    }
                    watched.entry(v.data).or_default().push(owner);
                    for k in vm.lists().items(v.data) {
                        pending.push(k);
                        pending.extend(vm.lists().get(v.data, k));
                    }
                }
            }
        }
        if !watched.is_empty() {
            let mut counts = vm.world.ref_counts.borrow_mut();
            let (lists, _) = counts
                .band_lists
                .get_or_insert_with(|| (HashMap::new(), watch.clone()));
            for (list_id, owners) in watched {
                let dst = lists.entry(list_id).or_default();
                for owner in owners {
                    dst.push((id, owner));
                }
            }
        }
        self.watch_id = id;
        if self.install.is_none() {
            vm.world.light_suppress_region(self.rect);
        }
        Ok(())
    }
    pub fn close(&mut self, vm: &Vm) {
        if self.watch_id != 0 {
            let id = std::mem::take(&mut self.watch_id);
            let w = &vm.world.tiles.as_ref().unwrap().band_watch;
            w.unregister(id);
            let mut counts = vm.world.ref_counts.borrow_mut();
            if let Some((lists, _)) = &mut counts.band_lists {
                lists.retain(|_, owners| {
                    owners.retain(|&(wid, _)| wid != id);
                    !owners.is_empty()
                });
                if lists.is_empty() {
                    counts.band_lists = None;
                }
            }
            drop(counts);
            if self.install.is_none() && !self.skipped.is_empty() {
                vm.world.light_requeue_region(self.rect);
            }
        }
    }
    pub fn total(&self) -> usize {
        usize::from(self.rect.w) * usize::from(self.rect.h)
    }

    pub(super) fn changes(&mut self, tiles: &TileMap) -> Vec<u32> {
        if self.watch_id == 0 {
            return vec![];
        }
        let mut conflicts = Vec::new();
        for id in tiles.band_watch.take_dirty(self.watch_id) {
            let i = self.rect.offset(id);
            if i >= self.cursor {
                if self.skipped.insert(i) {
                    if self.checked && let Some(trace) = tiles.band_watch.trace.get() {
                        trace.write(id, "first_cursor_skip", None, Some(Val::num(self.cursor as f32)), false);
                    }
                    conflicts.push(id);
                }
            } else if self.modified.insert(i) && self.checked
                && let Some(trace) = tiles.band_watch.trace.get()
            {
                trace.write(id, "first_write_behind_cursor", None, Some(Val::num(self.cursor as f32)), false);
            }
        }
        conflicts
    }

    pub fn advance(&mut self, vm: &Vm, max_rows: u16) -> Result<Vec<u32>, String> {
        self.advance_mode(vm, max_rows, true)
    }

    pub fn advance_mode(&mut self, vm: &Vm, max_rows: u16, bulk: bool) -> Result<Vec<u32>, String> {
        let start = Instant::now();
        let _timer = self
            .install
            .as_ref()
            .map(|_| crate::engine::metrics::Timer::start(crate::engine::metrics::Stage::Commit));
        if max_rows == 0 {
            return Err("row count must be positive".into());
        }
        let tiles = self.rect.check(vm)?;
        if self.was_resized(tiles) {
            return Err("map resized during level operation".into());
        }
        Self::validate_proto(vm, self.proto)?;
        if self
            .install
            .as_ref()
            .is_some_and(|p| p.areas.iter().any(|&a| vm.heap().kind_of(a) != 0x0b))
        {
            return Err("destination area deleted during commit".into());
        }
        let mut conflicts = self.changes(tiles);
        if self.cursor == self.total() {
            return Ok(conflicts);
        }
        let _mute = Mute::new(&tiles.band_watch, self.watch_id, self.checked);
        let width = usize::from(self.rect.w);
        let last = (self.cursor + usize::from(max_rows) * width).min(self.total());
        if self.install.is_none() && !self.checked {
            for id in crate::engine::lighting::release_obligations(vm, self.span(self.cursor, last)) {
                if self.watch_id == 0 {
                    return Err("lighting holder requires DM teardown before release".into());
                }
                if self.skipped.insert(self.rect.offset(id)) {
                    conflicts.push(id);
                }
            }
        }
        if self.checked {
            let sub = self.span(self.cursor, last);
            let index = vm.engine.bands.cleanup.borrow();
            let native_release = self.install.is_none() && vm.world.lighting.get().is_some();
            let whole_plane = {
                let (w, h, _) = tiles.dims();
                (self.rect.x, self.rect.y, self.rect.w, self.rect.h) == (1, 1, w, h)
            };
            for (id, flags) in bridge::cleanup::obligations(
                vm,
                sub,
                &index,
                false,
                native_release,
                whole_plane,
            )? {
                let newly_skipped = self.skipped.insert(self.rect.offset(id));
                if let Some(trace) = &vm.engine.bridge.light_trace && trace.sample_obligation(id) {
                    bridge::cleanup::trace_obligation(vm, &index, id, flags, newly_skipped);
                }
                if newly_skipped {
                    conflicts.push(id);
                }
            }
        }
        while self.cursor < last {
            let i = self.cursor;
            if self.skipped.contains(&i) {
                if let Some(install) = &mut self.install {
                    install.missing(self.rect, i, tiles, &self.skipped);
                }
                self.cursor += 1;
            } else {
                let row_end = (i / width + 1) * width;
                let mut end = last;
                if let Some(&skip) = self.skipped.range(i..end).next() {
                    end = skip;
                }
                if i % width != 0 || end < row_end {
                    end = end.min(row_end);
                } else {
                    end -= end % width;
                }
                let sub = self.span(i, end);
                self.previous.extend(sub.previous_areas(tiles));
                sub.scrub(vm, tiles, self.install.is_none(), self.install.is_none().then_some(self.rect));
                if let Some(install) = &mut self.install {
                    install.apply(
                        vm,
                        tiles,
                        self.rect,
                        sub,
                        i,
                        end,
                        &self.skipped,
                        &self.modified,
                        bulk,
                    );
                } else {
                    if self.watch_id == 0 && sub == self.rect {
                        self.before = tiles.level_bytes(sub.z);
                    }
                    self.before += tiles.replace_band_defer(sub, self.proto, None, &vm.engine.jobs);
                    if vm.heap().tagged_class(self.proto.class) {
                        for id in sub.ids() {
                            vm.heap().add_tile_tag(id);
                        }
                    }
                }
                self.births
                    .0
                    .insert(i, (end, tiles.created_seq(self.rect.id(i))));
                sub.notify(vm);
                self.cursor = end;
            }
        }
        let settled = if self.cursor == self.total() {
            None
        } else {
            Some(self.rect.id(self.cursor.saturating_sub(width)))
        };
        if let Some(p) = &mut self.install {
            while let Some(&id) = p.boundary.first() {
                if settled.is_some_and(|limit| id >= limit) {
                    break;
                }
                p.stats.air_boundary.push(p.boundary.pop_first().unwrap());
            }
        }
        if self.cursor == self.total() {
            if let Some(p) = &mut self.install {
                p.stats.previous_areas = self.previous.iter().copied().collect();
            }
            if self.install.is_none() && self.skipped.is_empty() && self.modified.is_empty() {
                vm.world.light_release_plane(self.rect);
                if self.births.0.len() > 1 {
                    tiles.compact_released_plane_defer(
                        self.rect,
                        self.proto,
                        self.births.serial(0).unwrap(),
                        &vm.engine.jobs,
                    );
                }
            }
            if self.install.is_none() {
                self.freed = self.before.saturating_sub(tiles.level_bytes(self.rect.z));
            }
        }
        self.ms += start.elapsed().as_secs_f64() * 1000.;
        if let Some(p) = &mut self.install {
            p.stats.ms = self.ms;
        }
        Ok(conflicts)
    }
    fn span(&self, start: usize, end: usize) -> Rect {
        let (x, y, z) = tile_xyz(self.rect.id(start));
        let len = end - start;
        Rect {
            x,
            y,
            z,
            w: len.min(usize::from(self.rect.w)) as u16,
            h: len.div_ceil(usize::from(self.rect.w)) as u16,
        }
    }
    pub fn visit_roots(&self, visit: &mut impl FnMut(Val)) {
        visit(Val::object(self.proto.area));
        for &area in &self.previous {
            visit(Val::object(area));
        }
        if let Some(p) = &self.install {
            for &area in &p.areas {
                visit(Val::object(area));
            }
            for &v in &p.roots {
                visit(v);
            }
        }
    }
    pub fn release_stats(&self) -> ReleaseStats {
        ReleaseStats {
            tiles: self.cursor - self.skipped.range(..self.cursor).count(),
            previous_areas: self.previous.iter().copied().collect(),
            freed_bytes: self.freed,
            ms: self.ms,
        }
    }
    pub fn reset_to(&mut self, vm: &Vm, proto: Proto) -> Result<(), String> {
        Self::validate_proto(vm, proto)?;
        self.proto = proto;
        Ok(())
    }
    pub fn cancel(&mut self, vm: &Vm) -> Result<usize, String> {
        let tiles = vm.world.tiles.as_deref().ok_or("missing tile map")?;
        let mut count = self.cursor - self.skipped.range(..self.cursor).count();
        if self.install.is_some() {
            Self::validate_proto(vm, self.proto)?;
            let (w, h, d) = tiles.dims();
            let mut surviving = Vec::new();
            // A map can shrink and regrow while suspended. Only restore cells
            // that still carry the birth serial of this operation.
            for (&i, &(end, first)) in &self.births.0 {
                if !self.was_resized(tiles) {
                    let sub = self.span(i, end);
                    sub.empty(vm)?;
                    surviving.push(sub);
                    continue;
                }
                let mut j = i;
                while j < end {
                    let (x, y, z) = tile_xyz(self.rect.id(j));
                    if x > w
                        || y > h
                        || z > d
                        || first.checked_add((j - i) as u32)
                            != Some(tiles.created_seq(self.rect.id(j)))
                    {
                        j += 1;
                        continue;
                    }
                    let start = j;
                    j += 1;
                    while j < end
                        && j % usize::from(self.rect.w) != 0
                        && x as usize + j - start <= usize::from(w)
                        && first.checked_add((j - i) as u32)
                            == Some(tiles.created_seq(self.rect.id(j)))
                    {
                        j += 1;
                    }
                    let sub = self.span(start, j);
                    sub.empty(vm)?;
                    surviving.push(sub);
                }
            }
            let _mute = Mute::new(&tiles.band_watch, self.watch_id, self.checked);
            count = 0;
            for sub in surviving {
                sub.scrub(vm, tiles, true, None);
                tiles.replace_band_defer(sub, self.proto, None, &vm.engine.jobs);
                if vm.heap().tagged_class(self.proto.class) {
                    for id in sub.ids() {
                        vm.heap().add_tile_tag(id);
                    }
                }
                sub.notify(vm);
                count += usize::from(sub.w) * usize::from(sub.h);
            }
        } else {
            vm.world.light_requeue_region(self.rect);
        }
        self.close(vm);
        Ok(count)
    }
}

struct Mute<'a> {
    watch: &'a Watch,
    prev_id: u32,
    prev_checked: bool,
}
impl<'a> Mute<'a> {
    fn new(watch: &'a Watch, watch_id: u32, checked: bool) -> Self {
        let (prev_id, prev_checked) = if watch_id != 0 {
            (
                watch.muted_id.replace(watch_id),
                watch.muted_checked.replace(checked),
            )
        } else {
            (watch.muted_id.get(), watch.muted_checked.get())
        };
        Self {
            watch,
            prev_id,
            prev_checked,
        }
    }
}
impl Drop for Mute<'_> {
    fn drop(&mut self) {
        self.watch.muted_id.set(self.prev_id);
        self.watch.muted_checked.set(self.prev_checked);
    }
}

impl Install {
    pub fn masks(&self) -> Option<&[u8]> {
        self.layout.masks.as_deref()
    }
    pub(super) fn classes_len(&self) -> usize {
        self.data.classes.len()
    }
    pub(super) fn cell_area_class(&self, i: usize) -> (usize, usize) {
        let c = self.data.cells[self.layout.rows[i] as usize];
        (usize::from(c.area), usize::from(c.class))
    }
    /// The authored producer queues each visited turf in placement order. Its
    /// first reciprocal insertions determine the order of future SSair work.
    pub(crate) fn defer_horizontal_air(&mut self) {
        self.stats.ordinary_air = true;
        self.any_air_rows = false;
    }
    fn missing(&mut self, r: Rect, i: usize, tiles: &TileMap, skipped: &BTreeSet<usize>) {
        if self.stats.ordinary_air {
            return;
        }
        for d in [1, 3] {
            if let Some(j) = neighbour(i, d, r.w as usize, self.layout.rows.len())
                && !skipped.contains(&j)
            {
                let c = self.data.cells[self.layout.rows[j] as usize];
                let id = r.id(j);
                if c.flags & 1 == 0 && tiles.image_version(tiles.installed_image(id)) >= 3 {
                    self.boundary.insert(id);
                }
            }
        }
    }

    fn apply(
        &mut self,
        vm: &Vm,
        tiles: &TileMap,
        r: Rect,
        sub: Rect,
        start: usize,
        end: usize,
        skipped: &BTreeSet<usize>,
        modified: &BTreeSet<usize>,
        bulk: bool,
    ) {
        let mut cells: Vec<_> = (start..end).map(|i| self.cell(vm, tiles, r, i)).collect();
        if bulk {
            for c in &mut cells {
                if self.class_has_col[usize::from(c.class)] {
                    c.flags |= crate::engine::tiles::F_OWN;
                }
            }
        }
        let proto = Proto {
            class: vm.world.default_turf,
            area: self.areas[0],
        };
        tiles.replace_band_defer(
            sub,
            proto,
            Some((&cells, &self.data.classes, &self.areas, &self.data.looks)),
            &vm.engine.jobs,
        );
        if bulk {
            let mut fallbacks = Vec::new();
            for col in &self.columns {
                if !tiles.install_bound_column(
                    sub,
                    &col.fields,
                    &cells,
                    col.separate,
                    |off, ci| col.values.get(start + off, ci),
                    &mut fallbacks,
                ) {
                    for (off, (&c, id)) in cells.iter().zip(sub.ids()).enumerate() {
                        let ci = usize::from(c.class);
                        if let Some(f) = col.fields[ci] {
                            let v = col.values.get(start + off, ci);
                            if tiles.set_bound(id, f, v, false).is_err() {
                                vm.heap().set(id, f.field, v);
                            }
                            if col.separate {
                                tiles.invalidate_look(id);
                            }
                        }
                    }
                }
            }
            for (id, field, v) in fallbacks {
                vm.heap().set(id, field, v);
            }
            let mut area_counts = vec![0u32; self.areas.len()];
            let mut adj_batch: Vec<(u32, [Val; 4], u8)> = if self.any_air_rows {
                Vec::with_capacity(cells.len())
            } else {
                Vec::new()
            };
            let rw = r.w as usize;
            let total_len = self.layout.rows.len();
            for (off, (&c, id)) in cells.iter().zip(sub.ids()).enumerate() {
                let i = off + start;
                let ci = usize::from(c.class);
                if self.tagged {
                    vm.heap().add_tile_tag(id);
                }
                let ai = usize::from(c.area);
                area_counts[ai] += 1;
                self.stats.tiles += 1;
                if c.image == 0 {
                    self.stats.eager.push((i as u32, self.data.classes[ci]));
                } else if self.v3[c.look as usize] {
                    let source = self.emitting[c.look as usize];
                    if source {
                        self.stats.sources.push(id);
                    }
                    if self.lit[ai] || (self.ambient[ai].0 && (!self.ambient[ai].1 || source)) {
                        self.stats.lighting.push(id);
                    }
                }
                if !self.any_air_rows {
                    continue;
                }
                let open = c.image != 0 && c.flags & 1 == 0;
                let publish = open && (self.legacy_air || self.v3[c.look as usize]);
                let mut boundary = self.air[c.look as usize].is_none();
                let mut links = [Val::null(); 4];
                let mut count = 0usize;
                for d in 0..4 {
                    let Some(j) = neighbour(i, d, rw, total_len) else {
                        boundary = true;
                        continue;
                    };
                    if j >= end {
                        continue;
                    }
                    let past = j < start;
                    if !past && !publish {
                        continue;
                    }
                    let other = if past {
                        self.data.cells[self.layout.rows[j] as usize]
                    } else {
                        cells[j - start]
                    };
                    let other_id = r.id(j);
                    let unavailable = (!skipped.is_empty() && skipped.contains(&j))
                        || (!modified.is_empty() && modified.contains(&j));
                    let other_open = !unavailable
                        && other.flags & 1 == 0
                        && other.image != 0
                        && (!past || tiles.installed_image(other_id) == other.image);
                    let linked = open
                        && other_open
                        && self.air[c.look as usize].is_some()
                        && self.air[c.look as usize] == self.air[other.look as usize]
                        && self
                            .layout
                            .reciprocal
                            .as_ref()
                            .is_none_or(|m| m[i] & (1 << d) != 0);
                    if linked {
                        if publish {
                            links[count] = Val::object(other_id);
                            count += 1;
                        }
                        if past && (self.legacy_air || self.v3[other.look as usize]) {
                            self.join_bulk(vm, tiles, r, other_id, id, d ^ 1);
                        }
                    } else {
                        if other.flags & 1 == 0 || unavailable {
                            boundary = true;
                        }
                        if past && other_open && self.v3[other.look as usize] && c.flags & 1 == 0 {
                            self.boundary.insert(other_id);
                        }
                    }
                }
                if open && self.v3[c.look as usize] && boundary {
                    self.boundary.insert(id);
                }
                if count != 0 {
                    adj_batch.push((id, links, count as u8));
                }
            }
            for (ai, count) in area_counts.into_iter().enumerate() {
                if count != 0 {
                    *self.stats.area_tiles.entry(self.areas[ai]).or_default() += count;
                }
            }
            if !adj_batch.is_empty() {
                let mut adj_vals = Vec::new();
                vm.lists().create_tile_adj_batch(&adj_batch, &mut adj_vals);
                if self.legacy_air
                    || !tiles.install_native_adj_batch(sub.z, self.adjacency, &adj_vals)
                {
                    for (id, list_val) in adj_vals {
                        vm.heap().set(id, self.adjacency, list_val);
                    }
                }
            }
            if self.plane.is_some_and(|p| p.stacked()) && tiles.vertical.active() {
                for id in sub.ids() {
                    vertical::replaced(vm, tiles, id);
                }
            }
            return;
        }
        for (i, (&c, id)) in cells.iter().zip(sub.ids()).enumerate() {
            let i = i + start;
            let ci = usize::from(c.class);
            for col in &self.columns {
                if let Some(f) = col.fields[ci] {
                    let v = col.values.get(i, ci);
                    if tiles.set_bound(id, f, v, false).is_err() {
                        vm.heap().set(id, f.field, v);
                    }
                    if col.separate {
                        tiles.invalidate_look(id);
                    }
                }
            }
            if self.tagged {
                vm.heap().add_tile_tag(id);
            }
            let ai = usize::from(c.area);
            *self.stats.area_tiles.entry(self.areas[ai]).or_default() += 1;
            self.stats.tiles += 1;
            if c.image == 0 {
                self.stats.eager.push((i as u32, self.data.classes[ci]));
            } else if self.v3[c.look as usize] {
                let source = self.emitting[c.look as usize];
                if source {
                    self.stats.sources.push(id);
                }
                if self.lit[ai] || (self.ambient[ai].0 && (!self.ambient[ai].1 || source)) {
                    self.stats.lighting.push(id);
                }
            }
            if !self.any_air_rows {
                continue;
            }
            // Visit old-side endpoints even for a dense or eager new tile, so
            // the previous band's air_boundary agrees with an unsliced install.
            let open = c.image != 0 && c.flags & 1 == 0;
            let publish = open && (self.legacy_air || self.v3[c.look as usize]);
            let mut boundary = self.air[c.look as usize].is_none();
            let mut links = [Val::null(); 4];
            let mut count = 0;
            for d in 0..4 {
                let Some(j) = neighbour(i, d, r.w as usize, self.layout.rows.len()) else {
                    boundary = true;
                    continue;
                };
                if j >= end {
                    continue;
                }
                let past = j < start;
                if !past && !publish {
                    continue;
                }
                let other = if past {
                    self.data.cells[self.layout.rows[j] as usize]
                } else {
                    cells[j - start]
                };
                let other_id = r.id(j);
                let unavailable = skipped.contains(&j) || modified.contains(&j);
                let other_open = !unavailable
                    && other.flags & 1 == 0
                    && other.image != 0
                    && (!past || tiles.installed_image(other_id) == other.image);
                let linked = open
                    && other_open
                    && self.air[c.look as usize].is_some()
                    && self.air[c.look as usize] == self.air[other.look as usize]
                    && self
                        .layout
                        .reciprocal
                        .as_ref()
                        .is_none_or(|m| m[i] & (1 << d) != 0);
                if linked {
                    if publish {
                        links[count] = Val::object(other_id);
                        count += 1;
                    }
                    if past && (self.legacy_air || self.v3[other.look as usize]) {
                        self.join(vm, r, other_id, id, d ^ 1);
                    }
                } else {
                    if other.flags & 1 == 0 || unavailable {
                        boundary = true;
                    }
                    if past && other_open && self.v3[other.look as usize] && c.flags & 1 == 0 {
                        self.boundary.insert(other_id);
                    }
                }
            }
            if open && self.v3[c.look as usize] && boundary {
                self.boundary.insert(id);
            }
            if count != 0 {
                let list = vm.lists().create(Vec::new(), false);
                for &v in &links[..count] {
                    vm.lists().set(list, v, Val::num(1.));
                }
                vm.heap().set(
                    id,
                    self.adjacency,
                    Val {
                        tag: 0x28,
                        data: list,
                    },
                );
            }
        }
        if self.plane.is_some_and(|p| p.stacked()) && tiles.vertical.active() {
            for id in sub.ids() {
                vertical::replaced(vm, tiles, id);
            }
        }
    }

    // A held DM adjacency list keeps its identity. Insert the new endpoint
    // in canonical N,S,E,W order before assigning its associative value.
    fn join(&self, vm: &Vm, r: Rect, owner: u32, other: u32, direction: usize) {
        let lists = vm.lists();
        let value = vm
            .heap()
            .get(owner, self.adjacency)
            .filter(|v| v.tag == 0x28)
            .unwrap_or_else(|| {
                let v = Val {
                    tag: 0x28,
                    data: lists.create(Vec::new(), false),
                };
                vm.heap().set(owner, self.adjacency, v);
                v
            });
        let items = lists.items(value.data);
        let i = r.offset(owner);
        if let Some(at) = items.iter().position(|v| {
            (direction + 1..4).any(|d| {
                neighbour(i, d, r.w as usize, self.layout.rows.len())
                    .is_some_and(|n| *v == Val::object(r.id(n)))
            })
        }) {
            lists.insert_items(value.data, at, &[Val::object(other)]);
        }
        lists.set(value.data, Val::object(other), Val::num(1.));
    }

    fn join_bulk(&self, vm: &Vm, tiles: &TileMap, r: Rect, owner: u32, other: u32, direction: usize) {
        let lists = vm.lists();
        let existing = vm
            .heap()
            .get(owner, self.adjacency)
            .filter(|v| v.tag == 0x28);
        let Some(value) = existing else {
            let mut single = Vec::with_capacity(1);
            let mut links = [Val::null(); 4];
            links[0] = Val::object(other);
            lists.create_tile_adj_batch(&[(owner, links, 1)], &mut single);
            if self.legacy_air || !tiles.install_native_adj_batch(r.z, self.adjacency, &single) {
                vm.heap().set(owner, self.adjacency, single[0].1);
            }
            return;
        };
        let items = lists.items(value.data);
        let i = r.offset(owner);
        let insert_at = items.iter().position(|v| {
            (direction + 1..4).any(|d| {
                neighbour(i, d, r.w as usize, self.layout.rows.len())
                    .is_some_and(|n| *v == Val::object(r.id(n)))
            })
        });
        lists.join_tile_adj(value.data, insert_at, Val::object(other));
    }
}
