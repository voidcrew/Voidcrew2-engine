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
use std::hash::Hash;
use std::rc::Rc;

use super::bytes::Writer;
use super::ids::Table;
use super::server::ResourceFile;
use super::wire::{image_appearance_body, WireWorld};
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
    Add { conn: u64, object: u32, fields: Rc<Fields>, order: u64 },
    Remove { conn: u64, object: u32, order: u64 },
    /// The snapshot is the look at the moment of the write.
    Update { object: u32, fields: Rc<Fields>, order: u64 },
}

impl Event {
    /// An image entering one of the live connections' lists. Initial images for
    /// a fresh connection have no VM event, so they precede every ordered one.
    pub fn add(vm: &Vm<'_>, conn: u64, object: u32, order: u64) -> Self {
        Self::Add { conn, object, fields: Rc::new(vm.fields_of(object)), order }
    }

    fn order(&self) -> u64 {
        match *self {
            Self::Add { order, .. } | Self::Remove { order, .. } | Self::Update { order, .. } => order,
        }
    }
}

/// Which look a record should name. Add and update snapshots use separate
/// appearance keys so releasing an add look cannot recycle an update look a
/// client is still animating.
#[derive(Clone, Copy, Debug)]
pub enum Record<'a> {
    Add(&'a Rc<Fields>),
    Update(&'a Rc<Fields>),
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
    pub images: Vec<WireImage>,
    /// Images removed since the last flush, oldest first. Their ids go in the
    /// `0x0034`; their `vis` entries say which child records DD retracts.
    pending: Vec<WireImage>,
}

impl Held {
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
            Event::Add { conn, object, fields, .. } => {
                let Some(h) = held.get_mut(conn) else { continue };
                if h.images.iter().any(|i| i.object == *object) {
                    continue;
                }
                let Some(image) = record(*object, Record::Add(fields)) else { continue };
                let flush = h.take_pending();
                h.images.push(image.clone());
                out.push((vm_order, *conn, Out::Create { image, flush }));
            }
            Event::Remove { conn, object, .. } => {
                let Some(h) = held.get_mut(conn) else { continue };
                if let Some(at) = h.images.iter().position(|i| i.object == *object) {
                    let gone = h.images.remove(at);
                    h.pending.push(gone);
                }
            }
            Event::Update { object, fields, .. } => {
                for conn in order {
                    let Some(h) = held.get_mut(conn) else { continue };
                    let Some(slot) = h.images.iter_mut().find(|i| i.object == *object) else { continue };
                    let Some(image) = record(*object, Record::Update(fields)) else { continue };
                    *slot = image.clone();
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

/// Which look an image appearance belongs to. Every look is tied to the fields
/// at add/modify time: animate() changes the live object before the network pass
/// runs, so reading it later would replace the look a frame actually names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum AppearanceKey {
    Snapshot { object: u32, snapshot: usize, update: bool },
}

/// Server-wide image bookkeeping: an id per image a client holds, the shared
/// appearance id of each, and what each connection holds.
#[derive(Default)]
pub struct ImageCache {
    ids: HashMap<u32, u32>,
    free_ids: Vec<u32>,
    next_id: u32,
    /// look -> (appid, the body it was interned from).
    appearances: HashMap<AppearanceKey, (u32, Vec<u8>)>,
    pub held: HashMap<u64, Held>,
    warned_area_loc: bool,
    warned_untracked: bool,
}

impl ImageCache {
    pub(super) fn census(&self) -> serde_json::Value {
        serde_json::json!({"ids": self.ids.len(), "looks": self.appearances.len(),
            "held": self.held.values().map(|h| h.images.len()).sum::<usize>()})
    }

    fn image_id(&mut self, object: u32) -> u32 {
        if let Some(&id) = self.ids.get(&object) {
            return id;
        }
        let id = self.free_ids.pop().unwrap_or_else(|| {
            let id = self.next_id;
            self.next_id += 1;
            id
        });
        self.ids.insert(object, id);
        id
    }

    fn intern(
        &mut self,
        key: AppearanceKey,
        probe: Vec<u8>,
        world: &mut WireWorld,
        recycled: &mut Vec<u32>,
    ) -> u32 {
        let current = self.appearances.get(&key)
            .filter(|(_, body)| body.get(4..) == probe.get(4..))
            .map(|(appid, _)| *appid);
        match current {
            Some(appid) => appid,
            None => {
                let (appid, _, was_recycled) = world.intern_appearance(probe.clone());
                if was_recycled {
                    recycled.push(appid);
                }
                if let Some((old, _)) = self.appearances.insert(key, (appid, probe)) {
                    world.release_appearance(old);
                }
                appid
            }
        }
    }

    /// Encode the recorded look even when a later animate() call has changed the image.
    fn snapshot_appearance_body(
        vm: &Vm<'_>,
        resources: &[ResourceFile],
        object: u32,
        fields: &Rc<Fields>,
    ) -> Option<Vec<u8>> {
        if object >= vm.heap().arena_len() { return None; }
        let snapshot = super::wire::RecordedAppearance { vm, object, fields, filters: &[] };
        image_appearance_body(&snapshot, resources, object, 0)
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
        let image_id = self.image_id(object);
        Some(WireImage { object, image_id, appid, loc_kind, loc_id, vis })
    }

    /// The record for `0x0033`, built from the field snapshot taken when the
    /// image entered the client's list. Each `Add` event has its own snapshot,
    /// so two adds of one image in a tick can still share an appid by body.
    pub fn record_add(
        &mut self,
        vm: &Vm<'_>,
        resources: &[ResourceFile],
        world: &mut WireWorld,
        object: u32,
        fields: &Rc<Fields>,
        recycled: &mut Vec<u32>,
    ) -> Option<WireImage> {
        self.record_snapshot(vm, resources, world, object, fields, false, recycled)
    }

    /// The record for an image's `0x0035`, built from the look that write left
    /// behind. A later animate() call must not replace the appid this frame names.
    pub fn record_update(
        &mut self,
        vm: &Vm<'_>,
        resources: &[ResourceFile],
        world: &mut WireWorld,
        object: u32,
        fields: &Rc<Fields>,
        recycled: &mut Vec<u32>,
    ) -> Option<WireImage> {
        self.record_snapshot(vm, resources, world, object, fields, true, recycled)
    }

    fn record_snapshot(
        &mut self,
        vm: &Vm<'_>,
        resources: &[ResourceFile],
        world: &mut WireWorld,
        object: u32,
        fields: &Rc<Fields>,
        update: bool,
        recycled: &mut Vec<u32>,
    ) -> Option<WireImage> {
        if !vm.is_image_object(object) {
            return None;
        }
        let probe = Self::snapshot_appearance_body(vm, resources, object, fields)?;
        let key = AppearanceKey::Snapshot {
            object,
            snapshot: Rc::as_ptr(fields) as usize,
            update,
        };
        let appid = self.intern(key, probe, world, recycled);
        self.wire_record(vm, world, object, appid)
    }

    /// Drop add-time looks no connection is still being told about. Run at the
    /// start of a network pass: the previous pass's animate frames have already
    /// interned their own references to these bodies by then. Modify snapshots
    /// stay until their image leaves every client's list.
    pub fn release_stale_add_appearances(&mut self, world: &mut WireWorld) {
        let held: HashSet<u32> = self.held.values()
            .flat_map(|h| h.images.iter().map(|i| i.appid))
            .collect();
        let stale: Vec<(AppearanceKey, u32)> = self.appearances.iter()
            .filter(|(key, (appid, _))| {
                matches!(key, AppearanceKey::Snapshot { update: false, .. }) && !held.contains(appid)
            })
            .map(|(&key, &(appid, _))| (key, appid))
            .collect();
        for (key, appid) in stale {
            self.appearances.remove(&key);
            world.release_appearance(appid);
        }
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

    /// Release what no connection holds any more and whose DM image is gone.
    ///
    /// A `client.images` removal is not the end of the image's life: TG removes
    /// its chatmessage image during the grace period while later messages are
    /// being created. dd.exe keeps that image's per-client id until the image
    /// itself is deleted, so recycling it here can put a new message under an
    /// old animation chain. `live_image` is the VM's live `/image` check: an
    /// explicitly deleted image reads as `DELETED_CLASS` by the time the net
    /// layer runs.
    pub fn release_unheld(
        &mut self,
        world: &mut WireWorld,
        live_image: impl Fn(u32) -> bool,
    ) {
        let held: HashSet<u32> = self.held.values()
            .flat_map(|h| h.images.iter().map(|i| i.object))
            .collect();
        let dead = |object: u32| !held.contains(&object) && !live_image(object);
        let stale: Vec<AppearanceKey> = self.appearances.keys().copied()
            .filter(|key| match key {
                AppearanceKey::Snapshot { object, .. } => dead(*object),
            })
            .collect();
        for key in stale {
            if let Some((appid, _)) = self.appearances.remove(&key) {
                world.release_appearance(appid);
            }
        }
        let mut unheld: Vec<u32> = self.ids.keys().copied().filter(|&object| dead(object)).collect();
        unheld.sort_unstable();
        for object in unheld {
            if let Some(id) = self.ids.remove(&object) {
                self.free_ids.push(id);
            }
        }
    }

    /// Report once when a connection's list no longer matches what it was
    /// told: a list operation rustyond does not send changed it.
    pub fn check_in_step(&mut self, conn: u64, objects: &[u32]) {
        let Some(h) = self.held.get(&conn) else { return };
        let told: Vec<u32> = h.images.iter().map(|i| i.object).collect();
        let mut sorted_told = told.clone();
        sorted_told.sort_unstable();
        let mut sorted_now = objects.to_vec();
        sorted_now.sort_unstable();
        if sorted_told != sorted_now && !self.warned_untracked {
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
    for item in items {
        if item.tag == 0x29 && vm.is_image_object(item.data) && !out.contains(&item.data) {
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
        Event::Add { conn, object, fields: Rc::new(Fields::default()), order: 1 }
    }

    fn update(object: u32) -> Event {
        Event::Update { object, fields: Rc::new(Fields::default()), order: 2 }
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
    fn releasing_an_add_look_keeps_an_update_look_alive() {
        let mut cache = ImageCache::default();
        let mut world = capture_world_for_tests();
        let mut recycled = Vec::new();
        let add = cache.intern(
            AppearanceKey::Snapshot { object: 5, snapshot: 1, update: false },
            vec![0, 0, 0, 0, 0x11],
            &mut world,
            &mut recycled,
        );
        let update = cache.intern(
            AppearanceKey::Snapshot { object: 5, snapshot: 2, update: true },
            vec![0, 0, 0, 0, 0x22],
            &mut world,
            &mut recycled,
        );
        assert_ne!(add, update);
        cache.release_stale_add_appearances(&mut world);
        assert!(!world.appearances.contains_key(&add));
        assert!(world.appearances.contains_key(&update));
    }

    #[test]
    fn a_removed_live_image_keeps_its_wire_id_until_it_is_deleted() {
        let mut cache = ImageCache::default();
        let mut world = capture_world_for_tests();
        let mut recycled = Vec::new();
        let id = cache.image_id(7);
        let appid = cache.intern(
            AppearanceKey::Snapshot { object: 7, snapshot: 1, update: false },
            vec![0, 0, 0, 0, 0x11],
            &mut world,
            &mut recycled,
        );

        // Removal from client.images leaves the DM /image alive. Its id and look
        // must stay reserved so a new chat message does not inherit an old
        // animation chain through a recycled id.
        cache.release_unheld(&mut world, |_| true);
        assert_eq!(cache.ids.get(&7), Some(&id));
        assert!(cache.free_ids.is_empty());
        assert!(world.appearances.contains_key(&appid));
        assert_eq!(cache.image_id(8), id + 1);

        // The actual deletion is the point where dd.exe recycles them.
        cache.release_unheld(&mut world, |object| object != 7);
        assert!(!cache.ids.contains_key(&7));
        assert_eq!(cache.free_ids, vec![id]);
        assert!(!world.appearances.contains_key(&appid));
        assert_eq!(cache.image_id(9), id);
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
    fn frames_carry_vm_order_across_adds_and_updates() {
        let mut h = held(&[1]);
        let rec = |o: u32, look: Record<'_>| Some(img(o, o, match look {
            Record::Add(_) => 100,
            Record::Update(_) => 101,
        }, 0));
        replay(&mut h, &[1], &[add(1, 5)], rec);
        let out = replay(&mut h, &[1], &[
            Event::Update { object: 5, fields: Rc::new(Fields::default()), order: 10 },
            Event::Add { conn: 1, object: 6, fields: Rc::new(Fields::default()), order: 20 },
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
            Record::Add(_) => 100,
            Record::Update(_) => 101,
        }, 0)));
        assert_eq!(out, vec![
            (1, 1, Out::Create { image: img(5, 5, 100, 0), flush: vec![] }),
            (2, 1, Out::Modify(img(5, 5, 101, 0))),
        ]);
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
