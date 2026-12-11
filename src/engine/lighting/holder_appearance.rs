//! Reviewed planned-interior lighting appearance. The turf contains a real
//! interned underlay throughout, so both the map publisher and a later DM
//! observation see the most recently displayed mask.
use super::TileLight;
use crate::engine::level::bridge::global;
use crate::runtime::{Frame, MapMutation, Val, Var, Vm, WORLD};
use std::collections::HashMap;

#[derive(Clone, Copy)]
pub(super) struct Template {
    class: u32,
    dark: Val,
    dark_list: Val,
    plane: Val,
    underlays: u32,
    state: u32,
    color: u32,
    plane_id: u32,
    luminosity: u32,
    area_lit: u32,
}

impl Template {
    pub(super) fn dark_fields(&self) -> (u32, u32, Val, Val) {
        (self.underlays, self.luminosity, self.dark, self.dark_list)
    }

    pub(super) fn same_dark(&self, other: &Self) -> bool {
        self.class == other.class
            && self.dark == other.dark
            && self.dark_list == other.dark_list
            && self.plane == other.plane
    }

    pub(super) fn paint_holder(
        &self, vm: &Vm, frame: &mut Frame, depth: usize, turf: u32, mask: Val, light: &TileLight,
    ) -> Result<bool, String> {
        let fields = PaintFields {
            class: self.class, underlays: self.underlays, plane: self.plane_id,
            state: self.state, color: self.color,
        };
        fields.paint(vm, frame, depth, turf, mask, self.plane, light)
    }

    pub(super) fn level_mask(vm: &Vm, z: i32) -> Option<Val> {
        // Statically declared GLOB members live in the compiled globals table.
        let name = "default_lighting_underlays_by_z";
        let table = global(vm, "GLOB")
            .and_then(|glob| vm.field_by_name(glob, name))
            .filter(|v| v.tag == 0x28)
            .or_else(|| global(vm, name).filter(|v| v.tag == 0x28))?;
        Some(vm.lists().index_get(table.data, Val::num(z as f32)))
    }

    pub(super) fn read(vm: &Vm, frame: &Frame, z: i32) -> Option<Self> {
        Self::from_mask(vm, frame, Self::level_mask(vm, z)?)
    }

    pub(super) fn from_mask(vm: &Vm, frame: &Frame, mask: Val) -> Option<Self> {
        if mask.tag != 0x29 {
            return None;
        }
        let class = vm.heap().class_of(mask.data)?;
        if vm.class_paths.get(class as usize)?.as_str() != "/mutable_appearance" {
            return None;
        }
        // Snapshotting a nested mutable entry could itself read a turf's
        // appearance. Reject before conversion while the caller owns the registry.
        let (over, under) = vm.layered_appearances(mask);
        if !over.is_empty() || !under.is_empty() {
            return None;
        }
        let base = vm.read_appearance(frame, mask);
        // The game's mask template contains only scalar properties and an icon.
        // A custom mutable transform, nested underlays, filters or color list
        // can have independent observers. Keep construction in DM in that case.
        if vm.appearances.borrow().entries[base.data as usize]
            .entries()
            .any(|(_, v)| matches!(v.tag, 0x28 | 0x29 | crate::runtime::FROZEN_TRANSFORM))
            || vm.appearance_bits(base).dir_valid
        {
            return None;
        }
        let sid = |name: &str| vm.alloc_name(name);
        let state = sid("icon_state");
        let color = sid("color");
        let plane_id = sid("plane");
        if vm.appearance_field(base, color).truthy() {
            return None;
        }
        let dark = vm.appearance_with_fields(frame, base, &[(state, text(vm, "lighting_dark"))]);
        Some(Self {
            class,
            dark,
            dark_list: vm.frozen_single_underlay(frame, dark),
            plane: vm.appearance_field(base, plane_id),
            underlays: vm.special_list_ids()[1],
            state,
            color,
            plane_id,
            luminosity: sid("luminosity"),
            area_lit: sid("area_has_base_lighting"),
        })
    }
}

/// Both synchronous receiver refresh and end-of-move publication use the same
/// field assignments on the same mutable mask and the same underlays list.
#[derive(Clone, Copy)]
pub(super) struct PaintFields {
    class: u32,
    underlays: u32,
    plane: u32,
    state: u32,
    color: u32,
}

impl PaintFields {
    pub(super) fn new(vm: &Vm) -> Self {
        Self {
            class: vm.text_to_path("/mutable_appearance").data,
            underlays: vm.special_list_ids()[1],
            plane: vm.alloc_name("plane"),
            state: vm.alloc_name("icon_state"),
            color: vm.alloc_name("color"),
        }
    }

    pub(super) fn template_plane(&self, vm: &Vm, frame: &Frame, mask: Val) -> Option<Val> {
        if mask.tag != 0x29 || vm.heap().class_of(mask.data)? != self.class { return None; }
        frame.set_cache(mask);
        vm.read_var(frame, &Var::Field(self.plane)).ok()
    }

    pub(super) fn paint(&self, vm: &Vm, frame: &mut Frame, depth: usize, turf: u32, mask: Val,
        plane: Val, light: &TileLight,
    ) -> Result<bool, String> {
        if mask.tag != 0x29 || vm.heap().class_of(mask.data) != Some(self.class) {
            return Ok(false);
        }
        let Some(list) = vm.heap().get(turf, self.underlays).filter(|v| v.tag == 0x28) else {
            return Ok(false);
        };
        if vm.overlay_list_owner(list.data) != Some((turf, true)) {
            return Ok(false);
        }
        let (state, color) = mask_fields(vm, light);
        vm.overlay_list_method("Remove", list.data, &[mask], frame).unwrap()?;
        frame.set_cache(mask);
        for (field, value) in [(self.plane, plane), (self.state, state), (self.color, color)] {
            vm.assign(frame, Var::Field(field), value, depth)?;
        }
        vm.overlay_list_method("Add", list.data, &[mask], frame).unwrap()?;
        Ok(true)
    }
}

fn text(vm: &Vm, name: &str) -> Val {
    Val {
        tag: 6,
        data: vm.alloc_name(name),
    }
}

fn set_luminosity(vm: &Vm, turf: u32, field: u32, visible: bool) -> bool {
    let value = Val::num(u8::from(visible) as f32);
    if vm.heap().get(turf, field) == Some(value) {
        return false;
    }
    vm.heap().set(turf, field, value);
    true
}

fn area_lit(vm: &Vm, turf: u32, field: u32) -> bool {
    vm.heap()
        .loc_of(turf)
        .and_then(|area| vm.heap().get(area, field))
        .is_some_and(|v| v.truthy())
}

#[derive(Clone, Copy)]
pub(super) struct Installed {
    class: u32,
    initial: Val,
    current: Val,
}

impl Installed {
    pub(super) fn dark_from_template(template: &Template) -> Self {
        Self {
            class: template.class,
            initial: template.dark,
            current: template.dark,
        }
    }

    pub(super) fn is_dark(&self, template: &Template) -> bool {
        self.initial == template.dark && self.current == template.dark
    }

    /// The caller owns the generation guard and notifies luminosity watchers
    /// after releasing its lighting registry borrow.
    pub(super) fn install(vm: &Vm, turf: u32, template: &Template) -> Option<(Self, bool)> {
        let under = template.underlays;
        // An existing list, even an empty one, may be a live DM alias. A
        // nonempty prototype also needs the regular remove/append ordering.
        if vm.heap().own(turf, under).is_some_and(|v| v.tag != 0)
            || vm
                .heap()
                .get(turf, under)
                .is_some_and(|v| v.tag != 0 && (v.tag != 0x28 || vm.lists().len(v.data) != 0))
        {
            return None;
        }
        vm.heap().set(turf, under, template.dark_list);
        let changed = set_luminosity(
            vm,
            turf,
            template.luminosity,
            area_lit(vm, turf, template.area_lit),
        );
        vm.world.note_mutation(MapMutation::Visual(turf));
        Some((
            Self {
                class: template.class,
                initial: template.dark,
                current: template.dark,
            },
            changed,
        ))
    }

    pub(super) fn render(
        &mut self,
        vm: &Vm,
        frame: &Frame,
        turf: u32,
        template: &Template,
        light: &TileLight,
    ) -> bool {
        let _site = crate::runtime::reclaim::Site::enter(crate::runtime::reclaim::SITE_LIGHTING);
        let next = if !light.lit && self.initial == template.dark {
            template.dark
        } else {
            let (state, color) = mask_fields(vm, light);
            // rd_apply changes only these three fields of the original mask.
            vm.appearance_with_fields(
                frame,
                self.initial,
                &[
                    (template.plane_id, template.plane),
                    (template.state, state),
                    (template.color, color),
                ],
            )
        };
        let new_mask = self.current != next;
        if new_mask {
            let list = if next == template.dark {
                template.dark_list
            } else {
                vm.frozen_single_underlay(frame, next)
            };
            vm.heap().set(turf, template.underlays, list);
            self.current = next;
        }
        let visible = light.lit || area_lit(vm, turf, template.area_lit);
        let changed = set_luminosity(vm, turf, template.luminosity, visible);
        if new_mask || changed {
            if let Some(trace) = &vm.engine.bridge.light_trace {
                let changes = u8::from(new_mask) | (u8::from(changed) << 1);
                trace.write(turf, "private_mask_repaint", None, Some(Val::num(f32::from(changes))), false);
            }
            vm.world.note_mutation(MapMutation::Visual(turf));
        }
        changed
    }

    /// Recreate the private mutable mask. It has the same immutable appearance
    /// already installed on the turf and owns its mutable color matrix.
    pub(super) fn materialize_mask(&self, vm: &Vm, turf: u32) -> Val {
        let frame = vm.standalone_frame(WORLD, 0);
        let mut defaults = HashMap::new();
        vm.image_defaults(self.class, &mut defaults);
        let mut fields: Vec<_> = defaults.into_iter().collect();
        fields.push((
            vm.type_field,
            Val {
                tag: 0x3f,
                data: self.class,
            },
        ));
        let object = vm.heap().alloc(self.class, &fields);
        vm.world.dir_set.init_image_family(object, self.class);
        let mask = Val::object(object);
        vm.image_builtin_new(mask, &[self.current], &frame)
            .expect("reviewed mutable appearance")
            .expect("builtin appearance copy");
        for field in ["icon_state", "color"] {
            let field = vm.alloc_name(field);
            vm.heap()
                .set(object, field, vm.appearance_field(self.current, field));
        }
        vm.own_installed_underlay(&frame, turf, self.current);
        mask
    }

    /// Explicit receiver removal before level release. Successful level release
    /// already clears the turf's field edges as part of generation retirement.
    pub(super) fn remove(&self, vm: &Vm, turf: u32) -> bool {
        vm.heap().unset(turf, vm.special_list_ids()[1]);
        let changed = set_luminosity(vm, turf, vm.alloc_name("luminosity"), true);
        vm.world.note_mutation(MapMutation::Visual(turf));
        changed
    }
}

fn mask_fields(vm: &Vm, light: &TileLight) -> (Val, Val) {
    if !light.lit {
        return (text(vm, "lighting_dark"), Val::null());
    }
    if transparent(&light.colors) {
        return (text(vm, "lighting_transparent"), Val::null());
    }
    let mut matrix = Vec::with_capacity(20);
    for [r, g, b] in light.colors {
        matrix.extend([r, g, b, 0.].map(Val::num));
    }
    matrix.extend([0., 0., 0., 1.].map(Val::num));
    (Val::null(), Val { tag: 0x28, data: vm.lists().create(matrix, false) })
}

fn transparent(c: &[[f32; 3]; 4]) -> bool {
    // Preserve DM's integer & and the evaluated order of its floating sum.
    let red = c.iter().fold(-1, |bits, corner| bits & corner[0] as i32);
    let gb = c
        .iter()
        .map(|rgb| rgb[1])
        .chain(c.iter().map(|rgb| rgb[2]))
        .sum::<f32>();
    red != 0 && gb == 8.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::lighting::with_lighting_fixture;

    #[test]
    fn transfer_detaches_mutable_mask_and_underlay_aliases() {
        with_lighting_fixture(0, |vm, _| {
            let class = vm
                .class_paths
                .iter()
                .position(|p| p == "/mutable_appearance")
                .unwrap() as u32;
            let plane = vm.alloc_name("plane");
            let frame = vm.standalone_frame(WORLD, 0);
            let default = vm.heap().alloc(class, &[(plane, Val::num(-102.))]);
            let template = Template::from_mask(vm, &frame, Val::object(default)).unwrap();
            let [a, b, aliased] = [1, 2, 3].map(|x| vm.turf_at(x, 1, 1).unwrap());
            let under = template.underlays;
            let nested = Val {
                tag: 0x28,
                data: vm.lists().create(vec![Val::object(a)], false),
            };
            vm.heap().set(default, under, nested);
            assert!(Template::from_mask(vm, &frame, Val::object(default)).is_none());
            let empty = Val {
                tag: 0x28,
                data: vm.lists().create(vec![], false),
            };
            vm.heap().set(aliased, under, empty);
            assert!(Installed::install(vm, aliased, &template).is_none());
            assert_eq!(vm.heap().get(aliased, under), Some(empty));
            let (mut first, _) = Installed::install(vm, a, &template).unwrap();
            let (mut second, _) = Installed::install(vm, b, &template).unwrap();
            assert_eq!(vm.heap().get(a, under), vm.heap().get(b, under));
            let light = TileLight {
                lit: true,
                colors: [[1., 0.25, 0.5]; 4],
            };
            first.render(vm, &frame, a, &template, &light);
            second.render(vm, &frame, b, &template, &light);
            let shared = vm.heap().get(b, under).unwrap();
            assert_eq!(vm.heap().get(a, under), Some(shared));
            // The VM may collect temporary build lists between render and observation.
            vm.collect_tick();
            assert_eq!(vm.lists().items(shared.data), [second.current]);
            let mask = first.materialize_mask(vm, a);
            assert_eq!(vm.read_appearance(&frame, mask), second.current);
            assert_eq!(vm.field_by_name(mask, "plane"), Some(Val::num(-102.)));
            let own = vm.heap().get(a, under).unwrap();
            assert_eq!(vm.overlay_list_owner(own.data), Some((a, true)));
            assert_ne!(own, shared);
            vm.lists().cut(own.data, 0..1);
            let matrix = vm.field_by_name(mask, "color").unwrap();
            vm.lists().set_at(matrix.data, 0, Val::num(0.));
            assert_ne!(vm.read_appearance(&frame, mask), second.current);
            assert_eq!(vm.lists().items(shared.data), [second.current]);
            let frozen = vm.appearance_field(second.current, template.color);
            assert_eq!(vm.lists().items(frozen.data)[0], Val::num(1.));
            // A bounded transfer paints the living mask in place. Preserve the
            // observed list and color aliases and any earlier underlay entries.
            let mut paint = vm.standalone_frame(WORLD, 0);
            vm.overlay_list_method("Add", own.data, &[template.dark, mask], &paint).unwrap().unwrap();
            assert!(template.paint_holder(vm, &mut paint, 0, a, mask, &light).unwrap());
            assert_eq!(vm.heap().get(a, under), Some(own));
            assert_eq!(vm.lists().items(own.data), [template.dark, second.current]);
            assert_eq!(vm.read_appearance(&frame, mask), second.current);
            assert_eq!(vm.lists().items(matrix.data)[0], Val::num(0.));
            assert_ne!(vm.field_by_name(mask, "color"), Some(matrix));
            second.remove(vm, b);
            assert!(vm.layered_appearances(Val::object(b)).1.is_empty());
        });
    }
}
