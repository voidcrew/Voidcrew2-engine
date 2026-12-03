use super::{BridgeCx, Val, api, class_field, field};
use crate::engine::planet::spec::TileClass;
use crate::runtime::Vm;
use std::collections::BTreeMap;

const QUEUED: u8 = 16;
const HTML_INITIAL_ICON: u32 = 1 << 13;

/// VM-local resource ID and matrix components. No borrowed DM references
/// survive certification; the installed matrix is owned by the image palette.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Smoothed {
    icon: u32,
    transform: [u32; 6],
    flags: u8,
    groups: Vec<i32>,
    smooth_with: Vec<i32>,
    state: String,
    pub(crate) no_rock_mask: bool,
}

fn matrix(cx: &BridgeCx, value: Val) -> Result<[u32; 6], String> {
    cx.vm
        .matrix_components(cx.frame, value)
        .filter(|m| m.iter().all(|n| n.is_finite()))
        .map(|m| m.map(f32::to_bits))
        .ok_or_else(|| "expected a finite six-component transform".into())
}

fn signature(s: &str) -> Result<Vec<i32>, String> {
    s.trim_end_matches(',')
        .split(',')
        .map(|word| {
            word.trim()
                .parse::<i32>()
                .ok()
                .filter(|&n| n >= 0)
                .ok_or_else(|| "expected turf-only smoothing group signature".into())
        })
        .collect()
}

fn init_flags(vm: &Vm, class: u32) -> u32 {
    class_field(vm, class, "flags_1").map_or(0, |v| v.as_f32() as u32) | 32
}

impl Smoothed {
    pub(super) fn parse(cx: &BridgeCx, class: u32, declaration: Val) -> Result<Self, String> {
        let vm = cx.vm;
        api::spec_fields(
            cx,
            declaration,
            &[
                "icon",
                "transform",
                "smoothing_groups",
                "canSmoothWith",
                "no_rock_mask",
            ],
        )?;
        let get = |key| field(cx, declaration, key);
        let icon = get("icon")?;
        if icon.tag != 0x0c || vm.icon_store.resource_name(icon.data).is_none() {
            return Err("smoothed icon must be a compiled resource".into());
        }
        let transform = matrix(cx, get("transform")?)?;
        let no_rock_mask = match api::arg_int(cx, &[get("no_rock_mask")?], 0)? {
            0 => false,
            1 => true,
            _ => return Err("no_rock_mask must be zero or one".into()),
        };
        let path = &vm.class_paths[class as usize];
        if no_rock_mask != super::super::bridge::mineral(path) {
            return Err(
                "smoothed mineral declarations require no_rock_mask; open turfs cannot request it"
                    .into(),
            );
        }
        let base = vm.text_to_path(if no_rock_mask {
            "/turf/closed"
        } else {
            "/turf/open"
        });
        for proc in ["smooth_icon", "bitmask_smooth", "set_smoothed_icon_state"] {
            let method = vm.class_method(class as usize, proc);
            if method.is_none()
                || base.tag != 0x0a
                || method != vm.class_method(base.data as usize, proc)
            {
                return Err(format!("unsupported smoothing implementation: {proc}"));
            }
        }
        let flags = class_field(vm, class, "smoothing_flags").ok_or("missing smoothing_flags")?;
        let flags =
            u8::try_from(api::arg_int(cx, &[flags], 0)?).map_err(|_| "invalid smoothing_flags")?;
        if flags & 3 == 0 || flags & !(1 | 2 | 8) != 0 {
            return Err("only turf bitmask smoothing is supported".into());
        }
        let groups = |key| -> Result<Vec<i32>, String> {
            let value = get(key)?;
            if class_field(vm, class, key) != Some(value) {
                return Err(format!("{key} differs from the compiled signature"));
            }
            signature(&api::arg_text(cx, &[value], 0)?)
        };
        let state = class_field(vm, class, "base_icon_state").ok_or("missing base_icon_state")?;
        Ok(Self {
            icon: icon.data,
            transform,
            flags,
            groups: groups("smoothing_groups")?,
            smooth_with: groups("canSmoothWith")?,
            state: api::arg_text(cx, &[state], 0)?,
            no_rock_mask,
        })
    }

    pub(crate) fn validate_recipe(&self, tile: &TileClass) -> Result<(), String> {
        if tile.smoothing_flags != self.flags
            || tile.smoothing_groups != self.groups
            || tile.can_smooth_with != self.smooth_with
            || tile.base_icon_state != self.state
            || !tile.icon_variants.is_empty()
        {
            return Err("worker smoothing recipe differs from the certified class".into());
        }
        Ok(())
    }

    fn sampled_field(&self, cx: &BridgeCx, key: &str, value: Val) -> Result<bool, String> {
        Ok(match key {
            "icon" => {
                value
                    == (Val {
                        tag: 0x0c,
                        data: self.icon,
                    })
            }
            "transform" => matrix(cx, value)? == self.transform,
            "overlays" => value.tag == 0x28 && api::list_items(cx, value)?.is_empty(),
            "smoothing_flags" => value == Val::num(f32::from(self.flags | QUEUED)),
            _ => return Err(format!("unknown appearance field {key}")),
        })
    }

    pub(super) fn check_probe_field(
        &self,
        cx: &BridgeCx,
        key: &str,
        value: Val,
    ) -> Result<bool, String> {
        if !matches!(key, "icon" | "transform" | "overlays" | "smoothing_flags") {
            return Ok(false);
        }
        if !self.sampled_field(cx, key, value)? {
            return Err(format!(
                "probe self.{key} differs from the smoothed declaration"
            ));
        }
        Ok(true)
    }

    pub(super) fn check_samples(
        &self,
        cx: &BridgeCx,
        class: u32,
        probe: Val,
        requested: i64,
    ) -> Result<(), String> {
        let samples = api::list_items(cx, field(cx, probe, "appearance_samples")?)?;
        if samples.len() as i64 != requested {
            return Err("incomplete unguarded appearance samples".into());
        }
        for sample in samples {
            for key in ["icon", "transform", "overlays", "smoothing_flags"] {
                self.check_probe_field(cx, key, field(cx, sample, key)?)?;
            }
            if field(cx, sample, "flags_1")? != Val::num(init_flags(cx.vm, class) as f32)
                || Some(field(cx, sample, "icon_state")?) != class_field(cx.vm, class, "icon_state")
            {
                return Err("unguarded constructor flags or icon state differ from class".into());
            }
        }
        Ok(())
    }

    pub(crate) fn check_image(
        &self,
        cx: &BridgeCx,
        class: u32,
        row: &mut BTreeMap<String, Val>,
    ) -> Result<(), String> {
        let mask = row.remove("no_rock_mask").unwrap_or_else(|| Val::num(0.));
        if mask != Val::num(u8::from(self.no_rock_mask) as f32) || row.contains_key("wall_overlay")
        {
            return Err("image mask differs from smoothed declaration".into());
        }
        if row.get("flags_1")
            != Some(&Val::num(
                (init_flags(cx.vm, class) | HTML_INITIAL_ICON) as f32,
            ))
        {
            return Err("smoothed row needs the post-smoothing initialization flags".into());
        }
        for key in ["icon", "transform"] {
            if !self.sampled_field(
                cx,
                key,
                *row.get(key).ok_or_else(|| format!("missing image {key}"))?,
            )? {
                return Err(format!(
                    "image {key} differs from the certified declaration"
                ));
            }
        }
        // A caller can mutate its own matrix after defining the image. Store a
        // private copy and reuse it across classes, gas contexts and junctions.
        let tiles = cx.vm.world.tiles.as_deref().ok_or("missing tile storage")?;
        let transform = tiles
            .cached_image_value(cx.vm.transform_id, |v| matrix(cx, v) == Ok(self.transform))
            .or_else(|| {
                cx.vm
                    .new_matrix(cx.frame, self.transform.map(f32::from_bits))
            })
            .ok_or("cannot intern image transform")?;
        row.insert("transform".into(), transform);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn certified_groups_match_the_worker_recipe_including_cross_class_links() {
        let claim = Smoothed {
            icon: 3,
            transform: [0; 6],
            flags: 9,
            groups: signature("0,63,").unwrap(),
            smooth_with: signature("53,63,64,65,75,").unwrap(),
            state: "loam".into(),
            no_rock_mask: false,
        };
        let mut tile = TileClass {
            smoothing_flags: 9,
            smoothing_groups: vec![0, 63],
            can_smooth_with: vec![53, 63, 64, 65, 75],
            base_icon_state: "loam".into(),
            ..Default::default()
        };
        assert!(claim.validate_recipe(&tile).is_ok());
        tile.can_smooth_with.pop();
        assert!(claim.validate_recipe(&tile).is_err());
        assert!(signature("-1,63,").is_err());
    }
}
