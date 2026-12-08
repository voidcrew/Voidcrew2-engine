//! `client.images` on the wire: s2c `0x0033` (create), `0x0034` (delete) and
//! `0x0035` (modify).
//!
//! Layouts (byond-re `net/functions.c` ServerMakeImageMsg,
//! ServerSendImageDeleteMsg, ServerSendImageUpdateMsg, `net/NetMsg.c`
//! PutValueList; Fugue `proto/g4_imageop.cpp`):
//!
//! - `0x0033`/`0x0035`: `[image id u32][appid u32][loc kind u8][loc id u32]`
//!   `[vis_contents count u16]` then `count x [type u8][value u32]`. The loc is
//!   the image's `loc` in network-ref form (`NetRef_EncodeTypeId`): null is kind
//!   0 id 0xffff, a turf kind 7 with its flat cell, an obj kind 1, a mob kind 2,
//!   an area kind 4 with its area id. vis_contents entries are raw DM values:
//!   turf type 1, obj 2, mob 3, area 4, each with its id.
//! - `0x0034`: `n x [image id u32]`.
//!
//! When dd.exe sends them (byond-re `interp/functions.c`):
//!
//! - An image entering a client's list publishes its appearance, flushes that
//!   client's pending deletes as one `0x0034`, then sends `0x0033`
//!   (`ServerSendMsgToLinkFiltered`). An image already in the list sends nothing.
//! - An image leaving a list (`DelImageFromClient`) or deleted
//!   (`ServerSendDelImageMsg`) is pushed on the client's pending-delete stack;
//!   the stack is flushed newest first, before the next `0x0033` or at the end
//!   of the tick. The image rescan then retracts the movable records that were
//!   visible only through the removed image's `vis_contents`, with bare `new`
//!   entries in the obj/mob tables.
//! - Every change of an image's appearance or loc (`Image_WriteVar`,
//!   `MoveImage`, its loc being deleted) sends `0x0035` to each client holding
//!   it at that moment.
//!
//! The VM records those changes as `ImageEvent`s (`src/runtime/client_images.rs`)
//! and [`replay`] turns them into frames in the same order. A `0x0033` names the
//! appearance the image had when it entered the client's list, even when
//! animate() changed the live object before the network pass ran. A `0x0035`
//! names the look left by that write, so successive animate() calls in one tick
//! publish their own looks instead of both naming the final object state.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use super::bytes::Writer;
use super::ids::Table;
use super::server::ResourceFile;
use super::wire::{
    image_appearance_body, LiveOverlays, OverlaySink, PreparedAppearanceFields,
    PreparedAppearanceSource, WireWorld,
};
use crate::runtime::{Fields, Val, Vm};

pub const S2C_IMAGE_CREATE: u16 = 0x0033;
pub const S2C_IMAGE_DELETE: u16 = 0x0034;
pub const S2C_IMAGE_MODIFY: u16 = 0x0035;

/// One image as a client was last told about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WireImage {
    pub object: u32,
    pub image_id: u32,
    pub appid: u32,
    pub loc_kind: u8,
    pub loc_id: u32,
    /// vis_contents as `(DM value type, id)`.
    pub vis: Vec<(u8, u32)>,
}

impl WireImage {
    /// The `0x0033`/`0x0035` body.
    pub fn body(&self) -> Vec<u8> {
        let mut w = Writer::with_capacity(15 + self.vis.len() * 5);
        w.u32le(self.image_id).u32le(self.appid).u8(self.loc_kind).u32le(self.loc_id)
            .u16le(self.vis.len() as u16);
        for &(kind, id) in &self.vis {
            w.u8(kind).u32le(id);
        }
        w.into_vec()
    }
}

/// The `0x0034` body for these image ids.
pub fn delete_body(ids: &[u32]) -> Vec<u8> {
    let mut w = Writer::with_capacity(ids.len() * 4);
    for &id in ids {
        w.u32le(id);
    }
    w.into_vec()
}

/// A VM image change, addressed by connection.
#[derive(Clone, Debug)]
pub enum Event {
    /// The field snapshot is the look dd.exe published with `0x0033`.
    Add {
        conn: u64,
        object: u32,
        fields: Rc<Fields>,
        filters: Option<Rc<crate::runtime::animate::FilterSnapshot>>,
        order: u64,
    },
    Remove { conn: u64, object: u32, order: u64 },
    /// The snapshot is the look at the moment of the write.
    Update {
        object: u32,
        fields: Rc<Fields>,
        filters: Option<Rc<crate::runtime::animate::FilterSnapshot>>,
        order: u64,
    },
}

impl Event {
    /// An image entering one of the live connections' lists. Initial images for
    /// a fresh connection have no VM event, so they precede every ordered one.
    pub fn add(vm: &Vm<'_>, conn: u64, object: u32, order: u64) -> Self {
        Self::Add {
            conn,
            object,
            fields: Rc::new(vm.fields_of(object)),
            filters: vm.filter_snapshot_opt(object),
            order,
        }
    }

    fn order(&self) -> u64 {
        match *self {
            Self::Add { order, .. } | Self::Remove { order, .. } | Self::Update { order, .. } => order,
        }
    }
}

/// Which captured look a create or modify frame should name.
#[derive(Clone, Copy, Debug)]
pub enum Record<'a> {
    Add(&'a Rc<Fields>, Option<&'a Rc<crate::runtime::animate::FilterSnapshot>>),
    Update(&'a Rc<Fields>, Option<&'a Rc<crate::runtime::animate::FilterSnapshot>>),
}

/// A frame for one connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Out {
    /// Publish the appearance, send `0x0034` for `flush` when it is not empty,
    /// then `0x0033`. The removed images are kept, not just their ids, because a
    /// removal also retracts the atom records named by their `vis_contents`.
    Create { image: WireImage, flush: Vec<WireImage> },
    Modify(WireImage),
    /// A `0x0034` whose removed records still name their children.
    Delete(Vec<WireImage>),
}

/// What one connection holds, in the order it was told.
#[derive(Debug, Default)]
pub struct Held {
    pub(super) images: Vec<WireImage>,
    /// Ordered publication can outlive this version of the image list. Only
    /// membership changes detach the target map shared with the link workers.
    targets: Arc<HashMap<u32, u32>>,
    /// Membership immediately before each add/remove since the last animation flush.
    /// An animate() call can precede the first create or fall between removal and re-add.
    membership_changes: HashMap<u32, Vec<(u64, Option<u32>)>>,
    /// Ordinary writes have already been replayed when per-call image modifies are built.
    /// An earlier animate() must not overwrite the look left by one of those writes.
    last_plain_write: HashMap<u32, u64>,
    with_vis: usize,
    /// Images removed since the last flush, oldest first. Their ids go in the
    /// `0x0034`; their `vis` entries say which child records DD retracts.
    pending: Vec<WireImage>,
    /// The references this link gained or lost during replay. The publisher
    /// applies these only after every pending ordered frame has its own snapshot.
    look_changes: Vec<HeldLookChange>,
}

pub(super) struct ImageTargets {
    held: Arc<HashMap<u32, u32>>,
    changes: HashMap<u32, Vec<(u64, Option<u32>)>>,
}

fn target_at(held: &HashMap<u32, u32>, changes: &HashMap<u32, Vec<(u64, Option<u32>)>>,
             object: u32, order: u64) -> Option<u32> {
    if let Some(events) = changes.get(&object)
        && let Some(&(_, before)) = events.get(events.partition_point(|&(when, _)| when <= order))
    {
        return before;
    }
    held.get(&object).copied()
}

impl ImageTargets {
    pub(super) fn tracks(&self, object: u32) -> bool {
        self.held.contains_key(&object) || self.changes.contains_key(&object)
    }

    pub(super) fn at(&self, object: u32, order: u64) -> Option<u32> {
        target_at(&self.held, &self.changes, object, order)
    }
}

#[derive(Debug)]
struct HeldLookChange {
    object: u32,
    old: Option<u32>,
    new: Option<u32>,
}

impl Held {
    pub(super) fn targets(&self) -> &Arc<HashMap<u32, u32>> { &self.targets }

    pub(super) fn animation_targets(&mut self) -> ImageTargets {
        self.last_plain_write.clear();
        ImageTargets { held: Arc::clone(&self.targets), changes: std::mem::take(&mut self.membership_changes) }
    }

    pub(super) fn was_visible_at(&self, object: u32, order: u64) -> bool {
        target_at(&self.targets, &self.membership_changes, object, order).is_some()
    }

    pub(super) fn removed_objects(&self) -> impl Iterator<Item = u32> + '_ {
        self.membership_changes.keys().copied().filter(|id| !self.targets.contains_key(id))
    }

    pub(super) fn last_plain_write(&self, object: u32) -> u64 {
        self.last_plain_write.get(&object).copied().unwrap_or(0)
    }

    pub(super) fn has_children(&self) -> bool { self.with_vis != 0 }

    pub(super) fn add(&mut self, image: WireImage) {
        Arc::make_mut(&mut self.targets).insert(image.object, image.image_id);
        self.with_vis += usize::from(!image.vis.is_empty());
        self.look_changes.push(HeldLookChange { object: image.object, old: None, new: Some(image.appid) });
        self.images.push(image);
    }

    fn remove(&mut self, at: usize) -> WireImage {
        let image = self.images.remove(at);
        Arc::make_mut(&mut self.targets).remove(&image.object);
        self.with_vis -= usize::from(!image.vis.is_empty());
        self.look_changes.push(HeldLookChange { object: image.object, old: Some(image.appid), new: None });
        image
    }

    pub(super) fn replace(&mut self, at: usize, image: WireImage) {
        debug_assert_eq!(self.targets.get(&image.object), Some(&image.image_id));
        self.with_vis -= usize::from(!self.images[at].vis.is_empty());
        self.with_vis += usize::from(!image.vis.is_empty());
        let old = self.images[at].appid;
        if old != image.appid {
            self.look_changes.push(HeldLookChange { object: image.object, old: Some(old), new: Some(image.appid) });
        }
        self.images[at] = image;
    }

    fn take_pending(&mut self) -> Vec<WireImage> {
        // dd.exe's queue is a stack: the newest removal goes out first.
        let mut images = std::mem::take(&mut self.pending);
        images.reverse();
        images
    }
}

/// Turn `events` into frames tagged with the VM order that made them.
/// `order` lists the connections in dd.exe's link order (an update reaches them
/// in that order); `record` gives an image's wire record for the requested look,
/// or None when it is no longer a live image. The net loop buffers these frames
/// so `0x00f0` calls with an earlier VM order can go out first.
pub fn replay(
    held: &mut HashMap<u64, Held>,
    order: &[u64],
    events: &[Event],
    mut record: impl FnMut(u32, Record<'_>) -> Option<WireImage>,
) -> Vec<(u64, u64, Out)> {
    let mut out = Vec::new();
    for event in events {
        let vm_order = event.order();
        match event {
            Event::Add { conn, object, fields, filters, .. } => {
                let Some(h) = held.get_mut(conn) else { continue };
                if h.targets.contains_key(object) {
                    continue;
                }
                let Some(image) = record(*object, Record::Add(fields, filters.as_ref())) else { continue };
                let flush = h.take_pending();
                h.membership_changes.entry(*object).or_default().push((vm_order, None));
                h.last_plain_write.insert(*object, vm_order);
                h.add(image.clone());
                out.push((vm_order, *conn, Out::Create { image, flush }));
            }
            Event::Remove { conn, object, .. } => {
                let Some(h) = held.get_mut(conn) else { continue };
                if let Some(at) = h.images.iter().position(|i| i.object == *object) {
                    let gone = h.remove(at);
                    h.membership_changes.entry(*object).or_default().push((vm_order, Some(gone.image_id)));
                    h.pending.push(gone);
                }
            }
            Event::Update { object, fields, filters, .. } => {
                for conn in order {
                    let Some(h) = held.get_mut(conn) else { continue };
                    if !h.targets.contains_key(object) { continue; }
                    let Some(at) = h.images.iter().position(|i| i.object == *object) else { continue };
                    let Some(image) = record(*object, Record::Update(fields, filters.as_ref())) else { continue };
                    h.last_plain_write.insert(*object, vm_order);
                    h.replace(at, image.clone());
                    out.push((vm_order, *conn, Out::Modify(image)));
                }
            }
        }
    }
    // The end of the tick flushes what is still queued, after every event above.
    let end_order = events.iter().map(Event::order).max().unwrap_or(0).saturating_add(1);
    for conn in order {
        if let Some(h) = held.get_mut(conn)
            && !h.pending.is_empty()
        {
            out.push((end_order, *conn, Out::Delete(h.take_pending())));
        }
    }
    out
}

/// DD can still target a living image by its old numeric id after removal.
struct ImageIdentity {
    wire_id: u32,
    holders: usize,
    deleted: bool,
}

/// Server-wide image bookkeeping: an id per image a client holds, the shared
/// appearance id of each, and what each connection holds.
#[derive(Default)]
pub struct ImageCache {
    ids: HashMap<u32, ImageIdentity>,
    free_ids: Vec<u32>,
    next_id: u32,
    /// Identities first reserved during this publication. An unheld animation
    /// modify can reserve one without adding a link-change event.
    new_identities: Vec<u32>,
    /// One extra reference per look named during this publication, including
    /// intermediate updates already superseded in the final set of held images.
    pending_looks: HashSet<u32>,
    disconnected_changes: Vec<HeldLookChange>,
    pub held: HashMap<u64, Held>,
    warned_area_loc: bool,
    warned_untracked: bool,
}

impl ImageCache {
    pub(super) fn census(&self) -> serde_json::Value {
        let looks: HashSet<_> = self.held.values().flat_map(|h| h.images.iter().map(|i| i.appid))
            .chain(self.pending_looks.iter().copied()).collect();
        serde_json::json!({"ids": self.ids.len(), "looks": looks.len(),
            "identity_capacity_bytes": crate::engine::memory::map_bytes(&self.ids)
                + crate::engine::memory::vec_bytes(&self.free_ids) + crate::engine::memory::vec_bytes(&self.new_identities),
            "deleted_waiting_for_links": self.ids.values().filter(|i| i.deleted).count(),
            "link_record_bytes": self.held.values().map(|h| {
                crate::engine::memory::vec_bytes(&h.images) + crate::engine::memory::vec_bytes(&h.pending)
                    + h.images.iter().chain(&h.pending).map(|i| crate::engine::memory::vec_bytes(&i.vis)).sum::<usize>()
            }).sum::<usize>(),
            "ids_without_links": self.ids.values().filter(|i| i.holders == 0).count(),
            "free_ids": self.free_ids.len(),
            "held": self.held.values().map(|h| h.images.len()).sum::<usize>()})
    }

    /// Marginal counts can overlap. A stored reference, an active animation
    /// and a pending zero check describe different aspects of one identity.
    pub(super) fn unlinked_holders(&self, vm: &Vm<'_>) -> serde_json::Value {
        let heap = vm.heap();
        let counts = vm.world.ref_counts.borrow();
        let mut classes = std::collections::BTreeMap::<&str, [usize; 5]>::new();
        for (&id, identity) in &self.ids {
            if identity.holders != 0 { continue; }
            let class = heap.class_of(id).and_then(|class| vm.class_paths.get(class as usize))
                .map_or("<gone>", String::as_str);
            let row = classes.entry(class).or_default();
            row[0] += 1;
            row[1] += usize::from(counts.object(id) != 0);
            row[2] += usize::from(vm.world.animations.has_steps(id));
            row[3] += usize::from(counts.tick_pending_object(id));
            row[4] += usize::from(identity.deleted);
        }
        serde_json::json!({"columns": ["unlinked", "stored_ref", "active_animation", "queued_zero", "deleted"],
            "by_class": classes})
    }

    fn image_id(&mut self, object: u32) -> u32 {
        if let Some(identity) = self.ids.get(&object) {
            return identity.wire_id;
        }
        let id = self.free_ids.pop().unwrap_or_else(|| {
            let id = self.next_id;
            self.next_id += 1;
            id
        });
        self.ids.insert(object, ImageIdentity { wire_id: id, holders: 0, deleted: false });
        id
    }

    fn intern(
        &mut self,
        probe: Vec<u8>,
        world: &mut WireWorld,
        recycled: &mut Vec<u32>,
    ) -> u32 {
        let (appid, _, was_recycled) = world.intern_appearance(probe);
        if was_recycled {
            recycled.push(appid);
        }
        if !self.pending_looks.insert(appid) {
            world.release_appearance(appid);
        }
        appid
    }

    /// Encode the recorded look even when a later animate() call has changed the image.
    fn snapshot_appearance_body(
        vm: &Vm<'_>,
        resources: &[ResourceFile],
        object: u32,
        fields: &Rc<Fields>,
        filters: Option<&crate::runtime::animate::FilterSnapshot>,
        prepared: Option<&PreparedAppearanceFields>,
        sink: &mut dyn OverlaySink,
    ) -> Option<Vec<u8>> {
        if object >= vm.heap().arena_len() { return None; }
        let snapshot = super::wire::RecordedAppearance {
            vm,
            object,
            fields,
            filters: filters.map_or(&[][..], |f| f.as_slice()),
        };
        let source = PreparedAppearanceSource { source: &snapshot, object, fields: prepared };
        image_appearance_body(&source, resources, object, 0, sink)
    }

    fn wire_record(
        &mut self,
        vm: &Vm<'_>,
        world: &mut WireWorld,
        object: u32,
        appid: u32,
    ) -> Option<WireImage> {
        let loc = vm.field_by_name(Val::object(object), "loc").unwrap_or(Val::null());
        let (loc_kind, loc_id) = match self.wire_value(vm, world, loc) {
            Some((kind, id)) => net_ref_kind(kind).map_or((0, 0xffff), |kind| (kind, id)),
            None => (0, 0xffff),
        };
        let vis = self.vis_contents(vm, world, object);
        if !self.ids.contains_key(&object) {
            vm.watch_wire_image(object);
            self.new_identities.push(object);
        }
        let image_id = self.image_id(object);
        Some(WireImage { object, image_id, appid, loc_kind, loc_id, vis })
    }

    /// A create or modify names the captured look at the instant of the write.
    pub fn record_snapshot(
        &mut self,
        vm: &Vm<'_>,
        resources: &[ResourceFile],
        world: &mut WireWorld,
        object: u32,
        fields: &Rc<Fields>,
        filters: Option<&crate::runtime::animate::FilterSnapshot>,
        prepared: Option<&PreparedAppearanceFields>,
        recycled: &mut Vec<u32>,
    ) -> Option<WireImage> {
        if !vm.is_image_object(object) {
            return None;
        }
        let mut sink = LiveOverlays::new(world);
        let probe = Self::snapshot_appearance_body(vm, resources, object, fields, filters, prepared, &mut sink);
        recycled.append(&mut sink.recycled);
        let probe = probe?;
        let appid = self.intern(probe, world, recycled);
        self.wire_record(vm, world, object, appid)
    }

    /// A DM atom value as `(DM value type, id)`: turf 1 with its flat cell,
    /// obj 2 and mob 3 with their table refs, area 4 with its area id.
    fn wire_value(&mut self, vm: &Vm<'_>, world: &mut WireWorld, value: Val) -> Option<(u8, u32)> {
        if value.tag != 0x29 {
            return None;
        }
        let class = vm.heap().class_of(value.data)?;
        let path = vm.class_paths.get(class as usize)?;
        match crate::runtime::class_type_tag(path) {
            0x0A => super::server::vm_turf_cell(vm, world, value.data).map(|cell| (1, cell as u32)),
            0x09 => Some((2, world.refs.ensure(Table::Obj, value.data).0)),
            0x08 => Some((3, world.refs.ensure(Table::Mob, value.data).0)),
            0x0B => match world.area_index.get(&value.data) {
                Some(&index) => Some((4, index)),
                None => {
                    if !self.warned_area_loc {
                        self.warned_area_loc = true;
                        eprintln!("[rustyond] an image refers to an area with no map cells; it has no area id and is sent as null");
                    }
                    None
                }
            },
            _ => None,
        }
    }

    fn vis_contents(&mut self, vm: &Vm<'_>, world: &mut WireWorld, object: u32) -> Vec<(u8, u32)> {
        let Some(list) = vm.field_by_name(Val::object(object), "vis_contents").filter(|v| v.tag == 0x28) else {
            return Vec::new();
        };
        let items = vm.lists().with_positions(list.data, <[Val]>::to_vec);
        items.into_iter().filter_map(|item| self.wire_value(vm, world, item)).collect()
    }

    pub(super) fn forget_connection(&mut self, conn: u64) {
        if let Some(mut held) = self.held.remove(&conn) {
            self.disconnected_changes.append(&mut held.look_changes);
            self.disconnected_changes.extend(held.images.into_iter().map(|image| HeldLookChange {
                object: image.object, old: Some(image.appid), new: None,
            }));
        }
    }

    /// The ordered image frames have captured their Looks and animation steps
    /// own both endpoints. Only the latest look on each link remains pinned.
    /// VM deletion and last-link removal can arrive in either order.
    pub(super) fn finish_publication(&mut self, world: &mut WireWorld, mut candidates: Vec<u32>, mut released: impl FnMut(u32)) {
        let _wire = crate::serve_samples::WireStage::UnheldImages.time();
        for object in &candidates {
            if let Some(identity) = self.ids.get_mut(object) {
                identity.deleted = true;
            }
        }
        let changes = self.held.values_mut().flat_map(|held| held.look_changes.drain(..))
            .chain(self.disconnected_changes.drain(..));
        for change in changes {
            let Some(identity) = self.ids.get_mut(&change.object) else { continue };
            if let Some(appid) = change.new {
                world.appids.acquire(appid);
                identity.holders += 1;
            }
            if let Some(appid) = change.old {
                world.release_appearance(appid);
                identity.holders -= 1;
                if identity.holders == 0 {
                    candidates.push(change.object);
                }
            }
        }
        for appid in self.pending_looks.drain() {
            world.release_appearance(appid);
        }
        for object in self.new_identities.drain(..) {
            if self.ids.get(&object).is_some_and(|identity| identity.holders == 0) {
                candidates.push(object);
            }
        }
        // Multiple deletions in a publication use the existing deterministic
        // object order before putting their ids on the free stack.
        candidates.sort_unstable();
        candidates.dedup();
        for object in candidates {
            let Some(identity) = self.ids.get(&object) else { continue };
            if identity.holders != 0 { continue; }
            if identity.deleted {
                let id = self.ids.remove(&object).unwrap();
                self.free_ids.push(id.wire_id);
            } else {
                released(object);
            }
        }
    }

    /// Report once when a connection's list no longer matches what it was
    /// told: a list operation rustyond does not send changed it.
    pub fn check_in_step(&mut self, conn: u64, objects: &[u32]) {
        let Some(h) = self.held.get(&conn) else { return };
        if !self.warned_untracked
            && (h.targets.len() != objects.len() || objects.iter().any(|o| !h.targets.contains_key(o))) {
            self.warned_untracked = true;
            eprintln!("[rustyond] client.images was changed by a list operation that sends nothing \
                       (index write, len, Swap, Splice, &= or ^=); the client's images differ from the list");
        }
    }
}

/// `NetRef_EncodeTypeId` for the atom types: turf 1 -> 7, obj 2 -> 1,
/// mob 3 -> 2, area 4 -> 4.
fn net_ref_kind(kind: u8) -> Option<u8> {
    match kind {
        1 => Some(7),
        2 => Some(1),
        3 => Some(2),
        4 => Some(4),
        _ => None,
    }
}

/// The image objects in a client's `images` list, in list order, each once.
pub fn client_image_objects(vm: &Vm<'_>, client_id: u32) -> Vec<u32> {
    let Some(list) = vm.client_images_list(client_id) else { return Vec::new() };
    let items = vm.lists().with_positions(list, <[Val]>::to_vec);
    let mut out: Vec<u32> = Vec::with_capacity(items.len());
    let mut seen = HashSet::with_capacity(items.len());
    for item in items {
        if item.tag == 0x29 && vm.is_image_object(item.data) && seen.insert(item.data) {
            out.push(item.data);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::wire::capture_world_for_tests;

    fn img(object: u32, image_id: u32, appid: u32, loc: u32) -> WireImage {
        WireImage { object, image_id, appid, loc_kind: 7, loc_id: loc, vis: Vec::new() }
    }

    fn held(conns: &[u64]) -> HashMap<u64, Held> {
        conns.iter().map(|&c| (c, Held::default())).collect()
    }

    fn add(conn: u64, object: u32) -> Event {
        Event::Add { conn, object, fields: Rc::new(Fields::default()), filters: None, order: 1 }
    }

    fn update(object: u32) -> Event {
        Event::Update { object, fields: Rc::new(Fields::default()), filters: None, order: 2 }
    }

    #[test]
    fn create_body_matches_the_fugue_layout() {
        let body = img(5, 3, 0x1234, 0x20).body();
        assert_eq!(body, [3, 0, 0, 0, 0x34, 0x12, 0, 0, 7, 0x20, 0, 0, 0, 0, 0]);
        let mut with_vis = img(5, 3, 0x1234, 0x20);
        with_vis.vis = vec![(2, 9), (1, 0x101)];
        assert_eq!(&with_vis.body()[13..], [2, 0, 2, 9, 0, 0, 0, 1, 1, 1, 0, 0]);
    }

    #[test]
    fn intermediate_modifications_pin_their_looks_until_ordered_publication() {
        let mut cache = ImageCache::default();
        let mut world = capture_world_for_tests();
        let image_id = cache.image_id(7);
        let mut recycled = Vec::new();
        let first = cache.intern(vec![0, 0, 0, 0, 1], &mut world, &mut recycled);
        for conn in [1, 2] {
            cache.held.entry(conn).or_default().add(img(7, image_id, first, 0));
        }
        cache.finish_publication(&mut world, vec![], |_| {});

        let mut history = Vec::new();
        for i in 2..100 {
            let appid = cache.intern(vec![0, 0, 0, 0, i], &mut world, &mut recycled);
            cache.held.get_mut(&1).unwrap().replace(0, img(7, image_id, appid, 0));
            history.push(appid);
        }
        assert!(history.iter().all(|id| world.appearances.contains_key(id)));
        // The staged sender already captured the bodies for each ordered action.
        let queued_looks = world.appearances.clone();
        cache.finish_publication(&mut world, vec![], |_| {});
        let last = history.pop().unwrap();
        assert!(history.iter().all(|id| !world.appearances.contains_key(id)));
        assert!(history.iter().all(|id| queued_looks.contains_key(id)));
        assert!(world.appearances.contains_key(&first), "second link still holds the first look");
        assert!(world.appearances.contains_key(&last));
        cache.forget_connection(2);
        let mut released = Vec::new();
        cache.finish_publication(&mut world, vec![], |object| released.push(object));
        assert!(released.is_empty(), "link 1 still holds the image");
        assert!(!world.appearances.contains_key(&first));
        assert!(world.appearances.contains_key(&last));
        cache.forget_connection(1);
        cache.finish_publication(&mut world, vec![], |object| released.push(object));
        assert_eq!(released, [7]);
        assert_eq!(cache.image_id(7), image_id);
    }

    #[test]
    fn a_removed_live_image_keeps_its_wire_id_until_it_is_deleted() {
        let mut cache = ImageCache::default();
        let mut world = capture_world_for_tests();
        let id = cache.image_id(7);
        let appid = cache.intern(vec![0, 0, 0, 0, 0x11], &mut world, &mut Vec::new());
        let link = cache.held.entry(1).or_default();
        link.add(img(7, id, appid, 0));
        link.remove(0);
        cache.finish_publication(&mut world, vec![], |_| {});

        assert_eq!(cache.image_id(7), id);
        assert_eq!(cache.image_id(8), id + 1);
        assert!(!world.appearances.contains_key(&appid));
        cache.finish_publication(&mut world, vec![7], |_| {});
        assert!(!cache.ids.contains_key(&7));
        assert_eq!(cache.image_id(9), id);
    }

    #[test]
    fn deletion_waits_for_the_last_link_even_if_it_disconnects() {
        let mut cache = ImageCache::default();
        let mut world = capture_world_for_tests();
        let id = cache.image_id(7);
        let appid = cache.intern(vec![0, 0, 0, 0, 0x11], &mut world, &mut Vec::new());
        cache.held.entry(1).or_default().add(img(7, id, appid, 0));
        cache.finish_publication(&mut world, vec![7], |_| {});
        assert_eq!(cache.image_id(8), id + 1);
        assert!(world.appearances.contains_key(&appid));
        cache.forget_connection(1);
        cache.finish_publication(&mut world, vec![], |_| {});
        assert_eq!(cache.image_id(9), id);
        assert!(!world.appearances.contains_key(&appid));
    }

    #[test]
    fn delete_body_is_a_list_of_ids() {
        assert_eq!(delete_body(&[1, 0x102]), [1, 0, 0, 0, 2, 1, 0, 0]);
    }

    #[test]
    fn remove_then_readd_in_one_tick_deletes_then_creates() {
        let mut h = held(&[1]);
        let rec = |o: u32, _: Record<'_>| Some(img(o, o + 10, 100, 0));
        replay(&mut h, &[1], &[add(1, 5)], rec);
        let out = replay(&mut h, &[1], &[
            Event::Remove { conn: 1, object: 5, order: 1 },
            add(1, 5),
        ], rec);
        assert_eq!(out, vec![(1, 1, Out::Create {
            image: img(5, 15, 100, 0),
            flush: vec![img(5, 15, 100, 0)],
        })]);
    }

    #[test]
    fn duplicate_add_sends_nothing_and_updates_repeat() {
        let mut h = held(&[1, 2]);
        let rec = |o: u32, _: Record<'_>| Some(img(o, o, 100, 0));
        let out = replay(&mut h, &[1, 2], &[
            add(2, 7),
            add(2, 7),
            update(7),
            update(7),
            update(8),
        ], rec);
        assert_eq!(out, vec![
            (1, 2, Out::Create { image: img(7, 7, 100, 0), flush: vec![] }),
            (2, 2, Out::Modify(img(7, 7, 100, 0))),
            (2, 2, Out::Modify(img(7, 7, 100, 0))),
        ]);
    }

    #[test]
    fn animation_targets_follow_each_viewers_membership_at_the_call() {
        let mut h = held(&[1, 2]);
        let rec = |o: u32, _: Record<'_>| Some(img(o, 23, 100, 0));
        let add_at = |conn, order| Event::Add { conn, object: 700, order, fields: Default::default(), filters: None };
        replay(&mut h, &[1, 2], &[add_at(1, 2), add_at(2, 4),
            Event::Remove { conn: 1, object: 700, order: 6 }, add_at(1, 9)], rec);
        let a = h.get_mut(&1).unwrap().animation_targets();
        let b = h.get_mut(&2).unwrap().animation_targets();
        for (order, first, second) in [(1, None, None), (3, Some(23), None),
                (5, Some(23), Some(23)), (7, None, Some(23)), (10, Some(23), Some(23))] {
            assert_eq!((a.at(700, order), b.at(700, order)), (first, second));
        }
        assert!(h[&1].membership_changes.is_empty());
    }

    #[test]
    fn frames_carry_vm_order_across_adds_and_updates() {
        let mut h = held(&[1]);
        let rec = |o: u32, look: Record<'_>| Some(img(o, o, match look {
            Record::Add(..) => 100,
            Record::Update(..) => 101,
        }, 0));
        replay(&mut h, &[1], &[add(1, 5)], rec);
        let out = replay(&mut h, &[1], &[
            Event::Update { object: 5, fields: Rc::new(Fields::default()), filters: None, order: 10 },
            Event::Add { conn: 1, object: 6, fields: Rc::new(Fields::default()), filters: None, order: 20 },
        ], rec);
        assert_eq!(out, vec![
            (10, 1, Out::Modify(img(5, 5, 101, 0))),
            (20, 1, Out::Create { image: img(6, 6, 100, 0), flush: vec![] }),
        ]);
    }

    #[test]
    fn pending_deletes_flush_newest_first_at_the_end() {
        let mut h = held(&[1]);
        let rec = |o: u32, _: Record<'_>| Some(img(o, o, 100, 0));
        replay(&mut h, &[1], &[
            add(1, 1),
            add(1, 2),
            add(1, 3),
        ], rec);
        // A deleted image has no record any more; its id comes from what was sent.
        let out = replay(&mut h, &[1], &[
            Event::Remove { conn: 1, object: 1, order: 1 },
            Event::Remove { conn: 1, object: 3, order: 1 },
            update(2),
        ], |o, _| (o == 2).then(|| img(2, 2, 101, 0)));
        assert_eq!(out, vec![
            (2, 1, Out::Modify(img(2, 2, 101, 0))),
            (3, 1, Out::Delete(vec![img(3, 3, 100, 0), img(1, 1, 100, 0)])),
        ]);
        assert_eq!(h[&1].images, vec![img(2, 2, 101, 0)]);
    }

    #[test]
    fn removed_image_keeps_its_vis_for_retraction() {
        let mut h = held(&[1]);
        let mut image = img(5, 15, 100, 0);
        image.vis = vec![(2, 42), (3, 43)];
        let rec = |_: u32, _: Record<'_>| Some(image.clone());
        replay(&mut h, &[1], &[add(1, 5)], rec);
        let out = replay(&mut h, &[1], &[
            Event::Remove { conn: 1, object: 5, order: 1 },
        ], rec);
        assert_eq!(out, vec![(2, 1, Out::Delete(vec![image]))]);
    }

    #[test]
    fn events_for_unknown_connections_are_dropped() {
        let mut h = held(&[1]);
        let out = replay(&mut h, &[1], &[add(9, 1)], |o, _| Some(img(o, o, 1, 0)));
        assert!(out.is_empty());
    }

    #[test]
    fn add_and_update_use_their_own_snapshots() {
        let mut h = held(&[1]);
        let out = replay(&mut h, &[1], &[
            add(1, 5),
            update(5),
        ], |o, look| Some(img(o, o, match look {
            Record::Add(..) => 100,
            Record::Update(..) => 101,
        }, 0)));
        assert_eq!(out, vec![
            (1, 1, Out::Create { image: img(5, 5, 100, 0), flush: vec![] }),
            (2, 1, Out::Modify(img(5, 5, 101, 0))),
        ]);
    }

    #[test]
    fn queued_animation_targets_survive_list_edits_and_look_updates() {
        let mut held = Held::default();
        held.add(img(7, 20, 30, 0));
        let first = Arc::clone(held.targets());
        let mut replacement = img(7, 20, 31, 0);
        replacement.vis.push((2, 42));
        held.replace(0, replacement);
        assert!(held.has_children());
        assert!(Arc::ptr_eq(&first, held.targets()));
        held.remove(0);
        held.add(img(8, 20, 32, 0));
        assert!(!held.has_children());
        assert_eq!(first.get(&7), Some(&20));
        assert_eq!(first.get(&8), None);
        assert_eq!(held.targets().get(&7), None);
        assert_eq!(held.targets().get(&8), Some(&20));
    }

    #[test]
    fn net_ref_kinds_follow_net_ref_encode() {
        assert_eq!(net_ref_kind(1), Some(7));
        assert_eq!(net_ref_kind(2), Some(1));
        assert_eq!(net_ref_kind(3), Some(2));
        assert_eq!(net_ref_kind(4), Some(4));
        assert_eq!(net_ref_kind(0x0d), None);
    }
}
