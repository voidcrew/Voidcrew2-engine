//! Engine-managed visual projection for see-through planet tile classes.
//! Declaring a class see-through opts it out of per-tile DM transparency objects
//! and signals; the wire layer supplies direct turf `vis_contents` and on-demand
//! border holders for connected clients' views only.
use super::*;
use crate::engine::bridge::{self as api, BridgeCx, BridgeOut, BridgeResult};
use std::cell::{Cell, RefCell};

#[derive(Default)]
pub(crate) struct Registry {
    classes: RefCell<Vec<bool>>,
    active_count: Cell<usize>,
    generation: Cell<u64>,
}

impl Registry {
    pub(crate) fn is_class(&self, class: u32) -> bool {
        self.active_count.get() != 0
            && self
                .classes
                .borrow()
                .get(class as usize)
                .copied()
                .unwrap_or(false)
    }

    pub(crate) fn is_tile(&self, tiles: &TileMap, id: u32) -> bool {
        self.active_count.get() != 0 && tiles.class_of(id).is_some_and(|c| self.is_class(c))
    }

    pub(crate) fn active(&self) -> bool {
        self.active_count.get() != 0
    }

    pub(crate) fn classes_ref(&self) -> std::cell::Ref<'_, Vec<bool>> {
        self.classes.borrow()
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation.get()
    }

    pub(crate) fn bump(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
    }

    pub(crate) fn register(&self, class: u32, enabled: bool) {
        let mut rows = self.classes.borrow_mut();
        let i = class as usize;
        if i >= rows.len() {
            if !enabled {
                return;
            }
            rows.resize(i + 1, false);
        }
        let prev = rows[i];
        if prev != enabled {
            rows[i] = enabled;
            if enabled {
                self.active_count.set(self.active_count.get() + 1);
            } else {
                self.active_count.set(self.active_count.get() - 1);
            }
            self.bump();
        }
    }
}

pub(super) fn declare(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let class = api::arg_class(cx, a, 0)?;
    if a[0].tag != 0x0a {
        return Err("expected turf path".into());
    }
    let enabled = a[1].truthy();
    let tiles = cx.vm.world.tiles.as_deref().ok_or("tile map required")?;
    tiles.see_through.register(class, enabled);
    Ok(BridgeOut::Value(Val::num(1.)))
}

/// 1-based z-level directly below `z1` in the active multi-z stack, if any.
pub(crate) fn below_z(vm: &Vm<'_>, z1: u16) -> Option<u16> {
    let max_z = vm.world.tiles.as_deref()?.dims().2;
    if z1 == 0 || z1 > max_z {
        return None;
    }
    if let Some(below) = vm.world.light_below_z(i32::from(z1)) {
        return below.filter(|&b| b >= 1 && b <= max_z && b != z1);
    }
    stack::Plane::read(vm, z1)
        .and_then(|p| p.below)
        .filter(|&b| b >= 1 && b <= max_z && b != z1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_tracks_active_count_and_generation() {
        let reg = Registry::default();
        assert!(!reg.active());
        assert!(!reg.is_class(5));
        let g0 = reg.generation();

        reg.register(5, false);
        assert!(!reg.active());
        assert_eq!(reg.generation(), g0);

        reg.register(5, true);
        assert!(reg.active());
        assert!(reg.is_class(5));
        assert!(!reg.is_class(6));
        let g1 = reg.generation();
        assert_ne!(g1, g0);

        // Idempotent re-registration does not bump generation or double count.
        reg.register(5, true);
        assert_eq!(reg.generation(), g1);

        reg.register(5, false);
        assert!(!reg.active());
        assert!(!reg.is_class(5));
        assert_ne!(reg.generation(), g1);
    }
}
