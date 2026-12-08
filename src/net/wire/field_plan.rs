//! Frozen input projection for screen, image and animation records. Workers
//! deal only in raw values. Resource declarations and appearance IDs are
//! assigned by the ordinary encoders on the VM thread in publication order.
use super::*;
use crate::engine::world_read::WorldRead;
use crate::runtime::Fields;
use std::sync::OnceLock;

macro_rules! appearance_names {
    ($($variant:ident => $name:literal),+ $(,)?) => {
        #[derive(Clone, Copy)]
        enum Field { $($variant,)+ }
        const NAMES: &[&str] = &[$($name,)+];
        fn field_index(name: &str) -> Option<usize> {
            Some(match name {
                $($name => Field::$variant as usize,)+
                _ => return None,
            })
        }
    };
}

appearance_names! {
    Name => "name", Icon => "icon", State => "icon_state", Dir => "dir", Layer => "layer",
    ScreenLoc => "screen_loc", Verbs => "verbs", OverPointer => "mouse_over_pointer",
    DragPointer => "mouse_drag_pointer", DropPointer => "mouse_drop_pointer", Override => "override",
    Suffix => "suffix", Text => "text", Maptext => "maptext", Width => "maptext_width",
    Height => "maptext_height", MapX => "maptext_x", MapY => "maptext_y",
    Opacity => "opacity", Density => "density", MouseOpacity => "mouse_opacity",
    Movement => "animate_movement", Flags => "appearance_flags", Infra => "infra_luminosity",
    Luminosity => "luminosity", Invisibility => "invisibility", PixelX => "pixel_x",
    PixelY => "pixel_y", PixelW => "pixel_w", PixelZ => "pixel_z", Glide => "glide_size",
    Transform => "transform", Color => "color", Alpha => "alpha", Blend => "blend_mode",
    Plane => "plane", Source => "render_source", Target => "render_target", Vis => "vis_flags",
    IconW => "icon_w", IconZ => "icon_z", Filters => "filters",
}

#[derive(Clone, Copy)]
struct Defaults {
    ordinary: Option<Val>,
    live: Option<Val>,
}

/// One lazily built row per *used* class. Both the static field IDs and
/// inherited DMB defaults belong to this VM, including duplicate spellings.
pub(crate) struct AppearanceFieldSchema {
    aliases: Vec<Vec<u32>>,
    available: u64,
    classes: Vec<OnceLock<Box<[Defaults]>>>,
}

pub(in crate::net) struct AppearanceFieldPlan<'a> {
    schema: &'a AppearanceFieldSchema,
    dmb_defaults: &'a [Vec<(u32, Val)>],
}

#[derive(Clone, Copy)]
struct Input {
    own: Option<Val>,
    ordinary: Option<Val>,
    live: Option<Val>,
}

pub(in crate::net) struct PreparedAppearanceFields {
    values: Box<[Input]>,
    available: u64,
}

impl<'a> AppearanceFieldPlan<'a> {
    pub(in crate::net) fn new(vm: &'a Vm<'_>) -> Self {
        let schema = vm.wire_appearance_fields.get_or_init(|| {
            // Leave names the VM has never interned to the live path. A later
            // dynamic allocation must still be visible on its first lookup.
            let aliases: Vec<_> = NAMES.iter().map(|name| {
                if vm.string_ids(name).is_empty() { Vec::new() } else { field_ids(vm, name).to_vec() }
            }).collect();
            const { assert!(NAMES.len() <= 64); }
            let available = aliases.iter().enumerate().fold(0, |mask, (i, ids)| {
                mask | (u64::from(!ids.is_empty()) << i)
            });
            AppearanceFieldSchema {
                aliases, available,
                classes: (0..vm.world.class_parents.len()).map(|_| OnceLock::new()).collect(),
            }
        });
        Self { schema, dmb_defaults: &vm.dmb_defaults }
    }

    pub(in crate::net) fn prepare(
        &self, world: &WorldRead<'_>, object: u32, recorded: Option<&Fields>,
    ) -> Option<PreparedAppearanceFields> {
        // These objects have special allocated-field lookup in the live VM.
        // A retired object's historical fields still encode through that path.
        if crate::engine::tiles::is_tile(object) { return None; }
        let class = world.class_of(object)?;
        let defaults = self.schema.classes.get(class as usize)?.get_or_init(|| {
            let classes = world.classes();
            self.schema.aliases.iter().map(|ids| {
                let find = |keep_null| find_wire_default(
                    classes.defaults, self.dmb_defaults, classes.parents, class, ids, keep_null, false,
                );
                Defaults { ordinary: find(false), live: find(true) }
            }).collect()
        });
        let values = self.schema.aliases.iter().zip(defaults.iter()).map(|(ids, default)| {
            let get = |&field: &u32| match recorded {
                Some(fields) => fields.get(&field).copied(),
                None => world.own(object, field),
            };
            let own = ids.iter().find_map(get);
            let ordinary = match own {
                Some(v) if v.tag == 0 => ids.iter().filter_map(get).find(|v| v.tag != 0),
                other => other,
            }.or(default.ordinary);
            Input { own, ordinary, live: own.or(default.live) }
        }).collect();
        Some(PreparedAppearanceFields { values, available: self.schema.available })
    }
}

pub(in crate::net) struct PreparedAppearanceSource<'p, S> {
    pub(in crate::net) source: &'p S,
    pub(in crate::net) object: u32,
    pub(in crate::net) fields: Option<&'p PreparedAppearanceFields>,
}

impl<'a, S: AppearanceSource<'a>> AppearanceSource<'a> for PreparedAppearanceSource<'_, S> {
    fn vm(&self) -> &Vm<'a> { self.source.vm() }
    fn recorded(&self, id: u32) -> Option<&Fields> { self.source.recorded(id) }
    fn recorded_filters(&self, owner: u32) -> Option<&[(u32, Fields)]> { self.source.recorded_filters(owner) }
    fn prepared(&self, id: u32) -> Option<&PreparedAppearanceFields> {
        if id == self.object { self.fields } else { None }
    }
}

impl PreparedAppearanceFields {
    fn input(&self, name: &str) -> Option<&Input> {
        let i = field_index(name)?;
        (self.available & (1u64 << i) != 0).then(|| &self.values[i])
    }
    pub(in crate::net) fn own(&self, name: &str) -> Option<Option<Val>> {
        Some(self.input(name)?.own)
    }
    pub(in crate::net) fn field(&self, name: &str, honor_null: bool) -> Option<Option<Val>> {
        let input = self.input(name)?;
        Some(if honor_null { input.live } else { input.ordinary })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::jobs::{JobSystem, LinkWorkers};

    #[test]
    fn worker_inputs_publish_the_same_hud_and_preserve_screen_order() {
        crate::runtime::with_test_vm(|vm| {
            vm.engine.jobs = JobSystem::new(2);
            let name = vm.alloc_string("name".into());
            let screen = vm.alloc_string("screen".into());
            let alpha = vm.alloc_string("alpha".into());
            let pixel = vm.alloc_string("pixel_x".into());
            let label = Val { tag: 6, data: vm.alloc_string("panel".into()) };
            let heap = vm.heap();
            let a = heap.alloc(4, &[(name, label), (alpha, Val::null()), (pixel, Val::num(-3.0))]);
            let b = heap.alloc(4, &[(alpha, Val::num(37.0))]);
            let list = Val { tag: 0x28, data: vm.lists().create(
                vec![Val::object(b), Val::object(a), Val::object(b)], false,
            ) };
            let client = heap.alloc(0, &[(screen, list)]);
            let workers = LinkWorkers::default();
            let prepared = prepare_hud_fields(vm, [client, client].into_iter(), &workers);
            assert_eq!(prepared.len(), 2);
            let source = PreparedAppearanceSource { source: &*vm, object: a, fields: prepared.get(&a) };
            for &name in NAMES {
                assert_eq!(own_field(&source, a, name), own_field(vm, a, name));
                assert_eq!(field_any(&source, a, name), field_any(vm, a, name));
                assert_eq!(field_any_live(&source, a, name), field_any_live(vm, a, name));
            }
            let mut serial = capture_world_for_tests();
            let mut parallel = serial.clone();
            let (expected, ids) = serial.hud_from_vm(vm, &[], client, None, &HashMap::new());
            let (actual, recycled) = parallel.hud_from_vm(vm, &[], client, None, &prepared);
            assert_eq!(actual.placements.iter().map(|p| p.object_id).collect::<Vec<_>>(), [b, a, b]);
            assert_eq!((actual, recycled), (expected, ids));
        });
    }

    #[test]
    fn recorded_fields_take_precedence_in_prepared_images() {
        crate::runtime::with_test_vm(|vm| {
            let alpha = vm.alloc_string("alpha".into());
            let pixel = vm.alloc_string("pixel_x".into());
            let object = vm.heap().alloc(4, &[(alpha, Val::num(25.0)), (pixel, Val::num(9.0))]);
            let fields = Fields::from(vec![(alpha, Val::null()), (pixel, Val::num(2.0))]);
            let recorded = RecordedAppearance { vm, object, fields: &fields, filters: &[] };
            let plan = AppearanceFieldPlan::new(vm);
            let prepared = vm.engine.jobs.with_frozen_world(vm.world.shared(), |world, _| {
                plan.prepare(world, object, Some(&fields)).expect("ordinary arena object")
            });
            let source = PreparedAppearanceSource { source: &recorded, object, fields: Some(&prepared) };
            assert_eq!(field_any_live(&source, object, "alpha"), Some(Val::null()));
            assert_eq!(field_any(&source, object, "alpha"), Some(Val::num(255.0)));
            assert_eq!(field_any(&source, object, "pixel_x"), Some(Val::num(2.0)));
            let mut world_a = capture_world_for_tests();
            let mut sink_a = LiveOverlays::new(&mut world_a);
            let mut world_b = capture_world_for_tests();
            let mut sink_b = LiveOverlays::new(&mut world_b);
            assert_eq!(image_appearance_body(&source, &[], object, 41, &mut sink_a),
                image_appearance_body(&recorded, &[], object, 41, &mut sink_b));
        });
    }
}
