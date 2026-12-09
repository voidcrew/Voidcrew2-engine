//! Client-visible liquid overlays per `(kind, band, plane_offset)`.
//!
//! Each registered look is stored as an interned immutable VM `APPEARANCE` value
//! (traced as a GC root) and lazily plane-shifted (`-100 * plane_offset`,
//! respecting `SSmapping.plane_offset_blacklist`) for stacked levels. DM's
//! `turf.overlays` list is never mutated; the wire layer injects the overlay
//! while serializing turf appearances.

use crate::engine::bridge::{self as api, BridgeCx};
use crate::engine::level::stack::plane_blacklisted;
use crate::runtime::{APPEARANCE, AppearanceBits, Frame, Val, Vm, WORLD};
use std::collections::HashMap;

const DEFAULT_LIQUID_LAYER: f32 = 2.08; // ABOVE_NORMAL_TURF_LAYER
const DEFAULT_LIQUID_PLANE: f32 = -4.0; // GAME_PLANE

#[derive(Default)]
pub(crate) struct LookStore {
    /// Base `APPEARANCE` `Val` at plane offset 0, keyed by `(kind_id, band)`.
    base: HashMap<(u8, u8), Val>,
    /// Cached plane-shifted `APPEARANCE` `Val`, keyed by `(kind_id, band, plane_offset)`.
    shifted: HashMap<(u8, u8, u16), Val>,
    /// Recorded base plane `Val` per `(kind_id, band)`.
    base_plane: HashMap<(u8, u8), Val>,
    /// Incremented whenever any look is registered or cleared so wire caches never go stale.
    epoch: u32,
}

impl LookStore {
    #[inline]
    pub(crate) fn epoch(&self) -> u32 {
        self.epoch
    }

    pub(crate) fn visit_roots(&self, visit: &mut impl FnMut(Val)) {
        for &v in self.base.values() {
            visit(v);
        }
        for &v in self.shifted.values() {
            visit(v);
        }
    }

    pub(crate) fn clear_kind_band(&mut self, kind_id: u8, band: u8) {
        self.base.remove(&(kind_id, band));
        self.base_plane.remove(&(kind_id, band));
        self.shifted.retain(|&(k, b, _), _| !(k == kind_id && b == band));
        self.epoch = self.epoch.wrapping_add(1);
    }

    pub(crate) fn set_from_val(
        &mut self,
        cx: &BridgeCx<'_, '_>,
        kind_id: u8,
        band: u8,
        spec: Val,
    ) -> Result<(), String> {
        self.clear_kind_band(kind_id, band);
        if spec.tag == 0 {
            return Ok(());
        }
        let vm = cx.vm;
        let ids = vm.appearance_var_ids();
        let app = if spec.tag == APPEARANCE {
            spec
        } else if spec.tag == 0x29 {
            if !vm.heap().exists(spec.data) {
                return Err("look object has been deleted".into());
            }
            vm.read_appearance(cx.frame, spec)
        } else if spec.tag == 0x28 {
            let entries = api::spec_fields(
                cx,
                spec,
                &[
                    "icon",
                    "icon_state",
                    "layer",
                    "plane",
                    "alpha",
                    "color",
                    "appearance_flags",
                    "blend_mode",
                    "pixel_x",
                    "pixel_y",
                    "dir",
                ],
            )?;
            let mut fields: Vec<(u32, Val)> = Vec::with_capacity(entries.len() + 4);
            let mut has_layer = false;
            let mut has_plane = false;
            let mut has_dir = false;
            for (name, val) in entries {
                match name.as_str() {
                    "icon" => {
                        if val.tag != 0 {
                            fields.push((ids.icon, val));
                        }
                    }
                    "icon_state" => {
                        if val.tag == 0x06 {
                            fields.push((ids.icon_state, val));
                        } else if val.tag != 0 {
                            return Err("look 'icon_state' must be text or null".into());
                        }
                    }
                    "layer" => {
                        if val.tag == 0x2a && val.as_f32().is_finite() {
                            has_layer = true;
                            fields.push((ids.layer, val));
                        } else if val.tag != 0 {
                            return Err("look 'layer' must be a finite number".into());
                        }
                    }
                    "plane" => {
                        if val.tag == 0x2a && val.as_f32().is_finite() {
                            has_plane = true;
                            fields.push((ids.plane, val));
                        } else if val.tag != 0 {
                            return Err("look 'plane' must be a finite number".into());
                        }
                    }
                    "alpha" => {
                        if val.tag == 0x2a && val.as_f32().is_finite() {
                            fields.push((vm.alloc_name("alpha"), val));
                        } else if val.tag != 0 {
                            return Err("look 'alpha' must be a finite number".into());
                        }
                    }
                    "color" => {
                        if matches!(val.tag, 0 | 0x06 | 0x28) {
                            if val.tag != 0 {
                                fields.push((vm.alloc_name("color"), val));
                            }
                        } else {
                            return Err("look 'color' must be text, color list, or null".into());
                        }
                    }
                    "appearance_flags" => {
                        if val.tag == 0x2a && val.as_f32().is_finite() {
                            fields.push((vm.alloc_name("appearance_flags"), val));
                        } else if val.tag != 0 {
                            return Err("look 'appearance_flags' must be a number".into());
                        }
                    }
                    "blend_mode" => {
                        if val.tag == 0x2a && val.as_f32().is_finite() {
                            fields.push((vm.alloc_name("blend_mode"), val));
                        } else if val.tag != 0 {
                            return Err("look 'blend_mode' must be a number".into());
                        }
                    }
                    "pixel_x" | "pixel_y" => {
                        if val.tag == 0x2a && val.as_f32().is_finite() {
                            fields.push((vm.alloc_name(&name), val));
                        } else if val.tag != 0 {
                            return Err(format!("look '{name}' must be a number"));
                        }
                    }
                    "dir" => {
                        if val.tag == 0x2a && val.as_f32().is_finite() {
                            has_dir = true;
                            fields.push((ids.dir, val));
                        } else if val.tag != 0 {
                            return Err("look 'dir' must be a number".into());
                        }
                    }
                    _ => {}
                }
            }
            if !has_layer {
                fields.push((ids.layer, Val::num(DEFAULT_LIQUID_LAYER)));
            }
            if !has_plane {
                fields.push((ids.plane, Val::num(DEFAULT_LIQUID_PLANE)));
            }
            let bits = AppearanceBits {
                visible: true,
                dir_valid: has_dir,
                preserve_dir: has_dir,
            };
            vm.intern_appearance(cx.frame, fields, bits)
        } else {
            return Err("look must be an associative list, appearance/image object, or null".into());
        };

        let plane_val = vm.appearance_field(app, ids.plane);
        let plane = if plane_val.tag == 0x2a && plane_val.as_f32().is_finite() {
            plane_val
        } else {
            Val::num(DEFAULT_LIQUID_PLANE)
        };
        self.base.insert((kind_id, band), app);
        self.base_plane.insert((kind_id, band), plane);
        Ok(())
    }

    pub(crate) fn has_look(&self, kind_id: u8, band: u8) -> bool {
        self.base.contains_key(&(kind_id, band))
    }

    pub(crate) fn overlay_for(
        &mut self,
        vm: &Vm<'_>,
        kind_id: u8,
        band: u8,
        plane_offset: u16,
    ) -> Option<Val> {
        let base_app = *self.base.get(&(kind_id, band))?;
        if plane_offset == 0 {
            return Some(base_app);
        }
        if let Some(&cached) = self.shifted.get(&(kind_id, band, plane_offset)) {
            return Some(cached);
        }
        let plane = *self
            .base_plane
            .get(&(kind_id, band))
            .unwrap_or(&Val::num(DEFAULT_LIQUID_PLANE));
        let shifted_plane = shift_plane(vm, plane, plane_offset);
        let frame: Frame = vm.standalone_frame(WORLD, 0);
        let shifted = vm.appearance_on_plane(&frame, base_app, shifted_plane);
        self.shifted.insert((kind_id, band, plane_offset), shifted);
        Some(shifted)
    }
}

fn shift_plane(vm: &Vm<'_>, plane: Val, offset: u16) -> Val {
    if offset == 0 || plane.tag != 0x2a {
        return plane;
    }
    let base = plane.as_f32();
    if !base.is_finite() || base == -32767.0 {
        return plane;
    }
    let normalized = if base == 0.0 { 0.0 } else { base };
    if plane_blacklisted(vm, plane) {
        Val::num(normalized)
    } else {
        Val::num(normalized - 100.0 * f32::from(offset))
    }
}
