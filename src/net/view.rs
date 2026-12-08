//! Per-client map view.
//!
//! The wire layer's boot snapshot is authoritative for the initial scene, but a
//! client's view must follow its own bound mob: `client.eye`/`client.mob`, the
//! mob's current z, and the world's view dimensions. Keeping that state here
//! avoids baking the lobby fixture's coordinates into movement and refresh
//! packets.

use super::wire::{EyeState, Viewport, WireWorld};

/// What one connection currently believes about its place in the map.
///
/// `Clone` equality compares the fields a client can see, so the server can
/// keep the last *transmitted* view separately from the desired one.
#[derive(Clone, Debug, PartialEq)]
pub struct ClientView {
    /// VM object id of `client.mob`, or 0 before the VM binds one.
    pub mob: u32,
    /// VM object id of `client.eye`; usually the same as `mob`.
    pub eye: u32,
    /// Whether `client.mob` still has its own map appearance. A mob moved into
    /// a container's `.contents` loses it: DD replaces its positioned `0x0007`
    /// record with one bare `new`, then leaves it out, even when the eye is on
    /// another atom.
    pub mob_mapped: bool,
    /// Wire (zero-based) coordinates of the view centre.
    pub x: u16,
    pub y: u16,
    pub z: u16,
    pub dir: u8,
    /// Eye/vision values of the mob this connection is bound to. The boot
    /// snapshot may describe a different preview mob, especially on TG where
    /// `/client/New` swaps the player after the snapshot was built.
    pub eye_state: EyeState,
    /// The viewport dimensions from `world.view` plus stock's border.
    pub view_w: u16,
    pub view_h: u16,
    /// The window dimensions stock DD reports in `0x003e`.
    pub win_w: u16,
    pub win_h: u16,
    /// Per-side post-refresh overscan margins `[left, bottom, right, top]`.
    pub margin: [u16; 4],
}

impl ClientView {
    pub fn new(world: &WireWorld) -> Self {
        let mut view = Self::from_viewport(
            world.player.object_id,
            world.player.x,
            world.player.y,
            world.player.z,
            world.player.dir,
            world.viewport(),
        );
        view.eye_state = world.eye_state();
        view
    }

    pub fn from_viewport(mob: u32, x: u16, y: u16, z: u16, dir: u8, viewport: Viewport) -> Self {
        Self {
            mob,
            eye: mob,
            mob_mapped: true,
            x,
            y,
            z,
            dir,
            eye_state: EyeState::default(),
            view_w: viewport.view_w,
            view_h: viewport.view_h,
            win_w: viewport.win_w,
            win_h: viewport.win_h,
            margin: viewport.margin,
        }
    }

    pub fn viewport(&self) -> Viewport {
        Viewport {
            view_w: self.view_w,
            view_h: self.view_h,
            win_w: self.win_w,
            win_h: self.win_h,
            margin: self.margin,
        }
    }

    /// Re-centre the view on a VM turf. `x`/`y`/`z` are 1-based map coordinates.
    pub fn focus_turf(&mut self, x: i32, y: i32, z: i32) {
        self.x = wire_axis(x);
        self.y = wire_axis(y);
        self.z = wire_axis(z);
    }

    pub fn focus_mob(&mut self, mob: u32) {
        self.mob = mob;
        self.eye = mob;
    }

    /// Adopt a replacement snapshot's view/window dimensions without losing the
    /// mob and coordinates this client is already focused on.
    pub fn set_world_dimensions(&mut self, world: &WireWorld) {
        self.set_viewport(world.viewport().with_margin(self.margin));
    }

    pub fn set_viewport(&mut self, viewport: Viewport) {
        self.view_w = viewport.view_w;
        self.view_h = viewport.view_h;
        self.win_w = viewport.win_w;
        self.win_h = viewport.win_h;
        self.margin = viewport.margin;
    }
}

/// Map coordinates are 1-based in the VM and 0-based on the wire. Clamp rather
/// than wrap so a missing coordinate never turns into a huge viewport origin.
fn wire_axis(value: i32) -> u16 {
    value.saturating_sub(1).clamp(0, i32::from(u16::MAX)) as u16
}

/// Where a connection's view should be, as read from the VM after a tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViewTarget {
    /// `client.mob`: the connection's own mob and self record.
    pub mob: u32,
    /// The atom the view follows: `client.eye`, else the mob.
    pub eye: u32,
    /// Whether `client.mob` is directly on a turf rather than inside another
    /// atom's `.contents`; controls its `0x0007` self record independently of
    /// where the eye is.
    pub mob_mapped: bool,
    /// Bit 0 of `client.perspective` (`EYE_PERSPECTIVE`). DD sends this to the
    /// link as a live `0x003b` FormatFlags bit when the var changes.
    pub eye_perspective: bool,
    /// Zero-based coordinates of the outermost turf holding the eye, or `None`
    /// when the eye is in nullspace.
    pub pos: Option<(u16, u16, u16)>,
    pub dir: u8,
    /// `client.view` as a diameter; `(0, 0)` keeps the DMB default.
    pub view: (u16, u16),
}
