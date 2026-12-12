//! Typed call_ext entry points. Cache only string ids and registry entries, never DM references.
use super::jobs::JobHandle;
use crate::runtime::byondapi::ApiCall;
use crate::runtime::{
    Frame, LIST_TYPE, Val, Vm, WORLD_CONTENTS, builtin_type_path, vars_value,
};
use std::backtrace::Backtrace;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::sync::Once;

pub(crate) mod allocator;
mod screens;

pub(crate) const API_LEVEL: u32 = 1;
pub(crate) const LIBRARY: &str = "rustdream";
pub(crate) const ENV_NAME: &str = "RUSTDREAM_API";

pub(crate) struct BridgeCx<'v, 'a> {
    pub vm: &'v Vm<'a>,
    pub frame: &'v Frame,
    pub depth: usize,
    pub func: &'static str,
}

pub(crate) enum BridgeOut {
    Value(Val),
    Wait(JobHandle),
}

pub(crate) type BridgeResult = Result<BridgeOut, String>;
pub(crate) type BridgeFn = fn(&BridgeCx<'_, '_>, &[Val]) -> BridgeResult;

pub(crate) struct BridgeEntry {
    pub name: &'static str,
    pub system: &'static str,
    pub min_args: u8,
    pub max_args: u8,
    pub call: BridgeFn,
}

type Lookup = Result<&'static BridgeEntry, Rc<str>>;

pub(crate) struct Bridge {
    pub(crate) enabled: bool,
    test_functions: bool,
    pub(crate) light_trace: Option<Rc<crate::runtime::LightTrace>>,
    longest_test_call: Cell<(&'static str, u64)>,
    last_library: Cell<Option<(u32, bool)>>,
    functions: RefCell<HashMap<u32, Lookup>>,
    screen_classes: RefCell<Option<([u32; 2], Vec<bool>)>>,
}

impl Bridge {
    pub(super) fn from_env() -> Self {
        let mut bridge = Self::new(
            std::env::var("RUSTYOND_BRIDGE").as_deref() != Ok("0"),
            std::env::var("RUSTYOND_BRIDGE_TEST").as_deref() == Ok("1"),
        );
        if bridge.enabled && bridge.test_functions {
            bridge.light_trace = crate::runtime::LightTrace::from_env().map(Rc::new);
        }
        bridge
    }

    fn new(enabled: bool, test_functions: bool) -> Self {
        Self {
            enabled,
            test_functions,
            light_trace: None,
            longest_test_call: Cell::new(("", 0)),
            last_library: Cell::new(None),
            functions: RefCell::new(HashMap::new()),
            screen_classes: RefCell::new(None),
        }
    }

    pub(crate) fn api_level(&self, vm: &Vm) -> Val {
        if self.enabled {
            Val {
                tag: 0x06,
                data: vm.alloc_string(API_LEVEL.to_string()),
            }
        } else {
            Val::null()
        }
    }

    fn matches_library(&self, vm: &Vm, value: Val) -> bool {
        if !self.enabled || value.tag != 0x06 {
            return false;
        }
        if let Some((id, matched)) = self.last_library.get()
            && id == value.data
        {
            return matched;
        }
        let matched = vm.string_of(value.data) == LIBRARY;
        self.last_library.set(Some((value.data, matched)));
        matched
    }

    fn resolve(&self, id: u32, text: impl FnOnce(u32) -> String) -> Lookup {
        self.functions
            .borrow_mut()
            .entry(id)
            .or_insert_with(|| {
                let text = text(id);
                if let Some(name) = text.strip_prefix("byond:") {
                    let entries = super::SYSTEMS.iter().flat_map(|s| (s.entries)());
                    let tests = TEST_ENTRIES.iter().filter(|_| self.test_functions);
                    if let Some(entry) = entries.chain(tests).find(|e| e.name == name) {
                        return Ok(entry);
                    }
                    return Err(Rc::from(name));
                }
                Err(Rc::from(text))
            })
            .clone()
    }
}

// Capture the failing handler's stack before unwinding removes it. Preserve the
// process's original panic diagnostics on every other thread and outside bridge calls.
thread_local! { static PANIC_FUNCTION: Cell<Option<&'static str>> = const { Cell::new(None) }; }

fn install_panic_hook() {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if let Some(name) = PANIC_FUNCTION.get() {
                eprintln!("rustdream: {name}: {info}\n{}", Backtrace::force_capture());
            } else {
                previous(info);
            }
        }));
    });
}

pub(crate) fn try_call(
    vm: &Vm,
    f: &Frame,
    depth: usize,
    library: Val,
    function: Val,
    args: &[Val],
) -> Option<Result<ApiCall, String>> {
    let bridge = &vm.engine.bridge;
    if !bridge.matches_library(vm, library) {
        return None;
    }
    if function.tag != 0x06 {
        return Some(Err(
            "rustdream: <function>: expected a text function name".into()
        ));
    }
    install_panic_hook();
    let previous = PANIC_FUNCTION.replace(Some("<function>"));
    let result = catch_unwind(AssertUnwindSafe(|| {
        let entry = bridge
            .resolve(function.data, |id| vm.string_of(id))
            .map_err(|name| format!("rustdream: {name}: unknown function"))?;
        PANIC_FUNCTION.set(Some(entry.name));
        let (min, max) = (usize::from(entry.min_args), usize::from(entry.max_args));
        if !(min..=max).contains(&args.len()) {
            let expected = if min == max {
                min.to_string()
            } else {
                format!("{min}..{max}")
            };
            return Err(format!(
                "rustdream: {}: expected {expected} arguments, got {}",
                entry.name,
                args.len()
            ));
        }
        let cx = BridgeCx {
            vm,
            frame: f,
            depth,
            func: entry.name,
        };
        let start = bridge.test_functions.then(std::time::Instant::now);
        let result = (entry.call)(&cx, args);
        if let Some(start) = start {
            let us = start.elapsed().as_micros() as u64;
            if us > bridge.longest_test_call.get().1 {
                bridge.longest_test_call.set((entry.name, us));
            }
        }
        match result {
            Ok(BridgeOut::Value(value)) => Ok(ApiCall::Value(value)),
            Ok(BridgeOut::Wait(handle)) => Ok(ApiCall::Wait(handle)),
            Err(reason) => Err(format!("rustdream: {}: {reason}", cx.func)),
        }
    }));
    let name = PANIC_FUNCTION.replace(previous).unwrap_or("<function>");
    Some(result.unwrap_or_else(|payload| {
        if vm.serving_clients() {
            std::panic::resume_unwind(payload);
        }
        Err(format!("rustdream: {name}: internal error"))
    }))
}

fn argument(args: &[Val], i: usize, tag: u8, expected: &str) -> Result<Val, String> {
    args.get(i)
        .copied()
        .filter(|v| v.tag == tag)
        .ok_or_else(|| format!("argument {} must be {expected}", i + 1))
}

pub(crate) fn arg_num(_cx: &BridgeCx, args: &[Val], i: usize) -> Result<f32, String> {
    Ok(argument(args, i, 0x2a, "a number")?.as_f32())
}

pub(crate) fn arg_int(cx: &BridgeCx, args: &[Val], i: usize) -> Result<i64, String> {
    let n = arg_num(cx, args, i)?;
    // i64::MAX rounds UP to 2^63 in f32. Reject that endpoint before casting.
    if n.fract() != 0.0 || !(i64::MIN as f32..-(i64::MIN as f32)).contains(&n) {
        return Err(format!(
            "argument {} must be an integer in i64 range",
            i + 1
        ));
    }
    Ok(n as i64)
}

pub(crate) fn arg_text(cx: &BridgeCx, args: &[Val], i: usize) -> Result<String, String> {
    Ok(cx.vm.string_of(argument(args, i, 0x06, "text")?.data))
}

pub(crate) fn arg_class(cx: &BridgeCx, args: &[Val], i: usize) -> Result<u32, String> {
    let v = args.get(i).copied().unwrap_or_else(Val::null);
    let paths = cx.vm.class_paths;
    let named = |name: &str| paths.iter().position(|p| p == name).map(|i| i as u32);
    match v.tag {
        0x08..=0x0b | 0x20 | 0x3f | 0x59 => paths.get(v.data as usize).map(|_| v.data),
        0x3b if v.data == 0 => named("/client"),
        0x24 => builtin_type_path(v.data).and_then(named),
        _ if v == LIST_TYPE => named("/list"),
        _ => None,
    }
    .ok_or_else(|| format!("argument {} must be a type path with a class id", i + 1))
}

pub(crate) fn arg_object(cx: &BridgeCx, args: &[Val], i: usize) -> Result<u32, String> {
    let v = argument(args, i, 0x29, "an object")?;
    cx.frame.heap().exists(v.data).then_some(v.data)
        .ok_or_else(|| format!("argument {} must be a live object", i + 1))
}

pub(crate) fn list_items(cx: &BridgeCx, v: Val) -> Result<Vec<Val>, String> {
    if v.tag != 0x28 || (v != WORLD_CONTENTS && !cx.frame.lists().is_live(v.data)) {
        return Err("expected a list".into());
    }
    Ok(cx.frame.list_keys(v.data))
}

pub(crate) fn assoc_items(cx: &BridgeCx, v: Val) -> Result<Vec<(Val, Val)>, String> {
    let keys = list_items(cx, v)?;
    let proxy = cx.frame.world.vars_proxies.borrow().get(&v.data).copied();
    let lists = cx.frame.lists();
    keys.into_iter()
        .map(|key| {
            let value = match proxy {
                Some(p) if key.tag == 0x06 => Some(vars_value(cx.frame, p, key.data)),
                _ => lists.get(v.data, key),
            };
            value
                .map(|v| (key, v))
                .ok_or_else(|| "expected an associative list".into())
        })
        .collect()
}

pub(crate) fn spec_fields(
    cx: &BridgeCx,
    v: Val,
    allowed: &[&str],
) -> Result<Vec<(String, Val)>, String> {
    assoc_items(cx, v)?
        .into_iter()
        .map(|(key, value)| {
            if key.tag != 0x06 {
                return Err("spec keys must be text".into());
            }
            let name = cx.vm.string_of(key.data);
            if !allowed.contains(&name.as_str()) {
                return Err(format!("unknown spec key '{name}'"));
            }
            Ok((name, value))
        })
        .collect()
}

pub(crate) fn make_num(n: f64) -> Val {
    Val::num(n as f32)
}

pub(crate) fn make_text(cx: &BridgeCx, s: &str) -> Val {
    Val {
        tag: 0x06,
        data: cx.vm.alloc_string(s.to_owned()),
    }
}

pub(crate) fn make_list(cx: &BridgeCx, items: &[Val]) -> Val {
    Val {
        tag: 0x28,
        data: cx.frame.lists().create(items.to_vec(), false),
    }
}

pub(crate) fn make_assoc(cx: &BridgeCx, pairs: &[(&str, Val)]) -> Val {
    let list = make_list(cx, &[]);
    let lists = cx.frame.lists();
    for &(key, value) in pairs {
        lists.set(list.data, make_text(cx, key), value);
    }
    list
}

pub(crate) fn bridge_entries() -> &'static [BridgeEntry] {
    &[
        BridgeEntry {
            name: "rd_hello",
            system: "core",
            min_args: 0,
            max_args: 0,
            call: hello,
        },
        BridgeEntry {
            name: "rd_caps",
            system: "core",
            min_args: 0,
            max_args: 0,
            call: caps,
        },
        BridgeEntry {
            name: "rd_proc_owner",
            system: "core",
            min_args: 2,
            max_args: 3,
            call: |cx, args| {
                let class = arg_class(cx, args, 0)? as usize;
                let name = arg_text(cx, args, 1)?;
                let limit = if args.len() == 3 {
                    let n = arg_int(cx, args, 2)?;
                    Some(u16::try_from(n).ok().filter(|&n| n > 0)
                        .ok_or("expected 1..=65535 allowed same-type definitions")?)
                } else {
                    None
                };
                let Some((owner, mut method)) = cx.vm.class_method_with_owner(class, &name) else {
                    return Ok(BridgeOut::Value(Val::null()));
                };
                if let Some(mut remaining) = limit {
                    // A second body declared at exactly the same type path shadows
                    // the first, and ..() can reach it before the parent type.
                    while let Some(&Some(previous)) = cx.vm.previous_proc.get(method) {
                        remaining -= 1;
                        if remaining == 0 {
                            return Ok(BridgeOut::Value(Val::null()));
                        }
                        method = previous;
                    }
                }
                Ok(BridgeOut::Value(Val { tag: cx.vm.world.class_tags[owner], data: owner as u32 }))
            },
        },
        BridgeEntry {
            name: "rd_image_inherits_code",
            system: "core",
            min_args: 2,
            max_args: 2,
            call: |cx, args| {
                let class = arg_class(cx, args, 0)? as usize;
                let base = arg_class(cx, args, 1)? as usize;
                Ok(BridgeOut::Value(Val::num(cx.vm.image_inherits_code(class, base) as u8 as f32)))
            },
        },
        BridgeEntry {
            name: "rd_allocator_purge",
            system: "core",
            min_args: 0,
            max_args: 0,
            call: allocator_purge,
        },
        BridgeEntry {
            name: "rd_screen_objects",
            system: "core",
            min_args: 3,
            max_args: 3,
            call: screens::objects,
        },
    ]
}

fn hello(cx: &BridgeCx, _: &[Val]) -> BridgeResult {
    let text = format!("rustdream {} api {API_LEVEL}", env!("CARGO_PKG_VERSION"));
    Ok(BridgeOut::Value(make_text(cx, &text)))
}

/// Called by the game after a terrain unload has relinquished its footprint.
fn allocator_purge(cx: &BridgeCx, _: &[Val]) -> BridgeResult {
    let diagnostic = std::env::var_os("RUSTYOND_MEM_ALLOCATOR").is_some();
    let before = diagnostic.then(crate::runtime::progress::process_memory);
    let start = std::time::Instant::now();
    // A bridge call has live interpreter operands. Schedule reference reclamation
    // for the scheduler's complete root inventory, then return the VM purge time.
    cx.vm.request_unload_collection();
    allocator::collect_game_thread();
    let ms = start.elapsed().as_secs_f64() * 1000.;
    if let Some((_, private, _)) = before {
        eprintln!("[allocator-purge] {}", serde_json::json!({
            "ms": ms, "private_before": private,
            "private_after": crate::runtime::progress::process_memory().1,
        }));
    }
    Ok(BridgeOut::Value(make_num(ms)))
}

fn caps(cx: &BridgeCx, _: &[Val]) -> BridgeResult {
    let mut versions: Vec<_> = super::system_versions()
        .into_iter()
        .filter(|(name, _)| *name != "level" || cx.vm.world.tiles.is_some())
        .map(|(name, version)| (name, make_num(f64::from(version))))
        .collect();
    versions.push(("tag_index", Val::num(1.)));
    versions.push(("proc_owner", Val::num(2.)));
    versions.push(("allocator_purge", Val::num(1.)));
    versions.push(("screen_objects", Val::num(1.)));
    if versions.iter().any(|(name, _)| *name == "lighting") {
        versions.push(("light_publish_rects", Val::num(1.)));
        versions.push(("light_ambient_neighbors", Val::num(3.)));
        if cx.vm.world.tiles.is_some() {
            versions.push(("legacy_terrain_holder_batches", Val::num(1.)));
        }
    }
    if super::lighting::holders_available(cx.vm) {
        versions.push(("renderer_owned_holders", Val::num(1.)));
        versions.push(("light_retire_plan", Val::num(1.)));
        versions.push(("terrain_holder_batches", Val::num(1.)));
        versions.push(("level_lighting_bulk", Val::num(1.)));
        versions.push(("level_lighting_openings", Val::num(1.)));
    }
    if versions.iter().any(|(name, _)| *name == "level") {
        versions.push(("level_vertical", Val::num(2.)));
        versions.push(("level_see_through", Val::num(1.)));
        versions.push(("level_smoothed", Val::num(2.)));
        if versions.iter().any(|(name, _)| *name == "recipe") {
            versions.push(("recipe_perimeter", Val::num(1.)));
            versions.push(("recipe_ordered_air", Val::num(1.)));
        }
        versions.extend([("level_certify", Val::num(1.)), ("level_image", Val::num(3.)), ("level_lighting", Val::num(2.)),
            ("level_air", Val::num(1.)), ("region_all_type", Val::num(1.)), ("level_release_vertical", Val::num(1.)),
            ("level_commit_bands", Val::num(2.)), ("level_commit_concurrent", Val::num(1.)), ("level_commit_bulk", Val::num(1.)), ("level_edge_smooth", Val::num(1.)), ("level_eager_certify", Val::num(1.)), ("planet_populate_native", Val::num(1.)), ("level_stack", Val::num(1.)), ("planet_table", Val::num(1.)),
            ("level_cleanup", Val::num(4.)), ("level_cleanup_movables", Val::num(1.)), ("level_cleanup_seal", Val::num(2.)), ("level_pristine", Val::num(1.)),
            ("region_turfs_with", Val::num(1.)), ("stable_turf_refs", Val::num(1.)), ("level_area_lists", Val::num(1.)), ("level_legacy_table", Val::num(1.))]);
    }
    if versions.iter().any(|(name, _)| *name == "ruin") {
        versions.push(("template_footprint", Val::num(1.)));
    }
    Ok(BridgeOut::Value(make_assoc(cx, &versions)))
}

// Opt-in only in probe processes, including release builds.
const TEST_ENTRIES: &[BridgeEntry] = &[
    BridgeEntry {
        name: "rd_test_longest_call", system: "core", min_args: 0, max_args: 0,
        call: |cx, _| {
            let (name, us) = cx.vm.engine.bridge.longest_test_call.get();
            Ok(BridgeOut::Value(make_list(cx, &[make_text(cx, name), make_num(us as f64)])))
        },
    },
    BridgeEntry {
        name: "rd_test_level_sample",
        system: "core",
        min_args: 1,
        max_args: 1,
        call: level_sample,
    },
    BridgeEntry {
        name: "rd_test_trace_marker", system: "core", min_args: 1, max_args: 1,
        call: |cx, args| {
            if let Some(trace) = &cx.vm.engine.bridge.light_trace {
                trace.marker(cx.vm, &arg_text(cx, args, 0)?);
            }
            Ok(BridgeOut::Value(Val::null()))
        },
    },
    super::lighting::bridge::RECT_REFERENCE,
    super::level::bridge::FIXTURE,
    super::planet::bridge::WORKER_ROWS,
    super::planet::bridge::v2::PASSABILITY,
    BridgeEntry {
        name: "rd_test_panic",
        system: "core",
        min_args: 0,
        max_args: 0,
        call: |_, _| panic!("forced bridge probe panic"),
    },
    BridgeEntry {
        name: "rd_test_values",
        system: "core",
        min_args: 6,
        max_args: 6,
        call: test_values,
    },
];

// Sample inside the VM so driver pipe buffering and polling cannot move a boundary.
fn level_sample(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    use std::sync::OnceLock;
    use std::time::Instant;
    static START: OnceLock<Instant> = OnceLock::new();
    let ns = START.get_or_init(Instant::now).elapsed().as_nanos() as u64;
    let phase = arg_text(cx, args, 0)?;
    if let Some(trace) = &cx.vm.engine.bridge.light_trace {
        trace.marker(cx.vm, &phase);
    }
    let (rss, private, _) = crate::runtime::progress::process_memory();
    let (ticks, over_50_ms) = super::metrics::take_tick_summary();
    let tiles = cx.vm.world.tiles.as_ref().ok_or("sample requires a tile map")?;
    let (w,h,d) = tiles.dims();
    let bytes = (1..=d).map(|z| tiles.level_bytes(z)).sum::<usize>();
    eprintln!("LEVEL-SAMPLE {}", serde_json::json!({
        "phase": phase, "ns": ns, "rss": rss, "private": private, "dims": [w,h,d],
        "level_reserved": bytes, "tick": cx.vm.now.get(), "tick_summary": ticks, "tick_over_50_ms": over_50_ms,
    }));
    if phase == "ready" {
        cx.vm.boot_progress("probe_ready", true, None);
    }
    Ok(BridgeOut::Value(Val::null()))
}

fn test_values(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let number = arg_int(cx, args, 0)?;
    let text = arg_text(cx, args, 1)?;
    let class = arg_class(cx, args, 2)?;
    let object = arg_object(cx, args, 3)?;
    let items = list_items(cx, args[4])?;
    let fields = spec_fields(cx, args[5], &["v", "key"])?;
    let pairs: Vec<_> = fields.iter().map(|(k, v)| (k.as_str(), *v)).collect();
    let path = &cx.vm.class_paths[class as usize];
    Ok(BridgeOut::Value(make_list(
        cx,
        &[
            make_num(number as f64),
            make_text(cx, &text),
            make_text(cx, path),
            Val::object(object),
            make_list(cx, &items),
            make_assoc(cx, &pairs),
        ],
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn function_text_is_resolved_once_per_id_including_aliases_and_misses() {
        let bridge = Bridge::new(true, false);
        let reads = Cell::new(0);
        for id in [7, 8, 7, 9, 8, 9] {
            let result = bridge.resolve(id, |id| {
                reads.set(reads.get() + 1);
                if id == 9 {
                    "byond:missing"
                } else {
                    "byond:rd_hello"
                }
                .into()
            });
            assert_eq!(result.ok().map(|e| e.name), (id != 9).then_some("rd_hello"));
        }
        assert_eq!(reads.get(), 3);
    }
}
