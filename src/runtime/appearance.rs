//! Appearances, `/mutable_appearance`, and the `overlays` / `underlays` lists.
//!
//! The DM reference ("appearance var (atom)", "mutable appearance", "overlays var")
//! plus dd.exe probes (tests/probes_diff/overlays):
//!
//! - `new /mutable_appearance(source)` copies the appearance of `source`, which may be
//!   an atom, an image, a mutable appearance or an appearance value. That includes
//!   `density` and `dir`. With no source, the class defaults stand (layer -1, dir 2,
//!   alpha 255, plane 0).
//! - Reading `x.appearance` on an atom, image or mutable appearance gives an immutable
//!   appearance value. It is not a datum or an image, and it prints as "". Equal
//!   appearances are one value: they are interned by content, list vars such as
//!   `overlays` by their items, so `A.appearance == B.appearance` holds when they match.
//! - Assigning `x.appearance = y` copies the appearance var list (`APPEARANCE_VARS`)
//!   from `y`. When `y` is a mutable appearance, `density`, `dir`, `screen_loc` and
//!   `verbs` are copied too.
//! - Every entry put into `overlays` / `underlays` becomes an appearance: text is an
//!   icon_state at FLOAT_LAYER / FLOAT_PLANE with no icon, an icon the same with that
//!   icon, a type path its prototype, an atom, image or mutable appearance a snapshot
//!   of it. Null and numbers stay null entries. `+=`, `|=`, `Add` and `Insert` all
//!   append (Insert ignores its index), duplicates are kept, and `-=` / `Remove` drop
//!   the last equal entry. `A.overlays = L` copies; `L` is not kept, and assigning
//!   anything that is not a list empties the list.
//! - A `/mutable_appearance` is the exception: its `overlays` / `underlays` are plain
//!   lists of whatever was added (text, type paths, the mutable appearances
//!   themselves), converted only when the mutable appearance becomes an appearance.
//!   An `/image` converts at once, like an atom.
//! - A snapshot of an obj or mob whose `dir` was changed at runtime, or of an image or
//!   mutable appearance whose `dir` was assigned at all, gets dir 0 (dd.exe keeps a
//!   dir-valid bit in the appearance and drops the dir of such overlays). The dir
//!   argument of `image()` / `new /image()` sets both the dir-valid and
//!   preserve-explicit-dir bits, so it survives; `image(atom)` copies the atom's
//!   appearance, bits included. The low appearance word also tracks the visible bit.
//! - Indexed writes, `Swap` and growing `len` are runtime errors on an overlays list;
//!   `Splice(s, e, items...)` cuts `s..e` and appends the converted items, and `Cut`
//!   and shrinking `len` work as on any list.
//! - A mutable appearance that (directly or through others) holds itself drops that
//!   entry when it becomes an appearance (dd.exe).
//! - Equality is by stored form, not by how a var was written (dd.exe, probe
//!   overlayplanes_long). A colour is lowercase `#rrggbb`, null for white, or twenty
//!   numbers; alpha written in a colour goes to `alpha`; integer vars are truncated and
//!   clamped, and `plane` wraps at 16 bits. Null and "" text differ. Filters compare by
//!   their parameters, without rustyond's own bookkeeping fields. `glide_size` and
//!   `animate_movement` count. Only a transform tells -0.0 from 0.0. An overlay removed
//!   with a differently written copy of the same look would otherwise stay in the list.
//!
//! Appearance values use the `APPEARANCE` tag and index `Vm::appearances`.

use super::state::*;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

/// Value tag for an immutable appearance (index into `Vm::appearances`).
pub(crate) const APPEARANCE: u8 = 0x3A;
/// Private field value in an interned look. DM reads materialize an independent matrix.
pub(crate) const FROZEN_TRANSFORM: u8 = 0xFC;

const FLOAT_LAYER: f32 = -1.0;
const FLOAT_PLANE: f32 = -32767.0;

/// Pseudo var ids for dd.exe's low appearance-word bits. Never real string ids.
const DIR_VALID_FLAG: u32 = u32::MAX - 1;
const PRESERVE_DIR_FLAG: u32 = u32::MAX - 2;
const VISIBLE_FLAG: u32 = u32::MAX - 3;

/// The low bits of an appearance word that the VM tracks for overlays:
/// `0x4` visible, `0x200` dir-valid, `0x20000` preserve-explicit-dir.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AppearanceBits {
    pub(crate) visible: bool,
    pub(crate) dir_valid: bool,
    pub(crate) preserve_dir: bool,
}

impl AppearanceBits {
    fn from_word(word: u32) -> Self {
        Self {
            visible: word & 0x4 != 0,
            dir_valid: word & 0x200 != 0,
            preserve_dir: word & 0x20000 != 0,
        }
    }

    pub(crate) fn word(self) -> u32 {
        u32::from(self.visible) * 0x4
            | u32::from(self.dir_valid) * 0x200
            | u32::from(self.preserve_dir) * 0x20000
    }

    fn key(self, key: &mut Vec<(u32, u8, u32)>, stored: &mut Vec<(u32, Val)>) {
        let mut push = |id: u32, set: bool| {
            if set {
                key.push((id, 0x2A, 1));
                stored.push((id, Val::num(1.0)));
            }
        };
        push(VISIBLE_FLAG, self.visible);
        push(DIR_VALID_FLAG, self.dir_valid);
        push(PRESERVE_DIR_FLAG, self.preserve_dir);
    }
}

/// Vars that assigning `appearance` copies, per the DM reference.
const APPEARANCE_VARS: &[&str] = &[
    "alpha", "animate_movement", "appearance_flags", "blend_mode", "color", "desc", "gender",
    "glide_size", "icon", "icon_state", "icon_w", "icon_z", "invisibility", "infra_luminosity",
    "filters", "layer", "luminosity", "maptext", "maptext_width", "maptext_height", "maptext_x",
    "maptext_y", "mouse_over_pointer", "mouse_drag_pointer", "mouse_drop_pointer",
    "mouse_drop_zone", "mouse_opacity", "name", "opacity", "overlays", "override", "pixel_x",
    "pixel_y", "pixel_w", "pixel_z", "plane", "render_source", "render_target", "suffix", "text",
    "transform", "underlays", "vis_flags",
];

/// Also part of an appearance, but only copied from a mutable appearance (and by
/// `new /mutable_appearance(src)`).
const MUTABLE_EXTRA_VARS: &[&str] = &["density", "dir", "screen_loc", "verbs"];

/// What an appearance var reads as when the appearance does not set it. Vars not
/// listed here read as null. The pointer vars are among those: dd.exe keeps an unset
/// pointer and a pointer of 0 as two looks (tests/probes_diff/imagetypes T42).
const NUM_DEFAULTS: &[(&str, f32)] = &[
    ("alpha", 255.0), ("animate_movement", 1.0), ("appearance_flags", 0.0), ("blend_mode", 0.0),
    ("density", 0.0), ("dir", 2.0), ("glide_size", 0.0), ("icon_w", 0.0), ("icon_z", 0.0),
    ("infra_luminosity", 0.0), ("invisibility", 0.0), ("luminosity", 0.0),
    ("maptext_height", 32.0), ("maptext_width", 32.0), ("maptext_x", 0.0), ("maptext_y", 0.0),
    ("mouse_drop_zone", 0.0), ("mouse_opacity", 1.0), ("opacity", 0.0), ("override", 0.0),
    ("pixel_w", 0.0), ("pixel_x", 0.0), ("pixel_y", 0.0), ("pixel_z", 0.0), ("plane", 0.0),
    ("vis_flags", 0.0),
];

/// What appearance var `name` holds on a new `/mutable_appearance` without a source.
/// `None` for a var that is not a plain appearance value; `gender` and `transform`
/// are the caller's, because their values are ids.
pub(super) fn blank_look(name: &str) -> Option<Val> {
    if matches!(name, "gender" | "transform" | "overlays" | "underlays" | "filters" | "verbs")
        || !APPEARANCE_VARS.iter().chain(MUTABLE_EXTRA_VARS).any(|var| *var == name)
    {
        return None;
    }
    if name == "layer" { return Some(Val::num(FLOAT_LAYER)); }
    Some(NUM_DEFAULTS.iter().find(|(var, _)| *var == name).map_or_else(Val::null, |(_, value)| Val::num(*value)))
}

/// The objects carrying dd.exe's low appearance-word bits (see the module docs).
/// It lives in `WorldState`, so it belongs to one VM and the frame-level var write
/// can record it.
pub(crate) struct DirSet {
    dir_id: u32,
    /// Per class: `/image`, `/mutable_appearance` or a subtype.
    image_classes: Vec<bool>,
    /// An image's displayed location is weak. These ids let deletion clear
    /// every attachment, including images which no client is currently using.
    attached_images: RefCell<HashMap<u32, HashSet<u32>>>,
    /// Per class: `/mutable_appearance` or a subtype.
    mutable_classes: Vec<bool>,
    image_class: Option<u32>,
    /// Per class: `/client` or a subtype (`Vm::class_is_client`, `ref()` type 0x05).
    client_classes: Vec<bool>,
    /// `0x200`: a dir was written or an explicit image dir was supplied.
    dir_valid: RefCell<HashSet<u32>>,
    /// `0x20000`: an explicit image dir must survive overlay conversion.
    preserve_dir: RefCell<HashSet<u32>>,
    /// `0x4`: the object's appearance is visible.
    visible: RefCell<HashSet<u32>>,
    /// Atoms whose `0x4` visible bit was overridden away from their class default
    /// (e.g. `atom.appearance = ma`). Kept sparse so ordinary map atoms pay zero cost.
    atom_visible_override: RefCell<HashMap<u32, bool>>,
}

/// Clipped, row-major map cells touched by a movable bounding box.
pub(crate) fn bound_cells((tx, ty, z): Coords, size: (u16, u16), (maxx, maxy, _): Coords,
    num: impl Fn(&str, f32) -> f32) -> impl Iterator<Item = Coords> {
    let (tw, th) = (i32::from(size.0).max(1), i32::from(size.1).max(1));
    let x0 = (tx - 1) * tw + num("step_x", 0.0) as i32 + num("bound_x", 0.0) as i32;
    let y0 = (ty - 1) * th + num("step_y", 0.0) as i32 + num("bound_y", 0.0) as i32;
    let x1 = x0 + (num("bound_width", tw as f32) as i32).max(1) - 1;
    let y1 = y0 + (num("bound_height", th as f32) as i32).max(1) - 1;
    let tile = |p: i32, s: i32| p.div_euclid(s) + 1;
    let xs = tile(x0, tw).max(1)..=tile(x1, tw).min(maxx);
    (tile(y0, th).max(1)..=tile(y1, th).min(maxy))
        .flat_map(move |y| xs.clone().map(move |x| (x, y, z)))
}

/// Per class: whether it or an ancestor has one of `roots` as its path.
pub(crate) fn classes_under(class_paths: &[String], class_parents: &[u32], roots: &[&str]) -> Vec<bool> {
    (0..class_paths.len())
        .map(|class| {
            let mut c = Some(class);
            for _ in 0..64 {
                let Some(id) = c else { return false };
                if roots.contains(&class_paths[id].as_str()) {
                    return true;
                }
                c = class_parents.get(id).copied().filter(|&p| p != 0xFFFF)
                    .map(|p| p as usize).filter(|&p| p < class_paths.len() && p != id);
            }
            false
        })
        .collect()
}

impl DirSet {
    pub(crate) fn assert_idle(&self) {
        drop(self.attached_images.borrow_mut());
        drop(self.dir_valid.borrow_mut());
        drop(self.preserve_dir.borrow_mut());
        drop(self.visible.borrow_mut());
        drop(self.atom_visible_override.borrow_mut());
    }

    pub(crate) fn new(dir_id: u32, class_paths: &[String], class_parents: &[u32]) -> Self {
        let image_classes = classes_under(class_paths, class_parents, &["/image", "/mutable_appearance"]);
        let mutable_classes = classes_under(class_paths, class_parents, &["/mutable_appearance"]);
        let client_classes = classes_under(class_paths, class_parents, &["/client"]);
        let image_class = class_paths.iter().position(|p| p == "/image").map(|c| c as u32);
        Self {
            dir_id, image_classes, mutable_classes, image_class, client_classes,
            attached_images: RefCell::new(HashMap::new()),
            dir_valid: RefCell::new(HashSet::new()),
            preserve_dir: RefCell::new(HashSet::new()),
            visible: RefCell::new(HashSet::new()),
            atom_visible_override: RefCell::new(HashMap::new()),
        }
    }

    /// Whether the class is `/client` or a subtype of it.
    pub(crate) fn client_class_flags(&self) -> &[bool] { &self.client_classes }

    /// Whether the class is `/image`, `/mutable_appearance` or a subtype of one.
    pub(crate) fn image_class_flags(&self) -> &[bool] { &self.image_classes }

    pub(crate) fn is_client_class(&self, class_id: u32) -> bool {
        self.client_classes.get(class_id as usize).copied().unwrap_or(false)
    }

    /// Whether the class is `/image`, `/mutable_appearance` or a subtype.
    pub(crate) fn is_image_class(&self, class_id: u32) -> bool {
        self.image_classes.get(class_id as usize).copied().unwrap_or(false)
    }

    pub(super) fn move_attachment(&self, image: u32, old: Option<u32>, new: Option<u32>) {
        if old == new { return; }
        let mut attached = self.attached_images.borrow_mut();
        if let Some(old) = old
            && let Some(images) = attached.get_mut(&old)
        {
            images.remove(&image);
            if images.is_empty() { attached.remove(&old); }
        }
        if let Some(new) = new {
            attached.entry(new).or_default().insert(image);
        }
    }

    pub(super) fn take_attached_images(&self, target: u32) -> Option<HashSet<u32>> {
        self.attached_images.borrow_mut().remove(&target)
    }

    pub(crate) fn has_attached_images(&self, target: u32) -> bool {
        self.attached_images.borrow().contains_key(&target)
    }

    /// Whether the class is `/mutable_appearance` or a subtype.
    pub(crate) fn is_mutable_class(&self, class_id: u32) -> bool {
        self.mutable_classes.get(class_id as usize).copied().unwrap_or(false)
    }

    /// The `/image` class itself, if the DMB has one.
    pub(crate) fn image_class(&self) -> Option<u32> {
        self.image_class
    }

    /// Whether var `id` is `dir`.
    pub(crate) fn is_dir(&self, id: u32) -> bool {
        id == self.dir_id
    }

    /// A newly created `/image` has the visible bit; a newly created
    /// `/mutable_appearance` does not, until it copies an appearance.
    pub(crate) fn init_image_family(&self, object: u32, class_id: u32) {
        if !self.is_image_class(class_id) {
            return;
        }
        if self.is_mutable_class(class_id) {
            self.visible.borrow_mut().remove(&object);
        } else {
            self.visible.borrow_mut().insert(object);
        }
    }

    /// A write of `dir` on `object` (class `class_id`, class tag `tag`): an obj or mob
    /// gets bit `0x200` when its dir changes to a nonzero value, an image-family
    /// object on every write. A runtime write never sets `0x20000`.
    pub(crate) fn note_write(&self, object: u32, class_id: u32, tag: u8, old: Option<Val>, new: Val) {
        let record = match tag {
            0x08 | 0x09 => old != Some(new) && new.as_f32() != 0.0,
            0x0a | 0x0b => false,
            _ => self.is_image_class(class_id),
        };
        if record {
            self.dir_valid.borrow_mut().insert(object);
        }
    }

    /// The `dir` argument of `image()` / `new /image()` sets both dir bits when
    /// nonzero, and clears both when explicitly zero.
    pub(crate) fn set_explicit_dir(&self, object: u32, nonzero: bool) {
        if nonzero {
            self.dir_valid.borrow_mut().insert(object);
            self.preserve_dir.borrow_mut().insert(object);
        } else {
            self.dir_valid.borrow_mut().remove(&object);
            self.preserve_dir.borrow_mut().remove(&object);
        }
    }

    /// Set or clear the `0x200` dir-valid bit for one object.
    pub(crate) fn set_dir_valid(&self, object: u32, valid: bool) {
        if valid {
            self.dir_valid.borrow_mut().insert(object);
        } else {
            self.dir_valid.borrow_mut().remove(&object);
        }
    }

    /// Set or clear the `0x20000` preserve-explicit-dir bit for one object.
    pub(crate) fn set_preserve_dir(&self, object: u32, preserve: bool) {
        if preserve {
            self.preserve_dir.borrow_mut().insert(object);
        } else {
            self.preserve_dir.borrow_mut().remove(&object);
        }
    }

    pub(crate) fn set_bits(&self, object: u32, bits: AppearanceBits) {
        let set = |field: &RefCell<HashSet<u32>>, value: bool| {
            if value { field.borrow_mut().insert(object); }
            else { field.borrow_mut().remove(&object); }
        };
        set(&self.visible, bits.visible);
        set(&self.dir_valid, bits.dir_valid);
        set(&self.preserve_dir, bits.preserve_dir);
    }

    /// A supplied icon makes an image-family appearance visible. A source-less
    /// `/mutable_appearance` keeps the default hidden bit (maybe_Appearance__InternFromId
    /// sets `Appearance+0x48 = 4` for resource-backed appearances).
    pub(crate) fn set_visible(&self, object: u32) {
        self.visible.borrow_mut().insert(object);
    }

    pub(crate) fn set_visible_flag(&self, object: u32, visible: bool) {
        if visible {
            self.visible.borrow_mut().insert(object);
        } else {
            self.visible.borrow_mut().remove(&object);
        }
    }

    pub(crate) fn atom_visible(&self, object: u32, class_default: bool) -> bool {
        let overrides = self.atom_visible_override.borrow();
        if overrides.is_empty() {
            return class_default;
        }
        overrides.get(&object).copied().unwrap_or(class_default)
    }

    pub(crate) fn set_atom_visible(&self, object: u32, visible: bool, class_default: bool) {
        let mut overrides = self.atom_visible_override.borrow_mut();
        if visible == class_default {
            overrides.remove(&object);
        } else {
            overrides.insert(object, visible);
        }
    }

    pub(crate) fn forget_object(&self, object: u32) {
        if !self.visible.borrow().is_empty() {
            self.visible.borrow_mut().remove(&object);
        }
        if !self.dir_valid.borrow().is_empty() {
            self.dir_valid.borrow_mut().remove(&object);
        }
        if !self.preserve_dir.borrow().is_empty() {
            self.preserve_dir.borrow_mut().remove(&object);
        }
        if !self.atom_visible_override.borrow().is_empty() {
            self.atom_visible_override.borrow_mut().remove(&object);
        }
    }

    pub(crate) fn bits(&self, object: u32) -> AppearanceBits {
        AppearanceBits {
            visible: self.visible.borrow().contains(&object),
            dir_valid: self.dir_valid.borrow().contains(&object),
            preserve_dir: self.preserve_dir.borrow().contains(&object),
        }
    }

    pub(crate) fn has_bits_in(&self, rect: crate::engine::level::Rect) -> bool {
        let area = usize::from(rect.w) * usize::from(rect.h);
        for set in [&self.visible, &self.dir_valid, &self.preserve_dir] {
            let set = set.borrow();
            if set.is_empty() {
                continue;
            }
            let hit = if set.len() < area {
                set.iter().any(|&id| rect.contains(id))
            } else {
                rect.ids().any(|id| set.contains(&id))
            };
            if hit {
                return true;
            }
        }
        false
    }

    pub(crate) fn forget_rect(&self, rect: crate::engine::level::Rect) {
        let area = usize::from(rect.w) * usize::from(rect.h);
        for set in [&self.visible, &self.dir_valid, &self.preserve_dir] {
            let len = set.borrow().len();
            if len == 0 {
                continue;
            }
            let mut set = set.borrow_mut();
            if len < area {
                set.retain(|&id| !rect.contains(id));
            } else {
                for id in rect.ids() {
                    set.remove(&id);
                }
            }
        }
        let ov_len = self.atom_visible_override.borrow().len();
        if ov_len != 0 {
            let mut ov = self.atom_visible_override.borrow_mut();
            if ov_len < area {
                ov.retain(|&id, _| !rect.contains(id));
            } else {
                for id in rect.ids() {
                    ov.remove(&id);
                }
            }
        }
    }
}

/// Interned string ids of the appearance vars, built once per VM.
pub(crate) struct VarIds {
    base: Vec<u32>,
    extra: Vec<u32>,
    defaults: HashMap<u32, Val>,
    pub(crate) lists: [u32; 4],
    pub(crate) overlays: u32,
    pub(crate) underlays: u32,
    pub(crate) transform: u32,
    pub(crate) dir: u32,
    pub(crate) layer: u32,
    pub(crate) plane: u32,
    pub(crate) icon: u32,
    pub(crate) icon_state: u32,
    color: u32,
    alpha: u32,
    glide_size: u32,
    animate_movement: u32,
    maptext_width: u32,
    maptext_height: u32,
    pointers: [u32; 3],
    screen_loc: u32,
    all_vars: HashSet<u32>,
}

#[derive(Clone, Copy)]
struct OverlayView {
    owner: u32,
    under: bool,
    previous: Option<u32>,
    next: Option<u32>,
}

#[derive(Default)]
pub(crate) struct AppearanceStore {
    pub(crate) entries: Vec<Fields>,
    transforms: Vec<[f32; 6]>,
    transform_ids: HashMap<[u32; 6], u32>,
    index: HashMap<Vec<(u32, u8, u32)>, u32>,
    /// Native atoms/images retain the last committed appearance until replaced.
    owner_snapshots: HashMap<u32, u32>,
    snapshot_holds: HashMap<u32, usize>,
    prototype_snapshots: HashSet<u32>,
    /// Replacing an overlay list can leave an older view in DM code. Keep
    /// every registration for the owner until its last view is unaliased.
    special: HashMap<u32, OverlayView>,
    latest_view: HashMap<u32, u32>,
    ids: Option<Rc<VarIds>>,
    /// Objects being turned into an appearance right now, to break cycles of
    /// mutable appearances that hold each other.
    converting: Vec<u32>,
    field_scratch: Vec<(u32, Val)>,
    /// What a new object of each image class starts with (`image_type_fields`).
    image_fields: HashMap<u32, Rc<[(u32, Val)]>>,
    /// Creating proc or native site per entry (`RUSTYOND_STRING_PRODUCERS`).
    pub(crate) origin: Option<Vec<u32>>,
}

impl AppearanceStore {
    fn set_snapshot(&mut self, owner: u32, appearance: u32) {
        if self.owner_snapshots.get(&owner) == Some(&appearance) { return; }
        self.forget_snapshot(owner);
        self.owner_snapshots.insert(owner, appearance);
        *self.snapshot_holds.entry(appearance).or_default() += 1;
    }

    pub(crate) fn forget_snapshot(&mut self, owner: u32) {
        if let Some(id) = self.owner_snapshots.remove(&owner)
            && let std::collections::hash_map::Entry::Occupied(mut count) = self.snapshot_holds.entry(id)
        {
            if *count.get() == 1 { count.remove(); } else { *count.get_mut() -= 1; }
        }
    }

    pub(super) fn forget_snapshots_in(&mut self, rect: crate::engine::level::Rect) {
        if self.owner_snapshots.is_empty() {
            return;
        }
        let area = usize::from(rect.w) * usize::from(rect.h);
        if self.owner_snapshots.len() < area {
            let owners: Vec<u32> = self.owner_snapshots.keys().copied().filter(|&id| rect.contains(id)).collect();
            for owner in owners {
                self.forget_snapshot(owner);
            }
        } else {
            for owner in rect.ids() {
                self.forget_snapshot(owner);
            }
        }
    }

    fn freeze_transform(&mut self, components: [f32; 6]) -> Val {
        let bits = components.map(f32::to_bits);
        let slot = self.transform_ids.entry(bits).or_insert_with(|| {
            let next = self.transforms.len() as u32;
            self.transforms.push(components);
            next
        });
        Val { tag: FROZEN_TRANSFORM, data: *slot }
    }

    pub(super) fn owner_views(&self, owner: u32) -> impl Iterator<Item = (u32, bool)> + '_ {
        std::iter::successors(self.latest_view.get(&owner).copied(), |id| self.special[id].previous)
            .map(|id| (id, self.special[&id].under))
    }

    fn register_view(&mut self, owner: u32, under: bool, id: u32) {
        let previous = self.latest_view.insert(owner, id);
        if let Some(older) = previous {
            self.special.get_mut(&older).expect("previous overlay view").next = Some(id);
        }
        self.special.insert(id, OverlayView { owner, under, previous, next: None });
    }

    pub(super) fn detach_view(&mut self, id: u32) {
        let view = self.special.remove(&id).expect("registered overlay view");
        if let Some(older) = view.previous {
            self.special.get_mut(&older).expect("previous overlay view").next = view.next;
        }
        if let Some(newer) = view.next {
            self.special.get_mut(&newer).expect("next overlay view").previous = view.previous;
        } else if let Some(older) = view.previous {
            self.latest_view.insert(view.owner, older);
        } else {
            self.latest_view.remove(&view.owner);
        }
    }

    pub(super) fn detach_owner_views(&mut self, owner: u32, mut detach: impl FnMut(u32)) {
        let mut next = self.latest_view.remove(&owner);
        while let Some(id) = next {
            next = self.special.remove(&id).expect("registered overlay view").previous;
            detach(id);
        }
    }

    pub(crate) fn memory_stats(&self) -> serde_json::Value {
        use crate::engine::memory::{field_bytes, map_bytes, vec_bytes};
        let bytes = vec_bytes(&self.entries) + self.entries.iter().map(field_bytes).sum::<usize>()
            + map_bytes(&self.index) + self.index.keys().map(vec_bytes).sum::<usize>()
            + map_bytes(&self.owner_snapshots) + map_bytes(&self.snapshot_holds)
            + self.prototype_snapshots.capacity() * size_of::<u32>()
            + vec_bytes(&self.transforms) + map_bytes(&self.transform_ids)
            + map_bytes(&self.special) + map_bytes(&self.latest_view)
            + vec_bytes(&self.field_scratch) + vec_bytes(&self.converting);
        let entry_bytes = vec_bytes(&self.entries) + self.entries.iter().map(field_bytes).sum::<usize>();
        let index_bytes = map_bytes(&self.index) + self.index.keys().map(vec_bytes).sum::<usize>();
        let transform_bytes = vec_bytes(&self.transforms) + map_bytes(&self.transform_ids);
        serde_json::json!({"entries": self.entries.len(), "overlay_lists": self.special.len(), "distinct_transforms": self.transforms.len(), "bytes": bytes,
            "entry_bytes": entry_bytes, "index_bytes": index_bytes, "transform_bytes": transform_bytes,
            "view_bytes": map_bytes(&self.special) + map_bytes(&self.latest_view),
            "stored_values": self.entries.iter().map(|f| f.len()).sum::<usize>()})
    }

    /// Length against capacity, in bytes, for the entry table and its index.
    pub(crate) fn capacity_stats(&self) -> serde_json::Value {
        use crate::engine::memory::{map_bytes, vec_bytes};
        serde_json::json!({"entries": [self.entries.len() * size_of::<Fields>(), vec_bytes(&self.entries)],
            "index": [self.index.len() * size_of::<(Vec<(u32, u8, u32)>, u32)>(), map_bytes(&self.index)]})
    }

    /// Requested census only. A registered view can be current, replaced or
    /// associated with a retired owner. Break out external stored references.
    pub(crate) fn overlay_census(&self, vm: &Vm<'_>) -> serde_json::Value {
        let mut classes = std::collections::BTreeMap::<&str, [usize; 4]>::new();
        if let Some(ids) = &self.ids {
            let heap = vm.heap();
            let counts = vm.world.ref_counts.borrow();
            for (&id, view) in &self.special {
                let class = heap.class_of(view.owner);
                let name = class.and_then(|c| vm.class_paths.get(c as usize)).map_or(
                    if class.is_some() { "<native>" } else { "<deleted>" }, String::as_str);
                let field = if view.under { ids.underlays } else { ids.overlays };
                let current = heap.own(view.owner, field) == Some(Val { tag: 0x28, data: id });
                let row = classes.entry(name).or_default();
                row[0] += 1;
                row[1] += usize::from(current);
                row[2] += usize::from(counts.list(id) > u32::from(current));
                row[3] += usize::from(!current && counts.list(id) == 0);
            }
        }
        serde_json::json!({"columns": ["registered", "current", "external_stored", "superseded_zero"],
            "by_owner_class": classes})
    }

    /// Values owned by interned appearances. DD appearance records hold counted
    /// `Value`s; these are native roots/counters for the refcount table.
    pub(crate) fn for_each_value(&self, visit: impl FnMut(Val)) {
        self.for_each_except_view_pins(&[], visit);
    }

    pub(super) fn for_each_except_view_pins(&self, ignore: &[u32], mut visit: impl FnMut(Val)) {
        for fields in &self.entries {
            for (_, value) in fields.entries() {
                visit(value);
            }
        }
        for &list in self.special.keys() {
            if !ignore.contains(&list) { visit(Val { tag: 0x28, data: list }); }
        }
    }
}

/// The list operations that convert their operand on an overlays list.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum OverlayOp {
    Add,
    Remove,
}

impl<'a> Vm<'a> {
    pub(crate) fn appearance_var_ids(&self) -> Rc<VarIds> {
        if let Some(ids) = self.appearances.borrow().ids.clone() {
            return ids;
        }
        let id = |n: &str| self.alloc_name(n);
        let defaults = NUM_DEFAULTS.iter().map(|(n, v)| (id(n), Val::num(*v)))
            .chain([(id("gender"), Val { tag: 0x06, data: id("neuter") })])
            .collect();
        let base: Vec<u32> = APPEARANCE_VARS.iter().map(|n| id(n)).collect();
        let extra: Vec<u32> = MUTABLE_EXTRA_VARS.iter().map(|n| id(n)).collect();
        let all_vars: HashSet<u32> = base.iter().chain(&extra).copied().collect();
        let ids = Rc::new(VarIds {
            base,
            extra,
            defaults,
            lists: [id("overlays"), id("underlays"), id("verbs"), id("filters")],
            overlays: id("overlays"),
            underlays: id("underlays"),
            transform: id("transform"),
            dir: id("dir"),
            layer: id("layer"),
            plane: id("plane"),
            icon: id("icon"),
            icon_state: id("icon_state"),
            color: id("color"),
            alpha: id("alpha"),
            glide_size: id("glide_size"),
            animate_movement: id("animate_movement"),
            maptext_width: id("maptext_width"),
            maptext_height: id("maptext_height"),
            pointers: ["mouse_over_pointer", "mouse_drag_pointer", "mouse_drop_pointer"].map(id),
            screen_loc: id("screen_loc"),
            all_vars,
        });
        self.appearances.borrow_mut().ids = Some(ids.clone());
        ids
    }

    /// `/image`, `/mutable_appearance` and their subtypes.
    pub(crate) fn is_image_family(&self, class_id: u32) -> bool {
        self.world.dir_set.is_image_class(class_id)
    }

    /// Whether `field` is one of the built-in appearance vars valid on `/image`
    /// and `/mutable_appearance` (including `density`, `screen_loc`, `verbs`).
    pub(crate) fn is_image_appearance_var(&self, field: u32) -> bool {
        self.appearance_var_ids().all_vars.contains(&field)
    }

    fn is_mutable_appearance(&self, f: &Frame, v: Val) -> bool {
        v.tag == 0x29
            && f.heap().class_of(v.data).is_some_and(|c| self.world.dir_set.is_mutable_class(c))
    }

    /// The value of var `id` on an object (own field, else class default) or on an
    /// appearance value.
    fn appearance_source_var(&self, f: &Frame, source: Val, id: u32) -> Option<Val> {
        match source.tag {
            0x29 => f.heap().get(source.data, id),
            // The default identity transform is omitted from an interned
            // appearance, but a copy into an object must get a matrix it owns.
            APPEARANCE if id == self.transform_id => {
                Some(self.appearance_field_owned(f, source, id))
            }
            APPEARANCE => self.appearances.borrow().entries.get(source.data as usize)?.get(&id).copied(),
            _ => None,
        }
    }

    /// The low appearance-word bits of an object or an appearance value. Atoms
    /// take `0x4` from their compiled class word; image-family objects carry the
    /// bits in `DirSet` because `new /mutable_appearance()` starts with none.
    pub(crate) fn appearance_bits(&self, value: Val) -> AppearanceBits {
        match value.tag {
            APPEARANCE => self.appearances.borrow().entries.get(value.data as usize)
                .map(|e| AppearanceBits {
                    visible: e.get(&VISIBLE_FLAG).is_some(),
                    dir_valid: e.get(&DIR_VALID_FLAG).is_some(),
                    preserve_dir: e.get(&PRESERVE_DIR_FLAG).is_some(),
                })
                .unwrap_or_default(),
            0x29 => {
                let class = self.heap().allocated_class(value.data);
                match class {
                    Some(class) if self.world.dir_set.is_image_class(class) => {
                        self.world.dir_set.bits(value.data)
                    }
                    Some(class) => {
                        let mut bits = self.world.dir_set.bits(value.data);
                        let class_visible = self.class_flags_rc.get(class as usize)
                            .is_some_and(|&word| word & 0x4 != 0);
                        bits.visible = self.world.dir_set.atom_visible(value.data, class_visible);
                        bits
                    }
                    None => AppearanceBits::default(),
                }
            }
            _ => AppearanceBits::default(),
        }
    }

    fn copy_appearance_vars(&self, f: &Frame, target: u32, source: Val, with_mutable_extras: bool) {
        self.observe_lighting_turf(source);
        let ids = self.appearance_var_ids();
        let filters = self.filters_id();
        let target_class = f.heap().allocated_class(target);
        let target_is_image_family = target_class.is_some_and(|c| self.world.dir_set.is_image_class(c));
        let target_is_mutable = target_class.is_some_and(|c| self.world.dir_set.is_mutable_class(c));
        let target_is_image = target_is_image_family && !target_is_mutable;
        let compiled_app = if source.tag == APPEARANCE {
            Some(source)
        } else if source.tag == 0x29 && self.has_appearance_var(f, source) {
            // Compiling the source first matches dd.exe: a /mutable_appearance source
            // snapshots its overlays/underlays in place into static appearances, and both
            // source and target see the converted appearances (probe overlayplanes T12, T23).
            Some(self.read_appearance(f, source))
        } else {
            None
        };
        let target_kind = f.heap().kind_of(target);
        // A turf or area has no glide_size or animate_movement var of its own, but its
        // look keeps the source's (dd.exe, tests/probes_diff/imagetypes T39, T40).
        let target_has_movable_vars = matches!(target_kind, 0x08 | 0x09) || target_is_image_family;
        let extra_screen_loc = target_is_image && !with_mutable_extras;
        let names = ids.base.iter()
            .chain(if with_mutable_extras { &ids.extra[..] } else { &[] })
            .chain(if extra_screen_loc { std::slice::from_ref(&ids.screen_loc) } else { &[] });

        let mut owned: Vec<(u32, Val)> = Vec::with_capacity(ids.base.len());
        if let Some(app) = compiled_app {
            // Pull raw stored entries once without allocating throwaway copies.
            let stored: Vec<(u32, Option<Val>)> = {
                let store = self.appearances.borrow();
                let entry = store.entries.get(app.data as usize);
                names.map(|&id| (id, entry.and_then(|e| e.get(&id).copied()))).collect()
            };
            for (id, raw) in stored {
                if !target_has_movable_vars && raw.is_none()
                    && (id == ids.glide_size || id == ids.animate_movement)
                    && f.heap().own(target, id).is_none()
                {
                    continue;
                }
                if id == ids.overlays || id == ids.underlays {
                    let items = raw.filter(|v| v.tag == 0x28)
                        .map(|v| self.lists().items(v.data))
                        .unwrap_or_default();
                    if target_is_mutable {
                        if !items.is_empty() {
                            owned.push((id, Val { tag: 0x28, data: self.lists().create(items, false) }));
                        } else if f.heap().own(target, id).is_some_and(|v| v.tag == 0x28) {
                            owned.push((id, Val::null()));
                        }
                    } else if !items.is_empty() || f.heap().own(target, id).is_some_and(|v| v.tag == 0x28) {
                        let list = self.new_overlay_list(f, target, id == ids.underlays, items);
                        owned.push((id, Val { tag: 0x28, data: list }));
                    }
                    continue;
                }
                if id == filters {
                    let v = raw.unwrap_or_else(Val::null);
                    if v.tag != 0 || f.heap().own(target, id).is_some() {
                        owned.push((id, self.copy_appearance_filters(f, target, v)));
                    }
                    continue;
                }
                if id == ids.lists[2] {
                    // verbs
                    let items = raw.filter(|v| v.tag == 0x28)
                        .map(|v| self.lists().items(v.data))
                        .unwrap_or_default();
                    if !items.is_empty()
                        || f.heap().own(target, id).is_some_and(|v| v.tag == 0x28 && self.lists().len(v.data) > 0)
                    {
                        owned.push((id, Val { tag: 0x28, data: self.lists().create(items, false) }));
                    }
                    continue;
                }
                if id == self.transform_id {
                    if let Some(m) = self.appearance_transform(app) {
                        let mat = self.new_matrix(f, m).unwrap_or_else(Val::null);
                        owned.push((id, mat));
                    } else {
                        let identity = Val::object(self.shared_transform.get());
                        if f.heap().get(target, id).is_some_and(|v| v.tag != 0 && v != identity) {
                            owned.push((id, identity));
                        }
                    }
                    continue;
                }
                if id == ids.color && let Some(v) = raw.filter(|v| v.tag == 0x28) {
                    // Never alias the interned appearance's frozen colour-matrix list.
                    owned.push((id, Val { tag: 0x28, data: self.lists().copy(v.data, None) }));
                    continue;
                }
                let v = match raw {
                    Some(v) => v,
                    None if ids.pointers.contains(&id) => Val::null(),
                    None => ids.defaults.get(&id).copied().unwrap_or_else(Val::null),
                };
                let current = f.heap().get(target, id);
                if v.tag == 0 {
                    if current.is_some_and(|c| c.tag != 0) {
                        owned.push((id, Val::null()));
                    }
                } else if current != Some(v) {
                    owned.push((id, v));
                }
            }
        } else {
            // Non-appearance object source (e.g. `new /mutable_appearance(icon)`).
            for &id in names {
                if let Some(v) = self.appearance_source_var(f, source, id) {
                    let v = if (id == ids.overlays || id == ids.underlays) && v.tag == 0x28 {
                        let items = self.lists().items(v.data);
                        let list = if target_is_mutable {
                            self.lists().create(items, false)
                        } else {
                            self.new_overlay_list(f, target, id == ids.underlays, items)
                        };
                        Val { tag: 0x28, data: list }
                    } else if id == filters {
                        self.copy_appearance_filters(f, target, v)
                    } else {
                        v
                    };
                    owned.push((id, v));
                } else if id == filters && f.heap().own(target, id).is_some() {
                    owned.push((id, self.copy_appearance_filters(f, target, Val::null())));
                }
            }
        }
        let lighting_kind = f.world.lighting.get().map(|_| target_kind)
            .filter(|kind| matches!(kind, 0x08..=0x0b));
        let mut visual_changed = false;
        for (id, value) in owned {
            let old = f.heap().set(target, id, value);
            if old != Some(value) {
                visual_changed = true;
                if let Some(kind) = lighting_kind {
                    f.world.light_field_changed(target, kind, id);
                }
            }
        }
        if let Some(app) = compiled_app {
            let bits = self.appearance_bits(app);
            if target_is_image_family {
                if with_mutable_extras {
                    self.world.dir_set.set_bits(target, bits);
                } else {
                    self.world.dir_set.set_visible_flag(target, bits.visible);
                }
            } else {
                let class_visible = target_class
                    .and_then(|c| self.class_flags_rc.get(c as usize))
                    .is_some_and(|&word| word & 0x4 != 0);
                self.world.dir_set.set_atom_visible(target, bits.visible, class_visible);
                if with_mutable_extras {
                    self.world.dir_set.set_dir_valid(target, bits.dir_valid);
                    self.world.dir_set.set_preserve_dir(target, bits.preserve_dir);
                }
            }
            visual_changed = true;
        } else if with_mutable_extras {
            let bits = self.appearance_bits(source);
            self.world.dir_set.set_bits(target, bits);
            visual_changed = true;
        }
        if visual_changed && matches!(target_kind, 0x08..=0x0b) {
            f.world.note_mutation(MapMutation::Visual(target));
        }
    }

    /// `image(source)` / `new /image(source)`: image `image` takes the whole
    /// appearance of `source` (an atom, image, mutable appearance or appearance),
    /// vars it leaves unset at their defaults, the "dir set" bit included.
    pub(crate) fn image_from_appearance(&self, f: &Frame, image: u32, source: Val) {
        let app = if source.tag == APPEARANCE { source } else { self.read_appearance(f, source) };
        let ids = self.appearance_var_ids();
        let filters = self.filters_id();
        let mut owned: Vec<(u32, Val)> = Vec::new();
        for &id in ids.base.iter().chain(&ids.extra) {
            let v = self.appearance_field_owned(f, app, id);
            let v = if (id == ids.overlays || id == ids.underlays) && v.tag == 0x28 {
                let items = self.lists().items(v.data);
                Val { tag: 0x28, data: self.new_overlay_list(f, image, id == ids.underlays, items) }
            } else if id == filters {
                self.copy_appearance_filters(f, image, v)
            } else {
                v
            };
            owned.push((id, v));
        }
        for (id, value) in owned {
            f.heap().set(image, id, value);
        }
        let bits = self.appearance_bits(app);
        self.world.dir_set.set_bits(image, bits);
    }

    /// Built-in `New` for the image family: `new /mutable_appearance(source)` copies
    /// `source`'s appearance. Returns None when `src` isn't a mutable appearance.
    pub(crate) fn image_builtin_new(&self, src: Val, argv: &[Val], f: &Frame) -> Option<Result<Val, String>> {
        if !self.is_mutable_appearance(f, src) {
            // `..()` from an /image New override: the built-in takes image()'s
            // arguments. Named arguments of the DM New are bound to its
            // parameters by now, so `..()` forwards them positionally.
            if self.is_image_value(f, src) {
                return Some(self.apply_image_args(f, src.data, argv, &[]).map(|()| Val::null()));
            }
            return None;
        }
        if let Some(&source) = argv.first()
            && matches!(source.tag, 0x29 | APPEARANCE)
        {
            self.copy_appearance_vars(f, src.data, source, true);
            // Source-less mutable appearances start hidden, but a cache-backed
            // icon source is a visible appearance already: InternFromId sets
            // Appearance+0x48 to 4. TG's radial choices rely on that bit
            // reaching the client, and a class-flag copy can lose it.
            if matches!(source.tag, 0x0c | 0x27 | super::icons::PIXELS)
                || (source.tag == 0x29 && self.is_icon(source))
            {
                self.world.dir_set.set_visible(src.data);
            }
        }
        Some(Ok(Val::null()))
    }

    fn is_default_value(&self, ids: &VarIds, id: u32, v: Val) -> bool {
        match ids.defaults.get(&id) {
            Some(d) => v == *d || (v.tag == 0x00 && d.tag == 0x2A && d.as_f32() == 0.0),
            None => v.tag == 0x00,
        }
    }

    /// Intern an appearance from its var values. Vars at their default are left
    /// out, so the same look from different sources is one appearance; list vars
    /// are keyed and stored by their items, and a matrix by its components.
    pub(crate) fn intern_appearance(&self, f: &Frame, mut fields: Vec<(u32, Val)>, bits: AppearanceBits) -> Val {
        use crate::net::appearance::{color_matrix, ColorValue};
        use super::state::{color_matrix_entries, is_stored_color, with_text};
        let ids = self.appearance_var_ids();
        // DD materializes a run-time /icon as a cache resource when it becomes
        // an appearance icon (GetLocsAppearance 102005e0 ->
        // IconMath::AddToCache 10125230), not when icon() evaluates or when the
        // wire serializes it. Converting here makes a mutable appearance copied
        // from an /icon queue its resource before `declare_vm_resources` runs,
        // so the first appearance that names it carries a valid ordinal.
        for (id, v) in &mut fields {
            if *id == ids.icon {
                *v = self.appearance_icon(*v);
            } else if v.tag == 0x29 && ids.pointers.contains(id) {
                *v = self.normalize_pointer(f, *v);
            }
        }
        fields.sort_by_key(|(id, _)| *id);
        fields.dedup_by_key(|(id, _)| *id);

        // Canonicalize `color` (case, short hex, named colors, #rrggbbaa, white/null,
        // identity/reducible matrices, and 9/16/20/row-list colour matrices) together
        // with its effective `alpha` (probe overlayplanes_long T15, T30, T36).
        let current_alpha: u8 = fields.binary_search_by_key(&ids.alpha, |(id, _)| *id)
            .ok()
            .map_or(255u8, |idx| {
                let v = fields[idx].1;
                let x = v.as_f32();
                if x.is_nan() { 0 } else { x.trunc().clamp(0.0, 255.0) as u8 }
            });
        let mut canonical_color_matrix: Option<[f32; 20]> = None;
        let mut effective_alpha = current_alpha;
        if let Ok(color_idx) = fields.binary_search_by_key(&ids.color, |(id, _)| *id) {
            let raw = fields[color_idx].1;
            let new_color = match raw.tag {
                0x00 => Val::null(),
                0x06 | 0x0d => {
                    if with_text(f, raw.data, is_stored_color) {
                        Val { tag: 0x06, data: raw.data }
                    } else if let Some((rgb, alpha)) = with_text(f, raw.data, super::colors::parse) {
                        if let Some(a) = alpha {
                            effective_alpha = a;
                        }
                        if rgb == 0xffffff {
                            Val::null()
                        } else {
                            let [_, r, g, b] = rgb.to_be_bytes();
                            Val { tag: 0x06, data: self.alloc_string(format!("#{r:02x}{g:02x}{b:02x}")) }
                        }
                    } else {
                        Val::null()
                    }
                }
                0x28 => {
                    let entries = color_matrix_entries(f, raw.data);
                    match color_matrix(&entries, [255, 255, 255, current_alpha]) {
                        Some(ColorValue::Plain([r, g, b, a])) => {
                            effective_alpha = a;
                            if [r, g, b] == [255, 255, 255] {
                                Val::null()
                            } else {
                                Val { tag: 0x06, data: self.alloc_string(format!("#{r:02x}{g:02x}{b:02x}")) }
                            }
                        }
                        Some(ColorValue::Matrix(mut m)) => {
                            for slot in &mut m {
                                if *slot == 0.0 { *slot = 0.0; }
                            }
                            effective_alpha = (m[15] * 255.0 + 1e-4).clamp(0.0, 255.0) as u8;
                            canonical_color_matrix = Some(m);
                            raw
                        }
                        None => Val::null(),
                    }
                }
                _ => Val::null(),
            };
            fields[color_idx].1 = new_color;
        }
        if effective_alpha != current_alpha {
            let alpha_val = Val::num(f32::from(effective_alpha));
            match fields.binary_search_by_key(&ids.alpha, |(id, _)| *id) {
                Ok(idx) => fields[idx].1 = alpha_val,
                Err(idx) => fields.insert(idx, (ids.alpha, alpha_val)),
            }
        }

        let mut key: Vec<(u32, u8, u32)> = Vec::with_capacity(fields.len() + 1);
        let mut stored: Vec<(u32, Val)> = Vec::with_capacity(fields.len() + 1);
        let filters = self.filters_id();
        let mut frozen: Vec<(usize, Vec<Val>)> = Vec::new();
        let mut matrices: Vec<(usize, [f32; 6])> = Vec::new();
        for (id, mut v) in fields.drain(..) {
            if id == ids.color && let Some(m) = canonical_color_matrix {
                key.push((id, 0x28, 20));
                key.extend(m.iter().map(|c| (u32::MAX, 0x2A, c.to_bits())));
                frozen.push((stored.len(), m.iter().map(|&c| Val::num(c)).collect()));
                stored.push((id, Val::null()));
                continue;
            }
            if v.tag == 0x28 {
                let mut items = self.lists().items(v.data);
                // A mutable appearance keeps raw overlay entries; they become
                // appearances here, when the mutable appearance itself does. An
                // entry already being converted (a cycle) is dropped, as dd.exe does.
                if id == ids.overlays || id == ids.underlays {
                    items = items.into_iter()
                        .filter(|x| !(x.tag == 0x29 && self.appearances.borrow().converting.contains(&x.data)))
                        .map(|x| self.overlay_appearance(f, x).0)
                        .collect();
                }
                if items.is_empty() && ids.lists.contains(&id) {
                    continue;
                }
                key.push((id, 0x28, items.len() as u32));
                for item in &items {
                    if id == filters && self.is_filter(*item) {
                        self.append_filter_appearance_key(f, *item, &mut key);
                    } else {
                        key.push((u32::MAX, item.tag, item.data));
                    }
                }
                frozen.push((stored.len(), items));
                stored.push((id, v));
                continue;
            }
            if id == ids.transform
                && let Some(m) = if v.tag == FROZEN_TRANSFORM {
                    self.appearances.borrow().transforms.get(v.data as usize).copied()
                } else { self.matrix_components(f, v) }
            {
                // dd.exe compares a non-identity transform bit for bit, so -0.0 and
                // 0.0 stay apart here and nowhere else (overlayplanes_long T32, T37).
                if m == [1.0, 0.0, 0.0, 0.0, 1.0, 0.0] {
                    continue;
                }
                key.push((id, 0x29, 6));
                key.extend(m.iter().map(|c| (u32::MAX, 0x2A, c.to_bits())));
                // Store the component values, independently of the DM matrix's lifetime.
                matrices.push((stored.len(), m));
                stored.push((id, v));
                continue;
            }
            if id != ids.screen_loc && id != ids.color && !ids.lists.contains(&id)
                && let Some(field) = self.world.atom_field(id)
            {
                v = field.coerce(v);
            }
            if v.tag == 0x2A && v.as_f32() == 0.0 {
                v = Val::num(0.0);
            }
            if self.is_default_value(&ids, id, v) {
                continue;
            }
            let key_tag = if v.tag == 0x0d { 0x06 } else { v.tag };
            key.push((id, key_tag, v.data));
            stored.push((id, v));
        }
        bits.key(&mut key, &mut stored);
        {
            let mut store = self.appearances.borrow_mut();
            // Recursive overlay conversion may have returned a buffer already.
            if fields.capacity() > store.field_scratch.capacity() {
                store.field_scratch = fields;
            }
            if let Some(&id) = store.index.get(&key) {
                return Val { tag: APPEARANCE, data: id };
            }
        }
        for (at, mut items) in frozen {
            if stored[at].0 == filters {
                for filter in items.iter_mut().filter(|v| self.is_filter(**v)) {
                    *filter = self.copy_filter_value(f, *filter);
                }
            }
            stored[at].1 = Val { tag: 0x28, data: self.lists().create(items, false) };
        }
        let mut store = self.appearances.borrow_mut();
        for (at, m) in matrices { stored[at].1 = store.freeze_transform(m); }
        let id = store.entries.len() as u32;
        for &(_, value) in &stored {
            super::refcount::counted::track_add(&self.world.ref_counts, value);
        }
        store.entries.push(stored.into());
        if super::reclaim::producers_on() {
            let origin = super::reclaim::origin_of(self.exec.current_proc());
            store.origin.get_or_insert_with(Vec::new).resize(id as usize, u32::MAX);
            store.origin.as_mut().unwrap().push(origin);
        }
        store.index.insert(key, id);
        Val { tag: APPEARANCE, data: id }
    }

    /// An appearance rebuilt from parts read in another world (the WP-245 hand-over spike).
    /// List vars arrive as lists of appearances, the transform as its six components.
    pub(crate) fn intern_foreign_appearance(&self, f: &Frame, mut fields: Vec<(u32, Val)>, transform: Option<[f32; 6]>, bits: AppearanceBits) -> Val {
        if let Some(m) = transform {
            let frozen = self.appearances.borrow_mut().freeze_transform(m);
            fields.push((self.transform_id, frozen));
        }
        self.intern_appearance(f, fields, bits)
    }

    /// `x.appearance` on an atom, image or mutable appearance: the interned appearance.
    pub(crate) fn read_appearance(&self, f: &Frame, owner: Val) -> Val {
        self.observe_lighting_turf(owner);
        let ids = self.appearance_var_ids();
        let mut fields = std::mem::take(&mut self.appearances.borrow_mut().field_scratch);
        fields.extend(ids.base.iter().chain(&ids.extra)
            .filter_map(|&id| self.appearance_source_var(f, owner, id).map(|v| (id, v))));
        let object = (owner.tag == 0x29).then_some(owner.data);
        if let Some(object) = object {
            self.appearances.borrow_mut().converting.push(object);
        }
        let bits = self.appearance_bits(owner);
        let value = self.intern_appearance(f, fields, bits);
        if let Some(owner_id) = object {
            {
                let mut store = self.appearances.borrow_mut();
                store.converting.pop();
                store.set_snapshot(owner_id, value.data);
            }
            // Compiling a /mutable_appearance freezes its overlays/underlays into
            // static appearances and detaches any previously aliased temporary list
            // (dd.exe, probe overlayplanes T12, T14, T23, T31).
            if self.is_mutable_appearance(f, owner) {
                for list_field in [ids.overlays, ids.underlays] {
                    if f.heap().own(owner_id, list_field).is_some_and(|v| v.tag == 0x28) {
                        let converted = self.appearances.borrow().entries
                            .get(value.data as usize)
                            .and_then(|e| e.get(&list_field).copied())
                            .filter(|v| v.tag == 0x28)
                            .map(|v| self.lists().items(v.data))
                            .unwrap_or_default();
                        let next = if converted.is_empty() {
                            Val::null()
                        } else {
                            Val { tag: 0x28, data: self.lists().create(converted, false) }
                        };
                        f.heap().set(owner_id, list_field, next);
                    }
                }
            }
        }
        value
    }

    /// The appearance of type path `class`: its prototype's var values.
    fn prototype_appearance(&self, f: &Frame, class: u32) -> Val {
        let ids = self.appearance_var_ids();
        let mutable = self.world.dir_set.is_mutable_class(class);
        let mut fields = std::mem::take(&mut self.appearances.borrow_mut().field_scratch);
        fields.extend(ids.base.iter().chain(&ids.extra)
            .filter_map(|&id| {
                // Only an instance takes the alpha of a compiled `#rrggbbaa` colour
                // (overlayplanes_long T43).
                // A /mutable_appearance type keeps its values for this alone: an
                // instance of it starts blank (imagetypes T27, T30).
                let compiled = if id == ids.alpha {
                    self.world.class_initial_value(class, id)
                } else if mutable {
                    self.world.class_initial_value(class, id).map(|v| self.world.settled_value(id, v))
                } else {
                    None
                };
                compiled.or_else(|| class_default_value(
                    &self.world.class_defaults, self.world.class_tags.as_slice(), class, id,
                )).map(|v| (id, v))
            }));
        let mut bits = AppearanceBits::from_word(
            self.class_flags_rc.get(class as usize).copied().unwrap_or(0),
        );
        // The compiler clears the visible bit of a type with an `invisibility`, yet an
        // /image type and an instance of it are one look (imagetypes T23).
        bits.visible |= self.is_image_family(class) && !mutable;
        let value = self.intern_appearance(f, fields, bits);
        self.appearances.borrow_mut().prototype_snapshots.insert(value.data);
        value
    }

    /// Native ref liveness is separate from cached snapshot bytes. Never free
    /// the cache here: the renderer uses stable snapshot IDs across publishes.
    pub(super) fn appearance_ref_is_live(&self, f: &Frame, stack: &[Val], target: Val) -> bool {
        let Ok(store) = self.appearances.try_borrow() else { return true };
        let Some(fields) = store.entries.get(target.data as usize) else { return false };
        if store.snapshot_holds.contains_key(&target.data)
            || store.prototype_snapshots.contains(&target.data)
            || self.has_appearance_value(f, stack, target)
        {
            return true;
        }

        // An atom whose snapshot has not yet been read by DM can still hold an
        // equal native appearance. Rule it out using the unevaluated scalar
        // fields, without calling setters, freezing lists or loading resources.
        let Some(ids) = &store.ids else { return true };
        let heap = self.heap();
        let Some(arena_len) = heap.try_arena_len() else { return true };
        let tile_dims = self.world.tiles.as_deref().map(|t| t.dims());
        let tile_count = tile_dims.map_or(0usize, |(w, h, d)| {
            usize::from(w) * usize::from(h) * usize::from(d)
        });
        // Most references resolve above without inspecting the object table.
        // Defer this fallback if the table exceeds the scan budget.
        const UNOBSERVED_SCAN_LIMIT: usize = 262_144;
        if arena_len as usize + tile_count > UNOBSERVED_SCAN_LIMIT {
            return true;
        }
        let tags = self.world.class_tags.as_slice();
        let matches_field = |owner: u32, id: u32| {
            let expected = fields.get(&id).copied();
            let actual = heap.get(owner, id)
                .filter(|&value| !self.is_default_value(ids, id, value));
            // Lists, matrices, colours, coerced numeric fields and dynamic icons
            // can be canonicalized by snapshot creation. Uncertainty is not evidence of death.
            let complex = |v: Option<Val>| v.is_some_and(|v| matches!(v.tag, 0x28 | 0x29));
            let dynamic_icon = id == ids.icon
                && actual.is_some_and(|v| v.tag == super::icons::PIXELS);
            let canonicalized = id == ids.color || id == ids.alpha || id == ids.plane
                || id == ids.maptext_width || id == ids.maptext_height;
            dynamic_icon || canonicalized || complex(actual) || complex(expected) || actual == expected
        };
        let matches_owner = |owner: u32, class: u32| {
            (matches!(tags.get(class as usize), Some(0x08..=0x0b)) || self.is_image_family(class))
                && matches_field(owner, self.name_id)
                && matches_field(owner, ids.icon_state)
                && ids.base.iter().chain(&ids.extra).all(|&id| matches_field(owner, id))
        };
        for id in 0..arena_len {
            if store.owner_snapshots.contains_key(&id) {
                continue;
            }
            let Some(class) = heap.class_of(id) else { continue };
            if matches_owner(id, class) {
                return true;
            }
        }
        if let Some((w, h, d)) = tile_dims {
            for z in 1..=d {
                for id in (crate::engine::level::Rect { z, x: 1, y: 1, w, h }).ids() {
                    if store.owner_snapshots.contains_key(&id) {
                        continue;
                    }
                    let Some(class) = heap.class_of(id) else { continue };
                    if matches_owner(id, class) {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// `x.appearance = value`.
    pub(crate) fn write_appearance(&self, f: &Frame, owner: u32, value: Val) {
        let extras = self.is_mutable_appearance(f, value)
            || self.is_mutable_appearance(f, Val::object(owner));
        // An atom's or image's type path stands for its prototype (overlayplanes_long
        // T42, imagetypes T20, T31).
        let value = if matches!(value.tag, 0x08..=0x0b | super::IMAGE_PATH) { self.prototype_appearance(f, value.data) } else { value };
        if matches!(value.tag, 0x29 | APPEARANCE) {
            self.copy_appearance_vars(f, owner, value, extras);
        }
    }

    pub(crate) fn appearance_transform(&self, value: Val) -> Option<[f32; 6]> {
        let store = self.appearances.borrow();
        let field = store.entries.get(value.data as usize)?.get(&self.transform_id)?;
        (field.tag == FROZEN_TRANSFORM).then(|| store.transforms[field.data as usize])
    }

    /// A var read on an appearance value. A list var gives a fresh copy, so the
    /// interned appearance cannot be edited through it.
    pub(crate) fn appearance_field(&self, value: Val, id: u32) -> Val {
        if id == self.appearance_id() {
            return value;
        }
        let ids = self.appearance_var_ids();
        let own = self.appearances.borrow().entries.get(value.data as usize)
            .and_then(|m| m.get(&id).copied());
        match own {
            Some(v) if v.tag == FROZEN_TRANSFORM => {
                let m = self.appearances.borrow().transforms[v.data as usize];
                self.new_matrix(&self.standalone_frame(super::WORLD, 0), m).unwrap_or_else(Val::null)
            }
            Some(v) if v.tag == 0x28 => Val { tag: 0x28, data: self.lists().copy(v.data, None) },
            Some(v) => v,
            None if ids.lists.contains(&id) => Val { tag: 0x28, data: self.lists().create(Vec::new(), false) },
            None => ids.defaults.get(&id).copied().unwrap_or_else(Val::null),
        }
    }

    /// A var read on an appearance value that is copied into an object. A matrix
    /// is mutable, so the caller gets its own copy; the omitted default transform
    /// becomes a fresh identity matrix (dd.exe, imagevars T11/T15).
    pub(crate) fn appearance_field_owned(&self, f: &Frame, value: Val, id: u32) -> Val {
        if id == self.transform_id && let Some(m) = self.appearance_transform(value) {
            return self.new_matrix(f, m).unwrap_or_else(Val::null);
        }
        let v = self.appearance_field(value, id);
        if id == self.transform_id {
            return self.copy_matrix_value(f, v).unwrap_or(v);
        }
        v
    }

    pub(crate) fn appearance_id(&self) -> u32 {
        if self.appearance_var.get() == u32::MAX {
            self.appearance_var.set(self.alloc_name("appearance"));
        }
        self.appearance_var.get()
    }

    /// String ids of overlays, underlays, verbs, filters, vis_contents, vis_locs,
    /// group and locs, interned once.
    pub(crate) fn special_list_ids(&self) -> [u32; 8] {
        self.overlay_vars.get().unwrap_or_else(|| {
            let ids = ["overlays", "underlays", "verbs", "filters", "vis_contents", "vis_locs", "group", "locs"]
                .map(|name| self.alloc_name(name));
            self.overlay_vars.set(Some(ids));
            ids
        })
    }

    /// Per-pointer storage preserves a number, state name or resource. Other
    /// appearance-bearing values are frozen at assignment, including mutable /icons.
    pub(crate) fn normalize_pointer(&self, frame: &Frame, value: Val) -> Val {
        match value.tag {
            0 | 0x06 | APPEARANCE => value,
            0x0c => self.appearance_icon(value),
            0x29 if self.appearances.borrow().converting.contains(&value.data) => Val::null(),
            0x2a if (0.0..=7.0).contains(&value.as_f32()) && value.as_f32().fract() == 0.0 => value,
            _ => self.overlay_appearance(frame, value).1,
        }
    }

    /// The cursor child uses the original direction of the assigned appearance.
    pub(crate) fn pointer_appearance(&self, value: Val) -> Val {
        if value.tag == APPEARANCE { return value; }
        self.overlay_appearance(&self.standalone_frame(Val::null(), 0), value).1
    }

    /// The appearance an overlay entry `v` becomes, before and after dd.exe drops
    /// a set dir. Null and numbers (anything that has no appearance) stay null.
    pub(crate) fn overlay_appearance(&self, f: &Frame, v: Val) -> (Val, Val) {
        let ids = self.appearance_var_ids();
        let floating = |key: u32, v: Val| vec![
            (key, v),
            (ids.layer, Val::num(FLOAT_LAYER)),
            (ids.plane, Val::num(FLOAT_PLANE)),
        ];
        // A value with no source appearance has no VM-side low bits. dd.exe's
        // wire layer gives such appearances a default visible bit, but they are
        // equal to source-less mutable appearances here (overlays T22). An icon
        // or pixels source is itself a visible appearance: InternFromId sets
        // Appearance+0x48 to 4 before it is copied into the overlay.
        let icon_bits = AppearanceBits { visible: true, ..AppearanceBits::default() };
        let raw = match v.tag {
            APPEARANCE => v,
            0x06 => self.intern_appearance(f, floating(ids.icon_state, v), AppearanceBits::default()),
            0x0c | 0x27 | super::icons::PIXELS => self.intern_appearance(f, floating(ids.icon, self.appearance_icon(v)), icon_bits),
            0x29 if self.is_icon(v) => self.intern_appearance(f, floating(ids.icon, self.appearance_icon(v)), icon_bits),
            0x29 if self.has_appearance_var(f, v) => self.read_appearance(f, v),
            0x08..=0x0B | 0x20 | super::IMAGE_PATH => self.prototype_appearance(f, v.data),
            _ => return (Val::null(), Val::null()),
        };
        let bits = self.appearance_bits(raw);
        // Explicit image dirs are kept; a dir set at runtime is cleared on the
        // way into overlays. Only 0x200 is cleared; 0x20000 and 0x4 remain.
        if !bits.dir_valid || bits.preserve_dir {
            return (raw, raw);
        }
        let meta = |id: u32| matches!(id, DIR_VALID_FLAG | PRESERVE_DIR_FLAG | VISIBLE_FLAG);
        let mut fields: Vec<(u32, Val)> = self.appearances.borrow().entries
            .get(raw.data as usize)
            .map(|e| e.entries().filter(|(id, _)| !meta(*id)).collect())
            .unwrap_or_default();
        fields.retain(|(id, _)| *id != ids.dir);
        fields.push((ids.dir, Val::num(0.0)));
        let stripped = AppearanceBits { dir_valid: false, ..bits };
        (self.intern_appearance(f, fields, stripped), raw)
    }

    /// Immutable copy for an installed mineral mask on a different world plane.
    pub(crate) fn appearance_on_plane(&self, frame: &Frame, app: Val, plane: Val) -> Val {
        let plane_id = self.appearance_var_ids().plane;
        self.appearance_with_fields(frame, app, &[(plane_id, plane)])
    }

    /// Derive a new immutable look, preserving the source's appearance-word bits.
    pub(crate) fn appearance_with_fields(&self, frame: &Frame, app: Val, changes: &[(u32, Val)]) -> Val {
        let mut fields: Vec<_> = self.appearances.borrow().entries[app.data as usize].entries()
            .filter(|(id,_)| !matches!(*id, DIR_VALID_FLAG | PRESERVE_DIR_FLAG | VISIBLE_FLAG)
                && !changes.iter().any(|(changed, _)| changed == id))
            .collect();
        fields.extend_from_slice(changes);
        self.intern_appearance(frame, fields, self.appearance_bits(app))
    }

    /// A renderer can share the immutable backing list between unobserved atoms.
    /// A DM underlays read uses ensure_overlay_list to hand out an owner-specific view.
    pub(crate) fn frozen_single_underlay(&self, frame: &Frame, mask: Val) -> Val {
        let under = self.appearance_var_ids().underlays;
        let items = Val { tag: 0x28, data: self.lists().create(vec![mask], false) };
        let look = self.intern_appearance(frame, vec![(under, items)], AppearanceBits::default());
        *self.appearances.borrow().entries[look.data as usize].get(&under).unwrap()
    }

    /// Share an immutable 1-element `overlays` list between unobserved atoms.
    /// Any DM `overlays` read uses `ensure_overlay_list` to hand out an owner-specific view.
    pub(crate) fn frozen_single_overlay(&self, frame: &Frame, overlay: Val) -> Val {
        let over = self.appearance_var_ids().overlays;
        let items = Val { tag: 0x28, data: self.lists().create(vec![overlay], false) };
        let look = self.intern_appearance(frame, vec![(over, items)], AppearanceBits::default());
        *self.appearances.borrow().entries[look.data as usize].get(&over).unwrap()
    }

    /// Publish a real owner-specific overlay view before a lazy holder becomes
    /// visible. Reflection and BYONDAPI field reads can return the raw list.
    pub(crate) fn own_installed_underlay(&self, frame: &Frame, turf: u32, mask: Val) {
        let list = self.new_overlay_list(frame, turf, true, vec![mask]);
        self.heap().set(turf, self.special_list_ids()[1], Val { tag: 0x28, data: list });
    }

    /// A fresh `overlays` / `underlays` list for `owner` holding `items` converted.
    fn new_overlay_list(&self, f: &Frame, owner: u32, under: bool, items: Vec<Val>) -> u32 {
        let id = self.lists().create_pinned(Vec::new(), false);
        self.appearances.borrow_mut().register_view(owner, under, id);
        if !items.is_empty() {
            self.edit_overlay_items(f, id, (owner, under), OverlayOp::Add, items);
        }
        id
    }

    /// Network filter values without materializing a mutable DM list copy.
    pub(crate) fn appearance_filters(&self, source: Val) -> Vec<Val> {
        let id = self.special_list_ids()[3];
        let list = self.appearances.borrow().entries.get(source.data as usize)
            .and_then(|fields| fields.get(&id).copied());
        list.filter(|value| value.tag == 0x28)
            .map(|value| self.lists().items(value.data)).unwrap_or_default()
    }

    /// The overlay and underlay entries of an atom, image-family object or
    /// appearance value, in list order, for the network side. Null entries stay.
    pub(crate) fn layered_appearances(&self, source: Val) -> (Vec<Val>, Vec<Val>) {
        let ids = self.appearance_var_ids();
        let read = |id: u32| -> Vec<Val> {
            let list = match source.tag {
                APPEARANCE => self.appearances.borrow().entries.get(source.data as usize)
                    .and_then(|e| e.get(&id).copied()),
                0x29 => self.heap().get(source.data, id),
                _ => None,
            };
            list.filter(|l| l.tag == 0x28).map(|l| self.lists().items(l.data)).unwrap_or_default()
        };
        (read(ids.overlays), read(ids.underlays))
    }

    /// The owner and kind of a live `overlays` / `underlays` list.
    pub(crate) fn overlay_list_owner(&self, list: u32) -> Option<(u32, bool)> {
        self.appearances.borrow().special.get(&list).map(|view| (view.owner, view.under))
    }

    /// Whether `var` is `overlays` or `underlays` on an atom or image-family object.
    fn overlay_var(&self, f: &Frame, var: &Var) -> Option<(u32, bool)> {
        let Var::Field(id) = *var else { return None };
        let ids = self.appearance_var_ids();
        if id != ids.overlays && id != ids.underlays {
            return None;
        }
        let owner = Val::object(field_target(f)? as u32);
        (self.has_appearance_var(f, owner) && !self.is_mutable_appearance(f, owner))
            .then_some((owner.data, id == ids.underlays))
    }

    /// Mark an atom's look as changed for the network side.
    fn overlay_owner_changed(&self, f: &Frame, owner: u32) {
        if matches!(object_tag(f, owner), 0x08..=0x0B) {
            f.world.note_mutation(MapMutation::Visual(owner));
        }
    }

    /// `L += v`, `L |= v` (both append) or `L -= v` on overlays list `list`.
    /// Returns false when `list` is not an overlays list.
    pub(crate) fn overlay_list_edit(&self, f: &Frame, list: u32, op: OverlayOp, v: Val) -> bool {
        let Some(owner) = self.overlay_list_owner(list) else { return false };
        let items = if v.tag == 0x28 { f.list_keys(v.data) } else { vec![v] };
        self.edit_overlay_items(f, list, owner, op, items);
        true
    }

    /// Items are a private operand snapshot. Publishing this temporary as a DM
    /// list would leave a list ID and an extra reference to each raw operand.
    fn edit_overlay_items(&self, f: &Frame, list: u32, (owner, under): (u32, bool), op: OverlayOp, items: Vec<Val>) {
        #[cfg(feature = "vm-counters")]
        let _scope = crate::vm_counters::scopes::native("overlay edit");
        let entries: Vec<_> = items.into_iter().map(|item| self.overlay_appearance(f, item)).collect();
        let lists = self.lists();
        match op {
            OverlayOp::Add => {
                let items: Vec<Val> = entries.into_iter().map(|(app, _)| app).collect();
                lists.append(list, &items, &[]);
            }
            OverlayOp::Remove => {
                for (app, raw) in entries {
                    let current = lists.items(list);
                    // Overlays retry with the appearance as given; underlays don't.
                    let at = current.iter().rposition(|x| *x == app).or_else(|| {
                        (!under && raw != app).then(|| current.iter().rposition(|x| *x == raw)).flatten()
                    });
                    if let Some(at) = at {
                        lists.cut(list, at..at + 1);
                    }
                }
            }
        }
        self.overlay_owner_changed(f, owner);
    }

    /// `A.overlays = value` / `A.underlays = value`: a new list holding converted
    /// copies of the items. Anything but a list (null, text, an atom) leaves the
    /// list empty (dd.exe). None when `var` is neither.
    pub(crate) fn overlay_assign(&self, f: &Frame, var: &Var, value: Val) -> Option<Val> {
        let (owner, under) = self.overlay_var(f, var)?;
        #[cfg(feature = "vm-counters")]
        let _scope = crate::vm_counters::scopes::native("overlay assign");
        let items = if value.tag == 0x28 { f.list_keys(value.data) } else { Vec::new() };
        let list = self.new_overlay_list(f, owner, under, items);
        self.overlay_owner_changed(f, owner);
        Some(Val { tag: 0x28, data: list })
    }

    /// `Add`, `Insert`, `Remove`, `RemoveAll` and `Splice` on an overlays list convert
    /// their arguments; `Insert` appends whatever index it is given, `Swap` is an
    /// error, and `Cut` falls through to the generic list code (dd.exe).
    pub(crate) fn overlay_list_method(&self, name: &str, list: u32, argv: &[Val], f: &Frame) -> Option<Result<Val, String>> {
        let owner = self.overlay_list_owner(list)?;
        let args = |skip: usize| -> Vec<Val> {
            argv.iter().skip(skip)
                .flat_map(|a| if a.tag == 0x28 { f.list_keys(a.data) } else { vec![*a] })
                .collect()
        };
        match name {
            "Add" => {
                self.edit_overlay_items(f, list, owner, OverlayOp::Add, args(0));
                Some(Ok(Val::null()))
            }
            "Insert" => {
                self.edit_overlay_items(f, list, owner, OverlayOp::Add, args(1));
                Some(Ok(Val::num(self.lists().len(list) as f32)))
            }
            "Remove" => {
                self.edit_overlay_items(f, list, owner, OverlayOp::Remove, args(0));
                // dd.exe returns 0 from overlays/underlays.Remove even when an item is removed
                // (probe overlayplanes T13, T17, T26).
                Some(Ok(Val::num(0.0)))
            }
            "RemoveAll" => {
                let converted: Vec<Val> = args(0).into_iter().map(|v| self.overlay_appearance(f, v).0).collect();
                let kept: Vec<Val> = self.lists().items(list).into_iter().filter(|x| !converted.contains(x)).collect();
                let removed = self.lists().len(list) - kept.len();
                self.lists().replace_items(list, kept);
                self.overlay_owner_changed(f, owner.0);
                Some(Ok(Val::num(removed as f32)))
            }
            "Swap" => Some(Err("swap not allowed for this list".into())),
            // `Splice(start, end, items...)`: cut `start..end`, then append the
            // converted items, wherever `start` was (dd.exe).
            "Splice" => {
                let len = self.lists().len(list);
                let num = |i: usize, default: usize| argv.get(i).filter(|v| v.tag != 0x00)
                    .map_or(default as f32, |v| v.as_f32());
                let start = num(0, 1);
                let end = num(1, 0);
                let end = if end == 0.0 { len as f32 + 1.0 } else { end };
                if start < 1.0 || start > len as f32 + 1.0 || end < start || end > len as f32 + 1.0 {
                    return Some(Err("list index out of bounds".into()));
                }
                let (start, end) = (start as usize - 1, end as usize - 1);
                if end > start {
                    self.lists().cut(list, start..end);
                }
                self.edit_overlay_items(f, list, owner, OverlayOp::Add, args(2));
                Some(Ok(Val::null()))
            }
            // The generic list code does the work; the owner's look changes.
            "Cut" => {
                self.overlay_owner_changed(f, owner.0);
                None
            }
            _ => None,
        }
    }

    /// `L[i] = v` on an overlays list is a runtime error (dd.exe).
    pub(crate) fn overlay_index_write(&self, list: Val) -> Result<(), String> {
        if list.tag == 0x28 && self.overlay_list_owner(list.data).is_some() {
            return Err("cannot write to indexed value in this type of list".into());
        }
        Ok(())
    }

    /// `L.len = n` on an overlays list: growing it is a runtime error, shrinking it
    /// cuts the tail (dd.exe). Returns false when `list` is not an overlays list.
    pub(crate) fn overlay_len_write(&self, f: &Frame, list: Val, value: Val) -> Result<bool, String> {
        if list.tag != 0x28 {
            return Ok(false);
        }
        let Some((owner, _)) = self.overlay_list_owner(list.data) else { return Ok(false) };
        let len = self.lists().len(list.data);
        let new = value.as_f32().max(0.0) as usize;
        if new > len {
            return Err("list index out of bounds".into());
        }
        self.lists().resize(list.data, new);
        self.overlay_owner_changed(f, owner);
        Ok(true)
    }

    /// `overlays` / `underlays` / `verbs` / `filters` on an atom or image-family
    /// object are always lists in dd.exe. Create the empty list the first time a
    /// null one is read.
    pub(crate) fn ensure_overlay_list(&self, f: &Frame, var: &Var) {
        let Var::Field(id) = *var else { return };
        if self.ensure_vis_field(f, id) {
            return;
        }
        let ids = self.special_list_ids();
        let [over, under, verbs, filters, ..] = ids;
        if id != over && id != under && id != verbs && id != filters {
            if ids[4..].contains(&id) {
                self.ensure_special_list(f, id);
            }
            return;
        }
        let Some(owner) = field_target(f) else { return };
        if !self.has_appearance_var(f, Val::object(owner as u32)) {
            return;
        }
        let current = f.heap().get(owner as u32, id);
        if (id == over || id == under) && !self.is_mutable_appearance(f, Val::object(owner as u32)) {
            // The atom's own overlays list; a class default list or one stored
            // behind our back becomes a converted private copy.
            let own = current.filter(|v| v.tag == 0x28)
                .is_some_and(|v| self.overlay_list_owner(v.data) == Some((owner as u32, id == under)));
            if !own {
                let items = current.filter(|v| v.tag == 0x28).map(|v| f.list_keys(v.data)).unwrap_or_default();
                let list = self.new_overlay_list(f, owner as u32, id == under, items);
                f.heap().set(owner as u32, id, Val { tag: 0x28, data: list });
            }
            return;
        }
        let missing = current.is_none_or(|v| v.tag == 0);
        if missing {
            let list = f.push_list(Vec::new());
            if id == filters {
                self.note_filter_list(Val { tag: 0x28, data: list }, owner as u32);
            } else if id == verbs {
                self.world.verb_lists.borrow_mut().insert(list);
            }
            f.heap().set(owner as u32, id, Val { tag: 0x28, data: list });
            return;
        }
        if id != verbs {
            return;
        }
        // A class with verb procs has one `verbs` list in its defaults, and every
        // instance starts out pointing at it. dd.exe keeps the list per object
        // (`A.verbs += X` leaves another instance's verbs alone), so hand out a
        // private copy the first time an object's still-shared list is read.
        let shared = f.heap().class_of(owner as u32).and_then(|class| {
            let default = class_default_value(
                f.world.class_defaults.as_slice(),
                f.world.class_tags.as_slice(),
                class,
                id,
            )?;
            if default.tag != 0x28 {
                return None;
            }
            match f.heap().own(owner as u32, id) {
                None => Some(default.data),
                Some(own) if own == default => Some(own.data),
                _ => None,
            }
        });
        if let Some(shared) = shared {
            let items = f.lists().positional_items(shared);
            let list = f.push_list(items);
            self.world.verb_lists.borrow_mut().insert(list);
            f.heap().set(owner as u32, id, Val { tag: 0x28, data: list });
        }
    }

    /// The other built-in list vars, read through `ensure_overlay_list`
    /// (dd.exe, tests/probes_diff/atomlists and builtinwrites T7): mob `group`
    /// starts as an empty list and movable `locs` is a computed snapshot.
    /// `vis_contents` and `vis_locs` are live lists (`super::vis`), set up by
    /// `ensure_vis_field` before this runs.
    fn ensure_special_list(&self, f: &Frame, id: u32) {
        let ids = self.special_list_ids();
        let name = match ids[4..].iter().position(|&known| known == id) {
            Some(2) => "group",
            Some(3) => "locs",
            _ => return,
        };
        let Some(owner) = field_target(f) else { return };
        let tag = object_tag(f, owner as u32);
        let items = match name {
            "group" => {
                let applies = tag == 0x08;
                let missing = f.heap().get(owner as u32, id)
                    .is_none_or(|v| v.tag != 0x28);
                if !applies || !missing {
                    return;
                }
                Vec::new()
            }
            "locs" if matches!(tag, 0x08 | 0x09) => self.locs_of(f, owner as u32),
            _ => return,
        };
        let list = f.push_list(items);
        f.heap().set(owner as u32, id, Val { tag: 0x28, data: list });
    }

    /// A movable's `locs`: the turfs its bounding box covers on the map, its loc
    /// alone inside a container, nothing in nullspace (dd.exe, atomlists T7).
    fn locs_of(&self, f: &Frame, atom: u32) -> Vec<Val> {
        let Some(loc) = object_loc(f, atom) else { return Vec::new() };
        if object_tag(f, loc) != 0x0A {
            return vec![Val::object(loc)];
        }
        let Some(pos) = f.world.grid.borrow().positions.get(&loc).copied() else {
            return vec![Val::object(loc)];
        };
        let num = |name: &str, default: f32| {
            let id = self.alloc_name(name);
            f.heap().get(atom, id)
                .filter(|v| v.tag == 0x2A)
                .map_or(default, |v| v.as_f32())
        };
        let size = (f.world.tile_w, f.world.tile_h);
        let cells = bound_cells(pos, size, f.world.grid.borrow().dimensions, num);
        let mut out = Vec::new();
        for (x, y, z) in cells {
            if let Some(turf) = self.turf_at(x, y, z) { out.push(Val::object(turf)); }
        }
        if out.is_empty() {
            out.push(Val::object(loc));
        }
        out
    }

    /// The vars a new image-family object starts with, on top of what `fields` already
    /// names: the base values of an image or mutable appearance, with the type's own
    /// values over them for an `/image` type (dd.exe: an empty mutable appearance has
    /// dir 2, plane 0, alpha 255 whatever its type says; an image is on FLOAT_PLANE
    /// unless its type names a plane; both have override 0 and zero pixel offsets).
    pub(crate) fn image_defaults(&self, class_id: u32, fields: &mut HashMap<u32, Val>) {
        use std::collections::hash_map::Entry;
        for &(id, value) in self.image_type_fields(class_id).iter() {
            if let Entry::Vacant(slot) = fields.entry(id) {
                // Alpha writes edit a held colour matrix, so each image owns its list.
                slot.insert(if value.tag == 0x28 {
                    Val { tag: 0x28, data: self.lists().copy(value.data, None) }
                } else {
                    value
                });
            }
        }
    }

    /// `image_defaults` of one class, worked out once. The wire's appearance word and
    /// colour matrix, and animate()'s snapshots, read an object's own vars only, so a
    /// type value that they need is put on the object here. Every other type value is
    /// read through the class defaults.
    fn image_type_fields(&self, class_id: u32) -> Rc<[(u32, Val)]> {
        if let Some(fields) = self.appearances.borrow().image_fields.get(&class_id) {
            return fields.clone();
        }
        let mutable = self.world.dir_set.is_mutable_class(class_id);
        let type_value = |id: u32| class_default_value(
            &self.world.class_defaults, self.world.class_tags.as_slice(), class_id, id,
        );
        // dd.exe: a /mutable_appearance has an `override` var too (imagevars t9).
        let base = [
            ("dir", 2.0), ("plane", if mutable { 0.0 } else { FLOAT_PLANE }), ("alpha", 255.0),
            ("override", 0.0), ("opacity", 0.0), ("density", 0.0), ("pixel_x", 0.0), ("pixel_y", 0.0),
            ("pixel_w", 0.0), ("pixel_z", 0.0), ("glide_size", 0.0), ("animate_movement", 1.0),
        ];
        // dd.exe: a fresh `/image` defaults to `MOUSE_ACTIVE_POINTER` (1), whereas
        // a `/mutable_appearance` leaves `mouse_drop_pointer` null (wire 0).
        let pointer = (!mutable).then_some(("mouse_drop_pointer", 1.0));
        let mut fields: Vec<(u32, Val)> = base.into_iter().chain(pointer)
            .map(|(name, value)| {
                let id = self.alloc_name(name);
                (id, type_value(id).unwrap_or(Val::num(value)))
            })
            .collect();
        for (name, value) in [("mouse_opacity", 1.0), ("mouse_drop_zone", 0.0), ("appearance_flags", 0.0)] {
            let id = self.alloc_name(name);
            fields.extend(type_value(id).filter(|&v| v != Val::num(value)).map(|v| (id, v)));
        }
        let color = self.alloc_name("color");
        fields.extend(type_value(color).filter(|v| v.tag == 0x28).map(|v| (color, v)));
        let fields: Rc<[(u32, Val)]> = fields.into();
        self.appearances.borrow_mut().image_fields.insert(class_id, fields.clone());
        fields
    }

    /// Build one of BYOND's built-in datum types.
    ///
    /// `/sound`, `/savefile`, `/generator`, `/regex`, `/matrix` and `/database`
    /// are compiled by `dm.exe` as a type-path value rather than a DMB class, so
    /// they are absent from the class table and `new` used to fail on them. They
    /// are ordinary datums with vars, so this creates a real `ObjSlot` with the
    /// documented defaults: every existing var read/write, `vars` and `type`
    /// path works with no special cases elsewhere.
    ///
    /// `path` is either the type path (`/sound`, when the compiler pushes a
    /// string) or the built-in id `0x24` carries (`"0"` for `/savefile`, and so
    /// on); `builtin_path` normalises both.
    ///
    /// Returns `None` for a path this does not model, so the caller can report
    /// an honest gap instead of inventing an object.
    pub(crate) fn builtin_datum_new(
        &self,
        path: &str,
        argv: &[Val],
        f: &Frame,
    ) -> Option<Val> {
        self.builtin_datum_new_named(path, argv, &[], f)
    }

    /// As `builtin_datum_new`, plus named arguments from an assoc arglist
    /// (`sound(f, volume = 40)`), which bind by parameter name.
    pub(crate) fn builtin_datum_new_named(
        &self,
        path: &str,
        argv: &[Val],
        named: &[(String, Val)],
        f: &Frame,
    ) -> Option<Val> {
        // `/matrix` is built on every transform write and matrix(): no per-call
        // interning. Same fields as the general path below.
        if path == "/matrix" {
            let source = match argv {
                [] => None,
                [m] => self.matrix_components(f, *m),
                [..] if argv.len() == 6 => Some(std::array::from_fn(|i| argv[i].as_f32())),
                _ => None,
            };
            return Some(self.alloc_matrix(f, source.unwrap_or(super::builtins::MATRIX_IDENTITY), named));
        }
        // Defaults from the DM reference for each built-in datum. `channel`,
        // `wait` and `repeat` are null until set, which is what dd.exe reports.
        let defaults: &[(&str, Val)] = match path {
            "/sound" => &[
                ("file", Val::null()),
                ("repeat", Val::null()),
                ("wait", Val::null()),
                ("channel", Val::null()),
                ("volume", Val::num(100.0)),
                ("status", Val::num(0.0)),
                ("pan", Val::num(0.0)),
                ("priority", Val::num(0.0)),
                ("x", Val::null()),
                ("y", Val::null()),
                ("z", Val::null()),
                ("falloff", Val::null()),
                ("environment", Val::null()),
            ],
            "/savefile" => &[],
            "/generator" => &[],
            "/regex" => &[],
            // DM reference: the default matrix is the identity.
            "/matrix" => &[
                ("a", Val::num(1.0)),
                ("b", Val::num(0.0)),
                ("c", Val::num(0.0)),
                ("d", Val::num(0.0)),
                ("e", Val::num(1.0)),
                ("f", Val::num(0.0)),
            ],
            "/database" => &[],
            _ => return None,
        };
        let class_tag = match path {
            "/sound" => 0x24u8,
            "/savefile" => 0x24,
            "/generator" => 0x24,
            "/regex" => 0x24,
            "/matrix" => 0x24,
            "/database" => 0x24,
            _ => return None,
        };
        let mut fields: HashMap<u32, Val> = HashMap::new();
        for (name, value) in defaults {
            fields.insert(self.alloc_name(*name), *value);
        }
        // `new /sound(path)` and `sound(path)` take the file first; the second
        // positional argument is `repeat`, matching the DM reference.
        let positional = if path == "/sound" { argv } else { &[] };
        if let Some(&file) = positional.first().filter(|v| v.tag != 0x00) {
            fields.insert(self.alloc_name("file"), file);
        }
        if let Some(&repeat) = positional.get(1).filter(|v| v.tag != 0x00) {
            fields.insert(self.alloc_name("repeat"), repeat);
        }
        // `sound(file, repeat, wait, channel, volume)` continues positionally
        // from the third slot; every later parameter has a name.
        for (slot, name) in ["wait", "channel", "volume"].iter().enumerate() {
            if let Some(&value) = positional.get(slot + 2).filter(|v| v.tag != 0x00) {
                fields.insert(self.alloc_name(*name), value);
            }
        }
        // `new /matrix(a, b, c, d, e, f)` and `new /matrix(M)`, as /matrix/New does.
        if path == "/matrix" && !argv.is_empty() {
            let source = match argv {
                [m] => self.matrix_components(f, *m),
                [..] if argv.len() == 6 => Some(std::array::from_fn(|i| argv[i].as_f32())),
                _ => None,
            };
            if let Some(m) = source {
                for (name, value) in ["a", "b", "c", "d", "e", "f"].iter().zip(m) {
                    fields.insert(self.alloc_name(*name), Val::num(value));
                }
            }
        }
        // Named arguments win over position, as in DM.
        for (name, value) in named {
            fields.insert(self.alloc_string(name.clone()), *value);
        }
        let _ = class_tag;
        let mut fields: Vec<_> = fields.into_iter().collect();
        let class_id = self.builtin_class(path, &mut fields);
        let id = f.heap().alloc(class_id, &fields);
        // Record the tag so `istype(x, /sound)` and `"[x]"` can name it.
        self.register_builtin(id, path);
        if path == "/savefile" {
            self.savefile_open(f, id, argv);
        }
        Some(Val::object(id))
    }

    /// The class a built-in datum (`/sound`, `/matrix`, ...) runs as, with its `type`
    /// var set in `fields`. dm.exe emits these types in the class table, so the
    /// class gives method dispatch (`/datum/proc/x()` on a sound, TG's
    /// `/matrix/proc/get_x_shift()`) and `parent_type` (/datum). A table without
    /// the type falls back to /datum.
    pub(super) fn builtin_class(&self, path: &str, fields: &mut Vec<(u32, Val)>) -> u32 {
        let own = self.class_by_path(path);
        if let Some(class) = own {
            fields.push((self.type_field, Val { tag: 0x20, data: class as u32 }));
        } else if let Some(id) = (0..64).find(|&id| builtin_type_path(id) == Some(path)) {
            // /savefile is a built-in type id (0x24), not a class.
            fields.push((self.type_field, Val { tag: 0x24, data: id }));
        }
        own.or_else(|| self.class_by_path("/datum")).unwrap_or(0) as u32
    }

    pub(crate) fn register_builtin(&self, id: u32, path: &str) {
        self.builtin_types.borrow_mut().insert(id, BuiltinType { tag: 0x24, path: path.to_string() });
    }

    /// dd.exe's `vars` order for a built-in datum: its own built-in vars first, then
    /// the vars a codebase declares on /datum, then `tag`, `type`, `parent_type` and
    /// `vars` (tests/probes_diff/builtindatum). /savefile is not a /datum child.
    pub(crate) fn builtin_vars_order(&self, path: &str) -> Option<(&'static [&'static str], bool)> {
        Some(match path {
            "/sound" => (&[
                "x", "y", "z", "len", "file", "params", "status", "channel", "wait", "repeat",
                "frequency", "pan", "volume", "priority", "falloff", "environment", "echo",
                "transform", "offset", "pitch", "atom",
            ], true),
            "/matrix" => (&["a", "b", "c", "d", "e", "f"], true),
            "/regex" => (&["name", "text", "group", "_binobj", "flags", "index", "next", "match"], true),
            "/database" | "/generator" => (&["_binobj"], true),
            // dd.exe's order for /particles and its subtypes (tests/probes_diff/particlesdefaults).
            p if p == "/particles" || p.starts_with("/particles/") => (&[
                "icon", "icon_state", "transform", "color", "width", "height", "spawning", "count",
                "bound1", "bound2", "gradient", "lifespan", "fade", "position", "velocity", "gravity",
                "color_change", "friction", "drift", "scale", "rotation", "spin", "grow", "fadein",
            ], true),
            "/savefile" => (&["cd", "name", "eof", "dir", "byond_version", "byond_build"], false),
            _ => return None,
        })
    }

    /// Whether `v` is something with an appearance var: an atom or an image-family object.
    pub(crate) fn has_appearance_var(&self, f: &Frame, v: Val) -> bool {
        v.tag == 0x29 && f.heap().class_of(v.data).is_some_and(|class| {
            matches!(f.world.class_tags.get(class as usize), Some(0x08..=0x0B)) || self.is_image_family(class)
        })
    }
}

#[cfg(test)]
mod view_tests {
    use super::AppearanceStore;

    #[test]
    fn removing_an_overlay_registration_preserves_other_live_views() {
        let mut store = AppearanceStore::default();
        store.register_view(7, false, 11);
        store.register_view(7, true, 15);
        store.register_view(7, false, 19);
        store.register_view(9, true, 23);
        store.detach_view(15);
        assert_eq!(store.owner_views(7).collect::<Vec<_>>(), [(19, false), (11, false)]);
        store.detach_view(19);
        assert_eq!(store.owner_views(7).collect::<Vec<_>>(), [(11, false)]);
        store.detach_view(11);
        assert_eq!(store.owner_views(7).count(), 0);
        assert_eq!(store.owner_views(9).collect::<Vec<_>>(), [(23, true)]);
    }

    #[test]
    fn writing_atom_appearance_queues_visual_mutation() {
        use super::super::{state::{MapMutation, Val}, with_test_vm};
        with_test_vm(|vm| {
            let src = Val::object(vm.heap().alloc(4, &[]));
            let dst = Val::object(vm.heap().alloc(4, &[]));
            let alpha = vm.alloc_name("alpha");
            vm.heap().set(src.data, alpha, Val::num(111.0));
            let frame = vm.standalone_frame(dst, 0);
            vm.world.journal_enabled.set(true);
            vm.world.mutations.borrow_mut().clear();
            let app = vm.read_appearance(&frame, src);
            vm.write_appearance(&frame, dst.data, app);
            assert_eq!(vm.heap().get(dst.data, alpha), Some(Val::num(111.0)));
            let mutations = vm.world.mutations.borrow();
            assert!(mutations.iter().any(|m| *m == MapMutation::Visual(dst.data)));
        });
    }

    #[test]
    fn owner_snapshot_holds_track_replace_and_forget_without_leak() {
        let mut store = AppearanceStore::default();
        store.set_snapshot(10, 1);
        store.set_snapshot(11, 1);
        assert_eq!(store.snapshot_holds.get(&1), Some(&2));
        store.set_snapshot(10, 2);
        assert_eq!(store.snapshot_holds.get(&1), Some(&1));
        assert_eq!(store.snapshot_holds.get(&2), Some(&1));
        store.forget_snapshot(10);
        assert!(!store.snapshot_holds.contains_key(&2));
        assert!(!store.owner_snapshots.contains_key(&10));
        store.forget_snapshot(11);
        assert!(store.snapshot_holds.is_empty());
        assert!(store.owner_snapshots.is_empty());
    }

    #[test]
    fn appearance_ref_liveness_tracks_owner_list_and_deletion() {
        use super::super::{state::Val, with_test_vm};
        with_test_vm(|vm| {
            let a = Val::object(vm.heap().alloc(4, &[]));
            let name = vm.alloc_name("name");
            let label = Val { tag: 0x06, data: vm.alloc_name("unique-appearance-test") };
            vm.heap().set(a.data, name, label);
            let frame = vm.standalone_frame(Val::null(), 0);
            let app = vm.read_appearance(&frame, a);
            let list_id = vm.lists().create(vec![app], false);
            assert!(vm.appearance_ref_is_live(&frame, &[], app));

            // Deleting owner leaves list holding the typed appearance value.
            vm.forget_object(a.data);
            vm.heap().tombstone(a.data);
            assert!(vm.appearance_ref_is_live(&frame, &[], app));

            // Killing the list releases the last typed appearance reference without underflow.
            vm.lists().kill(list_id);
            assert!(!vm.appearance_ref_is_live(&frame, &[], app));
            assert_eq!(super::super::refcount::underflows(), 0);
        });
    }

    #[test]
    fn static_appearance_field_returns_self_and_blocks_field_target_fallback() {
        use super::super::{state::{Val, field_target}, with_test_vm};
        with_test_vm(|vm| {
            let src = Val::object(vm.heap().alloc(4, &[]));
            let frame = vm.standalone_frame(src, 0);
            let app = vm.read_appearance(&frame, src);
            assert_eq!(vm.appearance_field(app, vm.appearance_id()), app);
            assert_eq!(vm.appearance_field_owned(&frame, app, vm.appearance_id()), app);
            frame.set_cache(app);
            assert_eq!(field_target(&frame), None);
        });
    }

    #[test]
    fn mutable_appearance_read_freezes_overlays_in_new_list_preserving_old_alias() {
        use super::super::{state::Val, with_test_vm};
        with_test_vm(|vm| {
            let ma_class = vm.class_paths.iter().position(|p| p == "/mutable_appearance")
                .expect("/mutable_appearance class") as u32;
            let parent = Val::object(vm.heap().alloc(ma_class, &[]));
            let child = Val::object(vm.heap().alloc(ma_class, &[]));
            let state_id = vm.alloc_name("icon_state");
            let overlays_id = vm.alloc_name("overlays");
            vm.heap().set(child.data, state_id, Val { tag: 0x06, data: vm.alloc_name("em") });
            let old_list = vm.lists().create(vec![child], false);
            vm.heap().set(parent.data, overlays_id, Val { tag: 0x28, data: old_list });
            let frame = vm.standalone_frame(Val::null(), 0);
            let child_app = vm.read_appearance(&frame, child);
            let _parent_app = vm.read_appearance(&frame, parent);
            let new_list = vm.heap().own(parent.data, overlays_id).expect("overlays list");
            assert_eq!(new_list.tag, 0x28);
            assert_ne!(new_list.data, old_list);
            assert_eq!(vm.lists().items(old_list), vec![child]);
            assert_eq!(vm.lists().items(new_list.data), vec![child_app]);
        });
    }

    #[test]
    fn filter_tag_empty_name_and_identity_transform_do_not_split_appearances() {
        use super::super::{state::Val, with_test_vm};
        with_test_vm(|vm| {
            let ma_class = vm.class_paths.iter().position(|p| p == "/mutable_appearance")
                .expect("/mutable_appearance class") as u32;
            let frame = vm.standalone_frame(Val::null(), 0);
            let make_filter = |pairs: &[(&str, Val)]| {
                let mut keys = Vec::new();
                let mut assoc = Vec::new();
                for &(k, v) in pairs {
                    let kv = Val { tag: 0x06, data: vm.alloc_name(k) };
                    keys.push(kv);
                    assoc.push((kv, v));
                }
                let list = vm.lists().create(keys, false);
                for (k, v) in assoc {
                    vm.lists().set_assoc(list, k, v);
                }
                vm.make_filter(&frame, Val { tag: 0x28, data: list }).expect("filter")
            };
            let blur1 = make_filter(&[
                ("type", Val { tag: 0x06, data: vm.alloc_name("blur") }),
                ("size", Val::num(1.0)),
            ]);
            let blur2 = make_filter(&[
                ("type", Val { tag: 0x06, data: vm.alloc_name("blur") }),
                ("size", Val::num(2.0)),
            ]);
            let blur2_empty_name = make_filter(&[
                ("type", Val { tag: 0x06, data: vm.alloc_name("blur") }),
                ("size", Val::num(2.0)),
                ("name", Val { tag: 0x06, data: vm.alloc_name("") }),
            ]);
            let filters_id = vm.alloc_name("filters");
            let a = Val::object(vm.heap().alloc(ma_class, &[]));
            let list_a = vm.filters_list_for(&frame, a.data, Val::null()).unwrap();
            vm.heap().set(a.data, filters_id, list_a);
            vm.add_filters(&frame, a.data, list_a, blur1);
            vm.add_filters(&frame, a.data, list_a, blur2);
            let first = vm.lists().items(list_a.data)[0];
            vm.remove_filters(&frame, a.data, list_a, first);
            // Remaining filter has tag 2.
            assert_eq!(vm.filter_tag(vm.lists().items(list_a.data)[0]), 2);

            let b = Val::object(vm.heap().alloc(ma_class, &[]));
            let list_b = vm.filters_list_for(&frame, b.data, blur2).unwrap();
            vm.heap().set(b.data, filters_id, list_b);
            assert_eq!(vm.filter_tag(vm.lists().items(list_b.data)[0]), 1);

            let c = Val::object(vm.heap().alloc(ma_class, &[]));
            let list_c = vm.filters_list_for(&frame, c.data, blur2_empty_name).unwrap();
            vm.heap().set(c.data, filters_id, list_c);

            let app_a = vm.read_appearance(&frame, a);
            let app_b = vm.read_appearance(&frame, b);
            let app_c = vm.read_appearance(&frame, c);
            assert_eq!(app_a, app_b, "filter tag drift must not split appearance identity");
            assert_eq!(app_b, app_c, "empty filter name must equal omitted filter name");

            // Identity transform on layer filter equals omitted transform.
            let id_mat = vm.new_matrix(&frame, [1.0, 0.0, 0.0, 0.0, 1.0, 0.0]).unwrap();
            let lay_id = make_filter(&[
                ("type", Val { tag: 0x06, data: vm.alloc_name("layer") }),
                ("transform", id_mat),
            ]);
            let lay_def = make_filter(&[
                ("type", Val { tag: 0x06, data: vm.alloc_name("layer") }),
            ]);
            let d = Val::object(vm.heap().alloc(ma_class, &[]));
            let list_d = vm.filters_list_for(&frame, d.data, lay_id).unwrap();
            vm.heap().set(d.data, filters_id, list_d);
            let e = Val::object(vm.heap().alloc(ma_class, &[]));
            let list_e = vm.filters_list_for(&frame, e.data, lay_def).unwrap();
            vm.heap().set(e.data, filters_id, list_e);
            assert_eq!(vm.read_appearance(&frame, d), vm.read_appearance(&frame, e));
        });
    }

    #[test]
    fn color_plane_and_glide_canonicalization_deduplicate_appearances() {
        use std::collections::HashMap;
        use super::super::{state::{Val, Vm, set_object_field}, with_test_vm};
        with_test_vm(|vm| {
            let ma_class = vm.class_paths.iter().position(|p| p == "/mutable_appearance")
                .expect("/mutable_appearance class") as u32;
            let obj_class = vm.class_paths.iter().position(|p| p == "/obj")
                .expect("/obj class") as u32;
            let mut frame = vm.standalone_frame(Val::null(), 0);
            let color_id = vm.alloc_name("color");
            let alpha_id = vm.alloc_name("alpha");
            let plane_id = vm.alloc_name("plane");
            let glide_id = vm.alloc_name("glide_size");

            let mk_ma = |vm: &Vm<'_>| {
                let mut fields = HashMap::new();
                vm.image_defaults(ma_class, &mut fields);
                let vec_fields: Vec<_> = fields.into_iter().collect();
                Val::object(vm.heap().alloc(ma_class, &vec_fields))
            };

            // Color formats (#FF0000, #f00, red, #ff0000ff, diagonal red matrix) all match #ff0000.
            let a = mk_ma(vm);
            let b = mk_ma(vm);
            let c = mk_ma(vm);
            set_object_field(&mut frame, a.data, ma_class, color_id, Val { tag: 0x06, data: vm.alloc_name("#FF0000") }, None);
            set_object_field(&mut frame, b.data, ma_class, color_id, Val { tag: 0x06, data: vm.alloc_name("red") }, None);
            let red_mat = [1.,0.,0.,0., 0.,0.,0.,0., 0.,0.,0.,0., 0.,0.,0.,1., 0.,0.,0.,0.];
            let red_list = vm.lists().create(red_mat.iter().map(|&x| Val::num(x)).collect(), false);
            set_object_field(&mut frame, c.data, ma_class, color_id, Val { tag: 0x28, data: red_list }, None);
            assert_eq!(vm.read_appearance(&frame, a), vm.read_appearance(&frame, b));
            assert_eq!(vm.read_appearance(&frame, b), vm.read_appearance(&frame, c));

            // #ff000080 equals #ff0000 + alpha 128.
            let h8 = mk_ma(vm);
            let ha = mk_ma(vm);
            set_object_field(&mut frame, h8.data, ma_class, color_id, Val { tag: 0x06, data: vm.alloc_name("#ff000080") }, None);
            set_object_field(&mut frame, ha.data, ma_class, color_id, Val { tag: 0x06, data: vm.alloc_name("#ff0000") }, None);
            set_object_field(&mut frame, ha.data, ma_class, alpha_id, Val::num(128.5), None);
            assert_eq!(vm.read_appearance(&frame, h8), vm.read_appearance(&frame, ha));

            // Nested-row colour matrices freshly built each step intern to one appearance.
            let mk_rows = |vm: &Vm<'_>| {
                let r1 = Val { tag: 0x28, data: vm.lists().create(vec![Val::num(1.0), Val::num(0.0), Val::num(0.0), Val::num(0.0)], false) };
                let r2 = Val { tag: 0x28, data: vm.lists().create(vec![Val::num(0.0), Val::num(0.5), Val::num(0.0), Val::num(0.0)], false) };
                let r3 = Val { tag: 0x28, data: vm.lists().create(vec![Val::num(0.0), Val::num(0.0), Val::num(0.5), Val::num(0.0)], false) };
                let r4 = Val { tag: 0x28, data: vm.lists().create(vec![Val::num(0.0), Val::num(0.0), Val::num(0.0), Val::num(1.0)], false) };
                Val { tag: 0x28, data: vm.lists().create(vec![r1, r2, r3, r4], false) }
            };
            let m1 = mk_ma(vm);
            let m2 = mk_ma(vm);
            set_object_field(&mut frame, m1.data, ma_class, color_id, mk_rows(vm), None);
            set_object_field(&mut frame, m2.data, ma_class, color_id, mk_rows(vm), None);
            assert_eq!(vm.read_appearance(&frame, m1), vm.read_appearance(&frame, m2));

            // Plane wraps as signed 16-bit integer on MA and atom.
            let p1 = mk_ma(vm);
            let p2 = mk_ma(vm);
            set_object_field(&mut frame, p1.data, ma_class, plane_id, Val::num(40000.0), None);
            set_object_field(&mut frame, p2.data, ma_class, plane_id, Val::num(-25536.0), None);
            assert_eq!(vm.heap().get(p1.data, plane_id), Some(Val::num(-25536.0)));
            assert_eq!(vm.read_appearance(&frame, p1), vm.read_appearance(&frame, p2));

            // glide_size participates in appearance identity.
            let g1 = Val::object(vm.heap().alloc(obj_class, &[]));
            let g2 = Val::object(vm.heap().alloc(obj_class, &[]));
            set_object_field(&mut frame, g1.data, obj_class, glide_id, Val::num(8.0), None);
            set_object_field(&mut frame, g2.data, obj_class, glide_id, Val::num(16.0), None);
            assert_ne!(vm.read_appearance(&frame, g1), vm.read_appearance(&frame, g2));
        });
    }
}

/// Type values of `/image` and `/mutable_appearance` subtypes. The answers are
/// dd.exe's (tests/probes_diff/imagetypes).
#[cfg(test)]
mod image_type_tests {
    use super::super::state::{Frame, Val, Var, Vm, class_default_value, get_var, make_vars_list};
    use super::super::{IMAGE_PATH, TestClassDefault, WORLD, is_image_path, with_custom_classes_vm, with_test_vm};
    use super::{APPEARANCE, FLOAT_PLANE};
    use std::collections::HashMap;

    const CUE: &str = "/image/cue";
    const DEEP: &str = "/image/cue/deep";
    const GHOST: &str = "/image/ghost";
    const TYPED: &str = "/mutable_appearance/typed";

    fn with_types(test: impl FnOnce(&mut Vm<'_>)) {
        use TestClassDefault::{Num, Text};
        let mut defaults = Vec::new();
        for class in [CUE, DEEP, TYPED] {
            defaults.extend([
                (class, "plane", Num(if class == DEEP { 40000.0 } else { 28.0 })),
                (class, "layer", Num(5100.0)),
                (class, "alpha", Num(100.0)),
                (class, "pixel_x", Num(9.0)),
                (class, "appearance_flags", Num(10.0)),
                (class, "mouse_opacity", Num(1.0)),
                (class, "icon_state", Text("typed")),
                (class, "color", Text("#FF0000")),
                (class, "mouse_drop_pointer", Num(1.0)),
            ]);
        }
        defaults.push(("/image", "plane", Num(FLOAT_PLANE)));
        defaults.push(("/image", "layer", Num(-1.0)));
        defaults.push(("/mutable_appearance", "layer", Num(-1.0)));
        // The loader gives every type a full row; the fixture has no inheritance.
        for (name, value) in [("plane", FLOAT_PLANE), ("layer", -1.0), ("mouse_drop_pointer", 1.0), ("invisibility", 3.0)] {
            defaults.push((GHOST, name, Num(value)));
        }
        defaults.push((GHOST, "color", Text("#ff000080")));
        defaults.push((GHOST, "alpha", Num(255.0)));
        let classes = [(CUE, "/image"), (DEEP, CUE), (GHOST, "/image"), (TYPED, "/mutable_appearance")];
        with_custom_classes_vm(&classes, &defaults, test);
    }

    fn class(vm: &Vm, path: &str) -> u32 {
        vm.class_paths.iter().position(|p| p == path).unwrap() as u32
    }

    fn create(vm: &Vm, path: &str) -> u32 {
        let class = class(vm, path);
        let mut fields = HashMap::from([(vm.type_field, Val { tag: IMAGE_PATH, data: class })]);
        vm.image_defaults(class, &mut fields);
        let id = vm.heap().alloc(class, &fields.into_iter().collect::<Vec<_>>());
        vm.world.dir_set.init_image_family(id, class);
        id
    }

    fn number(vm: &Vm, object: u32, name: &str) -> Option<f32> {
        vm.heap().get(object, vm.alloc_name(name)).filter(|v| v.tag == 0x2a).map(|v| v.as_f32())
    }

    #[test]
    fn image_paths_are_whole_segments() {
        for path in ["/image", CUE, "/mutable_appearance", TYPED] { assert!(is_image_path(path), "{path}"); }
        for path in ["/images", "/mutable_appearances/x", "/datum/image", "/obj"] { assert!(!is_image_path(path), "{path}"); }
    }

    #[test]
    fn a_new_image_holds_what_its_type_says() {
        with_types(|vm| {
            let cue = create(vm, CUE);
            for (name, value) in [("plane", 28.0), ("alpha", 100.0), ("pixel_x", 9.0), ("layer", 5100.0),
                ("appearance_flags", 10.0), ("dir", 2.0), ("override", 0.0), ("pixel_y", 0.0)] {
                assert_eq!(number(vm, cue, name), Some(value), "{name}");
            }
            // Stored the way a run-time write stores it.
            assert_eq!(number(vm, create(vm, DEEP), "plane"), Some(-25536.0));
            // The wire's word is built from the image's own vars only.
            assert!(vm.heap().own(cue, vm.alloc_name("appearance_flags")).is_some());
            assert!(vm.heap().own(cue, vm.alloc_name("mouse_opacity")).is_none());
            let plain = create(vm, "/image");
            assert_eq!(number(vm, plain, "plane"), Some(FLOAT_PLANE));
            assert_eq!(number(vm, plain, "alpha"), Some(255.0));
            assert_eq!(number(vm, plain, "mouse_drop_pointer"), Some(1.0));
        });
    }

    #[test]
    fn a_typed_image_equals_the_same_look_written_at_run_time() {
        with_types(|vm| {
            let frame = vm.standalone_frame(WORLD, 0);
            let cue = create(vm, CUE);
            let plain = create(vm, "/image");
            let set = |name: &str, value: Val| { vm.heap().set(plain, vm.alloc_name(name), value); };
            for (name, value) in [("plane", 28.0), ("alpha", 100.0), ("pixel_x", 9.0), ("layer", 5100.0), ("appearance_flags", 10.0)] {
                set(name, Val::num(value));
            }
            for (name, text) in [("icon_state", "typed"), ("color", "#ff0000")] {
                set(name, Val { tag: 0x06, data: vm.alloc_name(text) });
            }
            let look = vm.read_appearance(&frame, Val::object(cue));
            assert_eq!(look, vm.read_appearance(&frame, Val::object(plain)));
            // `overlays += /image/cue` adds the look an instance has.
            let path = Val { tag: IMAGE_PATH, data: class(vm, CUE) };
            assert_eq!((look.tag, vm.overlay_appearance(&frame, path).0), (APPEARANCE, look));
            let ghost = vm.read_appearance(&frame, Val::object(create(vm, GHOST)));
            assert_eq!(vm.overlay_appearance(&frame, Val { tag: IMAGE_PATH, data: class(vm, GHOST) }).0, ghost);
            // An image drops the alpha of a compiled `#rrggbbaa`; an atom takes it.
            assert_eq!(vm.appearance_field(ghost, vm.alloc_name("alpha")), Val::num(255.0));
            // `x.appearance = /image/cue` takes it as well.
            let target = create(vm, "/image");
            vm.write_appearance(&frame, target, path);
            assert_eq!(number(vm, target, "plane"), Some(28.0));
        });
    }

    #[test]
    fn a_new_mutable_appearance_is_blank_whatever_its_type_says() {
        with_types(|vm| {
            let frame = vm.standalone_frame(WORLD, 0);
            let typed = create(vm, TYPED);
            for (name, value) in [("plane", Some(0.0)), ("alpha", Some(255.0)), ("pixel_x", Some(0.0)), ("layer", Some(-1.0)),
                ("appearance_flags", Some(0.0)), ("mouse_drop_pointer", None)] {
                assert_eq!(number(vm, typed, name), value, "{name}");
            }
            assert_eq!(vm.heap().get(typed, vm.alloc_name("icon_state")), Some(Val::null()));
            let plain = create(vm, "/mutable_appearance");
            assert_eq!(vm.read_appearance(&frame, Val::object(typed)), vm.read_appearance(&frame, Val::object(plain)));
            // The bare type used as a look still has them.
            let path = Val { tag: IMAGE_PATH, data: class(vm, TYPED) };
            let look = vm.overlay_appearance(&frame, path).0;
            for (name, value) in [("plane", 28.0), ("alpha", 100.0), ("layer", 5100.0), ("mouse_drop_pointer", 1.0)] {
                assert_eq!(vm.appearance_field(look, vm.alloc_name(name)), Val::num(value), "{name}");
            }
            let color = vm.appearance_field(look, vm.alloc_name("color"));
            assert_eq!(vm.string_of(color.data), "#ff0000");
        });
    }

    #[test]
    fn an_image_type_path_reads_its_compiled_values() {
        with_types(|vm| {
            let mut frame = vm.standalone_frame(Val::null(), 0);
            let field = |name: &str| Var::Field(vm.alloc_name(name));
            for (path, plane) in [(CUE, 28.0), (DEEP, 40000.0), (TYPED, 28.0), ("/image", FLOAT_PLANE)] {
                let value = Val { tag: IMAGE_PATH, data: class(vm, path) };
                frame.set_cache(value);
                assert_eq!(get_var(&frame, &field("plane")), Val::num(plane), "{path}");
                assert_eq!(get_var(&frame, &Var::Initial(Box::new(field("plane")))), Val::num(plane), "{path}");
                assert_eq!(get_var(&frame, &field("type")), value);
                assert_eq!(make_vars_list(&frame), Val::null());
            }
            frame.set_cache(Val { tag: IMAGE_PATH, data: class(vm, DEEP) });
            assert_eq!(get_var(&frame, &field("parent_type")), Val { tag: IMAGE_PATH, data: class(vm, CUE) });
            // An instance: the stored value, and the compiled one through initial().
            frame.set_cache(Val::object(create(vm, DEEP)));
            assert_eq!(get_var(&frame, &field("plane")), Val::num(-25536.0));
            assert_eq!(get_var(&frame, &Var::Initial(Box::new(field("plane")))), Val::num(40000.0));
            frame.set_cache(Val::object(create(vm, TYPED)));
            assert_eq!(get_var(&frame, &Var::Initial(Box::new(field("plane")))), Val::num(28.0));
        });
    }

    #[test]
    fn a_turf_look_keeps_glide_size_and_animate_movement() {
        with_test_vm(|vm| {
            let frame = vm.standalone_frame(WORLD, 0);
            let [glide, movement, alpha] = ["glide_size", "animate_movement", "alpha"].map(|n| vm.alloc_name(n));
            let source = create(vm, "/mutable_appearance");
            let turf = vm.heap().alloc(class(vm, "/turf"), &[]);
            vm.heap().set(source, alpha, Val::num(9.0));
            vm.write_appearance(&frame, turf, Val::object(source));
            assert_eq!((vm.heap().own(turf, glide), vm.heap().own(turf, movement)), (None, None), "defaults are not stored");
            vm.heap().set(source, glide, Val::num(6.0));
            vm.heap().set(source, movement, Val::num(3.0));
            vm.write_appearance(&frame, turf, Val::object(source));
            let look = vm.read_appearance(&frame, Val::object(turf));
            assert_eq!(vm.appearance_field(look, glide), Val::num(6.0));
            assert_eq!(vm.appearance_field(look, movement), Val::num(3.0));
            // And gives them up again for a look without them.
            let blank = create(vm, "/mutable_appearance");
            vm.write_appearance(&frame, turf, Val::object(blank));
            let look = vm.read_appearance(&frame, Val::object(turf));
            assert_eq!((vm.appearance_field(look, glide), vm.appearance_field(look, movement)), (Val::num(0.0), Val::num(1.0)));
        });
    }

    #[test]
    fn an_unset_pointer_and_a_zero_pointer_are_two_looks() {
        with_test_vm(|vm| {
            let frame = vm.standalone_frame(WORLD, 0);
            let pointer = vm.alloc_name("mouse_over_pointer");
            let unset = vm.read_appearance(&frame, Val::object(create(vm, "/image")));
            let image = create(vm, "/image");
            vm.heap().set(image, pointer, Val::num(0.0));
            let zero = vm.read_appearance(&frame, Val::object(image));
            assert_ne!(unset, zero);
            assert_eq!((vm.appearance_field(unset, pointer), vm.appearance_field(zero, pointer)), (Val::null(), Val::num(0.0)));
            vm.heap().set(image, pointer, Val::null());
            assert_eq!(vm.read_appearance(&frame, Val::object(image)), unset);
        });
    }

    #[test]
    fn image_coordinates_are_those_of_the_turf_it_is_on() {
        with_test_vm(|vm| {
            let mut frame = vm.standalone_frame(Val::null(), 0);
            let turf = vm.heap().alloc(class(vm, "/turf"), &[]);
            vm.world.grid.borrow_mut().positions.insert(turf, (3, 4, 2));
            let holder = vm.heap().alloc(class(vm, "/obj"), &[(vm.world.loc_id_spatial, Val::object(turf))]);
            let image = create(vm, "/image");
            let read = |vm: &Vm, frame: &mut Frame| {
                frame.set_cache(Val::object(image));
                [vm.world.x_id, vm.world.y_id, vm.world.z_id].map(|id| get_var(frame, &Var::Field(id)).as_f32())
            };
            assert_eq!(read(vm, &mut frame), [0.0; 3]);
            vm.heap().set(image, vm.world.loc_id_spatial, Val::object(turf));
            assert_eq!(read(vm, &mut frame), [3.0, 4.0, 2.0]);
            vm.heap().set(image, vm.world.loc_id_spatial, Val::object(holder));
            assert_eq!(read(vm, &mut frame), [0.0; 3]);
        });
    }

    #[test]
    fn settled_rows_stay_sorted_for_lookup() {
        with_types(|vm| {
            for path in [CUE, DEEP, TYPED] {
                let class = class(vm, path) as usize;
                assert!(vm.world.class_initials[class].is_sorted_by_key(|&(id, _)| id), "{path}");
                let plane = vm.alloc_name("plane");
                assert!(class_default_value(&vm.world.class_defaults, &vm.world.class_tags, class as u32, plane).is_some());
            }
        });
    }
}
