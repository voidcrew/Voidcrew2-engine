//! `client.images`: the per-client list of `/image` objects the client is shown.
//!
//! In dd.exe this is a special list backed by the client's link (list type 0x46),
//! not an ordinary `/list`. byond-re `List_AppendValue`, `List_AddAll`,
//! `List_Insert`, `List_Cut`, `List_RemoveOne`, `Interp_AssignListVar`,
//! `DelImageFromClient` and `ServerSendDelImageMsg` give its rules:
//!
//! - Adding takes image values only; anything else is the runtime error "wrong
//!   type of value for list". A list operand is added item by item, so the items
//!   before a bad one stay added. An image already in the list is skipped.
//! - `Insert(i, ...)` ignores the index and adds each item like `Add`.
//! - `Remove`, `-=` and `Cut` remove items; `Cut` goes from the last item back.
//! - `client.images = L` copies `L`, cuts the whole list and adds the copy's items.
//! - Deleting an image removes it from every client's list.
//!
//! rustyond keeps it as a real DM list (so reads, `in`, `len` and iteration work
//! unchanged) and runs those rules on every path that changes it. Each change
//! that dd.exe turns into a message is recorded as an [`ImageEvent`]; the net
//! layer replays them in order after VM work (`src/net/images.rs`).

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use super::state::*;
use super::heap::Heap;
use super::refcount::counted;

/// One change dd.exe sends to a client, in the order the VM made them.
#[derive(Clone, Debug)]
pub(crate) enum ImageEvent {
    /// `image` entered `client`'s list (dd.exe sends `0x0033`). The field
    /// snapshot is its look at that moment: animate() can change the live
    /// object before the network pass sends the create frame.
    Add {
        client: u32,
        image: u32,
        fields: Rc<Fields>,
        filters: Option<Rc<super::animate::FilterSnapshot>>,
        order: u64,
        send_time: f64,
    },
    /// `image` left `client`'s list (dd.exe queues it for `0x0034`).
    Remove { client: u32, image: u32, order: u64 },
    /// `image`'s appearance or loc changed (`0x0035` to every client holding it).
    /// The field snapshot is the look at the moment of the write, not the live
    /// object at the network pass: a later `animate()` call has already changed
    /// those fields. `call_id` is nonzero when animate() made the write, so the
    /// net layer can send the modify immediately before that call's `0x00f0`.
    /// `order` comes from the same VM counter as the animate() call id, so adds
    /// and animation frames can be sent in the order the VM made them.
    Update {
        image: u32,
        fields: Rc<Fields>,
        filters: Option<Rc<super::animate::FilterSnapshot>>,
        call_id: u64,
        order: u64,
    },
}

impl ImageEvent {
    /// The fields of a queued look remain readable until publication. The
    /// target is an identity. Membership in client.images owns the image.
    pub(crate) fn for_each_value(&self, mut visit: impl FnMut(Val)) {
        match self {
            ImageEvent::Add { fields, filters, .. } | ImageEvent::Update { fields, filters, .. } => {
                for (_, value) in fields.entries() {
                    visit(value);
                }
                if let Some(snapshot) = filters {
                    for (_, ffields) in snapshot.iter() {
                        for (_, value) in ffields.entries() {
                            visit(value);
                        }
                    }
                }
            }
            ImageEvent::Remove { .. } => {}
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum WireImageState {
    PublishingOrHeld,
    Released,
}

/// The clients' `images` lists and the changes waiting for the net layer.
#[derive(Debug, Default)]
pub(crate) struct ClientImages {
    by_list: HashMap<u32, u32>,
    by_client: HashMap<u32, u32>,
    /// Fast membership index per client `images` list (`list_id -> image_ids`) so
    /// `client.images |=` / `-=` avoid O(N) list scans and `Vec` clones.
    members: HashMap<u32, HashSet<u32>>,
    /// Before the first drawable burst, membership is hydrated from the live list.
    /// Keep the clock at which each current member was added, even if its ordered
    /// event was drained during an earlier pass. Discard this table on hydration.
    initial_add_times: HashMap<u32, HashMap<u32, f64>>,
    events: Vec<ImageEvent>,
    visual_vars: HashMap<u32, bool>,
    loc_var: Option<u32>,
    /// Only images for which the server has assigned a wire id participate.
    /// These are notifications keyed by identity, never VM reference roots.
    wire_images: HashMap<u32, WireImageState>,
    deleted_wire_images: Vec<u32>,
}

impl ClientImages {
    pub(super) fn event_count(&self) -> usize { self.events.len() }

    /// Every value held by queued looks at the time of a root scan.
    pub(crate) fn for_each_value(&self, mut visit: impl FnMut(Val)) {
        for event in &self.events {
            event.for_each_value(&mut visit);
        }
    }
}

/// The image vars whose writes change what a client draws (DM reference
/// `/image/var`, plus the appearance vars an image also carries). dd.exe's
/// `Image_WriteVar` sends `0x0035` when one of these changes.
pub(crate) const IMAGE_VISUAL_VARS: &[&str] = &[
    "alpha", "appearance", "appearance_flags", "blend_mode", "color", "desc", "dir",
    "filters", "icon", "icon_state", "icon_w", "icon_z", "invisibility", "layer", "loc",
    "maptext", "maptext_height", "maptext_width", "maptext_x", "maptext_y",
    "mouse_drag_pointer", "mouse_drop_pointer", "mouse_drop_zone", "mouse_opacity",
    "mouse_over_pointer", "name", "opacity", "overlays", "override", "pixel_w", "pixel_x",
    "pixel_y", "pixel_z", "plane", "render_source", "render_target", "suffix", "text",
    "transform", "underlays", "vis_contents", "vis_flags",
];

/// A pending image var write: the image, the field and its value before.
pub(crate) struct ImageWrite {
    image: u32,
    field: u32,
    before: Option<Val>,
}

impl<'a> Vm<'a> {
    pub(crate) fn watch_wire_image(&self, image: u32) {
        self.client_images.borrow_mut().wire_images.insert(image, WireImageState::PublishingOrHeld);
    }

    /// Last-link removal has finished publication. A new create can revoke
    /// this state before the next quiescent collection.
    pub(crate) fn released_wire_image(&self, image: u32) {
        if let Some(state) = self.client_images.borrow_mut().wire_images.get_mut(&image)
            && *state != WireImageState::Released
        {
            *state = WireImageState::Released;
            counted::candidate(&self.world.ref_counts, Val::object(image));
        }
    }

    pub(super) fn forget_wire_image(&self, object: u32) {
        let mut images = self.client_images.borrow_mut();
        if images.wire_images.remove(&object).is_some() {
            images.deleted_wire_images.push(object);
        }
    }

    pub(crate) fn take_deleted_wire_images(&self) -> Vec<u32> {
        std::mem::take(&mut self.client_images.borrow_mut().deleted_wire_images)
    }

    /// Register `list` as `client`'s `images` list (client creation).
    pub(crate) fn register_client_images(&self, client: u32, list: u32) {
        let mut initial = HashSet::new();
        self.lists().with_positions(list, |items| {
            for &v in items {
                if v.tag == 0x29 {
                    initial.insert(v.data);
                }
            }
        });
        let mut images = self.client_images.borrow_mut();
        images.by_list.insert(list, client);
        images.by_client.insert(client, list);
        images.members.insert(list, initial);
        images.initial_add_times.entry(client).or_default();
    }

    pub(crate) fn take_initial_image_times(&self, client: u32) -> HashMap<u32, f64> {
        self.client_images.borrow_mut().initial_add_times.remove(&client).unwrap_or_default()
    }

    /// The client is gone: its list is an ordinary dead list from now on, and
    /// nothing queued for it is sent.
    pub(crate) fn forget_client_images(&self, client: u32) {
        let mut images = self.client_images.borrow_mut();
        images.initial_add_times.remove(&client);
        if let Some(list) = images.by_client.remove(&client) {
            images.by_list.remove(&list);
            images.members.remove(&list);
        }
        images.events.retain(|event| {
            let gone = matches!(event,
                ImageEvent::Add { client: c, .. } | ImageEvent::Remove { client: c, .. } if *c == client);
            if gone {
                event.for_each_value(|v| counted::candidate(&self.world.ref_counts, v));
            }
            !gone
        });
    }

    /// The client owning `list` when it is a client's `images` list.
    pub(crate) fn client_image_list_owner(&self, list: u32) -> Option<u32> {
        self.client_images.borrow().by_list.get(&list).copied()
    }

    /// The `images` list of VM client `client`, if it is a live client.
    pub(crate) fn client_images_list(&self, client: u32) -> Option<u32> {
        self.client_images.borrow().by_client.get(&client).copied()
    }

    /// Take only ordinary writes. An image write made by animate() is held back
    /// for the animation flush, which sends its `0x0035` before that call's
    /// `0x00f0` instead of before every animation frame.
    pub(crate) fn take_plain_image_events(&self) -> Vec<ImageEvent> {
        self.take_image_events_where(|event| !matches!(event,
            ImageEvent::Update { call_id, .. } if *call_id != 0))
    }

    /// Take only the image writes made by animate(), in call order.
    pub(crate) fn take_animate_image_events(&self) -> Vec<ImageEvent> {
        self.take_image_events_where(|event| matches!(event,
            ImageEvent::Update { call_id, .. } if *call_id != 0))
    }

    fn take_image_events_where(&self, keep: impl Fn(&ImageEvent) -> bool) -> Vec<ImageEvent> {
        let events = std::mem::take(&mut self.client_images.borrow_mut().events);
        let mut kept = Vec::new();
        let mut deferred = Vec::new();
        for event in events {
            if keep(&event) {
                event.for_each_value(|v| counted::candidate(&self.world.ref_counts, v));
                kept.push(event);
            } else {
                deferred.push(event);
            }
        }
        self.client_images.borrow_mut().events.extend(deferred);
        kept
    }

    pub(crate) fn push_image_event(&self, event: ImageEvent) {
        self.client_images.borrow_mut().events.push(event);
    }

    /// Record the look an image write left behind. animate() uses this once per
    /// call instead of letting each var write push its own mid-call snapshot.
    pub(crate) fn record_image_update(&self, image: u32, fields: Fields, call_id: u64) {
        self.record_image_update_with_filters(image, fields, self.filter_snapshot_opt(image), call_id);
    }

    pub(crate) fn record_image_update_with_filters(
        &self,
        image: u32,
        fields: Fields,
        filters: Option<Rc<super::animate::FilterSnapshot>>,
        call_id: u64,
    ) {
        // An animate() write belongs to the call's order; an ordinary write gets
        // the next order when the VM performs it.
        let order = if call_id == 0 { self.world.next_vm_order() } else { call_id };
        self.push_image_event(ImageEvent::Update {
            image,
            fields: Rc::new(fields),
            filters,
            call_id,
            order,
        });
    }

    /// A value `client.images` accepts: an object of `/image` or a subtype. A
    /// `/mutable_appearance` is an appearance in dd.exe, not an image.
    pub(crate) fn is_image_value(&self, f: &Frame, v: Val) -> bool {
        v.tag == 0x29 && self.image_in_heap(f.heap(), v.data)
    }

    /// Whether VM object `id` is a live `/image` (used by the net layer).
    pub(crate) fn is_image_object(&self, id: u32) -> bool {
        self.image_in_heap(self.heap(), id)
    }

    fn image_in_heap(&self, heap: Heap<'_>, id: u32) -> bool {
        self.image_family(heap.own(id, self.type_field))
            && heap.class_of(id).is_some_and(|class| self.is_image_class(class))
    }

    /// Image-family objects (/image, /mutable_appearance) are created with a
    /// type value tagged 0x3F; checking it first keeps the common case cheap.
    fn image_family(&self, ty: Option<Val>) -> bool {
        ty.is_some_and(|ty| ty.tag == 0x3F)
    }

    pub(crate) fn is_image_class(&self, class: u32) -> bool {
        let mut c = Some(class as usize);
        for _ in 0..64 {
            let Some(id) = c else { return false };
            match self.class_paths.get(id).map(String::as_str) {
                Some("/image") => return true,
                None => return false,
                _ => {}
            }
            c = self.world.class_parents.get(id).copied().filter(|&p| p != 0xFFFF).map(|p| p as usize);
        }
        false
    }

    /// `client.images += x`, `|= x`, `Add(x)` and `Insert(i, x)`: add each
    /// image not already present. A list operand adds its items one by one, and
    /// the first non-image stops with an error after the earlier items went in
    /// (dd.exe `List_AddAll`). Null adds nothing.
    pub(crate) fn client_images_add(&self, f: &Frame, list: u32, value: Val) -> Result<(), String> {
        let Some(client) = self.client_image_list_owner(list) else { return Ok(()) };
        let fast = !crate::engine::rustdream_disabled("movable_bulk_fast");
        if fast && value.tag == 0x28 {
            let items = f.lists().items(value.data);
            if items.is_empty() {
                return Ok(());
            }
            let lists = f.lists();
            let mut to_append: Vec<Val> = Vec::new();
            let mut seen_new: HashSet<u32> = HashSet::new();
            let mut err: Option<String> = None;
            {
                let images = self.client_images.borrow();
                let existing = images.members.get(&list);
                for item in items {
                    if item.tag == 0x00 {
                        continue;
                    }
                    if !self.is_image_value(f, item) {
                        err = Some("wrong type of value for list".into());
                        break;
                    }
                    if existing.is_some_and(|set| set.contains(&item.data))
                        || !seen_new.insert(item.data)
                    {
                        continue;
                    }
                    to_append.push(item);
                }
            }
            if !to_append.is_empty() {
                lists.append(list, &to_append, &[]);
                let send_time = self.world.time.get();
                {
                    let mut images = self.client_images.borrow_mut();
                    let set = images.members.entry(list).or_default();
                    for &item in &to_append {
                        set.insert(item.data);
                    }
                    if let Some(times) = images.initial_add_times.get_mut(&client) {
                        for &item in &to_append {
                            times.insert(item.data, send_time);
                        }
                    }
                }
                for item in to_append {
                    self.push_image_event(ImageEvent::Add {
                        client,
                        image: item.data,
                        fields: Rc::new(self.fields_of(item.data)),
                        filters: self.filter_snapshot_opt(item.data),
                        order: self.world.next_vm_order(),
                        send_time,
                    });
                }
            }
            return match err {
                Some(e) => Err(e),
                None => Ok(()),
            };
        }
        let items = if value.tag == 0x28 { f.lists().items(value.data) } else { vec![value] };
        for item in items {
            if item.tag == 0x00 {
                continue;
            }
            if !self.is_image_value(f, item) {
                return Err("wrong type of value for list".into());
            }
            let lists = f.lists();
            let already_present = if fast {
                self.client_images
                    .borrow()
                    .members
                    .get(&list)
                    .is_some_and(|set| set.contains(&item.data))
            } else {
                lists.contains(list, item)
            };
            if !already_present {
                lists.append(list, &[item], &[]);
                let send_time = self.world.time.get();
                {
                    let mut images = self.client_images.borrow_mut();
                    images.members.entry(list).or_default().insert(item.data);
                    if let Some(times) = images.initial_add_times.get_mut(&client) {
                        times.insert(item.data, send_time);
                    }
                }
                self.push_image_event(ImageEvent::Add {
                    client,
                    image: item.data,
                    fields: Rc::new(self.fields_of(item.data)),
                    filters: self.filter_snapshot_opt(item.data),
                    order: self.world.next_vm_order(),
                    send_time,
                });
            }
        }
        Ok(())
    }

    /// `client.images -= x` and `Remove(x)`: remove each image present; other
    /// values are ignored (dd.exe `List_RemoveOne`).
    pub(crate) fn client_images_remove(&self, f: &Frame, list: u32, value: Val) -> bool {
        let fast = !crate::engine::rustdream_disabled("movable_bulk_fast");
        if fast && value.tag == 0x28 {
            let Some(client) = self.client_image_list_owner(list) else { return false };
            let items = f.lists().items(value.data);
            if items.len() > 1 {
                let mut to_remove: Vec<Val> = Vec::new();
                let mut seen: HashSet<u32> = HashSet::new();
                {
                    let images = self.client_images.borrow();
                    let Some(set) = images.members.get(&list) else {
                        return false;
                    };
                    for item in items {
                        if item.tag == 0x29 && set.contains(&item.data) && seen.insert(item.data) {
                            to_remove.push(item);
                        }
                    }
                }
                if to_remove.is_empty() {
                    return false;
                }
                f.lists().subtract_items(list, &to_remove);
                {
                    let mut images = self.client_images.borrow_mut();
                    if let Some(set) = images.members.get_mut(&list) {
                        for &item in &to_remove {
                            set.remove(&item.data);
                        }
                    }
                    if let Some(times) = images.initial_add_times.get_mut(&client) {
                        for &item in &to_remove {
                            times.remove(&item.data);
                        }
                    }
                }
                for item in to_remove {
                    self.push_image_event(ImageEvent::Remove {
                        client,
                        image: item.data,
                        order: self.world.next_vm_order(),
                    });
                }
                return true;
            }
        }
        let items = if value.tag == 0x28 { f.lists().items(value.data) } else { vec![value] };
        let mut removed = false;
        for item in items {
            removed |= self.client_images_remove_one(f, list, item);
        }
        removed
    }

    fn client_images_remove_one(&self, f: &Frame, list: u32, item: Val) -> bool {
        let Some(client) = self.client_image_list_owner(list) else { return false };
        if item.tag != 0x29 {
            return false;
        }
        let fast = !crate::engine::rustdream_disabled("movable_bulk_fast");
        if fast
            && !self
                .client_images
                .borrow()
                .members
                .get(&list)
                .is_some_and(|set| set.contains(&item.data))
        {
            return false;
        }
        let lists = f.lists();
        let at = if fast {
            lists.with_positions(list, |items| items.iter().position(|v| *v == item))
        } else {
            lists.items(list).iter().position(|v| *v == item)
        };
        let Some(at) = at else {
            if let Some(set) = self.client_images.borrow_mut().members.get_mut(&list) {
                set.remove(&item.data);
            }
            return false;
        };
        lists.cut(list, at..at + 1);
        {
            let mut images = self.client_images.borrow_mut();
            if let Some(set) = images.members.get_mut(&list) {
                set.remove(&item.data);
            }
            if let Some(times) = images.initial_add_times.get_mut(&client) {
                times.remove(&item.data);
            }
        }
        self.push_image_event(ImageEvent::Remove {
            client,
            image: item.data,
            order: self.world.next_vm_order(),
        });
        true
    }

    /// `client.images.Cut(start, end)`: remove the range from its last item
    /// back to its first (dd.exe `List_Cut` on a link list).
    pub(crate) fn client_images_cut(&self, f: &Frame, list: u32, range: std::ops::Range<usize>) {
        let items = f.lists().items(list);
        let range = range.start.min(items.len())..range.end.min(items.len());
        for &item in items[range].iter().rev() {
            self.client_images_remove_one(f, list, item);
        }
    }

    /// The list procs that change `client.images`. None leaves the call to the
    /// ordinary list code (reads like `Find` and `Copy`; `Swap` and `Splice`,
    /// which rustyond does not send).
    pub(crate) fn client_images_method(&self, name: &str, list: u32, argv: &[Val], f: &Frame) -> Option<Result<Val, String>> {
        let add_all = |items: &[Val]| -> Result<(), String> {
            for &value in items {
                self.client_images_add(f, list, value)?;
            }
            Ok(())
        };
        Some(match name {
            "Add" => add_all(argv).map(|()| Val::null()),
            // dd.exe `List_Insert`: a link list ignores the index, adds each
            // item and returns the new length.
            "Insert" => add_all(argv.get(1..).unwrap_or(&[]))
                .map(|()| Val::num(f.lists().len(list) as f32)),
            "Remove" | "RemoveAll" => {
                let mut removed = false;
                for &value in argv {
                    removed |= self.client_images_remove(f, list, value);
                }
                Ok(Val::num(if removed { 1.0 } else { 0.0 }))
            }
            "Cut" => {
                let len = f.lists().len(list);
                let number = |i: usize, default: f32| argv.get(i).filter(|v| v.tag == 0x2A).map_or(default, |v| v.as_f32());
                let start = number(0, 1.0).max(1.0) as usize;
                let end = number(1, 0.0) as usize;
                let end = if end == 0 { len + 1 } else { end };
                self.client_images_cut(f, list, start - 1..end.saturating_sub(1));
                Ok(Val::null())
            }
            _ => return None,
        })
    }

    /// `client.images = L` (TG's `mob/Login` does `client.images = list()`): the
    /// client keeps its own special list. dd.exe copies `L`, cuts the whole list
    /// and adds the copy's items, so even `client.images = client.images`
    /// removes and re-adds everything. A single image value is one item; null
    /// just empties the list.
    pub(crate) fn assign_client_images(&self, f: &Frame, list: u32, value: Val) -> Result<(), String> {
        if value.tag != 0x00 && value.tag != 0x28 && !self.is_image_value(f, value) {
            return Err("wrong type of value for list".into());
        }
        let source = match value.tag {
            0x28 => f.lists().items(value.data),
            0x00 => Vec::new(),
            _ => vec![value],
        };
        self.client_images_cut(f, list, 0..usize::MAX);
        for item in source {
            self.client_images_add(f, list, item)?;
        }
        Ok(())
    }

    /// The client `images` list a field write on `owner` would replace, if any.
    pub(crate) fn client_images_field(&self, f: &Frame, owner: u32, field: u32) -> Option<u32> {
        let list = self.client_images_list(owner)?;
        let current = f.heap().own(owner, field)?;
        (current.tag == 0x28 && current.data == list).then_some(list)
    }

    /// A deleted image leaves every client's `images` list (dd.exe
    /// `ServerSendDelImageMsg`, links in ascending order; the net layer then
    /// sends `0x0034`).
    pub(crate) fn forget_client_image(&self, f: &Frame, image: u32) {
        let mut lists: Vec<(u32, u32)> = self.client_images.borrow().by_client.iter()
            .map(|(&client, &list)| (client, list))
            .collect();
        lists.sort_unstable();
        for (_, list) in lists {
            self.client_images_remove_one(f, list, Val::object(image));
        }
    }

    /// An obj or mob is being deleted: dd.exe clears the loc of every image on
    /// it and sends `0x0035` for each (`DeallocateObj`, `DeallocateMob`).
    /// rustyond reads a deleted loc as null already; this records the update
    /// for the images a client holds.
    pub(crate) fn image_loc_deleted(&self, f: &Frame, atom: u32) {
        if self.client_images.borrow().by_list.is_empty() {
            return;
        }
        let cached_loc = self.client_images.borrow().loc_var;
        let loc_id = cached_loc.unwrap_or_else(|| {
            let id = self.alloc_name("loc");
            self.client_images.borrow_mut().loc_var = Some(id);
            id
        });
        if !crate::engine::rustdream_disabled("movable_bulk_fast")
            && loc_id == self.world.loc_id_spatial
            && !self.world.dir_set.has_attached_images(atom)
        {
            return;
        }
        let lists: Vec<u32> = self.client_images.borrow().by_list.keys().copied().collect();
        let mut seen = HashSet::new();
        for list in lists {
            for item in f.lists().items(list) {
                if item.tag != 0x29 || seen.contains(&item.data) {
                    continue;
                }
                let on_atom = f.heap().own(item.data, loc_id)
                    == Some(Val::object(atom));
                if on_atom {
                    seen.insert(item.data);
                    f.heap().set(item.data, loc_id, Val::null());
                    self.record_image_update(item.data, self.fields_of(item.data), 0);
                }
            }
        }
    }

    pub(crate) fn is_image_visual_var(&self, field: u32) -> bool {
        if let Some(&visual) = self.client_images.borrow().visual_vars.get(&field) {
            return visual;
        }
        // Do not cache an invalid id: a future interned string could acquire it.
        if field as usize >= self.strings.len() + self.world.dyn_strings.borrow().len() {
            return false;
        }
        let visual = IMAGE_VISUAL_VARS.contains(&self.string_of(field).as_str());
        self.client_images.borrow_mut().visual_vars.insert(field, visual);
        visual
    }

    /// Before an assignment: note an image var write that may change what a
    /// client draws. Cheap when no client exists (headless runs).
    pub(crate) fn image_write_watch(&self, f: &Frame, var: &Var) -> Option<ImageWrite> {
        if self.client_images.borrow().by_client.is_empty() {
            return None;
        }
        let Var::Field(field) = *var else { return None };
        let owner = field_target(f)? as u32;
        if !self.is_image_value(f, Val::object(owner)) {
            return None;
        }
        if !self.is_image_visual_var(field) {
            return None;
        }
        let before = f.heap().own(owner, field);
        Some(ImageWrite { image: owner, field, before })
    }

    /// After the assignment: record an update when the value changed. A list
    /// var (overlays, filters, ...) keeps its list id, so any write counts.
    pub(crate) fn image_write_done(&self, f: &Frame, write: ImageWrite) {
        let after = f.heap().own(write.image, write.field);
        let changed = after != write.before || write.before.is_some_and(|v| v.tag == 0x28);
        if changed {
            // animate() records one snapshot for the whole call after its writes.
            // Skipping the per-var events here keeps a multi-var call from sending
            // several 0x0035 frames with intermediate looks.
            if crate::runtime::animate::in_animate_write() {
                return;
            }
            self.record_image_update(write.image, self.fields_of(write.image), 0);
        }
    }

    /// `target << image`: the DM reference's other way to show an image; it
    /// adds the image to the `images` list of every client `target` reaches
    /// (`world` reaches all of them).
    pub(crate) fn output_image(&self, f: &Frame, target: Val, image: Val) -> Result<(), String> {
        let Some(clients) = self.wire_targets(&target) else { return Ok(()) };
        let mut lists: Vec<(u32, u32)> = self.client_images.borrow().by_client.iter()
            .filter(|(client, _)| clients.is_empty() || clients.contains(*client))
            .map(|(&client, &list)| (client, list))
            .collect();
        lists.sort_unstable();
        for (_, list) in lists {
            self.client_images_add(f, list, image)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_viewer_keeps_only_current_add_times_until_its_first_burst() {
        crate::runtime::with_test_vm(|vm| {
            let frame = vm.standalone_frame(WORLD, 0);
            let image = vm.new_image(&frame, &[], Val::null()).unwrap();
            let list = vm.lists().create_pinned(vec![], false);
            vm.register_client_images(100, list);
            vm.world.time.set(10.0);
            vm.client_images_add(&frame, list, image).unwrap();
            drop(vm.take_plain_image_events());
            assert!(vm.client_images_remove(&frame, list, image));
            assert!(vm.client_images.borrow().initial_add_times[&100].is_empty());
            vm.world.time.set(13.5);
            vm.client_images_add(&frame, list, image).unwrap();
            drop(vm.take_plain_image_events());
            vm.world.time.set(14.5);
            assert_eq!(vm.take_initial_image_times(100), HashMap::from([(image.data, 13.5)]));
            assert!(!vm.client_images.borrow().initial_add_times.contains_key(&100));
            vm.forget_client_images(100);
            vm.register_client_images(100, list);
            assert!(vm.take_initial_image_times(100).is_empty(), "reused client id has a fresh clock table");
        });
    }

    #[test]
    fn batch_add_and_remove_match_single_item_semantics() {
        crate::runtime::with_test_vm(|vm| {
            let frame = vm.standalone_frame(WORLD, 0);
            let a = vm.new_image(&frame, &[], Val::null()).unwrap();
            let b = vm.new_image(&frame, &[], Val::null()).unwrap();
            let c = vm.new_image(&frame, &[], Val::null()).unwrap();
            let list = vm.lists().create_pinned(vec![], false);
            vm.register_client_images(101, list);

            // Batch add with duplicates and null preserves first-occurrence order.
            let add_batch = vm.lists().create(vec![a, Val::null(), b, a, c], false);
            vm.client_images_add(&frame, list, Val { tag: 0x28, data: add_batch }).unwrap();
            assert_eq!(vm.lists().items(list), vec![a, b, c]);
            let added = vm.take_plain_image_events();
            assert_eq!(added.len(), 3);

            // Batch add stops on invalid item after adding earlier valid ones.
            let d = vm.new_image(&frame, &[], Val::null()).unwrap();
            let bad_batch = vm.lists().create(vec![d, Val::num(42.0)], false);
            assert!(vm.client_images_add(&frame, list, Val { tag: 0x28, data: bad_batch }).is_err());
            assert_eq!(vm.lists().items(list), vec![a, b, c, d]);
            assert_eq!(vm.take_plain_image_events().len(), 1);

            // Batch remove with duplicates and non-members removes present items once in order.
            let rm_batch = vm.lists().create(vec![b, Val::num(1.0), d, b], false);
            assert!(vm.client_images_remove(&frame, list, Val { tag: 0x28, data: rm_batch }));
            assert_eq!(vm.lists().items(list), vec![a, c]);
            let removed = vm.take_plain_image_events();
            assert_eq!(removed.len(), 2);
            assert!(!vm.client_images_remove(&frame, list, Val { tag: 0x28, data: rm_batch }));
        });
    }

    #[test]
    fn object_cleanup_notifies_only_registered_wire_images_once() {
        crate::runtime::with_test_vm(|vm| {
            let image = vm.heap().alloc(0, &[]);
            let other = vm.heap().alloc(0, &[]);
            vm.watch_wire_image(image);
            vm.watch_wire_image(image);
            vm.forget_object(other);
            assert!(vm.take_deleted_wire_images().is_empty());
            vm.forget_object(image);
            vm.forget_object(image);
            assert_eq!(vm.take_deleted_wire_images(), vec![image]);
            assert!(vm.take_deleted_wire_images().is_empty());
        });
    }

    #[test]
    #[ignore = "release field lookup microbenchmark; run explicitly with --ignored --nocapture"]
    fn benchmark_image_visual_lookup() {
        use std::{hint::black_box, time::Instant};
        let names: Vec<String> = IMAGE_VISUAL_VARS.iter().chain(&["unrelated_var"])
            .map(|name| (*name).to_owned()).collect();
        let mut images = ClientImages::default();
        for (id, name) in names.iter().enumerate() {
            images.visual_vars.insert(id as u32, IMAGE_VISUAL_VARS.contains(&name.as_str()));
        }
        let mut times = [Vec::new(), Vec::new()];
        for run in 0..3 {
            for cached in if run % 2 == 0 { [false, true] } else { [true, false] } {
                let start = Instant::now();
                let mut count = 0;
                for i in 0..2_000_000 {
                    let id = black_box(i % names.len()) as u32;
                    count += usize::from(if cached {
                        images.visual_vars[&id]
                    } else {
                        IMAGE_VISUAL_VARS.contains(&black_box(names[id as usize].clone()).as_str())
                    });
                }
                assert_eq!(count, 2_000_000 - 2_000_000 / names.len());
                times[usize::from(cached)].push(start.elapsed().as_secs_f64());
            }
        }
        println!("image_lookup_only string_seconds={:?} cached_seconds={:?}", times[0], times[1]);
    }
}
